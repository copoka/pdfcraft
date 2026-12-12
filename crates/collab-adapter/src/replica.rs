//! The app's edit path through a joined room: one session and the replica it edits.
//!
//! Increment 1.14 left `RoomBase` as the Save's copy of the room, but the window still edited its
//! own build and the room never saw those edits. This is the seam that closes it: an engine
//! `Edit` the window applies is first mapped onto a [`PdfChange`], submitted through the joined
//! [`PdfSession`], applied to the session's [`PdfAdapter`], and only then applied to the window as
//! the edit the room accepted (a comment carries the `/NM` the room names, a text edit the value
//! `Texts` resolved). An edit the projection cannot represent is refused before anything changes
//! (`adapters.md` §4), and a remote entry is applied to the same replica and handed back as the
//! window edit that shows it.
//!
//! The two whole-string properties travel through [`crate::text`], as `Texts` operations: the
//! local editor's typed value is what the engine merges, not a compare-and-set. Everything else
//! is a merge-class change or, for pages, an ordered command under the page-tree scope.
//!
//! A document without a replica keeps the single-user edit path unchanged: [`Replica`] is only
//! attached when the app's edits joined the session.

use std::sync::Arc;

use craft_live::{Entry, Presence, Session as LiveSession, TextOp, Texts};
use pdfcraft_engine::{Edit, FieldValue, FormFieldKind, NewAnnotation, Shape, Style};

use crate::apply::{AdapterError, Applied, PdfAdapter, field_value};
use crate::change::{Mark, PdfChange, StyleOverride};
use crate::hub::{DocSchema, HubAdapter, PdfSession};
use crate::schema::PdfSchema;
use crate::text::{TextBody, TextTarget};
use crate::view::PdfView;

/// What one submitted edit produced: the window edit the app applies, and the entries the relay
/// sequenced (a text edit is several operations; a change is one).
#[derive(Clone, Debug)]
pub struct Submitted {
    pub window: Edit,
    pub entries: Vec<Entry>,
}

/// The inverse of one locally submitted edit, as the room's undo runs it: a reverse change
/// submitted as an ordinary operation, or the `Texts` operations that put a property back. Never
/// a snapshot: the room's document is the authority, so an undo is a new edit that only touches
/// what this participant changed.
#[derive(Clone, Debug)]
enum Inverse {
    Change(PdfChange),
    Batch(Vec<PdfChange>),
    Text { target: TextTarget, ops: Vec<TextOp> },
}

/// The window's edit path when its document joined a room. `DocView` holds one as a trait object;
/// `PdfReplica` is the implementation over a joined [`PdfSession`].
pub trait Replica {
    /// The room's merge-class projection, as this replica sees it.
    fn view(&self) -> PdfView;

    /// The room's base, as Commit publishes it: every participant's accepted changes.
    fn base(&self) -> Result<Vec<u8>, AdapterError>;

    /// Publish one window edit through the room and apply it to this replica. The returned
    /// [`Submitted::window`] is what the window applies; an edit outside the projection is
    /// refused before the document changes.
    fn submit(&mut self, edit: &Edit) -> Result<Submitted, AdapterError>;

    /// Apply the entries the transport handed over since the last call and return the window
    /// edits that show them, in order.
    fn receive(&mut self, entry: &Entry) -> Result<Option<Edit>, AdapterError>;

    /// Read what the relay accepted after this replica's sequence (the in-process relay has no
    /// push channel) and return the window edits that show it.
    fn catch_up(&mut self) -> Result<Vec<Edit>, AdapterError>;

    /// Whether this participant has an edit of its own to undo (a remote edit is never undone by
    /// someone else's Undo).
    fn can_undo(&self) -> bool;

    /// Undo this participant's last edit as a new operation: an added comment is deleted, a
    /// deleted one restored from its body, a whole-string property put back by its inverse
    /// `Texts` operations, a page change reversed. Returns the window edits that show it; empty
    /// when there is nothing of this participant's to undo.
    fn undo(&mut self) -> Result<Vec<Edit>, AdapterError>;
}

/// One participant's replica: the joined session and the document it edits.
pub struct PdfReplica<H> {
    session: PdfSession<H>,
    replica: PdfAdapter,
    next_name: u64,
    /// The window edits the join's tail produced: the app applies them on its first poll, so a
    /// late joiner starts from the room and shows what it replayed.
    pending: Vec<Edit>,
    /// This participant's own submitted edits, newest last: the room's per-user undo. A remote
    /// entry never enters it, so Undo never takes back someone else's change.
    history: Vec<Inverse>,
}

impl<H: LiveSession + Presence + Texts> PdfReplica<H> {
    /// Bind a joined session to the replica its edits apply to. The join's tail is applied first,
    /// so a late joiner starts from the room and not from the file alone; the edits that show it
    /// wait for the window's first poll.
    pub fn new(session: PdfSession<H>, replica: PdfAdapter) -> Result<Self, AdapterError> {
        let mut this = Self { session, replica, next_name: 0, pending: Vec::new(), history: Vec::new() };
        let tail = this.session.tail().to_vec();
        for entry in &tail {
            if let Some(edit) = this.receive(entry)? {
                this.pending.push(edit);
            }
        }
        // `Texts` values are not journaled: read them back and hand the window the writes that
        // changed, so a late joiner shows the current comment bodies and field values too.
        let before = this.replica.view();
        this.session.sync_texts(&mut this.replica)?;
        let after = this.replica.view();
        for annotation in &after.annotations {
            let Some(name) = annotation.name.as_ref() else { continue };
            let previous = before.annotation(name).and_then(|annotation| annotation.contents.as_deref());
            if previous != annotation.contents.as_deref() {
                this.pending.push(Edit::SetAnnotationContents {
                    page: annotation.page,
                    index: annotation.index,
                    text: annotation.contents.clone().unwrap_or_default(),
                });
            }
        }
        for field in &after.fields {
            let previous = before.field(&field.name).and_then(|field| field.value.as_deref());
            if previous != field.value.as_deref() {
                this.pending.push(Edit::SetFieldValue {
                    name: field.name.clone(),
                    value: field_value(field_kind(&field.kind)?, field.value.as_deref().unwrap_or("")),
                });
            }
        }
        Ok(this)
    }

    /// A name for a comment the window adds: the room addresses it by `/NM`, so every replica
    /// writes the one this author chose.
    fn name(&mut self) -> String {
        let number = self.next_name;
        self.next_name = self.next_name.saturating_add(1);
        format!("{}-c{number}", self.session.peer().id.as_str())
    }

    /// The annotation at an engine address, as the room names it.
    fn annotation_name(view: &PdfView, page: usize, index: usize) -> Result<String, AdapterError> {
        view.annotation_at(page, index)
            .and_then(|annotation| annotation.name.clone())
            .ok_or_else(|| AdapterError::Conflict(format!("there is no named comment at page {page}, annot {index}")))
    }

    /// One window edit as the model change the room carries.
    fn change(&mut self, edit: &Edit, view: &PdfView) -> Result<PdfChange, AdapterError> {
        match edit {
            Edit::AddAnnotation(new) => {
                let name = self.name();
                add_change(new, &name)
            }
            Edit::AddAnnotationNamed(new, name) => add_change(new, name),
            Edit::SetAnnotationContents { page, index, text } => {
                let name = Self::annotation_name(view, *page, *index)?;
                Ok(PdfChange::SetAnnotationContents { name, text: text.clone() })
            }
            Edit::SetFieldValue { name, value } => Ok(PdfChange::SetFieldValue { name: name.clone(), value: text_value(value)? }),
            Edit::ReplyToAnnotation { page, index, text, author } => {
                let name = self.name();
                let parent = Self::annotation_name(view, *page, *index)?;
                Ok(PdfChange::Reply { name, parent, text: Some(text.clone()), author: author.clone(), state: None })
            }
            Edit::ReplyToAnnotationNamed { page, index, text, author, name } => {
                let parent = Self::annotation_name(view, *page, *index)?;
                Ok(PdfChange::Reply { name: name.clone(), parent, text: Some(text.clone()), author: author.clone(), state: None })
            }
            Edit::SetAnnotationStatus { page, index, state, author } => {
                let name = self.name();
                let parent = Self::annotation_name(view, *page, *index)?;
                Ok(PdfChange::Reply { name, parent, text: None, author: author.clone(), state: Some(*state) })
            }
            Edit::SetAnnotationStatusNamed { page, index, state, author, name } => {
                let parent = Self::annotation_name(view, *page, *index)?;
                Ok(PdfChange::Reply { name: name.clone(), parent, text: None, author: author.clone(), state: Some(*state) })
            }
            Edit::DeleteAnnotation { page, index } => Ok(PdfChange::DeleteAnnotation { name: Self::annotation_name(view, *page, *index)? }),
            Edit::RotatePages { pages, degrees } if !pages.is_empty() => Ok(PdfChange::RotatePages { pages: pages.clone(), degrees: *degrees }),
            Edit::DeletePages { pages } if !pages.is_empty() => Ok(PdfChange::DeletePages { pages: pages.clone() }),
            Edit::DuplicatePages { pages, at } if !pages.is_empty() => Ok(PdfChange::DuplicatePages { pages: pages.clone(), at: *at }),
            other => Err(AdapterError::Unsupported(format!("the `{}` edit in a room", other.label()))),
        }
    }

    /// Publish a whole-string edit through `Texts`, apply the resolved value to this replica and
    /// hand the window the write the relay now holds. The target and its inverse operations are
    /// the per-user undo: a new submission of the inverse, never a reverted snapshot.
    fn submit_text(&mut self, change: &PdfChange, view: &PdfView) -> Result<(Edit, Vec<Entry>, TextTarget, Vec<TextOp>), AdapterError> {
        let (target, from) = match change {
            PdfChange::SetAnnotationContents { name, .. } => {
                (TextTarget::Annotation(name.clone()), view.annotation(name).and_then(|annotation| annotation.contents.clone()).unwrap_or_default())
            }
            PdfChange::SetFieldValue { name, .. } => {
                (TextTarget::Field(name.clone()), view.field(name).and_then(|field| field.value.clone()).unwrap_or_default())
            }
            _ => return Err(AdapterError::Unsupported("a whole-string edit".to_owned())),
        };
        let text = match change {
            PdfChange::SetAnnotationContents { text, .. } => text.clone(),
            PdfChange::SetFieldValue { value, .. } => value.clone(),
            _ => return Err(AdapterError::Unsupported("a whole-string edit".to_owned())),
        };
        let edit = self.session.edit_text(&target, &from, &text)?;
        for entry in &edit.entries {
            self.session.apply_entry(&mut self.replica, entry)?;
        }
        let after = self.replica.view();
        let window = match &target {
            TextTarget::Annotation(name) => {
                let annotation = after.annotation(name).ok_or_else(|| AdapterError::Conflict(format!("the comment {name} is not in the replica")))?;
                Edit::SetAnnotationContents { page: annotation.page, index: annotation.index, text: annotation.contents.clone().unwrap_or_default() }
            }
            TextTarget::Field(name) => {
                let field = after.field(name).ok_or_else(|| AdapterError::Conflict(format!("the field {name} is not in the replica")))?;
                Edit::SetFieldValue { name: name.clone(), value: field_value(field_kind(&field.kind)?, field.value.as_deref().unwrap_or("")) }
            }
        };
        Ok((window, edit.entries, target, edit.inverse))
    }

    /// The window edit that puts one model change into the document.
    fn window_edit(&self, change: &PdfChange, view: &PdfView) -> Result<Edit, AdapterError> {
        match change {
            PdfChange::AddAnnotation { name, page, mark, style, contents, author } => {
                Ok(Edit::AddAnnotationNamed(new_annotation(*page, mark, style, contents, author), name.clone()))
            }
            PdfChange::SetAnnotationContents { name, text } => {
                let annotation = view.annotation(name).ok_or_else(|| AdapterError::Conflict(format!("the comment {name} is not in the replica")))?;
                Ok(Edit::SetAnnotationContents { page: annotation.page, index: annotation.index, text: text.clone() })
            }
            PdfChange::Reply { name, parent, text, author, state } => {
                let parent = view.annotation(parent).ok_or_else(|| AdapterError::Conflict(format!("the comment {parent} is not in the replica")))?;
                Ok(match state {
                    Some(state) => Edit::SetAnnotationStatusNamed {
                        page: parent.page,
                        index: parent.index,
                        state: *state,
                        author: author.clone(),
                        name: name.clone(),
                    },
                    None => Edit::ReplyToAnnotationNamed {
                        page: parent.page,
                        index: parent.index,
                        text: text.clone().unwrap_or_default(),
                        author: author.clone(),
                        name: name.clone(),
                    },
                })
            }
            PdfChange::DeleteAnnotation { name } => {
                let annotation = view.annotation(name).ok_or_else(|| AdapterError::Conflict(format!("the comment {name} is not in the replica")))?;
                Ok(Edit::DeleteAnnotation { page: annotation.page, index: annotation.index })
            }
            PdfChange::RestoreAnnotation { body: Some(body), .. } => {
                let restored = PdfChange::from_value(body)?;
                self.window_edit(&restored, view)
            }
            PdfChange::SetFieldValue { name, value } => {
                let field = view.field(name).ok_or_else(|| AdapterError::Conflict(format!("the field {name} is not in the replica")))?;
                Ok(Edit::SetFieldValue { name: name.clone(), value: field_value(field_kind(&field.kind)?, value) })
            }
            PdfChange::RotatePages { pages, degrees } => Ok(Edit::RotatePages { pages: pages.clone(), degrees: *degrees }),
            PdfChange::DeletePages { pages } => Ok(Edit::DeletePages { pages: pages.clone() }),
            PdfChange::InsertPage { at, copy } => Ok(insert_edit(copy.clone(), *at)),
            PdfChange::DuplicatePages { pages, at } => Ok(Edit::DuplicatePages { pages: pages.clone(), at: *at }),
            PdfChange::RestorePage { at, page_copy: Some(copy), .. } => Ok(insert_edit(copy.clone(), *at)),
            PdfChange::RestorePage { page_copy: None, .. } => Err(AdapterError::Unsupported("a restored page outside a session replica".to_owned())),
            PdfChange::RestoreAnnotation { body: None, .. } => Err(AdapterError::Unsupported("a restored comment without its body".to_owned())),
        }
    }
}

impl<H: LiveSession + Presence + Texts> Replica for PdfReplica<H> {
    fn view(&self) -> PdfView {
        self.replica.view()
    }

    fn base(&self) -> Result<Vec<u8>, AdapterError> {
        self.replica.save()
    }

    fn submit(&mut self, edit: &Edit) -> Result<Submitted, AdapterError> {
        let view = self.replica.view();
        let change = self.change(edit, &view)?;
        if matches!(&change, PdfChange::SetAnnotationContents { .. } | PdfChange::SetFieldValue { .. }) {
            let (window, entries, target, ops) = self.submit_text(&change, &view)?;
            self.history.push(Inverse::Text { target, ops });
            return Ok(Submitted { window, entries });
        }
        let body = PdfSchema.body(&change)?;
        let sequence = self.session.submit(change.clone())?;
        let applied = self.replica.apply(change.clone())?;
        let window = match &change {
            PdfChange::AddAnnotation { .. } => self.window_edit(&change, &view)?,
            _ => edit.clone(),
        };
        if let Some(inverse) = inverse_of(&change, &applied) {
            self.history.push(inverse);
        }
        Ok(Submitted { window, entries: vec![Entry { sequence, body }] })
    }

    fn receive(&mut self, entry: &Entry) -> Result<Option<Edit>, AdapterError> {
        if let Some(text) = TextBody::from_body(&entry.body)? {
            self.session.apply_entry(&mut self.replica, entry)?;
            let view = self.replica.view();
            let edit = match &text.target {
                TextTarget::Annotation(name) => {
                    let annotation =
                        view.annotation(name).ok_or_else(|| AdapterError::Conflict(format!("the comment {name} is not in the replica")))?;
                    Edit::SetAnnotationContents {
                        page: annotation.page,
                        index: annotation.index,
                        text: annotation.contents.clone().unwrap_or_default(),
                    }
                }
                TextTarget::Field(name) => {
                    let field = view.field(name).ok_or_else(|| AdapterError::Conflict(format!("the field {name} is not in the replica")))?;
                    Edit::SetFieldValue { name: name.clone(), value: field_value(field_kind(&field.kind)?, field.value.as_deref().unwrap_or("")) }
                }
            };
            return Ok(Some(edit));
        }
        let change = PdfSchema.change(&entry.body)?;
        let before = self.replica.view();
        let window = self.window_edit(&change, &before)?;
        self.replica.apply(change)?;
        Ok(Some(window))
    }

    fn catch_up(&mut self) -> Result<Vec<Edit>, AdapterError> {
        let mut edits = std::mem::take(&mut self.pending);
        let entries = self.session.catch_up()?;
        for entry in &entries {
            if let Some(edit) = self.receive(entry)? {
                edits.push(edit);
            }
        }
        Ok(edits)
    }

    fn can_undo(&self) -> bool {
        !self.history.is_empty()
    }

    fn undo(&mut self) -> Result<Vec<Edit>, AdapterError> {
        let Some(inverse) = self.history.pop() else { return Ok(Vec::new()) };
        match inverse {
            Inverse::Change(change) => Ok(vec![self.publish_inverse(change)?]),
            Inverse::Batch(changes) => changes.into_iter().map(|change| self.publish_inverse(change)).collect(),
            Inverse::Text { target, ops } => {
                // The inverse operations are a new submission: a concurrent write between the
                // edit and its undo stays, and the property comes back only to the extent the
                // inverse still applies (the branch's per-user undo).
                let entries = self.session.undo_text(&target, &ops)?;
                let mut edits = Vec::new();
                for entry in &entries {
                    if let Some(edit) = self.receive(entry)? {
                        edits.push(edit);
                    }
                }
                Ok(edits)
            }
        }
    }
}

impl<H: LiveSession + Presence + Texts> PdfReplica<H> {
    /// Submit an inverse as an ordinary change: the room sequences it, this replica applies it and
    /// the window gets the edit that shows it. An undo enters no history (there is no room Redo).
    fn publish_inverse(&mut self, change: PdfChange) -> Result<Edit, AdapterError> {
        let view = self.replica.view();
        let window = self.window_edit(&change, &view)?;
        self.session.submit(change.clone())?;
        self.replica.apply(change)?;
        Ok(window)
    }
}

/// The change that undoes one this participant submitted, when there is one: an add or a reply is
/// deleted, a delete is restored from the body the room can broadcast, a rotation is rotated back,
/// pages a delete removed come back at their positions, and what a page change inserted is
/// deleted. A comment the file had before the session has no body here, so it has no undo.
fn inverse_of(change: &PdfChange, applied: &Applied) -> Option<Inverse> {
    Some(match change {
        PdfChange::AddAnnotation { name, .. } | PdfChange::Reply { name, .. } => Inverse::Change(PdfChange::DeleteAnnotation { name: name.clone() }),
        PdfChange::RestoreAnnotation { .. } => Inverse::Change(PdfChange::DeleteAnnotation { name: applied.name.clone()? }),
        PdfChange::DeleteAnnotation { .. } => {
            let body = applied.body.clone()?;
            Inverse::Change(PdfChange::RestoreAnnotation { copy: None, body: Some(body) })
        }
        PdfChange::RotatePages { pages, degrees } => {
            Inverse::Change(PdfChange::RotatePages { pages: pages.clone(), degrees: degrees.checked_neg()? })
        }
        PdfChange::DeletePages { .. } => {
            if applied.page_copies.is_empty() {
                return None;
            }
            let mut pages: Vec<(usize, Vec<u8>)> = applied.page_copies.clone();
            pages.sort_by_key(|(at, _)| *at);
            Inverse::Batch(pages.into_iter().map(|(at, bytes)| PdfChange::RestorePage { at, copy: None, page_copy: Some(bytes) }).collect())
        }
        PdfChange::InsertPage { at, .. } => Inverse::Change(PdfChange::DeletePages { pages: vec![*at] }),
        PdfChange::DuplicatePages { pages, at } => {
            let mut order = pages.clone();
            order.sort_unstable();
            order.dedup();
            let last = *order.last()?;
            let start = at.unwrap_or(last.saturating_add(1));
            Inverse::Change(PdfChange::DeletePages { pages: (start..start.saturating_add(order.len())).collect() })
        }
        PdfChange::RestorePage { at, .. } => Inverse::Change(PdfChange::DeletePages { pages: vec![*at] }),
        PdfChange::SetAnnotationContents { .. } | PdfChange::SetFieldValue { .. } => return None,
    })
}

/// A comment as the room adds it, with the `/NM` the author chose.
fn add_change(new: &NewAnnotation, name: &str) -> Result<PdfChange, AdapterError> {
    let mark = mark_of(&new.shape)?;
    // A local mark must fail the same bounds a body read from the wire fails.
    mark.check()?;
    let style = style_of(&new.shape, &new.style)?;
    Ok(PdfChange::AddAnnotation { name: name.to_owned(), page: new.page, mark, style, contents: new.contents.clone(), author: new.author.clone() })
}

/// The engine edit that adds the comment a change carries.
fn new_annotation(page: usize, mark: &Mark, style: &StyleOverride, contents: &str, author: &str) -> NewAnnotation {
    let shape = mark.to_shape();
    let style = style.apply(&shape);
    NewAnnotation { page, shape, style, contents: contents.to_owned(), author: author.to_owned() }
}

/// The wire shape of a comment the projection can carry.
fn mark_of(shape: &Shape) -> Result<Mark, AdapterError> {
    match shape {
        Shape::Note { at, icon } => Ok(Mark::Note { at: *at, icon: *icon }),
        Shape::TextMarkup { kind, quads } => Ok(Mark::TextMarkup { markup: *kind, quads: quads.clone() }),
        Shape::Rectangle { rect } => Ok(Mark::Rectangle { rect: *rect }),
        Shape::Oval { rect } => Ok(Mark::Oval { rect: *rect }),
        Shape::Line { from, to, start, end } => Ok(Mark::Line { from: *from, to: *to, start: *start, end: *end }),
        Shape::Ink { strokes } => Ok(Mark::Ink { strokes: strokes.clone() }),
        Shape::Stamp { rect, stamp, by } => Ok(Mark::Stamp { rect: *rect, stamp: *stamp, by: by.clone() }),
        _ => Err(AdapterError::Unsupported("a comment of this shape".to_owned())),
    }
}

/// The wire style, refusing anything the increment does not carry rather than dropping it.
fn style_of(shape: &Shape, style: &Style) -> Result<StyleOverride, AdapterError> {
    let kept = Style { color: style.color, opacity: style.opacity, width: style.width, ..Style::default_for(shape) };
    if *style != kept {
        return Err(AdapterError::Unsupported("comment style properties outside colour, opacity and width".to_owned()));
    }
    Ok(StyleOverride { color: Some(style.color), opacity: Some(style.opacity), width: Some(style.width) })
}

/// A form value as the one string the room carries.
fn text_value(value: &FieldValue) -> Result<String, AdapterError> {
    match value {
        FieldValue::Text(text) => Ok(text.clone()),
        FieldValue::Radio(state) => Ok(state.clone().unwrap_or_default()),
        FieldValue::Choice(values) if values.len() <= 1 => Ok(values.first().cloned().unwrap_or_default()),
        _ => Err(AdapterError::Unsupported("a form value of this kind".to_owned())),
    }
}

/// The field kind a view node names (`format!("{:?}")` of `FormFieldKind`).
fn field_kind(kind: &str) -> Result<FormFieldKind, AdapterError> {
    match kind {
        "Text" => Ok(FormFieldKind::Text),
        "CheckBox" => Ok(FormFieldKind::CheckBox),
        "Radio" => Ok(FormFieldKind::Radio),
        "PushButton" => Ok(FormFieldKind::PushButton),
        "Combo" => Ok(FormFieldKind::Combo),
        "List" => Ok(FormFieldKind::List),
        "Signature" => Ok(FormFieldKind::Signature),
        other => Err(AdapterError::Invalid(format!("the field kind `{other}`"))),
    }
}

/// One page's PDF inserted at `at`, as `apply.rs` inserts a page copy.
fn insert_edit(bytes: Vec<u8>, at: usize) -> Edit {
    Edit::InsertPagesFrom {
        name: "page-copy.pdf".to_owned(),
        bytes: Arc::new(bytes),
        pages: Some(vec![0]),
        at,
        field_conflicts: pdfcraft_engine::FieldConflicts::Rename,
    }
}
