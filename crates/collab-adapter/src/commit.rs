//! The cabinet's commit: a room's base becomes the cabinet's next version.
//!
//! The cabinet contract is PdfCraft's own (`INTEGRATION.md` §6, `adapters.md` §5): a commit carries
//! the room's bytes and the etag of the copy it replaces, the cabinet answers `committed
//! {version, etag}`, a stale etag is a `409`, and the callback body is
//! `{fileId, bytes(base64), sha256, version, expectedVersion}`. The idempotency key is
//! `fileId:version:sha256`, so a publication replayed after a restart is one version, not two.
//!
//! This module is the app-side half: [`CommitRequest`] builds the callback body, [`Cabinet`] is the
//! transport the app plugs in (plain `http://` today, `craft-cloud` later), and [`CabinetLink`]
//! holds the etag the cabinet has for one file and advances it only when the cabinet accepts a
//! commit. A refused commit leaves the link untouched, which is the room's "stays dirty" and the
//! interface's save answer. The short commit lock and the publication queue are the caller's.

use base64::Engine as _;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::apply::AdapterError;

/// The SHA-256 of the commit's bytes, lowercase hex: the callback's `sha256` and half the
/// idempotency key.
pub fn sha256(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push(DIGITS[usize::from(byte >> 4)] as char);
        hex.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    hex
}

/// What the cabinet holds after it accepted a commit: the version it numbered and the etag of the
/// bytes it now has. A later commit must name that etag as its `expectedVersion`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committed {
    pub version: u64,
    pub etag: String,
}

/// One commit as the cabinet receives it: the bytes, their hash, the room's version and the etag of
/// the copy the commit replaces. The first commit of a file has no `expected`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitRequest {
    pub file: String,
    pub version: u64,
    pub expected: Option<String>,
    pub sha256: String,
    pub bytes: Vec<u8>,
}

impl CommitRequest {
    /// A commit of `bytes` as the room's `version`, replacing the copy with `expected`.
    pub fn new(file: impl Into<String>, version: u64, expected: Option<String>, bytes: Vec<u8>) -> Self {
        let sha256 = sha256(&bytes);
        Self { file: file.into(), version, expected, sha256, bytes }
    }

    /// `fileId:version:sha256`: the cabinet sees one version when the queue replays a commit.
    pub fn idempotency_key(&self) -> String {
        format!("{}:{}:{}", self.file, self.version, self.sha256)
    }

    /// The callback the cabinet receives:
    /// `{fileId, bytes(base64), sha256, version, expectedVersion}`. `expectedVersion` is the etag
    /// of the copy this commit replaces and is absent on a file's first commit.
    pub fn callback(&self) -> Value {
        let mut body = Map::new();
        body.insert("fileId".to_owned(), Value::String(self.file.clone()));
        body.insert("bytes".to_owned(), Value::String(base64::engine::general_purpose::STANDARD.encode(&self.bytes)));
        body.insert("sha256".to_owned(), Value::String(self.sha256.clone()));
        body.insert("version".to_owned(), Value::from(self.version));
        if let Some(expected) = &self.expected {
            body.insert("expectedVersion".to_owned(), Value::String(expected.clone()));
        }
        Value::Object(body)
    }
}

/// Why the cabinet did not accept a commit. A refusal never loses the room's base: the caller keeps
/// it and the publication queue retries the same idempotency key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CabinetError {
    /// The cabinet holds another etag: the contract's `409`. The room is flagged, its edits keep
    /// arriving, and the cabinet's copy has to be resolved before the base is published again.
    Stale { expected: Option<String>, actual: String },
    /// The cabinet could not be reached or answered outside the contract; the queue retries.
    Unavailable(String),
}

impl CabinetError {
    /// The HTTP status the contract gives this answer: a stale etag is `409`, an unreachable
    /// cabinet is not a conflict and is retried.
    pub const fn status(&self) -> u16 {
        match self {
            Self::Stale { .. } => 409,
            Self::Unavailable(_) => 502,
        }
    }
}

/// The transport the interface plugs in: the cabinet's `commit` endpoint. The implementation owns
/// URLs, timeouts and bodies; the adapter owns the payload and the version/etag state.
pub trait Cabinet {
    fn commit(&mut self, request: &CommitRequest) -> Result<Committed, CabinetError>;
}

/// The app's link to the cabinet for one file: the version and etag the cabinet has, and the last
/// commit it accepted. Only an accepted commit advances either, so a refused one is exactly the
/// room staying dirty.
pub struct CabinetLink<C> {
    cabinet: C,
    file: String,
    version: u64,
    expected: Option<String>,
    last: Option<Committed>,
}

impl<C: Cabinet> CabinetLink<C> {
    /// A link to a file the cabinet does not hold yet: its first commit has no `expectedVersion`.
    pub fn new(cabinet: C, file: impl Into<String>) -> Self {
        Self { cabinet, file: file.into(), version: 0, expected: None, last: None }
    }

    /// A link to a file the cabinet already holds at `version` with `etag` (a rejoin, or a restart
    /// that read `CABINET`).
    pub fn from_copy(cabinet: C, file: impl Into<String>, version: u64, etag: impl Into<String>) -> Self {
        Self { cabinet, file: file.into(), version, expected: Some(etag.into()), last: None }
    }

    /// The version the cabinet has for the file; the next commit is `version + 1`.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// The etag the next commit must name as `expectedVersion`; `None` before the first commit.
    pub fn expected(&self) -> Option<&str> {
        self.expected.as_deref()
    }

    /// The last commit the cabinet accepted, if this link made one.
    pub fn last(&self) -> Option<&Committed> {
        self.last.as_ref()
    }

    /// Publish the room's base as its next version. On `committed` the link advances; a stale etag
    /// is [`AdapterError::Conflict`] (the cabinet's `409`) and the link keeps the old version and
    /// etag, so the room keeps its base and the conflict is shown, not swallowed.
    pub fn commit(&mut self, bytes: Vec<u8>) -> Result<Committed, AdapterError> {
        let request = CommitRequest::new(self.file.clone(), self.version + 1, self.expected.clone(), bytes);
        let committed = self.cabinet.commit(&request).map_err(|error| match error {
            CabinetError::Stale { expected, actual } => AdapterError::Conflict(format!(
                "the cabinet holds the etag {actual}; this commit expected {} (409)",
                expected.as_deref().unwrap_or("no copy")
            )),
            CabinetError::Unavailable(reason) => AdapterError::Live(format!("the cabinet could not take the commit: {reason}")),
        })?;
        self.version = committed.version;
        self.expected = Some(committed.etag.clone());
        self.last = Some(committed.clone());
        Ok(committed)
    }
}
