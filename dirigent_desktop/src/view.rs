use crate::input::{Kind, tokens};
use crate::markdown;
use dirigent_protocol::PromptMode;
use dirigent_protocol::transcript::{self, Api, Assistant, Block, Body, Entry, Event, Notice, Stop, text_of};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    User { text: String, images: Vec<String>, at: i64 },
    Work(Work),
    Assistant(String),
    Error(String),
    Compaction { summary: String },
    Notice(String),
    Child { thread_id: String, text: String },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Work {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub started: i64,
    pub ended: Option<i64>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Thinking(String),
    Text(String),
    Tool(ToolCall),
    Steer { text: String, images: Vec<String>, pending: Option<Pending> },
    Notice(String),
    CacheMiss(String),
    Child { thread_id: String, text: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Pending {
    Answer,
    Queued(Echo),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub primary: String,
    pub args: String,
    pub timeout_secs: Option<f64>,
    pub spawned: Option<String>,
    pub started: Option<i64>,
    pub ended: Option<i64>,
    pub result: Option<ToolResult>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
    pub images: Vec<String>,
}

impl Work {
    pub fn tool_count(&self) -> usize {
        self.steps.iter().filter(|s| matches!(s, Step::Tool(_))).count()
    }

    pub fn latest_text(&self) -> Option<&str> {
        self.steps
            .iter()
            .rev()
            .take_while(|s| !matches!(s, Step::Steer { pending: None, .. }))
            .find_map(|s| if let Step::Text(t) = s { Some(t.as_str()) } else { None })
    }

    pub fn duration_ms(&self) -> i64 {
        let end =
            self.ended.or_else(|| self.steps.iter().rev().find_map(|s| if let Step::Tool(t) = s { t.ended.or(t.started) } else { None }));
        (end.unwrap_or(self.started) - self.started).max(0)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Stats {
    pub prompt: u64,
    pub output: u64,
    pub cached: u64,
    pub cost: f64,
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub compactions: usize,
}

impl Stats {
    pub fn of<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Self {
        let mut s = Self::default();
        for e in entries {
            let usage = match &e.body {
                Body::User { .. } => {
                    s.user_messages += 1;
                    continue;
                }
                Body::Assistant(a) => {
                    s.assistant_messages += 1;
                    &a.usage
                }
                Body::Compaction { usage, .. } => {
                    s.compactions += 1;
                    usage
                }
                _ => continue,
            };
            s.prompt += usage.prompt();
            s.cached += usage.cache_read;
            s.output += usage.output;
            s.cost += usage.cost.total();
        }
        s
    }

    pub fn cached_pct(&self) -> u64 {
        if self.prompt == 0 { 0 } else { (self.cached as f64 / self.prompt as f64 * 100.).round() as u64 }
    }
}

const MISS_FLOOR: i64 = 1024;
fn cache_ttl_ms(api: Api) -> i64 {
    match api {
        Api::Anthropic => 60 * 60 * 1000,
        Api::Codex => 5 * 60 * 1000,
    }
}

#[derive(Debug, Default)]
struct CacheBaseline {
    prev: Option<Request>,
    read_rate: std::collections::HashMap<String, f64>,
}

#[derive(Debug)]
struct Request {
    tokens: u64,
    model: String,
    at: i64,
    cache_seen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct CacheMiss {
    tokens: u64,
    cost: f64,
    idle_past_ttl_ms: Option<i64>,
    model_changed: bool,
}

impl CacheBaseline {
    fn observe(&mut self, entry: &Entry) -> Option<CacheMiss> {
        match &entry.body {
            Body::Compaction { .. } => self.prev = None,
            Body::Assistant(a) => return self.assistant(a, entry.at - a.duration_ms),
            _ => {}
        }
        None
    }

    fn assistant(&mut self, a: &Assistant, at: i64) -> Option<CacheMiss> {
        let u = &a.usage;
        let (input, read, write, tokens) = (u.input, u.cache_read, u.cache_write, u.prompt());
        if read > 0 {
            self.read_rate.insert(a.model.clone(), u.cost.cache_read / read as f64);
        }
        let miss = self.prev.as_ref().filter(|p| tokens > 0 && (read + write > 0 || p.cache_seen)).and_then(|p| {
            let missed = p.tokens.min(tokens) as i64 - read as i64;
            (missed > MISS_FLOOR).then(|| {
                let paid = input + write;
                let paid_rate = if paid > 0 { (u.cost.input + u.cost.cache_write) / paid as f64 } else { 0. };
                let read_rate = self.read_rate.get(&a.model).copied().unwrap_or(0.);
                CacheMiss {
                    tokens: missed as u64,
                    cost: missed as f64 * (paid_rate - read_rate).max(0.),
                    idle_past_ttl_ms: Some(at - p.at).filter(|&idle| idle >= cache_ttl_ms(a.api)),
                    model_changed: a.model != p.model,
                }
            })
        });
        if tokens > 0 {
            let cache_seen = read + write > 0 || self.prev.as_ref().is_some_and(|p| p.cache_seen);
            self.prev = Some(Request { tokens, model: a.model.clone(), at, cache_seen });
        }
        miss
    }
}

impl CacheMiss {
    fn notice(&self) -> Option<String> {
        if self.tokens < 20_000 && self.cost < 0.1 {
            return None;
        }
        let label = if self.model_changed {
            "cache miss after model switch".to_owned()
        } else if let Some(idle_ms) = self.idle_past_ttl_ms {
            format!("cache miss after {}m idle", (idle_ms as f64 / 60_000.).round())
        } else {
            "cache miss".to_owned()
        };
        let cost = if self.cost >= 0.01 { format!(" (~${:.2})", self.cost) } else { String::new() };
        Some(format!("{label}: {} tokens re-billed{cost}", crate::theme::kilo(self.tokens)))
    }
}

#[derive(Debug, Default)]
pub struct Timeline {
    pub items: Vec<Item>,
    pub images: Vec<String>,
    pub context_tokens: Option<u64>,
    ids: Vec<String>,
    current: String,
    cache: CacheBaseline,
}

impl Timeline {
    pub fn from_entries<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Self {
        let mut t = Self::default();
        for e in entries {
            t.push(e);
        }
        t
    }

    pub fn push(&mut self, entry: &Entry) -> Option<usize> {
        self.current = entry.id.clone();
        self.images.extend(entry.message_images().into_iter().map(str::to_owned));
        let miss = self.cache.observe(entry).and_then(|m| m.notice());
        match &entry.body {
            Body::User { content } => Some(self.said(text_of(content), images_of(content), entry.at)),
            Body::Assistant(a) => Some(self.push_assistant(a, entry.at, miss)),
            Body::ToolResult(r) => self.push_result(r, entry.at),
            Body::Notice(notice) => Some(self.push_notice(notice, entry.at)),
            Body::Compaction { summary, .. } => Some(self.cut(Item::Compaction { summary: summary.clone() }, entry.at)),
            Body::CompactionFailed { error } => Some(self.cut(Item::Error(error.clone()), entry.at)),
            Body::Store { .. } => None,
            Body::Unknown => Some(self.add(Item::Notice("an entry this version of dirigent doesn't know".into()))),
        }
    }

    fn cut(&mut self, item: Item, at: i64) -> usize {
        let work = self.open_work();
        if let Some(ix) = work {
            self.work_mut(ix).ended = Some(at);
        }
        let added = self.add(item);
        work.unwrap_or(added)
    }

    fn said(&mut self, text: String, images: Vec<String>, at: i64) -> usize {
        match self.open_work() {
            Some(ix) => {
                self.work_mut(ix).steps.push(Step::Steer { text, images, pending: None });
                ix
            }
            None => self.add(Item::User { text, images, at }),
        }
    }

    fn push_notice(&mut self, notice: &Notice, at: i64) -> usize {
        let text = match notice {
            Notice::Answer { questions, answers, .. } => {
                let answers = answers.as_ref().map(|a| a.iter().map(Vec::as_slice));
                return self.said(answer_markdown(questions.iter().map(|q| q.text.as_str()), answers), vec![], at);
            }
            Notice::Child { thread_id, name, asking, failed, .. } => {
                let what = match (asking, failed) {
                    (true, _) => "is asking the user",
                    (false, true) => "stopped without a reply",
                    (false, false) => "finished",
                };
                let (thread_id, text) = (thread_id.clone(), format!("sub-agent \"{name}\" {what}"));
                return match self.open_work() {
                    Some(ix) => {
                        self.work_mut(ix).steps.push(Step::Child { thread_id, text });
                        ix
                    }
                    None => self.add(Item::Child { thread_id, text }),
                };
            }
            Notice::Job { command, exit_code, duration_ms, .. } => {
                format!("job {} · exit {exit_code} · {}", command.lines().next().unwrap_or(""), crate::thread::duration(*duration_ms))
            }
            Notice::Info { text } => text.clone(),
        };
        match self.open_work() {
            Some(ix) => {
                self.work_mut(ix).steps.push(Step::Notice(text));
                ix
            }
            None => self.add(Item::Notice(text)),
        }
    }

    fn push_result(&mut self, r: &transcript::ToolResult, at: i64) -> Option<usize> {
        let result = ToolResult { text: text_of(&r.content), is_error: r.is_error, images: images_of(&r.content) };
        let ix = self.open_work()?;
        let w = self.work_mut(ix);
        let tool = w.steps.iter_mut().rev().find_map(|s| match s {
            Step::Tool(t) if t.id == r.call_id => Some(t),
            _ => None,
        })?;
        tool.ended = Some(at);
        if r.duration_ms > 0 {
            tool.started = Some(at - r.duration_ms);
        }
        let spawned = tool
            .spawned
            .clone()
            .zip(spawned_id(&result))
            .map(|(name, thread_id)| Step::Child { thread_id, text: format!("sub-agent \"{name}\" started") });
        tool.result = Some(result);
        w.steps.extend(spawned);
        Some(ix)
    }

    fn push_assistant(&mut self, a: &Assistant, at: i64, miss: Option<String>) -> usize {
        let used = a.usage.prompt() + a.usage.output;
        if used > 0 && !matches!(a.stop, Stop::Error | Stop::Aborted) {
            self.context_tokens = Some(used);
        }
        let ix = self.open_work().unwrap_or_else(|| self.start_work(at - a.duration_ms));
        let w = self.work_mut(ix);
        w.model = Some(a.model.clone());
        w.effort = a.effort.clone();
        let calls_tools = a.content.iter().any(|b| matches!(b, Block::ToolCall { .. }));
        let mut reply = vec![];
        for b in &a.content {
            match step_of(b) {
                Some(Step::Text(t)) if !calls_tools => reply.push(t),
                Some(Step::Tool(t)) => w.steps.push(Step::Tool(ToolCall { started: Some(at), ..t })),
                Some(step) => w.steps.push(step),
                None => {}
            }
        }
        let error = a.error.clone().or(match a.stop {
            Stop::Aborted => Some("aborted".into()),
            Stop::Error => Some("the request failed".into()),
            _ => None,
        });
        let miss = miss.filter(|_| error.is_none());
        w.steps.extend(miss.map(Step::CacheMiss));
        if calls_tools && error.is_none() {
            return ix;
        }
        w.ended = Some(at);
        if w.steps.is_empty() {
            self.items.remove(ix);
            self.ids.remove(ix);
        }
        if !reply.is_empty() {
            self.add(Item::Assistant(reply.join("\n")));
        }
        if let Some(e) = error {
            self.add(Item::Error(e));
        }
        ix.min(self.items.len().saturating_sub(1))
    }

    fn add(&mut self, item: Item) -> usize {
        self.items.push(item);
        self.ids.push(self.current.clone());
        self.items.len() - 1
    }

    pub fn entry_id(&self, ix: usize) -> Option<&str> {
        self.ids.get(ix).map(String::as_str)
    }

    pub fn has_item_of(&self, entry_id: &str) -> bool {
        self.ids.iter().rev().any(|id| id == entry_id)
    }

    pub fn open_work(&self) -> Option<usize> {
        match self.items.last() {
            Some(Item::Work(w)) if w.ended.is_none() => Some(self.items.len() - 1),
            _ => None,
        }
    }

    pub fn latest_work(&self) -> Option<usize> {
        self.items.iter().rposition(|i| matches!(i, Item::Work(_)))
    }

    pub fn begins_work(&self, event: &Event) -> bool {
        self.open_work().is_none() && *event == Event::MessageStart
    }

    pub fn prompted_at(&self) -> Option<i64> {
        let prompted = self.items.iter().rev().find_map(|i| match i {
            Item::User { at, .. } => Some(Some(*at).filter(|a| *a > 0)),
            Item::Notice(_) | Item::Child { .. } => None,
            Item::Work(_) | Item::Assistant(_) | Item::Error(_) | Item::Compaction { .. } => Some(None),
        });
        prompted.flatten()
    }

    fn start_work(&mut self, at: i64) -> usize {
        self.add(Item::Work(Work { started: self.prompted_at().unwrap_or(at), ..Work::default() }))
    }

    fn work_mut(&mut self, ix: usize) -> &mut Work {
        match &mut self.items[ix] {
            Item::Work(w) => w,
            _ => unreachable!("not a work item"),
        }
    }
}

fn step_of(b: &Block) -> Option<Step> {
    Some(match b {
        Block::Text { text, blobs } if blobs.is_empty() => Step::Text(text.clone()),
        Block::Text { text, blobs } => Step::Text(markdown::link_blobs(text, blobs)),
        Block::Thinking { redacted: true, .. } => Step::Thinking("(redacted)".into()),
        Block::Thinking { text, .. } if text.is_empty() => return None,
        Block::Thinking { text, .. } => Step::Thinking(text.clone()),
        Block::ToolCall { id, name, input } => Step::Tool(tool_call(id, name, input)),
        Block::Image { .. } => return None,
    })
}

fn tool_call(id: &str, name: &str, input: &Value) -> ToolCall {
    let primary = match name {
        "ask_user" => args_primary(input.pointer("/questions/0")),
        _ => args_primary(Some(input)),
    };
    let arg = |k: &str| input.get(k).and_then(Value::as_str);
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        primary,
        args: args_multiline(Some(input)),
        timeout_secs: transcript::known_timeout_secs(name, input),
        spawned: (name == "dirigent" && arg("action") == Some("spawn")).then(|| arg("name").unwrap_or("untitled").to_owned()),
        ..Default::default()
    }
}

fn answer_markdown<'a>(questions: impl Iterator<Item = &'a str>, answers: Option<impl Iterator<Item = &'a [String]>>) -> String {
    let Some(mut answers) = answers else { return "Dismissed the questions.".into() };
    questions
        .map(|text| {
            let picked = answers.next().unwrap_or(&[]);
            match picked {
                [] => format!("**{text}**\\\n_no answer_"),
                // A backslash before the newline is markdown's hard break.
                [one] => format!("**{text}**\\\n{one}"),
                many => format!("**{text}**\n{}", many.iter().map(|a| format!("- {a}")).collect::<Vec<_>>().join("\n")),
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn draft_reply(questions: &[dirigent_protocol::Question], answers: &[Vec<String>]) -> (String, usize) {
    let mut text = String::new();
    let mut cursor = None;
    for (i, q) in questions.iter().enumerate() {
        if i > 0 {
            text.push_str("\n\n");
        }
        let quoted: Vec<String> = q.text.lines().map(|l| format!("> {l}").trim_end().to_owned()).collect();
        text.push_str(&quoted.join("\n"));
        text.push_str("\n\n");
        let answer = answers.get(i).map(|a| a.join(", ")).unwrap_or_default();
        if answer.is_empty() {
            cursor.get_or_insert(text.len());
        }
        text.push_str(&answer);
    }
    let end = text.len();
    (text, cursor.unwrap_or(end))
}

// MUST KILL: type: spawned_id parses "Spawned sub-agent thread <id>." → a structured spawn result
fn spawned_id(result: &ToolResult) -> Option<String> {
    if result.is_error {
        return None;
    }
    let rest = result.text.strip_prefix("Spawned sub-agent thread ")?;
    Some(rest.split('.').next()?.to_owned())
}

#[derive(Debug, Default, PartialEq)]
pub struct Refs<'a> {
    pub images: Vec<u32>,
    pub files: Vec<(u32, &'a str)>,
}

fn read_ref(line: &str) -> Option<(Kind, u32, &str)> {
    let (range, kind, n) = tokens(line).into_iter().next().filter(|(range, ..)| range.start == 0)?;
    let path = line[range.end..].strip_prefix(": ")?;
    Some((kind, n, path.strip_prefix('<').and_then(|p| p.strip_suffix('>')).unwrap_or(path)))
}

pub fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

// MUST KILL: rearchitect: split_refs parses dirigent_agent's appended [image-N] and [file-N] lines → one format both crates share
pub fn split_refs(text: &str) -> (&str, Refs<'_>) {
    let mut end = text.len();
    while let Some(at) = text[..end].rfind("\n\n") {
        let para = &text[at + 2..end];
        let refs: Option<Vec<_>> = para.lines().map(read_ref).collect();
        match refs {
            Some(refs) if !refs.is_empty() => {
                let of = |wanted: Kind| refs.iter().filter(move |(kind, ..)| *kind == wanted);
                let images = of(Kind::Image).map(|(_, n, _)| *n).collect();
                let files = of(Kind::File).map(|(_, n, path)| (*n, *path)).collect();
                return (&text[..at], Refs { images, files });
            }
            _ if para.lines().all(|l| l.starts_with("[Image") || l.starts_with("[File omitted")) => end = at,
            _ => break,
        }
    }
    (text, Refs::default())
}

fn images_of(content: &[Block]) -> Vec<String> {
    let blobs = content.iter().filter_map(|b| match b {
        Block::Image { blob, .. } => Some(blob.clone()),
        _ => None,
    });
    blobs.collect()
}

pub fn item_images(item: &Item) -> Vec<String> {
    match item {
        Item::User { images, .. } => images.clone(),
        Item::Assistant(text) => linked_images(text),
        Item::Work(w) => {
            let steers = w.steps.iter().filter_map(|s| if let Step::Steer { images, .. } = s { Some(images) } else { None });
            steers.flatten().cloned().chain(w.latest_text().map(linked_images).unwrap_or_default()).collect()
        }
        _ => vec![],
    }
}

pub fn step_images(step: &Step, expanded: bool) -> Vec<String> {
    match step {
        Step::Text(text) => linked_images(text),
        Step::Tool(t) if expanded => t.result.iter().flat_map(|r| r.images.iter().cloned()).collect(),
        _ => vec![],
    }
}

fn linked_images(text: &str) -> Vec<String> {
    markdown::blob_links(text).map(str::to_owned).collect()
}

fn args_primary(args: Option<&Value>) -> String {
    let Some(Value::Object(map)) = args else { return String::new() };
    let Some(s) = map.values().find_map(Value::as_str) else { return String::new() };
    let first = s.lines().next().unwrap_or("");
    let short: String = first.chars().take(120).collect();
    if short.len() < s.len() { format!("{short}…") } else { short }
}

fn args_multiline(args: Option<&Value>) -> String {
    let Some(Value::Object(map)) = args else { return String::new() };
    map.iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| match v {
            Value::String(s) => format!("{k}: {s}"),
            other => format!("{k}: {other}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Echo {
    pub text: String,
    pub mode: PromptMode,
    pub queued: Option<String>,
}

impl Echo {
    pub fn sent(text: String, mode: PromptMode) -> Self {
        Self { text, mode, queued: None }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Streaming {
    pub steps: Vec<Step>,
    pub ended_calls: HashSet<String>,
    pub echo: Vec<Echo>,
    pub answers: Vec<(String, String)>,
}

impl Streaming {
    pub fn echo_answer(&mut self, ask_id: &str, questions: &[dirigent_protocol::Question], answers: Option<&[Vec<String>]>) {
        let text = answer_markdown(questions.iter().map(|q| q.text.as_str()), answers.map(|a| a.iter().map(|v| v.as_slice())));
        self.answers.push((ask_id.to_owned(), text));
    }

    pub fn confirm(&mut self, entry: &Entry, on_its_own: impl FnOnce() -> bool) {
        match &entry.body {
            Body::User { content } if on_its_own() => self.confirm_prompt(&text_of(content)),
            Body::Notice(Notice::Answer { ask_id, .. }) => self.confirm_answer(ask_id),
            _ => {}
        }
    }

    pub fn confirm_answer(&mut self, id: &str) {
        self.answers.retain(|(a, _)| a != id);
    }

    pub fn confirm_prompt(&mut self, text: &str) {
        let i = self
            .echo
            .iter()
            .position(|e| e.mode == PromptMode::Prompt)
            .or_else(|| self.echo.iter().position(|e| e.queued.is_none() && split_refs(text).0 == e.text));
        if let Some(i) = i {
            self.echo.remove(i);
        }
    }

    pub fn live_steps(&self) -> impl Iterator<Item = Step> {
        let streamed = self.steps.iter().filter_map(|s| match s {
            Step::Text(x) => x.contains('\n').then(|| Step::Text(markdown::committed(x).to_owned())),
            Step::Thinking(x) => x.contains('\n').then(|| Step::Thinking(markdown::committed(x).to_owned())),
            tool => Some(tool.clone()),
        });
        let queued = self.echo.iter().filter(|e| e.mode == PromptMode::Steer).map(|e| (&e.text, Pending::Queued(e.clone())));
        let answers = self.answers.iter().map(|(_, text)| (text, Pending::Answer));
        let pending =
            queued.chain(answers).map(|(text, pending)| Step::Steer { text: text.clone(), images: vec![], pending: Some(pending) });
        streamed.chain(pending)
    }

    pub fn apply(&mut self, event: &Event) -> bool {
        match event {
            Event::MessageStart => {
                self.steps.clear();
                self.ended_calls.clear();
            }
            Event::Text { index, delta } => return self.append(*index, delta, Step::Text),
            Event::Thinking { index, delta } => return self.append(*index, delta, Step::Thinking),
            Event::ToolCall { index, id, name, input } => self.set(*index, Step::Tool(tool_call(id, name, input))),
            Event::ToolEnd { id } => {
                self.ended_calls.insert(id.clone());
                return false;
            }
            Event::Queue { steering, follow_up, ids } => {
                let mut echo = self.echo.clone();
                echo.retain(|e| e.mode == PromptMode::Prompt && !follow_up.iter().any(|f| split_refs(f).0 == e.text));
                let queued = steering.iter().map(|t| (t, PromptMode::Steer)).chain(follow_up.iter().map(|t| (t, PromptMode::FollowUp)));
                let mut ids = ids.iter().cloned();
                echo.extend(queued.map(|(text, mode)| Echo { text: text.clone(), mode, queued: ids.next() }));
                let changed = echo != self.echo;
                self.echo = echo;
                return changed;
            }
            Event::RunEnd => self.settle(),
            _ => return false,
        }
        true
    }

    pub fn settle(&mut self) {
        self.steps.clear();
        self.ended_calls.clear();
        self.echo.clear();
        self.answers.clear();
    }

    pub fn running_since(&self, call: &ToolCall, run_began: Option<i64>) -> Option<i64> {
        let of_this_run = call.started.filter(|at| run_began.is_some_and(|began| *at >= began));
        of_this_run.filter(|_| call.ended.is_none() && !self.ended_calls.contains(&call.id))
    }

    fn append(&mut self, idx: usize, delta: &str, make: impl FnOnce(String) -> Step) -> bool {
        match self.steps.get_mut(idx) {
            Some(Step::Text(s) | Step::Thinking(s)) => s.push_str(delta),
            _ => self.set(idx, make(delta.to_owned())),
        }
        delta.contains('\n')
    }

    fn set(&mut self, idx: usize, step: Step) {
        while self.steps.len() <= idx {
            self.steps.push(Step::Text(String::new()));
        }
        self.steps[idx] = step;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirigent_protocol::transcript::{Api, Cost, Usage};
    use serde_json::json;

    fn entry(at: i64, body: Body) -> Entry {
        Entry { seq: 0, id: String::new(), parent_id: None, at, body }
    }

    fn user(at: i64, text: &str) -> Entry {
        entry(at, Body::User { content: vec![Block::text(text)] })
    }

    fn assistant(at: i64, stop: Stop, content: Vec<Block>) -> Entry {
        let a = Assistant {
            content,
            model: "m".into(),
            provider: "anthropic".into(),
            api: Api::Anthropic,
            effort: Some("high".into()),
            usage: Usage::default(),
            stop,
            error: None,
            duration_ms: 0,
        };
        entry(at, Body::Assistant(a))
    }

    fn call(id: &str, name: &str, input: Value) -> Block {
        Block::ToolCall { id: id.into(), name: name.into(), input }
    }

    fn result(at: i64, call_id: &str, content: Vec<Block>, is_error: bool) -> Entry {
        entry(
            at,
            Body::ToolResult(transcript::ToolResult { call_id: call_id.into(), tool: String::new(), content, is_error, duration_ms: 0 }),
        )
    }

    fn notice(at: i64, notice: Notice) -> Entry {
        entry(at, Body::Notice(notice))
    }

    fn thinking(text: &str) -> Block {
        Block::Thinking { text: text.into(), signature: None, redacted: false }
    }

    fn compaction() -> Entry {
        entry(
            0,
            Body::Compaction {
                summary: "so far".into(),
                first_kept: String::new(),
                tokens_before: 0,
                model: "m".into(),
                usage: Usage::default(),
            },
        )
    }

    #[test]
    fn dead_run_duration_stops_at_its_last_tool() {
        let tool = |started, ended| Step::Tool(ToolCall { started, ended, ..Default::default() });
        let w =
            Work { started: 1000, ended: None, steps: vec![tool(Some(1500), Some(2000)), tool(Some(4000), None)], ..Default::default() };
        assert_eq!(w.duration_ms(), 3000);
        assert_eq!(Work { started: 1000, ..Default::default() }.duration_ms(), 0);
        assert_eq!(Work { started: 1000, ended: Some(9000), steps: w.steps.clone(), ..Default::default() }.duration_ms(), 8000);
    }

    #[test]
    fn turn_becomes_user_work_reply() {
        let mut bash = result(2000, "c1", vec![Block::text("a\nb")], false);
        if let Body::ToolResult(r) = &mut bash.body {
            r.duration_ms = 300;
        }
        let entries = [
            user(1000, "hi"),
            assistant(
                1500,
                Stop::ToolUse,
                vec![
                    thinking("hmm"),
                    thinking(""),
                    Block::text("looking"),
                    call("c1", "bash", json!({"command":"ls -la\nnext","timeout":60})),
                ],
            ),
            bash,
            assistant(3000, Stop::End, vec![Block::text("done")]),
        ];
        let t = Timeline::from_entries(&entries);
        assert_eq!(t.items.len(), 3);
        assert_eq!(t.items[0], Item::User { text: "hi".into(), images: vec![], at: 1000 });
        let Item::Work(w) = &t.items[1] else { panic!() };
        assert_eq!((w.model.as_deref(), w.effort.as_deref(), w.started, w.ended), (Some("m"), Some("high"), 1000, Some(3000)));
        assert_eq!(w.tool_count(), 1);
        assert_eq!(w.steps[0], Step::Thinking("hmm".into()));
        assert_eq!(w.steps[1], Step::Text("looking".into()));
        let Step::Tool(c) = &w.steps[2] else { panic!() };
        assert_eq!((c.primary.as_str(), c.timeout_secs, c.started, c.ended), ("ls -la…", Some(60.), Some(1700), Some(2000)));
        assert_eq!(c.result.as_ref().map(|r| r.text.as_str()), Some("a\nb"));
        assert_eq!(t.items[2], Item::Assistant("done".into()));
    }

    #[test]
    fn a_run_that_died_ends_where_it_was_last_heard_of_and_the_next_message_starts_anew() {
        let bash = |id: &str| call(id, "bash", json!({}));
        let mut end = assistant(12_000, Stop::Error, vec![]);
        if let Body::Assistant(a) = &mut end.body {
            a.error = Some("The run was interrupted when Dirigent stopped".into());
        }
        let days = 3 * 24 * 3_600_000;
        let entries = [
            user(1000, "go"),
            assistant(2000, Stop::ToolUse, vec![bash("c1")]),
            result(5000, "c1", vec![], false),
            assistant(12_000, Stop::ToolUse, vec![bash("c2")]),
            end,
            user(days, "again"),
            assistant(days + 1000, Stop::ToolUse, vec![bash("c3")]),
            result(days + 21_000, "c3", vec![], false),
            assistant(days + 22_000, Stop::End, vec![Block::text("ok")]),
        ];
        let t = Timeline::from_entries(&entries);
        let works: Vec<_> =
            t.items.iter().filter_map(|i| if let Item::Work(w) = i { Some((w.duration_ms(), w.tool_count())) } else { None }).collect();
        assert_eq!(works, [(11_000, 2), (22_000, 1)]);
        assert_eq!(t.items[2], Item::Error("The run was interrupted when Dirigent stopped".into()));
        assert_eq!(t.items[3], Item::User { text: "again".into(), images: vec![], at: days });
        assert!(matches!(t.items[4], Item::Work(_)) && t.items[5] == Item::Assistant("ok".into()) && t.items.len() == 6);
    }

    #[test]
    fn a_work_is_open_where_the_transcript_says_a_run_is() {
        let calls = |stop| assistant(2, stop, vec![call("c", "bash", json!({}))]);
        let mut failed = calls(Stop::ToolUse);
        if let Body::Assistant(a) = &mut failed.body {
            a.error = Some("529".into());
        }
        let taken_in = vec![
            result(3, "c", vec![], false),
            notice(4, Notice::Info { text: "moved".into() }),
            notice(4, Notice::Answer { text: "pg".into(), ask_id: "a".into(), questions: vec![], answers: None }),
            notice(4, Notice::Child { text: "done".into(), thread_id: "kid".into(), name: "Review".into(), asking: false, failed: false }),
            entry(5, Body::Store { values: Default::default() }),
            user(6, "this way"),
        ];
        let after_calls = |entry: Entry| vec![calls(Stop::ToolUse), entry];
        let ends = [
            vec![],
            vec![calls(Stop::ToolUse)],
            [vec![calls(Stop::ToolUse)], taken_in].concat(),
            vec![calls(Stop::MaxTokens)],
            after_calls(assistant(7, Stop::End, vec![Block::text("done")])),
            vec![calls(Stop::Aborted)],
            vec![calls(Stop::Error)],
            vec![failed],
            after_calls(compaction()),
            after_calls(entry(7, Body::CompactionFailed { error: "Compaction failed: 529".into() })),
            after_calls(entry(7, Body::Unknown)),
        ];
        let open: Vec<(bool, bool)> = ends
            .into_iter()
            .map(|end| {
                let branch = [vec![user(1, "go")], end].concat();
                (Timeline::from_entries(&branch).open_work().is_some(), transcript::open_run(&branch).is_some())
            })
            .collect();
        let said = |open: bool| (open, open);
        assert_eq!(open, [false, true, true, true, false, false, false, false, false, false, false].map(said));
    }

    #[test]
    fn spawn_adds_a_child_step() {
        let spawn =
            |id: &str| assistant(1, Stop::ToolUse, vec![call(id, "dirigent", json!({"action":"spawn","name":"Review","task":"look"}))]);
        let entries = [
            spawn("c1"),
            result(2, "c1", vec![Block::text("Spawned sub-agent thread kid. You will get a message when it finishes.")], false),
            spawn("c2"),
            result(2, "c2", vec![Block::text("no project to spawn in")], true),
        ];
        let t = Timeline::from_entries(&entries);
        let Item::Work(w) = &t.items[0] else { panic!() };
        assert_eq!(w.steps.len(), 3);
        assert_eq!(w.steps[1], Step::Child { thread_id: "kid".into(), text: "sub-agent \"Review\" started".into() });
        assert!(matches!(&w.steps[2], Step::Tool(c) if c.spawned.as_deref() == Some("Review")));
    }

    #[test]
    fn steer_stays_inside_the_work() {
        let bash = |id: &str| call(id, "bash", json!({}));
        let steer = entry(4, Body::User { content: vec![Block::text("no, other way"), Block::image("image/png", "abc")] });
        let entries = [
            user(1, "hi"),
            assistant(2, Stop::ToolUse, vec![Block::text("before"), bash("c1")]),
            result(3, "c1", vec![], false),
            steer,
            assistant(5, Stop::ToolUse, vec![Block::text("after"), bash("c2")]),
            result(6, "c2", vec![], false),
            assistant(7, Stop::End, vec![Block::text("done")]),
            user(8, "next prompt"),
        ];
        let mut t = Timeline::default();
        let changed: Vec<_> = entries.iter().map(|e| t.push(e)).collect();
        assert_eq!(changed[3], Some(1));
        let Item::Work(w) = &t.items[1] else { panic!() };
        assert_eq!(w.steps[2], Step::Steer { text: "no, other way".into(), images: vec!["abc".into()], pending: None });
        assert_eq!(item_images(&t.items[1]), ["abc"]);
        assert_eq!(w.tool_count(), 2);
        assert_eq!(t.items[2], Item::Assistant("done".into()));
        assert_eq!(t.items[3], Item::User { text: "next prompt".into(), images: vec![], at: 8 });
        let mut w = w.clone();
        assert_eq!(w.latest_text(), Some("after"));
        w.steps.push(Step::Steer { text: "again".into(), images: vec![], pending: Some(Pending::Answer) });
        assert_eq!(w.latest_text(), Some("after"));
        w.steps.push(Step::Steer { text: "again".into(), images: vec![], pending: None });
        assert_eq!(w.latest_text(), None);
    }

    #[test]
    fn model_writing_with_no_work_open_begins_a_work() {
        let job = Notice::Info { text: "job done".into() };
        let waiting = assistant(2, Stop::End, vec![thinking("hm"), Block::text("waiting on the job")]);
        let mut t = Timeline::from_entries(&[user(1, "go"), waiting, notice(300, job)]);
        assert!(t.begins_work(&Event::MessageStart));
        assert!(!t.begins_work(&Event::RunStart));
        assert_eq!(t.prompted_at(), None);
        let mut woken = assistant(400, Stop::ToolUse, vec![call("c", "bash", json!({}))]);
        if let Body::Assistant(a) = &mut woken.body {
            a.duration_ms = 50;
        }
        t.push(&woken);
        assert!(!t.begins_work(&Event::MessageStart));
        let started: Vec<i64> = t.items.iter().filter_map(|i| if let Item::Work(w) = i { Some(w.started) } else { None }).collect();
        assert_eq!(started, [1, 350]);
        let t = Timeline::from_entries(&[user(1, "go"), notice(2, Notice::Info { text: "moved".into() })]);
        assert_eq!(t.prompted_at(), Some(1));
    }

    #[test]
    fn compaction_splits_a_run_in_two_works() {
        let mut after = assistant(50, Stop::End, vec![thinking("so"), Block::text("done")]);
        if let Body::Assistant(a) = &mut after.body {
            a.duration_ms = 10;
        }
        let failed = entry(0, Body::CompactionFailed { error: "Compaction failed: 529".into() });
        for (cut, item) in
            [(compaction(), Item::Compaction { summary: "so far".into() }), (failed, Item::Error("Compaction failed: 529".into()))]
        {
            let run = [user(1, "go"), assistant(20, Stop::ToolUse, vec![call("c", "bash", json!({}))]), result(25, "c", vec![], false)];
            let mut t = Timeline::from_entries(&run);
            assert_eq!(t.push(&Entry { at: 30, ..cut }), Some(1));
            t.push(&after);
            let works: Vec<_> =
                t.items.iter().filter_map(|i| if let Item::Work(w) = i { Some((w.started, w.ended)) } else { None }).collect();
            assert_eq!(works, [(1, Some(30)), (40, Some(50))]);
            assert_eq!(t.items[2], item);
        }
    }

    #[test]
    fn queued_steers_follow_the_streaming_message() {
        let s = Streaming {
            steps: vec![Step::Thinking("hm\nhalf a line".into()), Step::Text("no line yet".into())],
            echo: vec![Echo::sent("wait".into(), PromptMode::Steer), Echo::sent("later".into(), PromptMode::FollowUp)],
            answers: vec![("ask".into(), "pg".into())],
            ..Default::default()
        };
        let steer = |text: &str, pending| Step::Steer { text: text.into(), images: vec![], pending: Some(pending) };
        let wait = steer("wait", Pending::Queued(s.echo[0].clone()));
        assert_eq!(s.live_steps().collect::<Vec<_>>(), vec![Step::Thinking("hm\n".into()), wait, steer("pg", Pending::Answer)]);
    }

    #[test]
    fn the_queue_owns_steer_and_follow_up_echoes() {
        let queue = |steering: &[&str], follow_up: &[&str]| {
            let texts = |list: &[&str]| list.iter().map(|t| (*t).to_owned()).collect();
            Event::Queue { steering: texts(steering), follow_up: texts(follow_up), ids: vec![] }
        };
        let sent = |text: &str, mode| Echo::sent(text.into(), mode);
        let echo = vec![sent("p", PromptMode::Prompt), sent("s1", PromptMode::Steer), sent("s2", PromptMode::Steer)];
        let mut s = Streaming { echo, ..Streaming::default() };
        assert!(s.apply(&queue(&["s2"], &["f"])));
        assert_eq!(s.echo, vec![sent("p", PromptMode::Prompt), sent("s2", PromptMode::Steer), sent("f", PromptMode::FollowUp)]);
        s.confirm_prompt("p");
        assert_eq!(s.echo.len(), 2);
        s.confirm_prompt("s2\n\n[image-1]: /a.png");
        assert_eq!(s.echo, vec![sent("f", PromptMode::FollowUp)]);
        s.echo.push(sent("late", PromptMode::Prompt));
        s.apply(&queue(&[], &["late"]));
        assert_eq!(s.echo, vec![sent("late", PromptMode::FollowUp)]);
        s.echo = vec![sent("see [image-1]", PromptMode::Prompt)];
        s.apply(&queue(&[], &["see [image-1]\n\n[image-1]: /a.png"]));
        assert_eq!(s.echo, vec![sent("see [image-1]\n\n[image-1]: /a.png", PromptMode::FollowUp)]);
        let ids = vec!["q1".into(), "q2".into()];
        let with_ids = Event::Queue { steering: vec!["s".into()], follow_up: vec!["f".into()], ids };
        assert!(s.apply(&with_ids));
        assert!(!s.apply(&with_ids), "the host sends the queue again as the thread opens: nothing new");
        let queued = |text: &str, mode, id: &str| Echo { queued: Some(id.into()), ..sent(text, mode) };
        assert_eq!(s.echo, vec![queued("s", PromptMode::Steer, "q1"), queued("f", PromptMode::FollowUp, "q2")]);
        s.confirm_prompt("f");
        assert_eq!(s.echo.len(), 2, "a message with the same text came in, but the host still has this one");
        s.apply(&Event::RunEnd);
        assert!(s.echo.is_empty());
        assert!(!s.apply(&queue(&[], &[])));
    }

    #[test]
    fn notices_are_answers_or_lines() {
        let q = |text: &str| dirigent_protocol::Question { text: text.into(), options: vec![], allow_custom: false, multi: false };
        let picks = |list: &[&str]| list.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let answer = notice(
            500,
            Notice::Answer {
                text: "raw".into(),
                ask_id: "a".into(),
                questions: vec![q("Db?"), q("Tests?"), q("Fruit?")],
                answers: Some(vec![picks(&["pg"]), vec![], picks(&["Apple", "Kiwi, sliced"])]),
            },
        );
        let job = notice(
            500,
            Notice::Job {
                text: "raw".into(),
                job_id: "j".into(),
                command: "cargo check\n".into(),
                exit_code: 1,
                duration_ms: 12000,
                log: "/l".into(),
            },
        );
        let asks = assistant(900, Stop::ToolUse, vec![call("c", "ask_user", json!({"questions":[{"text":"Db?"}]}))]);
        let t = Timeline::from_entries([&job, &answer, &asks]);
        assert_eq!(t.items[0], Item::Notice("job cargo check · exit 1 · 12s".into()));
        assert_eq!(
            t.items[1],
            Item::User {
                text: "**Db?**\\\npg\n\n**Tests?**\\\n_no answer_\n\n**Fruit?**\n- Apple\n- Kiwi, sliced".into(),
                images: vec![],
                at: 500
            }
        );
        let Item::Work(w) = &t.items[2] else { panic!() };
        assert_eq!(w.started, 500);
        let Step::Tool(c) = &w.steps[0] else { panic!() };
        assert_eq!(c.primary, "Db?");
        let t = Timeline::from_entries([&asks, &job, &answer]);
        let Item::Work(w) = &t.items[0] else { panic!() };
        assert_eq!(w.steps[1], Step::Notice("job cargo check · exit 1 · 12s".into()));
        assert!(matches!(&w.steps[2], Step::Steer { pending: None, .. }));
        let child = |asking, failed| {
            notice(0, Notice::Child { text: "raw".into(), thread_id: "kid".into(), name: "Review".into(), asking, failed })
        };
        let t = Timeline::from_entries([&child(false, false)]);
        assert_eq!(t.items[0], Item::Child { thread_id: "kid".into(), text: "sub-agent \"Review\" finished".into() });
        let t = Timeline::from_entries([&asks, &child(false, true)]);
        let Item::Work(w) = &t.items[0] else { panic!() };
        assert_eq!(w.steps[1], Step::Child { thread_id: "kid".into(), text: "sub-agent \"Review\" stopped without a reply".into() });
        let dismissed = notice(0, Notice::Answer { text: "raw".into(), ask_id: "a".into(), questions: vec![], answers: None });
        assert_eq!(
            Timeline::from_entries([&dismissed]).items[0],
            Item::User { text: "Dismissed the questions.".into(), images: vec![], at: 0 }
        );
    }

    #[test]
    fn draft_reply_quotes_questions_and_lands_on_the_first_gap() {
        let q = |text: &str| dirigent_protocol::Question { text: text.into(), options: vec![], allow_custom: false, multi: false };
        let (text, cursor) =
            draft_reply(&[q("Db?"), q("Two\n\nlines?"), q("Fruit?")], &[vec!["pg".into()], vec![], vec!["Apple".into(), "Kiwi".into()]]);
        assert_eq!(text, "> Db?\n\npg\n\n> Two\n>\n> lines?\n\n\n\n> Fruit?\n\nApple, Kiwi");
        assert_eq!(&text[..cursor], "> Db?\n\npg\n\n> Two\n>\n> lines?\n\n");
        let (text, cursor) = draft_reply(&[q("Db?")], &[vec!["pg".into()]]);
        assert_eq!(cursor, text.len());
    }

    fn used(mut e: Entry, input: u64, read: u64, write: u64, output: u64, cost: Cost) -> Entry {
        if let Body::Assistant(a) = &mut e.body {
            a.usage = Usage { input, output, cache_read: read, cache_write: write, cost };
        }
        e
    }

    #[test]
    fn stats_sum_what_the_requests_used() {
        let reply = |input, read, write, output, cost| {
            used(assistant(0, Stop::End, vec![]), input, read, write, output, Cost { output: cost, ..Cost::default() })
        };
        let mut summary = compaction();
        if let Body::Compaction { usage, .. } = &mut summary.body {
            *usage = Usage { input: 100, output: 5, cost: Cost { input: 0.25, ..Cost::default() }, ..Usage::default() };
        }
        let entries =
            [user(0, "hi"), reply(2, 90, 8, 10, 0.5), result(0, "c", vec![], false), reply(0, 95, 5, 20, 0.25), summary, user(0, "more")];
        let s = Stats::of(&entries);
        assert_eq!((s.prompt, s.output, s.cached, s.cost), (300, 35, 185, 1.));
        assert_eq!((s.user_messages, s.assistant_messages, s.compactions), (2, 2, 1));
        assert_eq!(s.cached_pct(), 62);
    }

    #[test]
    fn cache_misses() {
        let msg = |at: i64, model: &str, input: u64, read: u64, write: u64, stop: Stop| {
            let content = if stop == Stop::ToolUse { vec![call("c", "bash", json!({}))] } else { vec![Block::text("ok")] };
            let cost =
                Cost { input: input as f64 * 5e-6, cache_read: read as f64 * 0.5e-6, cache_write: write as f64 * 6.25e-6, output: 0. };
            let mut e = used(assistant(at, stop, content), input, read, write, 10, cost);
            if let Body::Assistant(a) = &mut e.body {
                a.model = model.into();
            }
            e
        };
        let min = 60_000;
        let entries = [
            user(0, "go"),
            msg(0, "m", 100, 0, 50_000, Stop::ToolUse),
            result(0, "c", vec![], false),
            msg(min, "m", 40_000, 10_000, 0, Stop::ToolUse),
            result(0, "c", vec![], false),
            msg(8 * min, "m", 0, 0, 60_000, Stop::End),
            user(0, "go"),
            msg(9 * min, "m", 0, 50_000, 12_000, Stop::End),
            user(0, "go"),
            msg(10 * min, "other", 62_000, 0, 0, Stop::Aborted),
            compaction(),
            user(0, "go"),
            msg(11 * min, "m", 0, 0, 30_000, Stop::End),
            user(0, "go"),
            msg(12 * min, "m", 0, 0, 30_000, Stop::End),
        ];
        let misses = |t: &Timeline| -> Vec<String> {
            t.items
                .iter()
                .flat_map(|i| match i {
                    Item::Work(w) => {
                        w.steps.iter().filter_map(|s| if let Step::CacheMiss(m) = s { Some(m.clone()) } else { None }).collect()
                    }
                    _ => vec![],
                })
                .collect()
        };
        let t = Timeline::from_entries(&entries);
        assert_eq!(
            misses(&t),
            [
                "cache miss: 40k tokens re-billed (~$0.18)",
                "cache miss: 50k tokens re-billed (~$0.29)",
                "cache miss: 30k tokens re-billed (~$0.17)",
            ]
        );
        let codex = entries.clone().map(|mut e| {
            if let Body::Assistant(a) = &mut e.body {
                a.api = Api::Codex;
            }
            e
        });
        assert_eq!(misses(&Timeline::from_entries(&codex))[1], "cache miss after 7m idle: 50k tokens re-billed (~$0.29)");
        let ix = t.items.iter().rposition(|i| matches!(i, Item::Work(_))).unwrap();
        let Item::Work(w) = &t.items[ix] else { unreachable!() };
        assert_eq!(w.steps, [Step::CacheMiss("cache miss: 30k tokens re-billed (~$0.17)".into())]);
        assert_eq!(t.items[ix + 1], Item::Assistant("ok".into()));
    }

    #[test]
    fn refs_split_off() {
        let images = |ns: &[u32]| Refs { images: ns.to_vec(), files: vec![] };
        let text = "see [image-2] and [image-1]\n\nfoo\n\n[image-1]: /d/a.png\n[image-2]: <C:\\My Docs\\b.png>";
        assert_eq!(split_refs(text), ("see [image-2] and [image-1]\n\nfoo", images(&[1, 2])));
        let typed = "x\n\n[image-1]: mine\nand more";
        assert_eq!(split_refs(typed), (typed, images(&[])));
        let resized = "see [image-1]\n\n[image-1]: /a.png\n\n[Image: original 4000x3000, displayed at 2000x1500.]";
        assert_eq!(split_refs(resized), ("see [image-1]", images(&[1])));
        assert_eq!(split_refs("plain"), ("plain", images(&[])));
        let mixed = "[file-1] [image-2] [file-3]\n\n[file-1]: <C:\\My Docs\\a.pdf>\n[image-2]: /b.png\n[file-3]: /d/c";
        let files = vec![(1, "C:\\My Docs\\a.pdf"), (3, "/d/c")];
        assert_eq!(split_refs(mixed), ("[file-1] [image-2] [file-3]", Refs { images: vec![2], files }));
        assert_eq!((file_name("C:\\My Docs\\a.pdf"), file_name("/d/c")), ("a.pdf", "c"));
    }

    #[test]
    fn images_read_and_shown() {
        let (id, old) = ("a".repeat(64), "b".repeat(64));
        let read = vec![Block::text("Read image file [image/png]"), Block::image("image/png", "read1")];
        let shows = Block::Text {
            text: format!("Here it is:\n\n![home]( /s/home.png)\n![old](blob:{old})\n\nand not ![x](blob:short)"),
            blobs: [("/s/home.png".to_owned(), id.clone())].into(),
        };
        let entries = [
            user(1, "look"),
            assistant(2, Stop::ToolUse, vec![call("c1", "read", json!({"path":"shot.png"}))]),
            result(3, "c1", read, false),
            assistant(4, Stop::End, vec![shows]),
        ];
        let t = Timeline::from_entries(&entries);
        let Item::Work(w) = &t.items[1] else { panic!() };
        let Step::Tool(c) = &w.steps[0] else { panic!() };
        assert_eq!(c.result.as_ref().unwrap().images, vec!["read1".to_owned()]);
        assert!(item_images(&t.items[1]).is_empty(), "a tool's image shows once its step is open");
        assert!(step_images(&w.steps[0], false).is_empty());
        assert_eq!(step_images(&w.steps[0], true), ["read1"]);
        assert_eq!(item_images(&t.items[2]), [id, old]);
    }

    #[test]
    fn plain_reply_has_no_work() {
        let entries = [
            user(1, "hi"),
            assistant(2, Stop::End, vec![Block::text("yo")]),
            compaction(),
            entry(0, Body::CompactionFailed { error: "Compaction failed: 529".into() }),
            entry(0, Body::Store { values: Default::default() }),
            entry(0, Body::Unknown),
        ];
        let t = Timeline::from_entries(&entries);
        assert_eq!(t.items[1], Item::Assistant("yo".into()));
        assert_eq!(t.items[2], Item::Compaction { summary: "so far".into() });
        assert_eq!(t.items[3], Item::Error("Compaction failed: 529".into()));
        assert!(matches!(&t.items[4], Item::Notice(_)));
        assert_eq!(t.items.len(), 5);
    }

    #[test]
    fn items_carry_their_entry_id() {
        let id = |id: &str, e: Entry| Entry { id: id.into(), ..e };
        let entries = [id("u1", user(1, "hi")), id("a1", assistant(2, Stop::End, vec![Block::text("hello")])), id("c1", compaction())];
        let t = Timeline::from_entries(&entries);
        assert_eq!(t.items.len(), 3);
        assert_eq!((t.entry_id(0), t.entry_id(1), t.entry_id(2), t.entry_id(3)), (Some("u1"), Some("a1"), Some("c1"), None));
    }

    #[test]
    fn a_timeline_knows_its_images_and_the_context_after_its_last_whole_reply() {
        let blob = |c: &str| c.repeat(64);
        let image = |c: &str| Block::image("image/png", blob(c));
        let shown = Block::Text { text: "see ![chart](chart.png)".into(), blobs: [("chart.png".into(), blob("b"))].into() };
        let replied = |stop, content, input| used(assistant(2, stop, content), input, 0, 0, 10, Cost::default());
        let entries = [
            entry(1, Body::User { content: vec![Block::text("look"), image("a")] }),
            replied(Stop::ToolUse, vec![shown, call("c", "read", json!({}))], 100),
            result(3, "c", vec![image("c")], false),
            replied(Stop::End, vec![Block::text("done")], 200),
            replied(Stop::Aborted, vec![], 300),
        ];
        let t = Timeline::from_entries(&entries);
        assert_eq!(t.images, [blob("a"), blob("b")], "a tool's result shows its images once it is opened");
        assert_eq!(t.context_tokens, Some(210));
        assert_eq!(Timeline::from_entries(&entries[..1]).context_tokens, None);
    }

    #[test]
    fn streaming_accumulates_deltas() {
        let mut s = Streaming::default();
        assert!(s.apply(&Event::MessageStart));
        let delta = |d: &str| Event::Text { index: 0, delta: d.into() };
        assert!(!s.apply(&delta("he")));
        assert!(s.apply(&delta("llo\n")));
        assert!(!s.apply(&delta("")));
        s.steps.clear();
        s.apply(&delta("he"));
        s.apply(&delta("llo"));
        s.apply(&Event::Thinking { index: 1, delta: "t".into() });
        assert!(s.apply(&Event::ToolCall { index: 2, id: "c".into(), name: "bash".into(), input: json!({"command":"ls"}) }));
        assert_eq!(s.steps[..2], [Step::Text("hello".into()), Step::Thinking("t".into())]);
        assert!(matches!(&s.steps[2], Step::Tool(c) if c.primary == "ls"));
        s.apply(&Event::RunEnd);
        assert!(s.steps.is_empty());
    }

    #[test]
    fn calls_that_run_keep_their_time_when_the_thread_is_opened_again() {
        let calls = vec![call("c1", "bash", json!({})), call("c2", "async_bash", json!({"action": "wait"}))];
        let t = Timeline::from_entries(&[user(1, "go"), assistant(20, Stop::ToolUse, calls)]);
        let Item::Work(w) = &t.items[1] else { panic!("{:?}", t.items) };
        let mut opened = Streaming::default();
        let running = |s: &Streaming, run_began| -> Vec<_> {
            w.steps.iter().map(|step| if let Step::Tool(c) = step { s.running_since(c, run_began) } else { panic!("{step:?}") }).collect()
        };
        assert_eq!(running(&opened, Some(2)), [Some(20), Some(20)]);
        assert!(!opened.apply(&Event::ToolEnd { id: "c1".into() }), "no new output");
        assert_eq!(running(&opened, Some(2)), [None, Some(20)]);
        assert_eq!(running(&opened, None), [None, None], "the run died");
        assert_eq!(running(&opened, Some(500)), [None, None], "the run died, and the next one began");
    }
}
