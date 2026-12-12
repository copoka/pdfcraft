//! The RFC-0020 contract seams: `DocSchema` for the model half and `HubAdapter` for the session.
//!
//! Increment 1 named no trait: the contracts PR did not exist, and a local `DocSchema`-shaped
//! trait would have been a second protocol copy. `storytold/craft-libs#8139` now ships those
//! contracts as `craft-live`, so this module binds the existing projection to them instead of
//! inventing a wire: a change is serialised with the wire names `change.rs` already asserts
//! stable, and the contract decides only whether it travels as a lock-free operation or an
//! ordered command under the page-tree scope. These traits are the app-side seam over
//! `craft_live`; they add no message and no payload.
//!
//! The PDF mapping keeps its two classes: a merge-class change (a comment, a reply, a field value)
//! rides lock-free and is resolved when each replica applies it; a structural page change takes
//! the page-tree scope for the length of one submission, so two clients cannot renumber pages
//! concurrently. Presence and the two whole-string text properties use the contract's `Presence`
//! and `Texts` surfaces unchanged.
//!
//! The pin follows ADR-0016 §3: `craft-live` comes from `copoka/craft-libs` at `bd573ed6`
//! (PR `storytold/craft-libs#8139`) until that PR lands, recorded in `docs/collab/adapters.md`.

use std::sync::Arc;

use craft_live::{
    Body, DocumentId, Entry, Join, JoinRequest, Joined, Peer, PeerPresence, Presence, PresenceError, Role, SELECTION, Scope, Sequence,
    Session as LiveSession, SessionError, SessionId, TextError, TextId, Texts,
};
use serde_json::Value;

use crate::apply::{Access, AdapterError, PdfAdapter};
use crate::change::{ChangeClass, PdfChange};
use crate::presence::{self, PAGE_KIND, PageSelection, Room};
use crate::schema::PdfSchema;

/// The lock-free kind a merge-class change travels under. The relay never reads the payload.
pub const MERGE_KIND: &str = "pdf.change";

/// The scope a structural page change locks while it is submitted.
pub const PAGE_TREE_SCOPE: &str = "pdf.page-tree";

/// How long one submission holds the page-tree scope; the release follows the submit at once.
pub const LOCK_TTL_MS: u64 = 30_000;

/// The model half of the adapter, as the session contracts call it.
pub trait DocSchema {
    /// The contract body that carries one change.
    fn body(&self, change: &PdfChange) -> Result<Body, AdapterError>;

    /// The change a sequenced entry carries.
    fn change(&self, body: &Body) -> Result<PdfChange, AdapterError>;

    /// The text a whole-string change addresses, when it is one of the two `Texts` properties.
    fn text_id(&self, change: &PdfChange) -> Option<TextId>;
}

impl DocSchema for PdfSchema {
    fn body(&self, change: &PdfChange) -> Result<Body, AdapterError> {
        let payload = serde_json::to_vec(&change.to_value()).map_err(|error| AdapterError::Invalid(error.to_string()))?;
        Ok(match change.class() {
            ChangeClass::Merge => Body::Crdt { kind: MERGE_KIND.to_owned(), payload },
            ChangeClass::Structural => Body::Command { scope: Scope::new(PAGE_TREE_SCOPE), payload },
        })
    }

    fn change(&self, body: &Body) -> Result<PdfChange, AdapterError> {
        let payload = match body {
            Body::Crdt { kind, payload } if kind == MERGE_KIND => payload,
            Body::Command { scope, payload } if scope.as_str() == PAGE_TREE_SCOPE => payload,
            Body::Crdt { kind, .. } => return Err(AdapterError::Unsupported(format!("the lock-free kind `{kind}`"))),
            Body::Command { scope, .. } => return Err(AdapterError::Unsupported(format!("the ordered scope `{scope}`"))),
            Body::Frame(_) => return Err(AdapterError::Unsupported("an opaque frame".to_owned())),
        };
        let value: Value = serde_json::from_slice(payload).map_err(|error| AdapterError::Invalid(error.to_string()))?;
        PdfChange::from_value(&value)
    }

    fn text_id(&self, change: &PdfChange) -> Option<TextId> {
        match change {
            PdfChange::SetAnnotationContents { name, .. } => Some(TextId::new(format!("text:annotation:{name}"))),
            PdfChange::SetFieldValue { name, .. } => Some(TextId::new(format!("text:field:{name}"))),
            _ => None,
        }
    }
}

/// The session half of the adapter: a participant joined through the live contract.
pub trait HubAdapter {
    fn document(&self) -> &DocumentId;

    fn session(&self) -> &SessionId;

    fn peer(&self) -> &Peer;

    fn access(&self) -> Access;

    fn sequence(&self) -> Sequence;

    /// Submit one change under this participant's role.
    fn submit(&mut self, change: PdfChange) -> Result<Sequence, AdapterError>;

    /// Apply one sequenced entry to a replica.
    fn apply_entry(&self, replica: &mut PdfAdapter, entry: &Entry) -> Result<(), AdapterError>;

    /// Publish ephemeral state; allowed without edit permission.
    fn publish(&self, kind: &str, payload: Vec<u8>) -> Result<(), AdapterError>;

    /// Everyone's latest presence.
    fn peers(&self) -> Result<Vec<PeerPresence>, AdapterError>;

    /// Read a whole-string property back through the contract's `Texts` surface.
    fn text(&self, change: &PdfChange) -> Result<Option<String>, AdapterError>;

    fn leave(&mut self) -> Result<(), AdapterError>;
}

/// A PDF participant joined through the RFC-0020 session contract.
pub struct PdfSession<H> {
    hub: Arc<H>,
    document: DocumentId,
    access: Access,
    joined: Joined,
    sequence: Sequence,
}

impl<H: LiveSession + Presence + Texts> PdfSession<H> {
    /// Join a document. The relay grants the session, the replica and the tail the caller missed.
    pub fn join(hub: Arc<H>, document: DocumentId, display: &str, access: Access, resume: Join) -> Result<Self, AdapterError> {
        let request = JoinRequest { display: display.to_owned(), role: role(access), resume };
        let joined = hub.join(&document, &request).map_err(session_error)?;
        Ok(Self { hub, document, access, sequence: joined.sequence, joined })
    }

    /// The entries the relay handed over at join, oldest first.
    pub fn tail(&self) -> &[Entry] {
        &self.joined.tail
    }

    /// Apply the join tail to a replica; the count is what was replayed.
    pub fn replay(&self, replica: &mut PdfAdapter) -> Result<usize, AdapterError> {
        for entry in &self.joined.tail {
            self.apply_entry(replica, entry)?;
        }
        Ok(self.joined.tail.len())
    }

    /// Create the text behind a whole-string change, if it is one.
    pub fn create_text(&self, change: &PdfChange) -> Result<Option<TextId>, AdapterError> {
        let Some(id) = PdfSchema.text_id(change) else { return Ok(None) };
        self.hub.create(&self.document, &id).map_err(text_error)?;
        Ok(Some(id))
    }

    /// The interface's room: the join's participant and every peer's latest ephemeral state.
    ///
    /// This is the live feed `PresenceView` draws; nothing on it touches the document, and a
    /// view-only session reads it like any other.
    pub fn room(&self) -> Result<Room, AdapterError> {
        let snapshot = self.hub.snapshot(&self.document).map_err(presence_error)?;
        Ok(presence::room(&self.joined.peer, self.access, &snapshot))
    }

    /// Publish the page this reader is on. Latest-wins, never journaled.
    pub fn publish_page(&self, page: usize) -> Result<(), AdapterError> {
        self.publish(PAGE_KIND, page.to_string().into_bytes())
    }

    /// Publish this reader's selection, or `None` to clear it.
    pub fn publish_selection(&self, selection: Option<&PageSelection>) -> Result<(), AdapterError> {
        match selection {
            Some(selection) => self.publish(SELECTION, selection.to_payload()),
            None => self.publish(SELECTION, b"null".to_vec()),
        }
    }
}

impl<H: LiveSession + Presence + Texts> HubAdapter for PdfSession<H> {
    fn document(&self) -> &DocumentId {
        &self.document
    }

    fn session(&self) -> &SessionId {
        &self.joined.session
    }

    fn peer(&self) -> &Peer {
        &self.joined.peer
    }

    fn access(&self) -> Access {
        self.access
    }

    fn sequence(&self) -> Sequence {
        self.sequence
    }

    fn submit(&mut self, change: PdfChange) -> Result<Sequence, AdapterError> {
        if self.access == Access::View || (self.access == Access::Comment && !change.is_annotation()) {
            return Err(AdapterError::Forbidden);
        }
        let body = PdfSchema.body(&change)?;
        let sequence = match body {
            Body::Command { scope, payload } => {
                self.hub.acquire(&self.document, &self.joined.session, &scope, LOCK_TTL_MS).map_err(session_error)?;
                let submitted = self.hub.submit(&self.document, &self.joined.session, Body::Command { scope: scope.clone(), payload });
                let released = self.hub.release(&self.document, &self.joined.session, &scope);
                let sequence = submitted.map_err(session_error)?;
                released.map_err(session_error)?;
                sequence
            }
            other => self.hub.submit(&self.document, &self.joined.session, other).map_err(session_error)?,
        };
        self.sequence = sequence;
        Ok(sequence)
    }

    fn apply_entry(&self, replica: &mut PdfAdapter, entry: &Entry) -> Result<(), AdapterError> {
        let change = PdfSchema.change(&entry.body)?;
        replica.apply(change).map(|_| ())
    }

    fn publish(&self, kind: &str, payload: Vec<u8>) -> Result<(), AdapterError> {
        self.hub.publish(&self.document, &self.joined.session, kind, payload).map_err(presence_error)
    }

    fn peers(&self) -> Result<Vec<PeerPresence>, AdapterError> {
        self.hub.snapshot(&self.document).map_err(presence_error)
    }

    fn text(&self, change: &PdfChange) -> Result<Option<String>, AdapterError> {
        let Some(id) = PdfSchema.text_id(change) else { return Ok(None) };
        self.hub.text(&self.document, &id).map(Some).map_err(text_error)
    }

    fn leave(&mut self) -> Result<(), AdapterError> {
        LiveSession::leave(&*self.hub, &self.document, &self.joined.session).map_err(session_error)
    }
}

fn role(access: Access) -> Role {
    match access {
        Access::View => Role::View,
        Access::Comment => Role::Comment,
        Access::Edit => Role::Edit,
    }
}

fn session_error(error: SessionError) -> AdapterError {
    match error {
        SessionError::ReadOnly => AdapterError::Forbidden,
        SessionError::Locked { scope, holder } => AdapterError::Conflict(format!("scope {scope} is locked by {holder}")),
        SessionError::LockRequired(scope) => AdapterError::Conflict(format!("scope {scope} must be locked first")),
        SessionError::SequenceAhead => AdapterError::Conflict("the relay sequence is behind the join".to_owned()),
        other => AdapterError::Live(other.to_string()),
    }
}

fn presence_error(error: PresenceError) -> AdapterError {
    AdapterError::Live(error.to_string())
}

fn text_error(error: TextError) -> AdapterError {
    AdapterError::Live(error.to_string())
}
