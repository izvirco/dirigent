//! What a client says about itself as it connects: a header of the websocket's upgrade request,
//! a `Wire` as JSON. A host from before it doesn't read it, and a client without it gets
//! every push, with the thread list whole each time.

use serde::{Deserialize, Serialize};

pub const HEADER: &str = "dirigent-wire";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wire {
    pub pushes: Pushes,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pushes {
    /// Every push; the thread list whole whenever a thread changed (`ServerMessage::Threads`).
    #[default]
    Lists,
    /// Every push; of the thread list what changed (`ServerMessage::ThreadsChanged`), once
    /// the client has asked for the list.
    Changes,
    /// None: only the replies to its requests.
    None,
}

impl Wire {
    pub fn header(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The header's `Wire`; the default for one that a newer client wrote and this host can't read.
    pub fn parse(header: &str) -> Self {
        serde_json::from_str(header).unwrap_or_default()
    }
}
