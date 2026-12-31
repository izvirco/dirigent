//! One format all the way: what the model said is an `Entry`, in memory, in sqlite and on
//! the wire. Images are never inline: an entry names them by blob id (`Block::Image`), and
//! the host keeps the bytes (`ClientMessage::GetBlob`).

use crate::Question;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use std::collections::BTreeMap;

/// One entry of a thread's history. A thread is a tree: each entry is a child of the one
/// before it (`parent_id`), except where an `EditMessage` branched off an earlier entry.
/// The branch that counts, what the model sees and clients show, is the last entry's and
/// its ancestors (`branch`); older branches stay in the history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Append order within the thread, from 0. Given by the host as it stores the entry.
    #[serde(default)]
    pub seq: u64,
    pub id: String,
    pub parent_id: Option<String>,
    /// When it was written, unix millis: for a reply or a tool's result, when that ended
    /// (its `duration_ms` earlier it began).
    pub at: i64,
    pub body: Body,
}

/// How much of a tool result's text clients show.
pub const SHOWN_RESULT_CHARS: usize = 20_000;

impl Entry {
    /// The blob ids of the images a client shows with the message itself. Those of a tool's
    /// result are not among them: they show once the user opens it.
    pub fn message_images(&self) -> Vec<&str> {
        match &self.body {
            Body::User { content } => {
                content.iter().filter_map(|b| if let Block::Image { blob, .. } = b { Some(blob.as_str()) } else { None }).collect()
            }
            Body::Assistant(reply) => {
                let texts = reply.content.iter().filter_map(|b| if let Block::Text { blobs, .. } = b { Some(blobs) } else { None });
                texts.flat_map(|blobs| blobs.values().map(String::as_str)).collect()
            }
            _ => vec![],
        }
    }

    /// The entry as clients get it, without what they have no use for: a reasoning block's
    /// signature, which only its provider reads, and a tool result's text past what is shown
    /// (but for one more character, which tells that there is more).
    pub fn for_clients(mut self) -> Self {
        match &mut self.body {
            Body::Assistant(reply) => {
                for block in &mut reply.content {
                    if let Block::Thinking { signature, .. } = block {
                        *signature = None;
                    }
                }
            }
            Body::ToolResult(result) => {
                for block in &mut result.content {
                    if let Block::Text { text, .. } = block
                        && let Some((cut, _)) = text.char_indices().nth(SHOWN_RESULT_CHARS + 1)
                    {
                        text.truncate(cut);
                    }
                }
            }
            _ => {}
        }
        self
    }
}

/// An `Entry` as clients get it, with its body still the JSON a host stores.
#[derive(Debug, Clone, Serialize)]
pub struct StoredEntry {
    pub seq: u64,
    pub id: String,
    pub parent_id: Option<String>,
    pub at: i64,
    pub body: Box<RawValue>,
}

impl PartialEq for StoredEntry {
    fn eq(&self, other: &Self) -> bool {
        let head = |e: &Self| (e.seq, e.at);
        head(self) == head(other) && self.id == other.id && self.parent_id == other.parent_id && self.body.get() == other.body.get()
    }
}

/// `Entry::for_clients` of a stored body (`kind` is its `type`) without parsing it. `None` for
/// one that has to be parsed: it may show images (`Entry::message_images`).
pub fn stored_for_clients(kind: &str, json: &str) -> Option<Box<RawValue>> {
    #[derive(Deserialize)]
    struct KnownBody<'a> {
        #[serde(borrow)]
        content: Vec<KnownBlock<'a>>,
        #[serde(rename = "stop")]
        _stop: Option<Stop>,
        #[serde(rename = "api")]
        _api: Option<Api>,
    }
    #[derive(Deserialize)]
    struct KnownBlock<'a> {
        #[serde(rename = "type")]
        _type: BlockType,
        #[serde(borrow, default)]
        signature: Option<&'a RawValue>,
        #[serde(borrow, default)]
        blobs: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum BlockType {
        Text,
        Thinking,
        ToolCall,
        Image,
    }
    let sent_whole = kind == "assistant" || (kind == "tool_result" && json.len() <= SHOWN_RESULT_CHARS);
    if !sent_whole {
        return None;
    }
    let KnownBody { content, .. } = serde_json::from_str(json).ok()?;
    let (mut shown, mut taken) = (String::with_capacity(json.len()), 0);
    for block in content {
        if block.blobs.is_some() {
            return None;
        }
        let Some(signature) = block.signature.map(RawValue::get) else { continue };
        let at = signature.as_ptr() as usize - json.as_ptr() as usize;
        shown.push_str(&json[taken..at]);
        shown.push_str("null");
        taken = at + signature.len();
    }
    shown.push_str(&json[taken..]);
    RawValue::from_string(shown).ok()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Body {
    /// What the user sent: a prompt, a steer or a follow-up. Text and images.
    User {
        content: Vec<Block>,
    },
    Assistant(Assistant),
    ToolResult(ToolResult),
    /// Something the model was told that nobody typed.
    Notice(Notice),
    /// The context was compacted here: `summary` stands for everything before the entry
    /// `first_kept`, or before this one when `first_kept` names no entry before it (empty:
    /// Claude's API compacted it). `model` and `usage` are of the request that wrote the summary.
    Compaction {
        summary: String,
        first_kept: String,
        /// The context's size before, in tokens.
        tokens_before: u64,
        model: String,
        usage: Usage,
    },
    /// Compacting the context failed. Not part of the model's context.
    CompactionFailed {
        /// What to tell the user: that it failed, and why.
        error: String,
    },
    /// Values a codemode script kept with `store()`, by key; `null` forgets one. Not part of
    /// the model's context: the scripts on this branch `load()` them.
    Store {
        values: BTreeMap<String, Value>,
    },
    /// A kind a newer host writes.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
        /// The images an assistant's text shows (`crate::images`): link target, as written,
        /// to blob id.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        blobs: BTreeMap<String, String>,
    },
    /// The model's reasoning, or the summary of it the provider gives. `signature` is the
    /// provider's proof of it, opaque, which the same wire (`Assistant::api`) wants back
    /// with the history; `redacted` reasoning has no text, only that.
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        redacted: bool,
    },
    ToolCall {
        id: String,
        name: String,
        input: Value,
    },
    Image {
        /// `image/png`, ...
        mime: String,
        /// The id of its bytes in the host's blobs (their sha256, hex).
        blob: String,
        /// The id of the blob that `blob` was scaled down from. The user sees that one, the model gets `blob`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        original: Option<String>,
    },
}

impl Block {
    pub fn text(text: impl Into<String>) -> Self {
        Block::Text { text: text.into(), blobs: BTreeMap::new() }
    }

    pub fn image(mime: impl Into<String>, blob: impl Into<String>) -> Self {
        Block::Image { mime: mime.into(), blob: blob.into(), original: None }
    }
}

/// The text of `blocks`, its text blocks joined by newlines.
pub fn text_of(blocks: &[Block]) -> String {
    let texts = blocks.iter().filter_map(|b| match b {
        Block::Text { text, .. } if !text.is_empty() => Some(text.as_str()),
        _ => None,
    });
    texts.collect::<Vec<_>>().join("\n")
}

/// The wire a model is reached over (`dirigent_agent`'s `proxy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Api {
    /// Anthropic's Messages: Claude.
    Anthropic,
    /// OpenAI's Responses as Codex speaks it: everything else.
    Codex,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Assistant {
    /// Thinking, text and tool calls, in the model's order.
    pub content: Vec<Block>,
    pub model: String,
    /// Who makes the model, as the proxy says: `anthropic`, `openai`. What usage is summed under.
    #[serde(default)]
    pub provider: String,
    pub api: Api,
    /// The reasoning effort asked for.
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub usage: Usage,
    pub stop: Stop,
    /// Why it failed (`Stop::Error`).
    #[serde(default)]
    pub error: Option<String>,
    /// From the request to the end of the reply.
    #[serde(default)]
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    /// The model was done: the reply ends the run.
    End,
    /// It called tools: the run goes on with their results.
    ToolUse,
    /// It ran into the output limit.
    MaxTokens,
    Error,
    /// The user stopped it.
    Aborted,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// Prompt tokens neither read from nor written to the cache.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Dollars at the model's list price (`dirigent_agent`'s `pricing`): what the tokens
    /// are worth, not what a subscription behind the proxy was billed.
    pub cost: Cost,
}

impl Usage {
    /// Every prompt token: fresh, read from cache and written to it.
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl Cost {
    pub fn total(&self) -> f64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    /// The `Block::ToolCall::id` it answers.
    pub call_id: String,
    pub tool: String,
    /// Text and images.
    pub content: Vec<Block>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub duration_ms: i64,
}

/// Something the model is told that nobody typed. `text` is what it reads; the rest is
/// for clients to show.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    /// An `async_bash` job ended.
    Job {
        text: String,
        job_id: String,
        command: String,
        exit_code: i32,
        duration_ms: i64,
        /// The file its output went to.
        log: String,
    },
    /// A sub-agent's run ended: with a reply, waiting on the user (`asking`), or without
    /// either (`failed`: it was aborted, or broke).
    Child {
        text: String,
        thread_id: String,
        name: String,
        #[serde(default)]
        asking: bool,
        #[serde(default)]
        failed: bool,
    },
    /// The user's answers to an `ask_user` call: one list per question, or `None` when
    /// they dismissed it.
    Answer { text: String, ask_id: String, questions: Vec<Question>, answers: Option<Vec<Vec<String>>> },
    /// Something else its host tells it: that the thread works in another directory now.
    Info { text: String },
}

impl Notice {
    /// What the model reads.
    pub fn text(&self) -> &str {
        match self {
            Notice::Job { text, .. } | Notice::Child { text, .. } | Notice::Answer { text, .. } | Notice::Info { text } => text,
        }
    }
}

pub const DEFAULT_BASH_TIMEOUT_S: f64 = 600.;
pub const DEFAULT_WAIT_TIMEOUT_S: f64 = 600.;

pub fn known_timeout_secs(tool: &str, input: &Value) -> Option<f64> {
    let default = match (tool, input.get("action").and_then(Value::as_str)) {
        ("bash", _) => Some(DEFAULT_BASH_TIMEOUT_S),
        ("async_bash", Some("wait")) => Some(DEFAULT_WAIT_TIMEOUT_S),
        _ => None,
    };
    input.get("timeout").and_then(Value::as_f64).or(default)
}

/// What happens in a thread between entries (`ServerMessage::Event`), never stored. A client
/// that opens a thread (`GetThread`) gets the reply streaming so far, the end of each tool call
/// whose result is not an entry yet, and the queue again; anything else it missed is gone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A run began: the model works on the thread until `RunEnd`.
    RunStart,
    /// The run is over: nothing streams, runs or is queued any more.
    RunEnd,
    /// The model began a reply. Its content streams next, by block `index`; the `Entry`
    /// that follows has the whole of it.
    MessageStart,
    Text {
        index: usize,
        delta: String,
    },
    Thinking {
        index: usize,
        delta: String,
    },
    /// A tool call of the streaming reply, whole.
    ToolCall {
        index: usize,
        id: String,
        name: String,
        input: Value,
    },
    /// The tool call `id` runs.
    ToolStart {
        id: String,
    },
    ToolEnd {
        id: String,
    },
    /// The user's messages waiting for the model, by the text they typed: steers go in after
    /// its current tool calls, follow-ups once it would stop. Sent whenever either changes.
    /// `ids` names them, the steers' then the follow-ups', for a client to act on one
    /// (`ClientMessage::CancelQueued`, `TakeQueued`, `SteerQueued`); empty from a host
    /// before ids.
    Queue {
        steering: Vec<String>,
        follow_up: Vec<String>,
        #[serde(default)]
        ids: Vec<String>,
    },
    CompactionStart,
    CompactionEnd,
    /// A request failed in a way worth another try, which comes in `delay_ms`.
    Retry {
        attempt: u32,
        delay_ms: u64,
        error: String,
    },
    /// Something the user should know that is no part of the conversation.
    Warning {
        message: String,
    },
    /// The thread got the name generated from its first prompt (`ThreadSummary::name`).
    Titled,
    /// A step of the thread's computer use. `frame` is the id of the picture its screen
    /// shows now (0: none yet; `ClientMessage::GetScreen` has it), `action` what the agent
    /// just did there, in a few words, and `cursor` where it clicked, as fractions `[x, y]`
    /// of the picture; both absent when only the picture changed. `desktop`: it happened on
    /// the desktop of the host's user, not on a screen of the thread's own.
    Screen {
        frame: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<[f32; 2]>,
        #[serde(default)]
        desktop: bool,
    },
    /// An event a newer host sends.
    #[serde(other)]
    Unknown,
}

impl Event {
    /// Whether only a client that shows the thread has a use for it: what streams, and the steps
    /// of tools and screens. The rest tells of a thread in the lists too.
    pub fn only_for_open_thread(&self) -> bool {
        !matches!(self, Event::RunStart | Event::RunEnd | Event::Queue { .. } | Event::Warning { .. } | Event::Titled | Event::Unknown)
    }

    pub fn is_delta(&self) -> bool {
        matches!(self, Event::Text { .. } | Event::Thinking { .. })
    }

    /// Take `next` in, when it is the delta that goes on where this one ends.
    pub fn extend(&mut self, next: &Event) -> bool {
        match (self, next) {
            (Event::Text { index, delta }, Event::Text { index: same, delta: more })
            | (Event::Thinking { index, delta }, Event::Thinking { index: same, delta: more })
                if index == same =>
            {
                delta.push_str(more);
                true
            }
            _ => false,
        }
    }
}

/// The branch of `entries` (a thread's, in `seq` order) that ends at the entry `leaf`: it
/// and its ancestors, oldest first; empty without such an entry. With the last entry as
/// `leaf`, the thread's current branch: all of it, unless an edit branched it.
pub fn branch<'a>(entries: &'a [Entry], leaf: &str) -> Vec<&'a Entry> {
    let Some(end) = entries.iter().rposition(|e| e.id == leaf) else { return vec![] };
    let entries = &entries[..=end];
    if entries.windows(2).all(|w| w[1].parent_id.as_deref() == Some(w[0].id.as_str())) {
        return entries.iter().collect();
    }
    let by_id: std::collections::HashMap<&str, &Entry> = entries.iter().map(|e| (e.id.as_str(), e)).collect();
    let mut branch = vec![&entries[end]];
    while let Some(parent) = branch[branch.len() - 1].parent_id.as_deref().and_then(|p| by_id.get(p))
        && branch.len() <= entries.len()
    {
        branch.push(parent);
    }
    branch.reverse();
    branch
}

/// The reply that leaves `branch` (oldest first) inside a run, if one does: a whole reply that
/// calls tools, with nothing after it but what a run takes in (tool results, steers, notices,
/// stored values). A run ends with a reply that calls none or failed, and a compaction ends
/// the work before it. With no run going, such a branch is a run that died: the app or the
/// service was killed or quit while it ran.
pub fn open_run(branch: &[Entry]) -> Option<&Assistant> {
    let taken_in = |e: &Entry| matches!(e.body, Body::User { .. } | Body::ToolResult(_) | Body::Notice(_) | Body::Store { .. });
    let Body::Assistant(last) = &branch.iter().rfind(|e| !taken_in(e))?.body else { return None };
    let calls_tools = last.content.iter().any(|b| matches!(b, Block::ToolCall { .. }));
    let whole = last.error.is_none() && !matches!(last.stop, Stop::Error | Stop::Aborted);
    (calls_tools && whole).then_some(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(id: &str, parent: Option<&str>, body: Body) -> Entry {
        Entry { seq: 0, id: id.into(), parent_id: parent.map(str::to_owned), at: 1, body }
    }

    #[test]
    fn bodies_keep_their_shape() {
        let user = Body::User { content: vec![Block::text("hi"), Block::image("image/png", "ab")] };
        assert_eq!(
            serde_json::to_value(&user).unwrap(),
            json!({"type":"user","content":[{"type":"text","text":"hi"},{"type":"image","mime":"image/png","blob":"ab"}]})
        );
        let assistant = Body::Assistant(Assistant {
            content: vec![
                Block::Thinking { text: "hm".into(), signature: Some("sig".into()), redacted: false },
                Block::ToolCall { id: "c".into(), name: "bash".into(), input: json!({"command":"ls"}) },
            ],
            model: "claude-opus-5-5".into(),
            provider: "anthropic".into(),
            api: Api::Anthropic,
            effort: Some("high".into()),
            usage: Usage { input: 1, output: 2, cache_read: 3, cache_write: 4, cost: Cost { input: 0.5, ..Cost::default() } },
            stop: Stop::ToolUse,
            error: None,
            duration_ms: 9,
        });
        assert_eq!(
            serde_json::to_value(&assistant).unwrap(),
            json!({"type":"assistant","model":"claude-opus-5-5","provider":"anthropic","api":"anthropic","effort":"high","stop":"tool_use","error":null,
                "duration_ms":9,
                "usage":{"input":1,"output":2,"cache_read":3,"cache_write":4,"cost":{"input":0.5,"output":0.0,"cache_read":0.0,"cache_write":0.0}},
                "content":[{"type":"thinking","text":"hm","signature":"sig"},{"type":"tool_call","id":"c","name":"bash","input":{"command":"ls"}}]})
        );
        let notice = Body::Notice(Notice::Info { text: "moved".into() });
        assert_eq!(serde_json::to_value(&notice).unwrap(), json!({"type":"notice","kind":"info","text":"moved"}));
        for body in [user, assistant, notice] {
            let e = entry("a", None, body);
            assert_eq!(serde_json::from_str::<Entry>(&serde_json::to_string(&e).unwrap()).unwrap(), e);
        }
        let newer = json!({"id":"a","parent_id":null,"at":1,"body":{"type":"hologram","x":1}});
        assert_eq!(serde_json::from_value::<Entry>(newer).unwrap().body, Body::Unknown);
        assert_eq!(serde_json::from_value::<Event>(json!({"type":"hologram"})).unwrap(), Event::Unknown);
    }

    #[test]
    fn a_stored_body_is_cut_for_clients_as_a_read_one_is() {
        let thinking = json!({"type":"thinking","text":"\"signature\":\"no\"","signature":"{\"id\":\"rs_1\",\"x\":\"\\\\\"}"});
        let hidden = json!({"type":"thinking","text":"","signature":"opaque","redacted":true});
        let unsigned = json!({"type":"thinking","text":"é"});
        let call = json!({"type":"tool_call","id":"c","name":"sign","input":{"signature":"kept","blobs":[1]}});
        let text = json!({"type":"text","text":"done"});
        let shows = json!({"type":"text","text":"![a](a.png)","blobs":{"a.png":"ab"}});
        let reply = |content: Value| json!({"type":"assistant","content":content,"model":"m","api":"anthropic","stop":"end"});
        let result = |text: String| json!({"type":"tool_result","call_id":"c","tool":"bash","content":[{"type":"text","text":text}]});
        let bodies = [
            (reply(json!([thinking, hidden, unsigned, call, text])), true),
            (reply(json!([thinking, shows])), false),
            (reply(json!([])), true),
            (result("é\n".repeat(200)), true),
            (result("é".repeat(SHOWN_RESULT_CHARS + 1)), false),
            (result("é\n\"\\\u{1}".repeat(SHOWN_RESULT_CHARS / 5) + "\u{1}\u{2}\u{3}"), false),
            (result("no text past what is shown".repeat(700)), true),
            (json!({"type":"user","content":[text]}), false),
            (reply(json!([{"type":"citation","of":"a newer block"}])), false),
            (json!({"type":"assistant","content":[],"model":"m","api":"anthropic","stop":"a newer one"}), false),
            (json!({"type":"tool_result","call_id":"c","tool":"t","content":[{"type":"a newer block"}]}), false),
        ];
        for (body, unparsed) in bodies {
            let stored = body.to_string();
            let sent = stored_for_clients(body["type"].as_str().unwrap(), &stored);
            assert_eq!(sent.is_some(), unparsed, "{stored}");
            let read =
                Entry { body: serde_json::from_str(&stored).unwrap_or(Body::Unknown), ..entry("a", None, Body::Unknown) }.for_clients();
            assert!(!serde_json::to_string(&read).unwrap().contains("opaque"));
            if let Some(sent) = sent {
                assert_eq!(serde_json::from_str::<Body>(sent.get()).unwrap(), read.body);
                assert!(!sent.get().contains("opaque") && !sent.get().contains("rs_1"), "{sent}");
            }
        }
        assert!(stored_for_clients("assistant", "no json").is_none() && stored_for_clients("tool_result", "{").is_none());
    }

    #[test]
    fn branches_follow_parent_links() {
        let e = |id: &str, parent: Option<&str>| entry(id, parent, Body::User { content: vec![] });
        let entries = [e("a", None), e("b", Some("a")), e("c", Some("b")), e("d", Some("b")), e("e", Some("d"))];
        let ids = |b: Vec<&Entry>| b.iter().map(|e| e.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(branch(&entries, "e")), ["a", "b", "d", "e"]);
        assert_eq!(ids(branch(&entries, "c")), ["a", "b", "c"]);
        assert_eq!(ids(branch(&entries[..3], "c")), ["a", "b", "c"]);
        assert!(branch(&entries, "x").is_empty());
    }
}
