//! A message thread: Claude's API holds a conversation for some minutes after its last reply
//! (five to plan with, an hour at the most, and it may be gone at any time), and a request sends
//! what is new to it and the id of that reply.
//! <https://platform.claude.com/docs/en/build-with-claude/message-threads>

use super::{Reply, anthropic};
use dirigent_protocol::transcript::Stop;
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;

pub(super) const BETA: &str = "message-threads-2026-08-12";

/// What the API holds of a session's conversation (`Request::message_thread`).
#[derive(Debug, Default)]
pub struct MessageThread(Mutex<Option<Held>>);

#[derive(Debug)]
struct Held {
    reply_id: String,
    settings_digest: u64,
    message_digests: Vec<u64>,
}

impl MessageThread {
    pub(super) fn go_on(&self, whole: &Value) -> Option<Value> {
        // The API goes on from a reply's id once.
        let held = self.0.lock().unwrap().take()?;
        let messages = whole["messages"].as_array()?;
        let (new, known) = messages.split_last()?;
        if digest_settings(whole) != held.settings_digest || !known.iter().map(digest_without_breakpoints).eq(held.message_digests) {
            return None;
        }
        // The API keeps `system` and `tools`, and turns down a request that goes on and has them.
        let sent_again = |key: &str| !matches!(key, "system" | "tools" | "messages");
        let mut body: Value = whole.as_object()?.iter().filter(|(key, _)| sent_again(key)).map(|(k, v)| (k.clone(), v.clone())).collect();
        body["messages"] = json!([new]);
        body["thread"] = json!({"type": "continue", "previous_message_id": held.reply_id});
        Some(body)
    }

    pub(super) fn hold(&self, whole: &Value, reply: &Reply, reply_id: Option<String>) {
        let answered = matches!(reply.message.stop, Stop::End | Stop::ToolUse | Stop::MaxTokens);
        let turn = anthropic::assistant_turn(&reply.message.content, reply.message.api).filter(|_| answered);
        *self.0.lock().unwrap() = turn.zip(reply_id).map(|(turn, reply_id)| {
            let messages = whole["messages"].as_array().into_iter().flatten().chain([&turn]);
            Held { reply_id, settings_digest: digest_settings(whole), message_digests: messages.map(digest_without_breakpoints).collect() }
        });
    }
}

fn digest_settings(body: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    for (key, value) in body.as_object().into_iter().flatten().filter(|(key, _)| !matches!(key.as_str(), "messages" | "thread")) {
        (key, value).hash(&mut hasher);
    }
    hasher.finish()
}

fn digest_without_breakpoints(message: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    message["role"].hash(&mut hasher);
    for block in message["content"].as_array().into_iter().flatten() {
        for (key, value) in block.as_object().into_iter().flatten().filter(|(key, _)| *key != "cache_control") {
            (key, value).hash(&mut hasher);
        }
    }
    hasher.finish()
}
