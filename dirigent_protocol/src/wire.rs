//! What a client says about itself as it connects: a header of the websocket's upgrade request,
//! a `Wire` as JSON. The host goes by it from its first message on, and says so in it
//! (`ServerMessage::Hello::wire`). A host from before it doesn't read it, and a client without
//! it gets every push, with the thread list whole each time, as text.
//!
//! With `Wire::zstd` a frame is binary: a piece of one zstd stream per direction that lasts as
//! long as the connection, so that what was sent before makes what comes after it smaller. A
//! piece unpacks to one or more messages, a line each. A text frame is a message, as ever.

use crate::MAX_MESSAGE;
use serde::{Deserialize, Serialize};
use std::io;
use zstd::stream::raw::{self, CParameter, DParameter, InBuffer, Operation, OutBuffer};

pub const HEADER: &str = "dirigent-wire";

const LEVEL: i32 = 3;
const WINDOW_LOG: u32 = 21;
/// What a reader makes room for: more than is written today, so that a later version can.
const MAX_WINDOW_LOG: u32 = 23;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wire {
    pub pushes: Pushes,
    /// The client reads zstd frames, and the host that says so back does too.
    pub zstd: bool,
    /// The client fetches threads ahead, and the host that says so back sends them in pieces
    /// (`ClientMessage::GetThread`'s `piece`).
    pub pieces: bool,
    /// The client says when the user writes to a thread, and the host that says so back takes
    /// that (`ClientMessage::PrepareThread`).
    pub prepares: bool,
    /// The client uploads what is attached to a message (`upload`), and the host that says so back
    /// takes that.
    pub uploads: bool,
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

pub struct Encoder(raw::Encoder<'static>);

impl Encoder {
    pub fn new() -> io::Result<Self> {
        let mut encoder = raw::Encoder::new(LEVEL)?;
        encoder.set_parameter(CParameter::WindowLog(WINDOW_LOG))?;
        Ok(Self(encoder))
    }

    /// The connection's next frame. Every one made has to be sent, in order.
    pub fn frame(&mut self, text: &str) -> io::Result<Vec<u8>> {
        let mut input = InBuffer::around(text.as_bytes());
        let mut frame = Vec::with_capacity(text.len() / 4 + 64);
        loop {
            let written = frame.len();
            let mut output = OutBuffer::around_pos(&mut frame, written);
            self.0.run(&mut input, &mut output)?;
            if input.pos() == text.len() && self.0.flush(&mut output)? == 0 {
                return Ok(frame);
            }
            frame.reserve(frame.capacity());
        }
    }
}

pub struct Decoder(raw::Decoder<'static>);

impl Decoder {
    pub fn new() -> io::Result<Self> {
        let mut decoder = raw::Decoder::new()?;
        decoder.set_parameter(DParameter::WindowLogMax(MAX_WINDOW_LOG))?;
        Ok(Self(decoder))
    }

    /// The text of the connection's next frame. After an error the connection is of no use.
    pub fn text(&mut self, frame: &[u8]) -> io::Result<String> {
        let mut input = InBuffer::around(frame);
        let mut text = Vec::with_capacity((frame.len() * 4 + 64).min(MAX_MESSAGE + 1));
        loop {
            let written = text.len();
            self.0.run(&mut input, &mut OutBuffer::around_pos(&mut text, written))?;
            let full = text.len() == text.capacity();
            if text.len() > MAX_MESSAGE {
                return Err(io::Error::other("a frame larger than any message"));
            }
            if input.pos() == frame.len() && !full {
                return String::from_utf8(text).map_err(io::Error::other);
            }
            if full {
                text.reserve_exact(text.len().min(MAX_MESSAGE + 1 - text.len()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text zstd can't make much of.
    fn noise(len: usize) -> String {
        let mut x = 1u64;
        let mut next = || {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            char::from(b' ' + (x >> 40) as u8 % 90)
        };
        (0..len).map(|_| next()).collect()
    }

    #[test]
    fn frames_read_back_in_order() {
        let (mut encoder, mut decoder) = (Encoder::new().unwrap(), Decoder::new().unwrap());
        for text in ["{}", "", &noise(5 << 20), "é", &"again and again ".repeat(400_000), "last"] {
            let frame = encoder.frame(text).unwrap();
            assert!(decoder.text(&frame).unwrap() == text, "{} bytes", text.len());
        }
    }

    #[test]
    fn a_frame_that_unpacks_past_a_message_is_refused() {
        let frame = Encoder::new().unwrap().frame(&" ".repeat(3 * MAX_MESSAGE)).unwrap();
        assert!(Decoder::new().unwrap().text(&frame).is_err());
    }
}
