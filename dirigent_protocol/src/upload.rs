//! A file on its way to a host, before the message it is attached to. Each has a websocket of its
//! own, at the host's address with `QUERY` in the query. Only a host that says so takes them
//! (`Wire::uploads`).
//!
//! The client sends `Start`, the file's bytes in binary frames of 16 MiB at most, and `End`. The
//! host answers each binary frame with `Received`, and the upload with `Saved`, or with `Failed`,
//! which can come before `End`. The client closes after either. An upload cut off before its `End`
//! leaves nothing on the host.
//! The host gives up on a client that sends nothing for a minute.

use serde::{Deserialize, Serialize};

pub const QUERY: &str = "upload";

/// What a client sends, as JSON in a text frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    Start { name: String },
    End,
}

/// What the host sends, as JSON in a text frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// The bytes it has so far.
    Received(u64),
    /// The file's path on the host, for `Attachment::path`.
    Saved(String),
    /// Why it is not saved.
    Failed(String),
}
