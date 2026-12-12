//! The five cases ported from `crates/collab-ws/tests/e2e.rs`, plus a viewer's refusal, an
//! unsupported edit refused before the document changes, and the rest of the TASK §9 matrix that
//! needs no wire: reconnect from a committed base, three clients on different pages, commenter and
//! viewer roles, an encrypted PDF refused at open, a 600-page document edited and committed, a
//! field value with its compare-and-set conflict, two clients editing one comment body, three
//! clients following ordered structural changes, and a commit that keeps links and bookmarks.
//!
//! The room is gone here, as it is in increment 1: a case applies the change the author proposed
//! to the author's replica and then the same accepted change to the others, which is what the
//! room broadcasts. A late joiner applies the accepted changes in order to a fresh replica.

use std::sync::Arc;

use craft_live::{
    Body, DocumentId, ElementId, Frame, Join, JoinRequest, MockHub, ReplicaId, Role, Scope, Sequence, Session as LiveSession, SessionError, TextOp,
    Texts,
};
use pdfcraft_engine::{Markup, NoteIcon, ReviewState, Session};
use pdfcraft_render::LinkTarget;
use pdfcraft_testkit::Pdf;

use crate::apply::{Access, AdapterError, PdfAdapter};
use crate::change::{Mark, PdfChange, StyleOverride};
use crate::hub::{DocSchema, HubAdapter, PAGE_TREE_SCOPE, PdfSession};
use crate::presence::{PAGE_KIND, PageSelection};
use crate::schema::PdfSchema;

/// A small PDF with `pages` pages, each showing `Page N`.
fn fixture(pages: usize) -> Vec<u8> {
    let kids: Vec<String> = (0..pages).map(|page| format!("{} 0 R", 4 + 2 * page)).collect();
    let mut pdf = Pdf::new()
        .obj("<< /Type /Catalog /Pages 2 0 R >>")
        .obj(format!("<< /Type /Pages /Kids [{}] /Count {pages} /MediaBox [0 0 200 300] >>", kids.join(" ")))
        .obj("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
    for page in 0..pages {
        pdf = pdf
            .obj(format!("<< /Type /Page /Parent 2 0 R /Contents {} 0 R /Resources << /Font << /F1 3 0 R >> >> >>", 5 + 2 * page))
            .stream("", format!("BT /F1 24 Tf 20 150 Td (Page {}) Tj ET", page + 1));
    }
    pdf.build()
}

/// A one-page PDF with an AcroForm holding one text field `name`, whose value is `initial`.
fn acroform(initial: &str) -> Vec<u8> {
    Pdf::new()
        .obj("<< /Type /Catalog /Pages 2 0 R /AcroForm 3 0 R >>")
        .obj("<< /Type /Pages /Kids [4 0 R] /Count 1 /MediaBox [0 0 200 300] >>")
        .obj("<< /Fields [5 0 R] /DA (/Helv 10 Tf 0 g) /DR << /Font << /Helv 6 0 R >> >> >>")
        .obj("<< /Type /Page /Parent 2 0 R /Contents 7 0 R /Resources << /Font << /F1 6 0 R >> >> /Annots [5 0 R] >>")
        .obj(format!("<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /TU (Name) /Rect [20 250 180 270] /P 4 0 R /F 4 /V ({initial}) >>"))
        .obj("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
        .stream("", "BT /F1 18 Tf 20 150 Td (Form) Tj ET")
        .build()
}

/// A two-page PDF with an external link on page 0 and two bookmarks pointing at the pages.
fn linked_and_bookmarked() -> Vec<u8> {
    Pdf::new()
        .obj("<< /Type /Catalog /Pages 2 0 R /Outlines 7 0 R >>")
        .obj("<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 300] >>")
        .obj("<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Annots [6 0 R] >>")
        .obj("<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>")
        .stream("", "0 0 m 100 100 l S")
        .obj("<< /Type /Annot /Subtype /Link /Rect [10 10 60 60] /P 3 0 R /A << /S /URI /URI (https://example.com/) >> >>")
        .obj("<< /Type /Outlines /First 8 0 R /Last 9 0 R /Count 2 >>")
        .obj("<< /Title (Chapter 1) /Parent 7 0 R /Dest [3 0 R /Fit] /Next 9 0 R >>")
        .obj("<< /Title (Chapter 2) /Parent 7 0 R /Dest [4 0 R /Fit] >>")
        .build()
}

/// The same fixture encrypted with AES-256 and the given user password. An empty user password
/// opens without one and still reports `info.encrypted`.
fn encrypted_fixture(user_password: &str) -> Vec<u8> {
    let mut document = pdfcraft_cos::Document::open(Arc::new(fixture(1))).expect("the plain fixture opens");
    document
        .set_encryption(&pdfcraft_cos::NewEncryption {
            algorithm: pdfcraft_cos::Algorithm::Aes256,
            user_password,
            owner_password: "owner",
            permissions: -4,
            encrypt_metadata: true,
            seed: [3; 32],
        })
        .expect("the fixture is encrypted");
    pdfcraft_cos::write_full(&document, &pdfcraft_cos::SaveOptions::default()).expect("the encrypted fixture writes")
}

fn open(pages: usize) -> PdfAdapter {
    PdfAdapter::open("file-1.pdf", fixture(pages)).expect("the fixture opens")
}

fn note_on(name: &str, page: usize, contents: &str, author: &str) -> PdfChange {
    PdfChange::AddAnnotation {
        name: name.to_owned(),
        page,
        mark: Mark::Note { at: [40.0, 250.0], icon: NoteIcon::Comment },
        style: StyleOverride::default(),
        contents: contents.to_owned(),
        author: author.to_owned(),
    }
}

fn note(name: &str, contents: &str, author: &str) -> PdfChange {
    note_on(name, 0, contents, author)
}

fn names(adapter: &PdfAdapter) -> Vec<String> {
    adapter.view().annotation_names()
}

#[test]
fn three_clients_converge_and_a_late_joiner_catches_up() {
    let mut editor = open(1);
    let mut commenter = open(1);
    let mut viewer = open(1);

    // The editor adds a comment; everybody applies the name the room accepted.
    let add = note("ada-1", "hello", "ada");
    let applied = editor.submit(Access::Edit, add.clone()).expect("an editor may comment");
    assert_eq!(applied.name.as_deref(), Some("ada-1"));
    commenter.apply(add.clone()).expect("the accepted add");
    viewer.apply(add).expect("the accepted add");

    // The commenter replies in the same thread.
    let reply = PdfChange::Reply {
        name: "bo-1".to_owned(),
        parent: "ada-1".to_owned(),
        text: Some("agreed".to_owned()),
        author: "bo".to_owned(),
        state: None,
    };
    commenter.submit(Access::Edit, reply.clone()).expect("a commenter may reply");
    editor.apply(reply.clone()).expect("the accepted reply");
    viewer.apply(reply).expect("the accepted reply");
    for adapter in [&editor, &commenter, &viewer] {
        assert_eq!(names(adapter), vec!["ada-1".to_owned(), "bo-1".to_owned()]);
    }

    // A viewer may not write, even though the replica applies what the room accepts.
    let forbidden = note("cy-1", "x", "cy");
    assert!(matches!(viewer.submit(Access::View, forbidden), Err(AdapterError::Forbidden)));

    // The editor rotates the page; the change is structural, and everyone follows.
    let rotate = PdfChange::RotatePage { page: 0, degrees: 90 };
    editor.submit(Access::Edit, rotate.clone()).expect("an editor may rotate");
    commenter.apply(rotate.clone()).expect("the accepted rotation");
    viewer.apply(rotate).expect("the accepted rotation");
    for adapter in [&editor, &commenter, &viewer] {
        assert_eq!(adapter.view().page(0).map(|page| page.rotation), Some(90));
    }

    // A late joiner starts from the original file and replays the accepted changes.
    let mut late = open(1);
    for change in [note("ada-1", "hello", "ada"), reply_change(), PdfChange::RotatePage { page: 0, degrees: 90 }] {
        late.apply(change).expect("the journal replays");
    }
    assert_eq!(names(&late), vec!["ada-1".to_owned(), "bo-1".to_owned()]);
    assert_eq!(late.view().page(0).map(|page| page.rotation), Some(90));
    assert_eq!(late.view().annotations.len(), 2);
}

fn reply_change() -> PdfChange {
    PdfChange::Reply { name: "bo-1".to_owned(), parent: "ada-1".to_owned(), text: Some("agreed".to_owned()), author: "bo".to_owned(), state: None }
}

#[test]
fn two_clients_share_a_typed_highlight() {
    let mut ada = open(1);
    let mut bo = open(1);
    let quads = vec![[20.0, 200.0, 120.0, 200.0, 20.0, 190.0, 120.0, 190.0]];
    let change = PdfChange::AddAnnotation {
        name: "ada-hl-1".to_owned(),
        page: 0,
        mark: Mark::TextMarkup { markup: Markup::Highlight, quads: quads.clone() },
        style: StyleOverride { color: Some([0.1, 0.7, 0.3]), opacity: Some(0.4), width: None },
        contents: "look here".to_owned(),
        author: "ada".to_owned(),
    };
    ada.submit(Access::Edit, change.clone()).expect("an editor may highlight");
    bo.apply(change).expect("the accepted highlight");

    for adapter in [&ada, &bo] {
        let annotation = adapter.view().annotation("ada-hl-1").cloned().expect("the highlight reached the replica");
        assert_eq!(annotation.subtype, "Highlight");
        assert_eq!(annotation.contents.as_deref(), Some("look here"));
        assert_eq!(annotation.quads.len(), 1);
        for (got, want) in annotation.quads[0].iter().zip(&quads[0]) {
            assert!((got - want).abs() < 0.01);
        }
        let color = annotation.color.expect("the highlight carries its colour");
        for (got, want) in color.iter().zip([0.1, 0.7, 0.3]) {
            assert!((f64::from(*got) - want).abs() < 0.01);
        }
    }

    let mut late = open(1);
    late.apply(PdfChange::AddAnnotation {
        name: "ada-hl-1".to_owned(),
        page: 0,
        mark: Mark::TextMarkup { markup: Markup::Highlight, quads },
        style: StyleOverride { color: Some([0.1, 0.7, 0.3]), opacity: Some(0.4), width: None },
        contents: "look here".to_owned(),
        author: "ada".to_owned(),
    })
    .expect("the journal replays the highlight");
    assert!(late.view().annotation("ada-hl-1").is_some());
}

#[test]
fn two_clients_undo_a_deleted_comment_and_a_deleted_page() {
    let mut ada = open(2);
    let mut bo = open(2);

    let add = note("ada-1", "kept", "ada");
    ada.submit(Access::Edit, add.clone()).expect("the note");
    bo.apply(add).expect("the accepted note");

    // Bo deletes Ada's comment; both replicas lose it.
    let delete = PdfChange::DeleteAnnotation { name: "ada-1".to_owned() };
    let applied = bo.submit(Access::Edit, delete.clone()).expect("the delete");
    let copy = applied.copy.expect("the delete kept a copy");
    ada.apply(delete).expect("the accepted delete");
    for adapter in [&ada, &bo] {
        assert!(names(adapter).is_empty(), "the comment is gone on every replica");
    }

    // The undo names the server's copy; the restored body is what the room broadcasts.
    let restored = bo.submit(Access::Edit, PdfChange::RestoreAnnotation { copy: Some(copy), body: None }).expect("the undo");
    let body = restored.body.expect("a restore writes the body it put back");
    ada.apply(PdfChange::RestoreAnnotation { copy: None, body: Some(body) }).expect("the broadcast restore");
    for adapter in [&ada, &bo] {
        assert_eq!(names(adapter), vec!["ada-1".to_owned()], "the comment came back from the copy");
        assert_eq!(adapter.view().annotation("ada-1").and_then(|annotation| annotation.contents.clone()).as_deref(), Some("kept"));
    }

    // The same for a page: the copy the delete kept puts it back on both replicas.
    let delete = PdfChange::DeletePage { page: 1 };
    let applied = ada.submit(Access::Edit, delete.clone()).expect("the page delete");
    bo.apply(delete).expect("the accepted page delete");
    for adapter in [&ada, &bo] {
        assert_eq!(adapter.page_count(), 1);
    }
    let restored = ada.submit(Access::Edit, PdfChange::RestorePage { at: 1, copy: applied.copy, page_copy: None }).expect("the page undo");
    let bytes = restored.page_copy.expect("the restore carries the page back");
    bo.apply(PdfChange::RestorePage { at: 1, copy: None, page_copy: Some(bytes) }).expect("the broadcast page");
    for adapter in [&ada, &bo] {
        assert_eq!(adapter.page_count(), 2, "the page is back on every replica");
    }
}

#[test]
fn two_clients_insert_and_duplicate_a_page_and_converge() {
    let mut ada = open(2);
    let mut bo = open(2);

    // Bo edits page 0 first (a merge edit: it does not renumber anything).
    let comment = note("bo-1", "note", "bo");
    bo.submit(Access::Edit, comment.clone()).expect("the comment");
    ada.apply(comment).expect("the accepted comment");

    // Ada inserts a copy of page 1 at the top; the page travels whole.
    let copy = ada.page_copy(1).expect("a one-page copy");
    let insert = PdfChange::InsertPage { at: 0, copy };
    ada.submit(Access::Edit, insert.clone()).expect("the insert");
    bo.apply(insert).expect("the accepted insert");
    for adapter in [&ada, &bo] {
        assert_eq!(adapter.page_count(), 3, "the page is on every replica");
        assert_eq!(names(adapter), vec!["bo-1".to_owned()], "the comment survives the insert");
    }

    // The undo of the insert is a delete of the page it put there.
    let undo = PdfChange::DeletePage { page: 0 };
    ada.submit(Access::Edit, undo.clone()).expect("the insert's undo");
    bo.apply(undo).expect("the accepted delete");
    for adapter in [&ada, &bo] {
        assert_eq!(adapter.page_count(), 2, "the undo returns the page count");
    }

    // Duplicate page 0 right after itself.
    let duplicate = PdfChange::DuplicatePage { source: 0, at: Some(1) };
    ada.submit(Access::Edit, duplicate.clone()).expect("the duplicate");
    bo.apply(duplicate).expect("the accepted duplicate");
    for adapter in [&ada, &bo] {
        assert_eq!(adapter.page_count(), 3);
        // The copy carries the source page's comment and its `/NM` with it, so the document now
        // lists the name twice (the branch's page copy is whole bytes, not a rename). Both
        // replicas still agree on the order; addressing the first is increment 1's behaviour.
        assert_eq!(names(adapter), vec!["bo-1".to_owned(), "bo-1".to_owned()]);
    }
}

#[test]
fn a_commit_produces_a_readable_pdf() {
    let mut adapter = open(1);
    adapter.submit(Access::Edit, note("ada-1", "kept", "ada")).expect("the note");
    let bytes = adapter.save().expect("the commit writes the working file");
    assert!(bytes.starts_with(b"%PDF-"));

    let committed = PdfAdapter::open("committed.pdf", bytes).expect("the committed file opens");
    assert_eq!(committed.page_count(), 1);
    let annotation = committed.view().annotation("ada-1").cloned().expect("the comment is in the file");
    assert_eq!(annotation.contents.as_deref(), Some("kept"));
}

#[test]
fn a_viewer_cannot_write() {
    let mut viewer = open(1);
    let before = viewer.view();
    assert!(matches!(viewer.submit(Access::View, note("cy-1", "x", "cy")), Err(AdapterError::Forbidden)));
    assert_eq!(viewer.view(), before, "a refused change leaves the document as it was");
}

#[test]
fn an_unsupported_edit_is_refused_before_the_document_changes() {
    let adapter = open(1);
    let before = adapter.view();

    // The op table has no page-text path: it is refused at command entry.
    let text = serde_json::json!({"action": "page.text.set", "page": 0, "text": "x"});
    assert!(matches!(PdfChange::from_value(&text), Err(AdapterError::Unsupported(_))));

    // A shape the projection cannot carry is refused too, and nothing changes.
    let stamp = serde_json::json!({
        "action": "annotation.add", "nm": "s-1", "page": 0,
        "shape": {"kind": "stamp", "rect": [0, 0, 10, 10]},
        "contents": "", "author": "ada"
    });
    assert!(matches!(PdfChange::from_value(&stamp), Err(AdapterError::Unsupported(_))));
    assert_eq!(adapter.view(), before);
    assert_eq!(adapter.page_count(), 1);
}

#[test]
fn a_reply_to_a_comment_that_is_gone_is_refused() {
    let mut adapter = open(1);
    let reply = PdfChange::Reply {
        name: "bo-late".to_owned(),
        parent: "ada-1".to_owned(),
        text: Some("too late".to_owned()),
        author: "bo".to_owned(),
        state: None,
    };
    assert!(matches!(adapter.submit(Access::Edit, reply), Err(AdapterError::Conflict(_))));
    assert!(adapter.view().annotations.is_empty(), "the refused reply added nothing");
}

#[test]
fn a_status_reply_is_a_named_reply_and_survives_the_copy() {
    let mut ada = open(1);
    let mut bo = open(1);
    let add = note("ada-1", "please review", "ada");
    ada.submit(Access::Edit, add.clone()).expect("the note");
    bo.apply(add).expect("the accepted note");

    let status = PdfChange::Reply {
        name: "bo-status".to_owned(),
        parent: "ada-1".to_owned(),
        text: None,
        author: "bo".to_owned(),
        state: Some(ReviewState::Accepted),
    };
    bo.submit(Access::Edit, status.clone()).expect("the status");
    ada.apply(status).expect("the accepted status");
    for adapter in [&ada, &bo] {
        let reply = adapter.view().annotation("bo-status").cloned().expect("the status reply");
        assert_eq!(reply.state.as_deref(), Some("Accepted"));
        assert_eq!(reply.in_reply_to.as_deref(), Some("ada-1"));
        assert_eq!(reply.contents.as_deref(), Some("Accepted set by bo"));
    }

    // The status survives the delete copy: the restored reply is still a status reply.
    let delete = PdfChange::DeleteAnnotation { name: "bo-status".to_owned() };
    let applied = ada.submit(Access::Edit, delete.clone()).expect("the delete");
    bo.apply(delete).expect("the accepted delete");
    let restored = ada.submit(Access::Edit, PdfChange::RestoreAnnotation { copy: applied.copy, body: None }).expect("the undo");
    bo.apply(PdfChange::RestoreAnnotation { copy: None, body: restored.body }).expect("the broadcast restore");
    for adapter in [&ada, &bo] {
        let reply = adapter.view().annotation("bo-status").cloned().expect("the restored reply");
        assert_eq!(reply.state.as_deref(), Some("Accepted"));
        assert_eq!(reply.in_reply_to.as_deref(), Some("ada-1"));
    }
}

#[test]
fn a_field_value_is_a_whole_string_merge() {
    let mut ada = open(1);
    let mut bo = open(1);
    // The fixture has no form; a session refuses a field the document does not have.
    let set = PdfChange::SetFieldValue { name: "name".to_owned(), value: "Ada".to_owned(), expect: None };
    assert!(matches!(ada.submit(Access::Edit, set.clone()), Err(AdapterError::Conflict(_))));
    assert!(matches!(bo.apply(set), Err(AdapterError::Conflict(_))));
    assert_eq!(ada.view(), bo.view());
}

#[test]
fn a_reconnecting_client_catches_up_from_the_committed_base() {
    let mut ada = open(2);
    let mut bo = open(2);

    // A change lands while both are connected; the room commits the head.
    let add = note("ada-1", "before the drop", "ada");
    ada.submit(Access::Edit, add.clone()).expect("the note");
    bo.apply(add.clone()).expect("the accepted note");
    let committed = ada.save().expect("the commit writes the base");

    // Bo reconnects from the committed file, not from the original bytes: the journal cursor is
    // the committed version, so the base already carries the first change.
    let mut reconnected = PdfAdapter::open("reconnected.pdf", committed).expect("the base opens");
    assert_eq!(names(&reconnected), vec!["ada-1".to_owned()]);
    assert!(matches!(reconnected.apply(add), Err(AdapterError::Conflict(_))), "the base is not replayed as a tail change");

    // The tail made after the commit: a reply on page 0 and a structural insert, in the room's
    // order. The reconnecting replica applies exactly those and reaches the head.
    let reply = reply_change();
    ada.submit(Access::Edit, reply.clone()).expect("the reply");
    bo.apply(reply.clone()).expect("the accepted reply");
    let insert = PdfChange::InsertPage { at: 1, copy: ada.page_copy(1).expect("a one-page copy") };
    ada.submit(Access::Edit, insert.clone()).expect("the insert");
    bo.apply(insert.clone()).expect("the accepted insert");
    for change in [reply, insert] {
        reconnected.apply(change).expect("the journal tail replays");
    }
    assert_eq!(reconnected.view(), ada.view(), "the reconnected replica reaches the head");
    assert_eq!(reconnected.view(), bo.view(), "and agrees with the client that stayed connected");
    assert_eq!(reconnected.page_count(), 3);
}

#[test]
fn three_clients_comment_different_pages_and_converge() {
    let mut ada = open(3);
    let mut bo = open(3);
    let mut cy = open(3);
    let c0 = note_on("ada-p0", 0, "first", "ada");
    let c1 = note_on("bo-p1", 1, "second", "bo");
    let c2 = note_on("cy-p2", 2, "third", "cy");

    // Each client authors one comment on its own page; the room broadcasts each accepted change
    // to the other two. The authors keep the name the room accepted (its `/NM`).
    ada.submit(Access::Edit, c0.clone()).expect("ada comments page 0");
    for adapter in [&mut bo, &mut cy] {
        adapter.apply(c0.clone()).expect("the accepted comment");
    }
    bo.submit(Access::Edit, c1.clone()).expect("bo comments page 1");
    for adapter in [&mut ada, &mut cy] {
        adapter.apply(c1.clone()).expect("the accepted comment");
    }
    cy.submit(Access::Edit, c2.clone()).expect("cy comments page 2");
    for adapter in [&mut ada, &mut bo] {
        adapter.apply(c2.clone()).expect("the accepted comment");
    }

    for adapter in [&ada, &bo, &cy] {
        let view = adapter.view();
        assert_eq!(view.annotations.len(), 3, "every replica holds all three comments");
        for (name, page) in [("ada-p0", 0), ("bo-p1", 1), ("cy-p2", 2)] {
            let annotation = view.annotation(name).expect("the comment is on every replica");
            assert_eq!(annotation.page, page, "{name} stays on its page");
        }
        assert_eq!(adapter.page_count(), 3, "no client's comment renumbers a page");
    }
    assert_eq!(ada.view(), bo.view());
    assert_eq!(ada.view(), cy.view());

    // A late joiner replays the three accepted changes in order and sees the same document.
    let mut late = open(3);
    for change in [c0, c1, c2] {
        late.apply(change).expect("the journal replays");
    }
    assert_eq!(late.view(), ada.view());
}

#[test]
fn a_commenter_annotates_and_a_viewer_reads_only() {
    let mut editor = open(2);
    let mut commenter = open(2);
    let mut viewer = open(2);

    let add = note("ada-1", "please look", "ada");
    editor.submit(Access::Edit, add.clone()).expect("the editor's note");
    commenter.apply(add.clone()).expect("the accepted note");
    viewer.apply(add).expect("the accepted note");

    // A commenter may reply and change the comment body: annotation changes only.
    let reply = reply_change();
    commenter.submit(Access::Comment, reply.clone()).expect("a commenter may reply");
    editor.apply(reply.clone()).expect("the accepted reply");
    viewer.apply(reply).expect("the accepted reply");
    let body = PdfChange::SetAnnotationContents { name: "ada-1".to_owned(), text: "look here".to_owned(), expect: None };
    commenter.submit(Access::Comment, body.clone()).expect("a commenter may edit a comment body");
    editor.apply(body).expect("the accepted body");
    assert_eq!(editor.view().annotation("ada-1").and_then(|annotation| annotation.contents.clone()).as_deref(), Some("look here"));

    // A commenter may not rotate, delete or duplicate a page, nor write a form value; every
    // refusal happens before the replica changes.
    for change in [
        PdfChange::RotatePage { page: 0, degrees: 90 },
        PdfChange::DeletePage { page: 1 },
        PdfChange::DuplicatePage { source: 0, at: None },
        PdfChange::SetFieldValue { name: "name".to_owned(), value: "Ada".to_owned(), expect: None },
    ] {
        let before = commenter.view();
        assert!(matches!(commenter.submit(Access::Comment, change), Err(AdapterError::Forbidden)));
        assert_eq!(commenter.view(), before, "a refused commenter change leaves the replica as it was");
    }

    // A viewer may not even comment.
    let before = viewer.view();
    assert!(matches!(viewer.submit(Access::View, note("cy-1", "x", "cy")), Err(AdapterError::Forbidden)));
    assert_eq!(viewer.view(), before, "a refused viewer change leaves the replica as it was");
}

#[test]
fn an_encrypted_document_is_refused_before_it_opens() {
    // An owner-password-only file opens without a password, and the adapter still refuses it: a
    // collaborative replica would have to write through the encryption handler, and TASK §9 asks
    // for a correct refusal rather than a silent read-only mode.
    assert!(matches!(PdfAdapter::open("encrypted.pdf", encrypted_fixture("")), Err(AdapterError::Encrypted)));

    // With a user password the engine refuses the open first; the adapter reports the same
    // encryption refusal, not a generic parse error.
    assert!(matches!(PdfAdapter::open("locked.pdf", encrypted_fixture("user")), Err(AdapterError::Encrypted)));
}

#[test]
fn a_large_document_edits_and_commits() {
    const PAGES: usize = 600;
    let mut ada = open(PAGES);
    assert_eq!(ada.page_count(), PAGES);

    // Comments at both ends and a rotation in the middle: every page stays addressable.
    ada.submit(Access::Edit, note_on("ada-first", 0, "cover", "ada")).expect("a comment on page 0");
    ada.submit(Access::Edit, note_on("ada-last", PAGES - 1, "back cover", "ada")).expect("a comment on the last page");
    ada.submit(Access::Edit, PdfChange::RotatePage { page: PAGES / 2, degrees: 180 }).expect("a rotation");

    // A commenter's change on the last page reaches a second replica.
    let tail = note_on("bo-last", PAGES - 1, "seen", "bo");
    ada.submit(Access::Edit, tail.clone()).expect("a second comment on the last page");
    let mut bo = open(PAGES);
    bo.apply(tail).expect("the accepted comment");
    assert_eq!(bo.view().annotation("bo-last").map(|annotation| annotation.page), Some(PAGES - 1));
    assert_eq!(bo.page_count(), PAGES);

    // The commit stays a readable PDF with every page and the annotations.
    let committed = PdfAdapter::open("large.pdf", ada.save().expect("a 600-page commit writes")).expect("the commit opens");
    assert_eq!(committed.page_count(), PAGES);
    assert_eq!(committed.view().annotation("ada-first").map(|annotation| annotation.page), Some(0));
    assert_eq!(committed.view().annotation("ada-last").map(|annotation| annotation.page), Some(PAGES - 1));
    assert_eq!(committed.view().annotation("bo-last").map(|annotation| annotation.page), Some(PAGES - 1));
    assert_eq!(committed.view().page(PAGES / 2).map(|page| page.rotation), Some(180));
}

#[test]
fn a_field_value_is_a_whole_string_merge_with_a_compare_and_set() {
    let mut ada = PdfAdapter::open("form.pdf", acroform("draft")).expect("the form opens");
    let mut bo = PdfAdapter::open("form.pdf", acroform("draft")).expect("the form opens");

    // The projection reads the field and its whole-string value.
    for adapter in [&ada, &bo] {
        let field = adapter.view().field("name").cloned().expect("the field is in the view");
        assert_eq!(field.kind, "Text");
        assert_eq!(field.value.as_deref(), Some("draft"));
    }

    // Ada's compare-and-set sees the value she expected and writes the whole string; the room's
    // accepted change reaches Bo.
    let set = PdfChange::SetFieldValue { name: "name".to_owned(), value: "Ada".to_owned(), expect: Some("draft".to_owned()) };
    ada.submit(Access::Edit, set.clone()).expect("the value is still what the change expects");
    bo.apply(set).expect("the accepted value");
    for adapter in [&ada, &bo] {
        assert_eq!(adapter.view().field("name").and_then(|field| field.value.clone()).as_deref(), Some("Ada"));
    }

    // Bo built his change on "draft", which is gone: it is refused, never written over a value he
    // did not see, and his replica is unchanged.
    let before = bo.view();
    let stale = PdfChange::SetFieldValue { name: "name".to_owned(), value: "Bo".to_owned(), expect: Some("draft".to_owned()) };
    assert!(matches!(bo.submit(Access::Edit, stale), Err(AdapterError::Conflict(_))));
    assert_eq!(bo.view(), before, "a refused field value leaves the replica as it was");

    // Retrying against the head succeeds: the conflict is the stale expectation, not the value.
    bo.submit(Access::Edit, PdfChange::SetFieldValue { name: "name".to_owned(), value: "Bo".to_owned(), expect: Some("Ada".to_owned()) })
        .expect("the head is now what Bo expects");
    assert_eq!(bo.view().field("name").and_then(|field| field.value.clone()).as_deref(), Some("Bo"));
}

#[test]
fn two_clients_editing_one_comment_body_conflict_on_the_stale_expectation() {
    let mut ada = open(1);
    let mut bo = open(1);
    let add = note("ada-1", "draft", "ada");
    ada.submit(Access::Edit, add.clone()).expect("the note");
    bo.apply(add).expect("the accepted note");

    // Both clients hold "draft"; the room orders Ada's whole-string change first and delivers it
    // to Bo before Bo's own edit is considered.
    let ada_edit = PdfChange::SetAnnotationContents { name: "ada-1".to_owned(), text: "final".to_owned(), expect: Some("draft".to_owned()) };
    ada.submit(Access::Edit, ada_edit.clone()).expect("Ada saw the text she expected");
    bo.apply(ada_edit).expect("the room orders Ada's edit before Bo's");
    assert_eq!(bo.view().annotation("ada-1").and_then(|annotation| annotation.contents.clone()).as_deref(), Some("final"));

    // Bo's pending edit was built on "draft", which the head no longer holds: the
    // compare-and-set is refused, never overwriting a body he did not see.
    let before = bo.view();
    let bo_edit = PdfChange::SetAnnotationContents { name: "ada-1".to_owned(), text: "mine".to_owned(), expect: Some("draft".to_owned()) };
    assert!(matches!(bo.submit(Access::Edit, bo_edit), Err(AdapterError::Conflict(_))));
    assert_eq!(bo.view(), before, "a refused comment body leaves the replica as it was");

    // The retry against the head succeeds, and both replicas converge on the last accepted text.
    let retry = PdfChange::SetAnnotationContents { name: "ada-1".to_owned(), text: "mine".to_owned(), expect: Some("final".to_owned()) };
    bo.submit(Access::Edit, retry.clone()).expect("the head is now what Bo expects");
    ada.apply(retry).expect("the accepted retry");
    assert_eq!(ada.view().annotation("ada-1").and_then(|annotation| annotation.contents.clone()).as_deref(), Some("mine"));
    assert_eq!(ada.view(), bo.view());
}

#[test]
fn three_clients_follow_ordered_structural_changes_while_they_comment() {
    let mut ada = open(3);
    let mut bo = open(3);
    let mut cy = open(3);

    // Each client authors one comment on its own page; every accepted change reaches the others.
    let c0 = note_on("ada-p0", 0, "first", "ada");
    let c1 = note_on("bo-p1", 1, "second", "bo");
    let c2 = note_on("cy-p2", 2, "third", "cy");
    ada.submit(Access::Edit, c0.clone()).expect("ada comments page 0");
    bo.apply(c0.clone()).expect("the accepted comment");
    cy.apply(c0).expect("the accepted comment");
    bo.submit(Access::Edit, c1.clone()).expect("bo comments page 1");
    ada.apply(c1.clone()).expect("the accepted comment");
    cy.apply(c1).expect("the accepted comment");
    cy.submit(Access::Edit, c2.clone()).expect("cy comments page 2");
    ada.apply(c2.clone()).expect("the accepted comment");
    bo.apply(c2).expect("the accepted comment");

    // The room orders three structural changes by three different participants: a rotation, a
    // delete of a page that carries a comment, and an insert of a whole page from another file.
    let rotate = PdfChange::RotatePage { page: 0, degrees: 90 };
    ada.submit(Access::Edit, rotate.clone()).expect("ada rotates page 0");
    bo.apply(rotate.clone()).expect("the accepted rotation");
    cy.apply(rotate).expect("the accepted rotation");

    let delete = PdfChange::DeletePage { page: 1 };
    bo.submit(Access::Edit, delete.clone()).expect("bo deletes his own page");
    ada.apply(delete.clone()).expect("the accepted delete");
    cy.apply(delete).expect("the accepted delete");

    let insert = PdfChange::InsertPage { at: 2, copy: fixture(1) };
    cy.submit(Access::Edit, insert.clone()).expect("cy inserts a page");
    ada.apply(insert.clone()).expect("the accepted insert");
    bo.apply(insert).expect("the accepted insert");

    // Every participant followed the same order: one page fewer, one page in, and the comment on
    // the deleted page is gone on all three.
    for adapter in [&ada, &bo, &cy] {
        assert_eq!(adapter.page_count(), 3, "the structural changes keep one page count on every replica");
        assert_eq!(adapter.view().page(0).map(|page| page.rotation), Some(90));
        assert_eq!(names(adapter), vec!["ada-p0".to_owned(), "cy-p2".to_owned()], "the comment on the deleted page is gone");
    }
    assert_eq!(ada.view(), bo.view());
    assert_eq!(ada.view(), cy.view());
}

#[test]
fn a_commit_keeps_links_and_bookmarks() {
    let mut adapter = PdfAdapter::open("linked.pdf", linked_and_bookmarked()).expect("the fixture opens");
    assert_eq!(adapter.view().outline.iter().map(|node| node.title.as_str()).collect::<Vec<_>>(), vec!["Chapter 1", "Chapter 2"]);

    adapter.submit(Access::Edit, note("ada-1", "kept", "ada")).expect("a comment");
    let bytes = adapter.save().expect("the commit writes the working file");

    // The committed file still resolves the link and both bookmarks to their pages.
    let mut session = Session::new();
    let id = session.open_new("committed.pdf".to_owned(), Arc::new(bytes)).expect("the committed file opens");
    let document = session.get(id).expect("the document is open");
    let outline: Vec<(String, Option<usize>)> = document.info.outline.iter().map(|item| (item.title.clone(), item.page)).collect();
    assert_eq!(outline, vec![("Chapter 1".to_owned(), Some(0)), ("Chapter 2".to_owned(), Some(1))]);
    assert_eq!(document.info.links.len(), 1);
    assert!(matches!(&document.info.links[0].target, LinkTarget::Uri(uri) if uri.as_str() == "https://example.com/"));
    assert!(
        document.info.annotations.iter().any(|annotation| annotation.name.as_deref() == Some("ada-1")),
        "the comment is in the commit beside the link and the bookmarks"
    );
}

// ── increment 2: the RFC-0020 contract seams over `craft-live` ─────────────────

/// A participant on the shared in-process relay, joined through `PdfSession`.
fn live_session(hub: &Arc<MockHub>, access: Access, display: &str, join: Join) -> PdfSession<MockHub> {
    PdfSession::join(Arc::clone(hub), DocumentId::new("file-1"), display, access, join).expect("the session joins")
}

#[test]
fn two_clients_converge_through_the_contract_session() {
    let hub = Arc::new(MockHub::new());
    let mut author = live_session(&hub, Access::Edit, "ada", Join::New);
    let mut replica = open(1);

    let add = note("ada-1", "hello", "ada");
    let first = author.submit(add.clone()).expect("the session sequences the comment");
    assert_eq!(first, Sequence(1));
    replica.apply(add).expect("the author applies its accepted change");

    let rotate = PdfChange::RotatePage { page: 0, degrees: 90 };
    let second = author.submit(rotate.clone()).expect("the session sequences the rotation");
    assert_eq!(second, Sequence(2));
    replica.apply(rotate).expect("the accepted rotation");
    assert_eq!(author.sequence(), Sequence(2));

    // A late peer joins at the persistent counter and replays the tail it missed.
    let late = live_session(&hub, Access::Edit, "bo", Join::New);
    assert_eq!(late.tail().len(), 2);
    let mut late_doc = open(1);
    assert_eq!(late.replay(&mut late_doc).expect("the tail replays"), 2);
    assert_eq!(replica.view().pages, late_doc.view().pages);
    assert_eq!(names(&replica), names(&late_doc));
    assert_eq!(late_doc.view().page(0).map(|page| page.rotation), Some(90));
}

#[test]
fn the_page_tree_scope_serialises_structural_changes() {
    let hub = Arc::new(MockHub::new());
    let ada = live_session(&hub, Access::Edit, "ada", Join::New);
    let mut bo = live_session(&hub, Access::Edit, "bo", Join::New);
    let document = DocumentId::new("file-1");
    let scope = Scope::new(PAGE_TREE_SCOPE);

    // The first client holds the tree; the second's ordered change is refused, not queued.
    hub.acquire(&document, ada.session(), &scope, 30_000).expect("the page tree is locked");
    assert!(matches!(bo.submit(PdfChange::RotatePage { page: 0, degrees: 90 }), Err(AdapterError::Conflict(_))));
    hub.release(&document, ada.session(), &scope).expect("the tree is released");
    bo.submit(PdfChange::RotatePage { page: 0, degrees: 90 }).expect("the ordered change goes once the tree is free");
}

#[test]
fn roles_are_enforced_before_the_session_accepts_a_change() {
    let hub = Arc::new(MockHub::new());
    let mut viewer = live_session(&hub, Access::View, "cy", Join::New);
    assert!(matches!(viewer.submit(note("cy-1", "x", "cy")), Err(AdapterError::Forbidden)));

    // The contract enforces the same role one layer down.
    let document = DocumentId::new("file-1");
    let request = JoinRequest { display: "di".to_owned(), role: Role::View, resume: Join::New };
    let joined = hub.join(&document, &request).expect("a viewer joins");
    let body = PdfSchema.body(&note("di-1", "x", "di")).expect("the schema writes a body");
    assert!(matches!(hub.submit(&document, &joined.session, body), Err(SessionError::ReadOnly)));

    // A commenter may comment but not restructure or fill a form.
    let mut commenter = live_session(&hub, Access::Comment, "bo", Join::New);
    commenter.submit(note("bo-1", "agreed", "bo")).expect("a commenter may comment");
    assert!(matches!(commenter.submit(PdfChange::RotatePage { page: 0, degrees: 90 }), Err(AdapterError::Forbidden)));
    assert!(matches!(
        commenter.submit(PdfChange::SetFieldValue { name: "name".to_owned(), value: "Ada".to_owned(), expect: None }),
        Err(AdapterError::Forbidden)
    ));
}

#[test]
fn presence_reaches_peers_without_touching_the_document() {
    let hub = Arc::new(MockHub::new());
    let ada = live_session(&hub, Access::Edit, "ada", Join::New);
    let cy = live_session(&hub, Access::View, "cy", Join::New);

    ada.publish("page", b"3".to_vec()).expect("presence publishes");
    cy.publish("cursor", b"1".to_vec()).expect("a viewer may publish presence");
    let peers = cy.peers().expect("the snapshot reads");
    let seen: Vec<(&str, &str)> = peers.iter().map(|entry| (entry.peer.display.as_str(), entry.kind.as_str())).collect();
    assert!(seen.contains(&("ada", "page")), "the editor's page is visible: {seen:?}");
    assert!(seen.contains(&("cy", "cursor")), "the viewer's cursor is visible: {seen:?}");
}

#[test]
fn the_room_feed_carries_each_peers_page_and_selection() {
    let hub = Arc::new(MockHub::new());
    let ada = live_session(&hub, Access::Edit, "ada", Join::New);
    let cy = live_session(&hub, Access::View, "cy", Join::New);

    ada.publish_page(2).expect("the editor's page publishes");
    let selection = PageSelection { page: 1, rects: vec![[10.0, 20.0, 30.0, 40.0], [10.0, 42.0, 28.0, 56.0]] };
    cy.publish_selection(Some(&selection)).expect("a viewer publishes its selection");

    // Each side reads the other through the same contract snapshot; the local reader is skipped.
    let seen_by_ada = ada.room().expect("the room reads");
    assert_eq!(seen_by_ada.me.name, "ada");
    assert_eq!(seen_by_ada.me.access, Access::Edit);
    assert_eq!(seen_by_ada.peers.len(), 1);
    let cy_seen = &seen_by_ada.peers[0];
    assert_eq!((cy_seen.name.as_str(), cy_seen.access), ("cy", Access::View), "the relay's role reaches the row");
    assert_eq!(cy_seen.page, None, "cy published no page");
    assert_eq!(cy_seen.selection.as_ref(), Some(&selection));

    let seen_by_cy = cy.room().expect("a view-only session reads the room");
    assert_eq!(seen_by_cy.me.access, Access::View);
    assert_eq!(seen_by_cy.peers.len(), 1);
    assert_eq!(seen_by_cy.peers[0].name, "ada");
    assert_eq!(seen_by_cy.peers[0].page, Some(2));
    assert_eq!(seen_by_cy.peers[0].selection, None);

    // Latest wins: a second publish replaces the first, and `None` clears the selection.
    ada.publish_page(0).expect("a page publish is latest-wins");
    cy.publish_selection(None).expect("a selection clears");
    let seen_by_cy = cy.room().expect("the room reads again");
    assert_eq!(seen_by_cy.peers[0].page, Some(0));
    assert_eq!(seen_by_cy.peers[0].selection, None);
}

#[test]
fn an_unreadable_presence_payload_keeps_the_peer_and_drops_the_value() {
    let hub = Arc::new(MockHub::new());
    let ada = live_session(&hub, Access::Edit, "ada", Join::New);
    let bo = live_session(&hub, Access::Comment, "bo", Join::New);
    bo.publish(PAGE_KIND, b"not-a-page".to_vec()).expect("the payload publishes");
    bo.publish(craft_live::SELECTION, b"{\"page\":".to_vec()).expect("a truncated payload publishes");

    let room = ada.room().expect("the room reads");
    assert_eq!(room.peers.len(), 1, "version skew does not empty the row");
    assert_eq!(room.peers[0].name, "bo");
    assert_eq!(room.peers[0].access, Access::Comment);
    assert_eq!((room.peers[0].page, room.peers[0].selection.clone()), (None, None));

    // A peer that leaves takes its presence with it.
    let mut bo = bo;
    bo.leave().expect("the session leaves");
    assert!(ada.room().expect("the room reads after the leave").peers.is_empty());
}

#[test]
fn a_page_selection_round_trips_through_its_payload() {
    let selection = PageSelection { page: 7, rects: vec![[1.0, 2.0, 3.0, 4.0]] };
    assert_eq!(PageSelection::from_payload(&selection.to_payload()), Some(selection));
    for payload in [&b"null"[..], b"{}", b"{\"page\":1}", b"{\"page\":1,\"rects\":[[1,2,3]]}"] {
        assert_eq!(PageSelection::from_payload(payload), None, "{:?} is not a selection", String::from_utf8_lossy(payload));
    }
}

#[test]
fn a_comment_body_has_a_text_id_on_the_contract() {
    let hub = Arc::new(MockHub::new());
    let ada = live_session(&hub, Access::Edit, "ada", Join::New);
    let change = PdfChange::SetAnnotationContents { name: "ada-1".to_owned(), text: "hi".to_owned(), expect: None };
    let id = PdfSchema.text_id(&change).expect("a comment body is a text");
    assert_eq!(id.as_str(), "text:annotation:ada-1");
    ada.create_text(&change).expect("the text is created").expect("a comment body has a text id");

    // The engine behind `Texts` takes a causal operation and the adapter reads the text back.
    let document = DocumentId::new("file-1");
    hub.apply(&document, &id, &TextOp::Insert { id: ElementId { replica: ReplicaId(1), counter: 0 }, after: None, text: 'h' })
        .expect("the engine takes an insert");
    assert_eq!(ada.text(&change).expect("the text reads").as_deref(), Some("h"));
    assert_eq!(ada.text(&note("x", "y", "z")).expect("not a text"), None);
}

#[test]
fn every_change_round_trips_through_the_contract_body() {
    let changes = vec![
        note("ada-1", "hello", "ada"),
        PdfChange::SetAnnotationContents { name: "ada-1".to_owned(), text: "hello".to_owned(), expect: None },
        PdfChange::SetFieldValue { name: "name".to_owned(), value: "Ada".to_owned(), expect: None },
        PdfChange::RotatePage { page: 0, degrees: 90 },
        PdfChange::InsertPage { at: 1, copy: b"%PDF-1.7\n".to_vec() },
        PdfChange::DeleteAnnotation { name: "ada-1".to_owned() },
    ];
    for change in changes {
        let body = PdfSchema.body(&change).expect("the schema writes a body");
        let back = PdfSchema.change(&body).expect("the schema reads its own body");
        assert_eq!(back, change);
    }

    // A body from another kind or an opaque frame is refused, never guessed at.
    let foreign = Body::Crdt { kind: "craft.text".to_owned(), payload: b"{}".to_vec() };
    assert!(matches!(PdfSchema.change(&foreign), Err(AdapterError::Unsupported(_))));
    let frame = Body::Frame(Frame::new(b"x".to_vec()));
    assert!(matches!(PdfSchema.change(&frame), Err(AdapterError::Unsupported(_))));
}
