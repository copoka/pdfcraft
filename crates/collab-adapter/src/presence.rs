//! The live presence feed: the contract's `Presence` surface as a room the interface can draw.
//!
//! `craft_live::Presence` stores latest-wins state per peer and kind, opaque to the relay and
//! never journaled. The app names the kinds; this module fixes them for PDF, so a [`PdfSession`]
//! is the only source of the room and `PresenceView` in `ui-egui` no longer needs a local seam.
//!
//! Two kinds carry the interface's data:
//!
//! - [`PAGE_KIND`] — the page the peer is working on, a decimal string;
//! - `craft_live::SELECTION` — a JSON [`PageSelection`]: the page plus the selected rectangles in
//!   that page's view-space points. The contract keeps the payload opaque; the shape is ours.
//!
//! A payload the app cannot read is dropped and the peer stays. Presence is best effort, and one
//! client's version skew must not empty the participants row. Nothing here edits a document: a
//! session that may only read still publishes and still appears.

use craft_live::{PeerPresence, Role as ContractRole, SELECTION};
use serde_json::{Value, json};

use crate::apply::Access;

/// The app-chosen presence kind that carries a peer's page.
pub const PAGE_KIND: &str = "pdf.page";

/// A selection on one page, in that page's view-space points (`x0, y0, x1, y1`, y down).
///
/// A text selection is a list of line rectangles, the same model the canvas paints for a local
/// selection (RFC-0020 surface 1, `adapters.md` §2).
#[derive(Clone, Debug, PartialEq)]
pub struct PageSelection {
    /// 0-based page index, as the adapter addresses pages.
    pub page: usize,
    /// The selected rectangles on that page.
    pub rects: Vec<[f32; 4]>,
}

impl PageSelection {
    /// The bytes this selection travels as under `craft_live::SELECTION`.
    pub fn to_payload(&self) -> Vec<u8> {
        serde_json::to_vec(&json!({ "page": self.page, "rects": self.rects })).unwrap_or_default()
    }

    /// Read a selection back, if the payload is one this app wrote.
    pub fn from_payload(payload: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(payload).ok()?;
        let page = usize::try_from(value.get("page")?.as_u64()?).ok()?;
        let rects = value
            .get("rects")?
            .as_array()?
            .iter()
            .map(|rect| {
                let points = rect.as_array()?;
                if points.len() != 4 {
                    return None;
                }
                let mut out = [0.0_f32; 4];
                for (slot, point) in out.iter_mut().zip(points) {
                    *slot = point.as_f64()? as f32;
                }
                Some(out)
            })
            .collect::<Option<Vec<_>>>()?;
        Some(PageSelection { page, rects })
    }
}

/// One participant as the room shows them.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomPeer {
    /// The session's identifier for the person; the source of their colour.
    pub id: String,
    /// A display name, never an identity.
    pub name: String,
    /// What they may do here, as the relay granted it.
    pub access: Access,
    /// The page they are working on, when they published one.
    pub page: Option<usize>,
    /// What they have selected, when they published it.
    pub selection: Option<PageSelection>,
}

impl RoomPeer {
    fn from_contract(peer: &craft_live::Peer) -> Self {
        RoomPeer { id: peer.id.as_str().to_owned(), name: peer.display.clone(), access: access(peer.role), page: None, selection: None }
    }

    /// Fold one latest-wins value into this peer; one unreadable payload changes nothing.
    fn apply(&mut self, kind: &str, payload: &[u8]) {
        match kind {
            PAGE_KIND => {
                if let Some(page) = std::str::from_utf8(payload).ok().and_then(|text| text.parse().ok()) {
                    self.page = Some(page);
                }
            }
            SELECTION => self.selection = PageSelection::from_payload(payload),
            _ => {}
        }
    }
}

/// Who is here: the local participant and everybody else's latest state.
///
/// Only peers that published at least one kind appear, which is exactly the contract's snapshot:
/// a participant that has not spoken yet is not in the room's ephemeral state.
#[derive(Clone, Debug, PartialEq)]
pub struct Room {
    /// The local participant, as the join named it.
    pub me: RoomPeer,
    /// Everybody else, ordered by identifier so two readers draw the same row.
    pub peers: Vec<RoomPeer>,
}

/// Assemble the room from the join's peer and the relay's latest-wins snapshot.
///
/// The local session's own entries are skipped: the pane draws the local reader from the join,
/// not from a publish it may not have made yet.
pub(crate) fn room(me: &craft_live::Peer, access: Access, snapshot: &[PeerPresence]) -> Room {
    let mut local = RoomPeer::from_contract(me);
    local.access = access;
    let mut peers: Vec<RoomPeer> = Vec::new();
    for value in snapshot {
        if value.peer.id == me.id {
            continue;
        }
        match peers.iter_mut().find(|peer| peer.id == value.peer.id.as_str()) {
            Some(peer) => peer.apply(&value.kind, &value.payload),
            None => {
                let mut peer = RoomPeer::from_contract(&value.peer);
                peer.apply(&value.kind, &value.payload);
                peers.push(peer);
            }
        }
    }
    peers.sort_by(|a, b| a.id.cmp(&b.id));
    Room { me: local, peers }
}

/// The contract role as the addressee's access. The app enforces it again before any change.
pub const fn access(role: ContractRole) -> Access {
    match role {
        ContractRole::View => Access::View,
        ContractRole::Comment => Access::Comment,
        ContractRole::Edit => Access::Edit,
    }
}
