//! The merge-class change mapping both ways, with the wire names the branch asserts stable.
//!
//! Increment 1 has no envelope, so a change carries its own address: a comment's `/NM` and a
//! page's index. The branch's operation body is the same JSON minus the envelope: `action` is the
//! stable name, `shape`/`style`/`contents`/`author` are an `annotation.add`, and the reply's
//! parent travels as `parent` because there is no target object to carry it yet. The structural
//! page changes are here because the ported cases need them; their page copy is base64 in the body
//! (`page.insert`, `page.restore`), exactly as the branch sends it.
//!
//! A `Texts` change is a whole string: `annotation.set_contents` and `field.set_value`. A change
//! the projection cannot represent is refused here, before the document changes.

use pdfcraft_engine::{Markup, NoteIcon, ReviewState, Shape, Style};
use serde_json::{Map, Value, json};

use crate::apply::AdapterError;
use crate::schema::{Kind, PdfSchema, Property};

/// The conflict class the branch assigns to a change: a comment or a field merges into the head,
/// a page change is ordered and exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeClass {
    Merge,
    Structural,
}

/// The shape of a new comment, as the branch's `ShapeWire` tags it.
#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    Note { at: [f64; 2], icon: NoteIcon },
    TextMarkup { markup: Markup, quads: Vec<[f64; 8]> },
    Rectangle { rect: [f64; 4] },
    Oval { rect: [f64; 4] },
}

impl Mark {
    /// The engine's description of the shape.
    pub fn to_shape(&self) -> Shape {
        match self {
            Self::Note { at, icon } => Shape::Note { at: *at, icon: *icon },
            Self::TextMarkup { markup, quads } => Shape::TextMarkup { kind: *markup, quads: quads.clone() },
            Self::Rectangle { rect } => Shape::Rectangle { rect: *rect },
            Self::Oval { rect } => Shape::Oval { rect: *rect },
        }
    }
}

/// The style properties the increment carries: the rest of `Style` keeps the engine's default for
/// the shape. A body that names another style property is refused, not silently dropped.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyleOverride {
    pub color: Option<[f64; 3]>,
    pub opacity: Option<f64>,
    pub width: Option<f64>,
}

impl StyleOverride {
    /// The engine style: the shape's default with the named properties over it.
    pub fn apply(&self, shape: &Shape) -> Style {
        let mut style = Style::default_for(shape);
        if let Some(color) = self.color {
            style.color = color;
        }
        if let Some(opacity) = self.opacity {
            style.opacity = opacity;
        }
        if let Some(width) = self.width {
            style.width = width;
        }
        style
    }
}

/// One change of the PDF model.
#[derive(Clone, Debug, PartialEq)]
pub enum PdfChange {
    /// A new comment, written with this `/NM`.
    AddAnnotation { name: String, page: usize, mark: Mark, style: StyleOverride, contents: String, author: String },
    /// A comment's text, whole. `expect` makes it a compare-and-set for an undo.
    SetAnnotationContents { name: String, text: String, expect: Option<String> },
    /// A reply, or a review-status reply when `state` is set.
    Reply { name: String, parent: String, text: Option<String>, author: String, state: Option<ReviewState> },
    /// Delete a comment; the accepted change keeps a copy for the undo.
    DeleteAnnotation { name: String },
    /// Put a deleted comment back: by the copy token the server kept, or by the body the room
    /// broadcast (a replica has the body, not the token).
    RestoreAnnotation { copy: Option<String>, body: Option<Value> },
    /// A form field's value, whole.
    SetFieldValue { name: String, value: String, expect: Option<String> },
    /// A page's rotation.
    RotatePage { page: usize, degrees: i64 },
    /// Delete one page; the accepted change keeps a copy for the undo.
    DeletePage { page: usize },
    /// Insert a one-page copy at `at` (the page count appends).
    InsertPage { at: usize, copy: Vec<u8> },
    /// Insert a copy of `source` at `at`, or right after it.
    DuplicatePage { source: usize, at: Option<usize> },
    /// Put a deleted page back: by the server's token, or with the bytes the room broadcast.
    RestorePage { at: usize, copy: Option<String>, page_copy: Option<Vec<u8>> },
}

impl PdfChange {
    /// The stable wire name of the change.
    pub const fn action(&self) -> &'static str {
        match self {
            Self::AddAnnotation { .. } => "annotation.add",
            Self::SetAnnotationContents { .. } => "annotation.set_contents",
            Self::Reply { .. } => "annotation.reply",
            Self::DeleteAnnotation { .. } => "annotation.delete",
            Self::RestoreAnnotation { .. } => "annotation.restore",
            Self::SetFieldValue { .. } => "field.set_value",
            Self::RotatePage { .. } => "page.rotate",
            Self::DeletePage { .. } => "page.delete",
            Self::InsertPage { .. } => "page.insert",
            Self::DuplicatePage { .. } => "page.duplicate",
            Self::RestorePage { .. } => "page.restore",
        }
    }

    /// Merge or structural, as the room assigns it.
    pub const fn class(&self) -> ChangeClass {
        match self {
            Self::AddAnnotation { .. }
            | Self::SetAnnotationContents { .. }
            | Self::Reply { .. }
            | Self::DeleteAnnotation { .. }
            | Self::RestoreAnnotation { .. }
            | Self::SetFieldValue { .. } => ChangeClass::Merge,
            Self::RotatePage { .. } | Self::DeletePage { .. } | Self::InsertPage { .. } | Self::DuplicatePage { .. } | Self::RestorePage { .. } => {
                ChangeClass::Structural
            }
        }
    }

    /// Whether this is an annotation change: what a commenter may submit. A form value is a
    /// merge-class change but not an annotation, so a commenter may not write one.
    pub const fn is_annotation(&self) -> bool {
        !matches!(self, Self::SetFieldValue { .. }) && matches!(self.class(), ChangeClass::Merge)
    }

    /// Read a change from its JSON body.
    pub fn from_value(value: &Value) -> Result<Self, AdapterError> {
        let action = value.get("action").and_then(Value::as_str).ok_or(AdapterError::Missing("action"))?;
        match action {
            "annotation.add" => add_from(value),
            "annotation.set_contents" => Ok(Self::SetAnnotationContents {
                name: bounded_text(value, "nm", Kind::Annotation, Property::Name)?,
                text: bounded_text(value, "text", Kind::Annotation, Property::Contents)?,
                expect: optional_text(value, "expect")?,
            }),
            "annotation.reply" => reply_from(value),
            "annotation.delete" => Ok(Self::DeleteAnnotation { name: bounded_text(value, "nm", Kind::Annotation, Property::Name)? }),
            "annotation.restore" => restore_from(value),
            "field.set_value" => Ok(Self::SetFieldValue {
                name: bounded_text(value, "name", Kind::Field, Property::Name)?,
                value: bounded_text(value, "value", Kind::Field, Property::Value)?,
                expect: optional_text(value, "expect")?,
            }),
            "page.rotate" | "page.delete" | "page.insert" | "page.duplicate" | "page.restore" => page_from(action, value),
            other => Err(AdapterError::Unsupported(format!("the change `{other}`"))),
        }
    }

    /// Write the change as its JSON body.
    pub fn to_value(&self) -> Value {
        match self {
            Self::AddAnnotation { name, page, mark, style, contents, author } => {
                let mut body = Map::new();
                body.insert("action".into(), json!(self.action()));
                body.insert("nm".into(), json!(name));
                body.insert("page".into(), json!(page));
                body.insert("shape".into(), mark_to_value(mark));
                let style = style_to_value(style);
                if !style.is_empty() {
                    body.insert("style".into(), Value::Object(style));
                }
                body.insert("contents".into(), json!(contents));
                body.insert("author".into(), json!(author));
                Value::Object(body)
            }
            Self::SetAnnotationContents { name, text, expect } => with_expect(json!({"action": self.action(), "nm": name, "text": text}), expect),
            Self::Reply { name, parent, text, author, state } => {
                let mut body = json!({"action": self.action(), "nm": name, "parent": parent, "author": author});
                if let Some(state) = state {
                    body["state"] = json!(state_name(*state));
                } else {
                    body["text"] = json!(text.as_deref().unwrap_or_default());
                }
                body
            }
            Self::DeleteAnnotation { name } => json!({"action": self.action(), "nm": name}),
            Self::RestoreAnnotation { copy, body } => match (copy, body) {
                (Some(copy), _) => json!({"action": self.action(), "copy": copy}),
                (None, Some(body)) => json!({"action": self.action(), "body": body}),
                (None, None) => json!({"action": self.action()}),
            },
            Self::SetFieldValue { name, value, expect } => with_expect(json!({"action": self.action(), "name": name, "value": value}), expect),
            Self::RotatePage { page, degrees } => json!({"action": self.action(), "page": page, "degrees": degrees}),
            Self::DeletePage { page } => json!({"action": self.action(), "page": page}),
            Self::InsertPage { at, copy } => json!({"action": self.action(), "at": at, "bytes": base64_encode(copy)}),
            Self::DuplicatePage { source, at } => json!({"action": self.action(), "source": source, "at": at}),
            Self::RestorePage { at, copy, page_copy } => match page_copy {
                Some(bytes) => json!({"action": self.action(), "at": at, "bytes": base64_encode(bytes)}),
                None => json!({"action": self.action(), "at": at, "copy": copy}),
            },
        }
    }
}

// ── reading ───────────────────────────────────────────────────────────────────

fn add_from(value: &Value) -> Result<PdfChange, AdapterError> {
    let mark = match value.get("shape") {
        Some(shape) => mark_from(shape)?,
        // A v1 sticky note carried `at` without a `shape`, as the branch reads it.
        None => Mark::Note { at: number_array::<2>(value, "at")?, icon: NoteIcon::Comment },
    };
    Ok(PdfChange::AddAnnotation {
        name: bounded_text(value, "nm", Kind::Annotation, Property::Name)?,
        page: index(value, "page")?,
        mark,
        style: style_from(value.get("style"))?,
        contents: bounded_text(value, "contents", Kind::Annotation, Property::Contents)?,
        author: bounded_text(value, "author", Kind::Annotation, Property::Author)?,
    })
}

fn reply_from(value: &Value) -> Result<PdfChange, AdapterError> {
    let state = match value.get("state").and_then(Value::as_str) {
        Some(name) => Some(state_from(name)?),
        None => None,
    };
    let text = if state.is_some() { None } else { Some(bounded_text(value, "text", Kind::Annotation, Property::Contents)?) };
    Ok(PdfChange::Reply {
        name: bounded_text(value, "nm", Kind::Annotation, Property::Name)?,
        parent: bounded_text(value, "parent", Kind::Annotation, Property::Name)?,
        text,
        author: bounded_text(value, "author", Kind::Annotation, Property::Author)?,
        state,
    })
}

fn restore_from(value: &Value) -> Result<PdfChange, AdapterError> {
    let copy = value.get("copy").and_then(Value::as_str).map(str::to_owned);
    let body = value.get("body").cloned().filter(Value::is_object);
    if copy.is_none() && body.is_none() {
        return Err(AdapterError::Missing("copy or body"));
    }
    Ok(PdfChange::RestoreAnnotation { copy, body })
}

fn page_from(action: &str, value: &Value) -> Result<PdfChange, AdapterError> {
    Ok(match action {
        "page.rotate" => PdfChange::RotatePage {
            page: index(value, "page")?,
            degrees: value.get("degrees").and_then(Value::as_i64).ok_or(AdapterError::Missing("degrees"))?,
        },
        "page.delete" => PdfChange::DeletePage { page: index(value, "page")? },
        "page.insert" => PdfChange::InsertPage { at: index(value, "at")?, copy: page_copy_field(value)? },
        "page.duplicate" => {
            let at = value.get("at").filter(|at| !at.is_null()).map(|_| index(value, "at")).transpose()?;
            PdfChange::DuplicatePage { source: index(value, "source")?, at }
        }
        _ => {
            let page_copy = value.get("bytes").map(|_| page_copy_field(value)).transpose()?;
            let copy = value.get("copy").and_then(Value::as_str).map(str::to_owned);
            if page_copy.is_none() && copy.is_none() {
                return Err(AdapterError::Missing("copy or bytes"));
            }
            PdfChange::RestorePage { at: index(value, "at")?, copy, page_copy }
        }
    })
}

fn with_expect(mut body: Value, expect: &Option<String>) -> Value {
    if let Some(expect) = expect {
        body["expect"] = json!(expect);
    }
    body
}

fn index(value: &Value, key: &'static str) -> Result<usize, AdapterError> {
    value.get(key).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or(AdapterError::Missing(key))
}

fn required<'a>(value: &'a Value, key: &'static str) -> Result<&'a Value, AdapterError> {
    value.get(key).ok_or(AdapterError::Missing(key))
}

fn string_field(value: &Value, key: &'static str) -> Result<String, AdapterError> {
    required(value, key)?.as_str().map(str::to_owned).ok_or(AdapterError::Type(key))
}

fn optional_text(value: &Value, key: &'static str) -> Result<Option<String>, AdapterError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(entry) => entry.as_str().map(|text| Some(text.to_owned())).ok_or(AdapterError::Type(key)),
    }
}

fn bounded_text(value: &Value, key: &'static str, kind: Kind, property: Property) -> Result<String, AdapterError> {
    let text = string_field(value, key)?;
    PdfSchema::check_bytes(kind, property, &text)?;
    Ok(text)
}

fn finite(value: &Value, what: &'static str) -> Result<f64, AdapterError> {
    value.as_f64().filter(|number| number.is_finite()).ok_or(AdapterError::Type(what))
}

fn number_array<const N: usize>(value: &Value, key: &'static str) -> Result<[f64; N], AdapterError> {
    let entries = required(value, key)?.as_array().ok_or(AdapterError::Type(key))?;
    if entries.len() != N {
        return Err(AdapterError::Invalid(format!("`{key}` needs {N} numbers")));
    }
    let mut out = [0.0; N];
    for (slot, entry) in out.iter_mut().zip(entries) {
        *slot = finite(entry, key)?;
    }
    Ok(out)
}

fn unit_field(value: &Value, key: &'static str) -> Result<f64, AdapterError> {
    let number = finite(value, key)?;
    if (0.0..=1.0).contains(&number) { Ok(number) } else { Err(AdapterError::Invalid(format!("`{key}` must be between 0 and 1"))) }
}

fn mark_from(shape: &Value) -> Result<Mark, AdapterError> {
    let kind = required(shape, "kind")?.as_str().ok_or(AdapterError::Type("kind"))?;
    match kind {
        "note" => {
            let at = number_array::<2>(shape, "at")?;
            let icon = match shape.get("icon").and_then(Value::as_str) {
                None => NoteIcon::Comment,
                Some(name) => icon_from(name).ok_or_else(|| AdapterError::Invalid(format!("unknown note icon `{name}`")))?,
            };
            Ok(Mark::Note { at, icon })
        }
        "text_markup" => {
            let name = required(shape, "markup")?.as_str().ok_or(AdapterError::Type("markup"))?;
            let markup = match name {
                "highlight" => Markup::Highlight,
                "underline" => Markup::Underline,
                "strike_out" => Markup::StrikeOut,
                "squiggly" => Markup::Squiggly,
                other => return Err(AdapterError::Unsupported(format!("the markup `{other}`"))),
            };
            Ok(Mark::TextMarkup { markup, quads: quads_from(shape)? })
        }
        "rectangle" => Ok(Mark::Rectangle { rect: number_array::<4>(shape, "rect")? }),
        "oval" => Ok(Mark::Oval { rect: number_array::<4>(shape, "rect")? }),
        other => Err(AdapterError::Unsupported(format!("the annotation shape `{other}`"))),
    }
}

fn quads_from(shape: &Value) -> Result<Vec<[f64; 8]>, AdapterError> {
    let entries = required(shape, "quads")?.as_array().ok_or(AdapterError::Type("quads"))?;
    PdfSchema::check_count(Kind::Annotation, Property::Quads, entries.len())?;
    let mut quads = Vec::with_capacity(entries.len());
    for entry in entries {
        let numbers = entry.as_array().filter(|numbers| numbers.len() == 8).ok_or(AdapterError::Type("quads"))?;
        let mut quad = [0.0; 8];
        for (slot, number) in quad.iter_mut().zip(numbers) {
            *slot = finite(number, "quads")?;
        }
        quads.push(quad);
    }
    Ok(quads)
}

fn style_from(style: Option<&Value>) -> Result<StyleOverride, AdapterError> {
    let Some(style) = style.filter(|style| !style.is_null()) else { return Ok(StyleOverride::default()) };
    let object = style.as_object().ok_or(AdapterError::Type("style"))?;
    for key in object.keys() {
        if !matches!(key.as_str(), "color" | "opacity" | "width") {
            return Err(AdapterError::Unsupported(format!("the style property `{key}`")));
        }
    }
    let color = match object.get("color") {
        None | Some(Value::Null) => None,
        Some(color) => {
            let entries = color.as_array().filter(|entries| entries.len() == 3).ok_or(AdapterError::Type("color"))?;
            let mut rgb = [0.0; 3];
            for (slot, entry) in rgb.iter_mut().zip(entries) {
                *slot = unit_field(entry, "color")?;
            }
            Some(rgb)
        }
    };
    let opacity = object.get("opacity").map(|value| unit_field(value, "opacity")).transpose()?;
    let width = match object.get("width") {
        None | Some(Value::Null) => None,
        Some(width) => {
            let width = finite(width, "width")?;
            if width < 0.0 {
                return Err(AdapterError::Invalid("`width` must not be negative".into()));
            }
            Some(width)
        }
    };
    Ok(StyleOverride { color, opacity, width })
}

/// The branch's `IconWire` snake_case names.
fn icon_from(name: &str) -> Option<NoteIcon> {
    Some(match name {
        "comment" => NoteIcon::Comment,
        "note" => NoteIcon::Note,
        "help" => NoteIcon::Help,
        "insert" => NoteIcon::Insert,
        "key" => NoteIcon::Key,
        "new_paragraph" => NoteIcon::NewParagraph,
        "paragraph" => NoteIcon::Paragraph,
        "check" => NoteIcon::Check,
        "circle" => NoteIcon::Circle,
        "cross" => NoteIcon::Cross,
        "cross_hairs" => NoteIcon::CrossHairs,
        "star" => NoteIcon::Star,
        "right_arrow" => NoteIcon::RightArrow,
        "up_arrow" => NoteIcon::UpArrow,
        _ => return None,
    })
}

const fn state_name(state: ReviewState) -> &'static str {
    match state {
        ReviewState::None => "none",
        ReviewState::Accepted => "accepted",
        ReviewState::Rejected => "rejected",
        ReviewState::Cancelled => "cancelled",
        ReviewState::Completed => "completed",
    }
}

fn state_from(name: &str) -> Result<ReviewState, AdapterError> {
    Ok(match name {
        "none" => ReviewState::None,
        "accepted" => ReviewState::Accepted,
        "rejected" => ReviewState::Rejected,
        "cancelled" => ReviewState::Cancelled,
        "completed" => ReviewState::Completed,
        other => return Err(AdapterError::Unsupported(format!("the review state `{other}`"))),
    })
}

fn page_copy_field(value: &Value) -> Result<Vec<u8>, AdapterError> {
    let text = required(value, "bytes")?.as_str().ok_or(AdapterError::Type("bytes"))?;
    let bytes = base64_decode(text)?;
    PdfSchema::check_len(Kind::Page, Property::PageCopy, bytes.len())?;
    if !bytes.starts_with(b"%PDF-") {
        return Err(AdapterError::Invalid("a page copy must be a PDF file".into()));
    }
    Ok(bytes)
}

// ── writing ──────────────────────────────────────────────────────────────────

fn mark_to_value(mark: &Mark) -> Value {
    match mark {
        Mark::Note { at, icon } => json!({"kind": "note", "at": at, "icon": icon_name(*icon)}),
        Mark::TextMarkup { markup, quads } => json!({"kind": "text_markup", "markup": markup_name(*markup), "quads": quads}),
        Mark::Rectangle { rect } => json!({"kind": "rectangle", "rect": rect}),
        Mark::Oval { rect } => json!({"kind": "oval", "rect": rect}),
    }
}

fn style_to_value(style: &StyleOverride) -> Map<String, Value> {
    let mut object = Map::new();
    if let Some(color) = style.color {
        object.insert("color".into(), json!(color));
    }
    if let Some(opacity) = style.opacity {
        object.insert("opacity".into(), json!(opacity));
    }
    if let Some(width) = style.width {
        object.insert("width".into(), json!(width));
    }
    object
}

const fn markup_name(markup: Markup) -> &'static str {
    match markup {
        Markup::Highlight => "highlight",
        Markup::Underline => "underline",
        Markup::StrikeOut => "strike_out",
        Markup::Squiggly => "squiggly",
    }
}

const fn icon_name(icon: NoteIcon) -> &'static str {
    match icon {
        NoteIcon::Comment => "comment",
        NoteIcon::Note => "note",
        NoteIcon::Help => "help",
        NoteIcon::Insert => "insert",
        NoteIcon::Key => "key",
        NoteIcon::NewParagraph => "new_paragraph",
        NoteIcon::Paragraph => "paragraph",
        NoteIcon::Check => "check",
        NoteIcon::Circle => "circle",
        NoteIcon::Cross => "cross",
        NoteIcon::CrossHairs => "cross_hairs",
        NoteIcon::Star => "star",
        NoteIcon::RightArrow => "right_arrow",
        NoteIcon::UpArrow => "up_arrow",
    }
}

// ── base64 ───────────────────────────────────────────────────────────────────

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64 of a page copy, standard alphabet with padding (the branch's `encode_base64`).
pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { ALPHABET[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { ALPHABET[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Decode the branch's base64 body; a malformed body is refused, never repaired.
pub fn base64_decode(text: &str) -> Result<Vec<u8>, AdapterError> {
    let malformed = || AdapterError::Invalid("the page copy is not base64".into());
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(malformed());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        let mut padding = 0usize;
        for (position, byte) in chunk.iter().enumerate() {
            if *byte == b'=' {
                if position < 2 {
                    return Err(malformed());
                }
                padding += 1;
                n <<= 6;
            } else {
                if padding > 0 {
                    return Err(malformed());
                }
                let value = ALPHABET.iter().position(|candidate| candidate == byte).ok_or_else(malformed)?;
                n = (n << 6) | value as u32;
            }
        }
        out.push((n >> 16) as u8);
        if padding < 2 {
            out.push((n >> 8) as u8);
        }
        if padding < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pdf_copy() -> Vec<u8> {
        b"%PDF-1.7\n".to_vec()
    }

    fn every_change() -> Vec<(PdfChange, &'static str, ChangeClass)> {
        use ChangeClass::{Merge, Structural};
        vec![
            (
                PdfChange::AddAnnotation {
                    name: "ada-1".into(),
                    page: 0,
                    mark: Mark::Note { at: [40.0, 250.0], icon: NoteIcon::Comment },
                    style: StyleOverride { color: Some([1.0, 0.82, 0.0]), opacity: Some(1.0), width: None },
                    contents: "hello".into(),
                    author: "ada".into(),
                },
                "annotation.add",
                Merge,
            ),
            (
                PdfChange::SetAnnotationContents { name: "ada-1".into(), text: "hi".into(), expect: Some("hello".into()) },
                "annotation.set_contents",
                Merge,
            ),
            (
                PdfChange::Reply { name: "bo-1".into(), parent: "ada-1".into(), text: Some("agreed".into()), author: "bo".into(), state: None },
                "annotation.reply",
                Merge,
            ),
            (
                PdfChange::Reply {
                    name: "bo-status".into(),
                    parent: "ada-1".into(),
                    text: None,
                    author: "bo".into(),
                    state: Some(ReviewState::Accepted),
                },
                "annotation.reply",
                Merge,
            ),
            (PdfChange::DeleteAnnotation { name: "ada-1".into() }, "annotation.delete", Merge),
            (PdfChange::RestoreAnnotation { copy: Some("c1".into()), body: None }, "annotation.restore", Merge),
            (PdfChange::SetFieldValue { name: "name".into(), value: "Ada".into(), expect: None }, "field.set_value", Merge),
            (PdfChange::RotatePage { page: 0, degrees: 90 }, "page.rotate", Structural),
            (PdfChange::DeletePage { page: 1 }, "page.delete", Structural),
            (PdfChange::InsertPage { at: 0, copy: pdf_copy() }, "page.insert", Structural),
            (PdfChange::DuplicatePage { source: 0, at: Some(1) }, "page.duplicate", Structural),
            (PdfChange::RestorePage { at: 1, copy: None, page_copy: Some(pdf_copy()) }, "page.restore", Structural),
        ]
    }

    #[test]
    fn the_wire_names_are_stable_and_a_body_round_trips() {
        for (change, name, class) in every_change() {
            assert_eq!(change.action(), name);
            assert_eq!(change.class(), class);
            let body = change.to_value();
            assert_eq!(body["action"], name);
            let read = PdfChange::from_value(&body).expect("the body reads back");
            assert_eq!(read, change, "{name} did not round-trip");
        }
    }

    #[test]
    fn a_change_outside_the_projection_is_refused_by_name() {
        let text = json!({"action": "page.text.set", "page": 0, "text": "x"});
        assert!(matches!(PdfChange::from_value(&text), Err(AdapterError::Unsupported(action)) if action.contains("page.text.set")));
        let stamp = json!({
            "action": "annotation.add", "nm": "s-1", "page": 0,
            "shape": {"kind": "stamp", "rect": [0, 0, 10, 10]}, "contents": "", "author": "ada"
        });
        assert!(matches!(PdfChange::from_value(&stamp), Err(AdapterError::Unsupported(_))));
        let style = json!({
            "action": "annotation.add", "nm": "s-1", "page": 0,
            "shape": {"kind": "note", "at": [1, 2]}, "style": {"fill": [1, 1, 1]},
            "contents": "", "author": "ada"
        });
        assert!(matches!(PdfChange::from_value(&style), Err(AdapterError::Unsupported(_))));
    }

    #[test]
    fn base64_round_trips_and_a_malformed_copy_is_refused() {
        for data in [b"".as_slice(), b"a", b"ab", b"abc", b"\x00\xff\x10page"] {
            let encoded = base64_encode(data);
            assert_eq!(base64_decode(&encoded).expect("our own base64 decodes"), data);
        }
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_decode("YWJj").expect("a known body"), b"abc");
        assert!(base64_decode("YWJ").is_err(), "a length that is not a multiple of four is refused");
        assert!(base64_decode("Y=Jj").is_err(), "padding in the middle is refused");
        let bad = json!({"action": "page.insert", "at": 0, "bytes": "***"});
        assert!(PdfChange::from_value(&bad).is_err());
    }
}
