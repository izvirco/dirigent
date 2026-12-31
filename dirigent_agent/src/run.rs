use crate::Out;
use crate::config::Config;
use crate::context::{self, Plan};
use crate::proxy::{Chunk, Compaction, Failure, Message, Model, Reply, Request};
use crate::session::{Counted, MAX_KEPT_IMAGE, MESSAGE_THREADS, Queued, SERVER_COMPACTION, Session, State};
use crate::tool::{Call, Content, Tool, ToolOutput, ToolSpec};
use crate::tools::images;
use anyhow::Result;
use dirigent_protocol::transcript::{Api, Assistant, Block, Body, Entry, Event, Stop, ToolResult, Usage};
use futures_util::FutureExt;
use serde_json::Value;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const MAX_RETRIES: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
const TOOL_STOP_GRACE: Duration = Duration::from_secs(3);
const BAD_INPUT_CHARS: usize = 300;

pub(crate) struct Asking {
    pub model: Model,
    pub effort: Option<String>,
    pub config: Config,
    pub compact_past: u64,
    pub server_compacts: bool,
}

pub(crate) struct Parts {
    system: String,
    tools: Vec<ToolSpec>,
    pub messages: Vec<Message>,
}

pub(crate) async fn run(session: Arc<Session>, cancel: CancellationToken) {
    match AssertUnwindSafe(session.turns(&cancel)).catch_unwind().await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => session.end_dead_run(&format!("{e:#}")),
        Err(panic) => session.die(crate::panic_message(&*panic)),
    }
}

pub(crate) async fn with_retries<Fut>(
    cancel: &CancellationToken,
    mut on_retry: impl FnMut(u32, Duration, &str),
    mut request: impl FnMut() -> Fut,
) -> Reply
where
    Fut: Future<Output = Reply>,
{
    let mut attempt = 0;
    loop {
        let mut reply = request().await;
        let Some(Failure::Transient { retry_after }) = reply.failure else { return reply };
        if attempt >= MAX_RETRIES || cancel.is_cancelled() {
            return reply;
        }
        attempt += 1;
        let delay = retry_after.unwrap_or(RETRY_DELAY * 2u32.pow(attempt - 1)).min(MAX_RETRY_DELAY);
        on_retry(attempt, delay, reply.message.error.as_deref().unwrap_or("the request failed"));
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = cancel.cancelled() => {
                reply.message.stop = Stop::Aborted;
                reply.message.error = None;
                reply.failure = None;
                return reply;
            }
        }
    }
}

impl Session {
    async fn turns(self: &Arc<Self>, cancel: &CancellationToken) -> Result<()> {
        loop {
            self.take_steers();
            let reply = self.turn(cancel).await?;
            if matches!(reply.stop, Stop::Error | Stop::Aborted) {
                self.end_run_keeping_notices();
                return Ok(());
            }
            let calls: Vec<(String, String, Value)> = reply
                .content
                .iter()
                .filter_map(|b| {
                    if let Block::ToolCall { id, name, input } = b { Some((id.clone(), name.clone(), input.clone())) } else { None }
                })
                .collect();
            if calls.is_empty() {
                if self.finish() {
                    return Ok(());
                }
                continue;
            }
            let results = self.call_tools(calls, reply.stop == Stop::MaxTokens, cancel).await;
            {
                let mut state = self.state.lock().unwrap();
                for result in results {
                    self.append(&mut state, Body::ToolResult(result));
                }
            }
            if cancel.is_cancelled() {
                self.end_aborted_run();
                return Ok(());
            }
        }
    }

    fn take_steers(&self) {
        let mut state = self.state.lock().unwrap();
        if state.steering.is_empty() {
            return;
        }
        let taken = std::mem::take(&mut state.steering);
        self.emit_queue_then_append(&mut state, taken);
    }

    fn emit_queue_then_append(&self, state: &mut State, taken: impl IntoIterator<Item = Queued>) {
        self.emit_queue(state);
        for queued in taken {
            match queued {
                Queued::User { content, .. } => self.append(state, Body::User { content }),
                Queued::Notice(notice) => self.append(state, Body::Notice(notice)),
            };
        }
    }

    fn finish(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if !state.steering.is_empty() {
            return false;
        }
        if let Some(next) = state.follow_up.pop_front() {
            self.emit_queue_then_append(&mut state, [next]);
            return false;
        }
        state.run = None;
        self.emit(Out::Event(Event::RunEnd));
        true
    }

    fn end_aborted_run(&self) {
        self.append_stand_in_reply(None);
        self.end_run_keeping_notices();
    }

    fn end_run_keeping_notices(&self) {
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        let waiting: Vec<Queued> = state.steering.drain(..).chain(state.follow_up.drain(..)).collect();
        self.emit_queue_then_append(state, waiting.into_iter().filter(|q| matches!(q, Queued::Notice(_))));
        state.run = None;
        self.emit(Out::Event(Event::RunEnd));
    }

    pub fn end_dead_run(&self, error: &str) {
        self.append_stand_in_reply(Some(error.to_owned()));
        self.end_run_keeping_notices();
    }

    fn die(&self, bug: &str) {
        if let Ok(mut state) = self.state.lock() {
            let state = &mut *state;
            let waiting: Vec<Queued> = state.steering.drain(..).chain(state.follow_up.drain(..)).collect();
            self.emit_queue_then_append(state, waiting);
            state.run = None;
        }
        let _ = self.env.out.send((self.env.thread_id.clone(), Out::Died(bug.to_owned())));
    }

    fn append_stand_in_reply(&self, error: Option<String>) {
        let mut state = self.state.lock().unwrap();
        let stand_in = Assistant {
            content: vec![],
            model: state.model.clone().unwrap_or_default(),
            provider: String::new(),
            api: Api::Anthropic,
            effort: None,
            usage: Usage::default(),
            stop: if error.is_some() { Stop::Error } else { Stop::Aborted },
            error,
            duration_ms: 0,
        };
        self.append(&mut state, Body::Assistant(stand_in));
    }

    pub(crate) fn window(&self) -> Vec<Entry> {
        context::window(&self.state.lock().unwrap().branch).to_vec()
    }

    pub(crate) async fn asking(&self) -> Result<Asking> {
        let (model, effort) = {
            let state = self.state.lock().unwrap();
            (state.model.clone().unwrap_or_default(), state.effort.clone())
        };
        let model = self.llm.model(&model).await?;
        let config = Config::load(&self.env.dirs)?;
        let effort = effort.filter(|e| model.efforts.contains(e));
        let compact_past = model.context_window.saturating_sub(config.reserve(&model.id));
        let server_compacts =
            model.api == Api::Anthropic && self.is_on(SERVER_COMPACTION) && !self.no_server_compaction.lock().unwrap().contains(&model.id);
        Ok(Asking { model, effort, config, compact_past, server_compacts })
    }

    pub(crate) async fn parts(&self, model: &Model, effort: Option<&str>, window: &[Entry]) -> Parts {
        self.servers_ready().await;
        let tools = self.declared();
        let system = self.system_prompt().system(&model.id, effort, &tools, self.scripted_servers(), &self.unconnected_servers());
        let messages = context::messages(window, &model.id, model.images, &mut |blob| self.image(blob));
        Parts { system, tools, messages }
    }

    pub(crate) fn request<'a>(
        &'a self,
        parts: &'a Parts,
        model: &'a Model,
        effort: Option<&'a str>,
        compact_at: Option<u64>,
    ) -> Request<'a> {
        Request {
            model,
            system: &parts.system,
            messages: &parts.messages,
            tools: &parts.tools,
            effort,
            max_output: None,
            cache_key: &self.env.thread_id,
            compact_at,
            message_thread: self.is_on(MESSAGE_THREADS).then_some(&self.message_thread),
        }
    }

    async fn turn(&self, cancel: &CancellationToken) -> Result<Assistant> {
        let Asking { model, effort, config, compact_past: limit, server_compacts: mut on_server } = self.asking().await?;
        let mut compacted =
            !on_server && context::tokens(&self.window()) > limit && self.compact(&model, effort.as_deref(), &config, cancel).await;
        loop {
            let window = self.window();
            let tokens = context::tokens(&window);
            let parts = self.parts(&model, effort.as_deref(), &window).await;
            let request = self.request(&parts, &model, effort.as_deref(), (on_server && !compacted).then_some(limit));
            let started = Instant::now();
            let retry = |attempt: u32, delay: Duration, error: &str| {
                self.emit(Out::Event(Event::Retry { attempt, delay_ms: delay.as_millis() as u64, error: error.to_owned() }));
            };
            let mut reply = with_retries(cancel, retry, || async {
                let mut on_chunk = |chunk| {
                    self.emit(Out::Event(match chunk {
                        Chunk::Start => Event::MessageStart,
                        Chunk::Compacting => Event::CompactionStart,
                        Chunk::Compacted => Event::CompactionEnd,
                        Chunk::Text { index, delta } => Event::Text { index, delta },
                        Chunk::Thinking { index, delta } => Event::Thinking { index, delta },
                        Chunk::ToolCall { index, id, name, input } => Event::ToolCall { index, id, name, input },
                    }));
                };
                self.requested.send_replace(());
                self.llm.stream(&request, &mut on_chunk, cancel).await
            })
            .await;
            let unwritten = reply.compaction.take_if(|compaction| compaction.summary.is_empty());
            if let Some(Compaction { usage, .. }) = &unwritten {
                self.emit(Out::Spent { provider: model.owner.clone(), model: model.id.clone(), usage: *usage });
            }
            if on_server && (unwritten.is_some() || reply.failure == Some(Failure::NoServerCompaction)) {
                self.no_server_compaction.lock().unwrap().insert(model.id.clone());
                on_server = false;
                compacted = tokens > limit && self.compact(&model, effort.as_deref(), &config, cancel).await;
                continue;
            }
            if let Some(Compaction { summary, usage }) = reply.compaction {
                let body = Body::Compaction { summary, first_kept: String::new(), tokens_before: tokens, model: model.id.clone(), usage };
                self.append_compaction(body);
                compacted = true;
                continue;
            }
            if reply.failure == Some(Failure::Overflow) && !compacted {
                compacted = true;
                if self.compact(&model, effort.as_deref(), &config, cancel).await {
                    continue;
                }
            }
            let mut message = reply.message;
            message.model = model.id.clone();
            message.provider = model.owner.clone();
            message.api = model.api;
            message.effort = effort.clone();
            message.duration_ms = started.elapsed().as_millis() as i64;
            self.link_images(&mut message.content);
            self.append(&mut self.state.lock().unwrap(), Body::Assistant(message.clone()));
            return Ok(message);
        }
    }

    async fn compact(&self, model: &Model, effort: Option<&str>, config: &Config, cancel: &CancellationToken) -> bool {
        let window = self.window();
        let Some(plan) = Plan::new(&window, config.compaction.keep_recent) else { return false };
        self.emit(Out::Event(Event::CompactionStart));
        let summary = plan.summarize(&*self.llm, model, effort, cancel).await;
        let done = summary.is_ok();
        match summary {
            Ok((summary, usage)) => {
                let body = Body::Compaction {
                    summary,
                    first_kept: plan.first_kept,
                    tokens_before: plan.tokens_before,
                    model: model.id.clone(),
                    usage,
                };
                self.append_compaction(body);
            }
            Err(_) if cancel.is_cancelled() => {}
            Err(e) => {
                self.append(&mut self.state.lock().unwrap(), Body::CompactionFailed { error: format!("Compaction failed: {e:#}") });
            }
        }
        self.emit(Out::Event(Event::CompactionEnd));
        done
    }

    fn append_compaction(&self, body: Body) {
        self.append(&mut self.state.lock().unwrap(), body);
        self.keep_images(&self.window());
    }

    async fn call_tools(&self, calls: Vec<(String, String, Value)>, cut_off: bool, cancel: &CancellationToken) -> Vec<ToolResult> {
        futures_util::future::join_all(calls.into_iter().map(|call| self.answer_call(call, cut_off, cancel))).await
    }

    async fn answer_call(&self, (id, name, input): (String, String, Value), cut_off: bool, cancel: &CancellationToken) -> ToolResult {
        self.emit(Out::Event(Event::ToolStart { id: id.clone() }));
        let started = Instant::now();
        let output = match self.tool(&name) {
            _ if cut_off => ToolOutput::error(format!(
                "Tool call \"{name}\" was not executed: the response hit the output token limit, so its arguments may be \
                 truncated. Re-issue the tool call with complete arguments."
            )),
            None => ToolOutput::error(format!("Tool {name} not found")),
            Some(_) if !input.is_object() => {
                let came = input.as_str().map_or_else(|| input.to_string(), str::to_owned);
                ToolOutput::error(format!(
                    "Tool call \"{name}\" was not executed: its arguments were not valid JSON. Re-issue the tool call with valid JSON \
                     arguments.\n\nReceived: {}",
                    came.chars().take(BAD_INPUT_CHARS).collect::<String>()
                ))
            }
            Some(tool) => self.call_tool(&tool, &name, input, &Call { id: id.clone(), cancel: cancel.clone(), script: false }).await,
        };
        self.emit(Out::Event(Event::ToolEnd { id: id.clone() }));
        ToolResult {
            call_id: id,
            tool: name,
            content: self.blocks(output.content).await,
            is_error: output.is_error,
            duration_ms: started.elapsed().as_millis() as i64,
        }
    }

    async fn blocks(&self, content: Vec<Content>) -> Vec<Block> {
        let mut blocks = vec![];
        for content in content {
            let data = match content {
                Content::Text(text) => {
                    blocks.push(Block::text(text));
                    continue;
                }
                Content::Image { data, .. } => data,
            };
            match tokio::task::spawn_blocking(move || (images::process(&data), data)).await {
                Ok((Ok(image), came)) => {
                    let keeps = image.scaled_down && came.len() as u64 <= MAX_KEPT_IMAGE;
                    let original = images::sniff(&came).filter(|_| keeps).map(|mime| self.env.host.put_blob(mime, &came));
                    blocks.push(Block::Image { blob: self.env.host.put_blob(&image.mime, &image.data), mime: image.mime, original });
                    blocks.extend(image.notes.into_iter().map(Block::text));
                }
                Ok((Err(why), _)) => blocks.push(Block::text(why)),
                Err(e) => blocks.push(Block::text(format!("[Image omitted: {e}.]"))),
            }
        }
        blocks
    }

    pub(crate) async fn call_tool(&self, tool: &Arc<dyn Tool>, name: &str, input: Value, call: &Call) -> ToolOutput {
        let _may_leave_work = self.is_host_tool(name).then(|| Counted::new(&self.may_leave_work));
        let stopped = async {
            call.cancel.cancelled().await;
            tokio::time::sleep(TOOL_STOP_GRACE).await;
        };
        tokio::select! {
            output = AssertUnwindSafe(tool.call(input, call)).catch_unwind() => match output {
                Ok(output) => output.unwrap_or_else(|e| ToolOutput::error(format!("{e:#}"))),
                Err(panic) => ToolOutput::error(format!("Tool {name} hit a bug in the agent: {}", crate::panic_message(&*panic))),
            },
            _ = stopped => ToolOutput::error("Operation aborted"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Prompt;
    use crate::testing::{Does, Script, Step, call, line, prompt, session, session_with, text};
    use dirigent_protocol::transcript::{Entry, Notice};
    use dirigent_protocol::{AttachedFile, Attachment, Notify, PromptMode};
    use serde_json::json;

    fn bash(id: &str, command: &str) -> Block {
        call(id, "bash", json!({ "command": command }))
    }

    #[tokio::test]
    async fn a_run_goes_on_until_a_reply_calls_no_tool() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![
            Step::Say(vec![text("looking"), bash("c1", "echo one"), bash("c2", "echo two; exit 3"), call("c3", "nope", json!({}))]),
            Step::Say(vec![text("done")]),
        ]);
        let (host, session) = session(dir.path(), script.clone());
        session.prompt(prompt("go")).await.unwrap();
        host.settled(1).await;
        assert_eq!(
            host.transcript(),
            [
                "user: go",
                r#"assistant: looking bash({"command":"echo one"}) bash({"command":"echo two; exit 3"}) nope({})"#,
                "result: one\n",
                "result!: two\n\n\nCommand exited with code 3",
                "result!: Tool nope not found",
                "assistant: done",
            ]
        );
        let entries = host.entries();
        assert!(entries.windows(2).all(|w| w[1].parent_id.as_deref() == Some(w[0].id.as_str())));
        assert!(script.requests.lock().unwrap()[1].0.contains("Command exited with code 3"));
        let events: Vec<Out> =
            host.outs.lock().unwrap().iter().filter(|o| matches!(o, Out::Event(Event::RunStart | Event::RunEnd))).cloned().collect();
        assert_eq!(events, [Out::Event(Event::RunStart), Out::Event(Event::RunEnd)]);
    }

    #[tokio::test]
    async fn what_comes_in_during_a_run_waits_its_turn() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![
            Step::Say(vec![bash("c1", "sleep 0.3")]),
            Step::Say(vec![text("steered")]),
            Step::Say(vec![text("followed up")]),
            Step::Say(vec![text("noticed")]),
        ]);
        let (host, session) = session(dir.path(), script);
        session.prompt(prompt("go")).await.unwrap();
        host.until(|outs| outs.iter().any(|o| matches!(o, Out::Event(Event::ToolStart { .. })))).await;
        session.prompt(Prompt { mode: Some(PromptMode::FollowUp), ..prompt("and then?") }).await.unwrap();
        session.prompt(Prompt { mode: Some(PromptMode::Steer), ..prompt("this way") }).await.unwrap();
        session.deliver(Notice::Info { text: "by the way".into() }, Notify::Asap);
        host.settled(1).await;
        session.deliver(Notice::Info { text: "wake up".into() }, Notify::WhenIdle);
        host.settled(2).await;
        assert_eq!(
            host.transcript(),
            [
                "user: go",
                r#"assistant: bash({"command":"sleep 0.3"})"#,
                "result: (no output)",
                "user: this way",
                "notice: by the way",
                "assistant: steered",
                "user: and then?",
                "assistant: followed up",
                "notice: wake up",
                "assistant: noticed",
            ]
        );
        let order: Vec<String> = host
            .outs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|o| match o {
                Out::Event(Event::Queue { steering, follow_up, .. }) => Some(format!("queue: {} {}", steering.len(), follow_up.len())),
                Out::Entry(entry) if matches!(entry.body, Body::User { .. }) => Some(line(entry)),
                _ => None,
            })
            .collect();
        assert_eq!(order, ["user: go", "queue: 0 1", "queue: 1 1", "queue: 0 1", "user: this way", "queue: 0 0", "user: and then?"]);
    }

    #[tokio::test]
    async fn the_user_takes_back_drops_or_steers_what_waits_until_it_leaves_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Say(vec![bash("c1", "sleep 1")]), Step::Say(vec![text("steered")])]);
        let (host, session) = session(dir.path(), script);
        session.prompt(prompt("go")).await.unwrap();
        host.until(|outs| outs.iter().any(|o| matches!(o, Out::Event(Event::ToolStart { .. })))).await;
        let image = Attachment { mime_type: "image/png".into(), data: "AAAA".into(), n: Some(1), file: None };
        let file = Attachment { n: Some(2), file: Some(AttachedFile::Named("a.txt".into())), ..image.clone() };
        let edit = Prompt { mode: Some(PromptMode::FollowUp), images: vec![image.clone(), file], ..prompt("see [image-1]") };
        session.prompt(edit).await.unwrap();
        for (mode, text) in [
            (PromptMode::FollowUp, "drop"),
            (PromptMode::FollowUp, "steer"),
            (PromptMode::FollowUp, "twin"),
            (PromptMode::Steer, "by text"),
            (PromptMode::Steer, "twin"),
        ] {
            session.prompt(Prompt { mode: Some(mode), ..prompt(text) }).await.unwrap();
        }
        let queue = |outs: &[Out]| {
            outs.iter().rev().find_map(|o| match o {
                Out::Event(Event::Queue { steering, follow_up, ids }) => Some((steering.clone(), follow_up.clone(), ids.clone())),
                _ => None,
            })
        };
        host.until(|outs| queue(outs).is_some_and(|(steering, _, _)| steering.len() == 2)).await;
        let (steering, follow_up, ids) = queue(&host.outs.lock().unwrap()).unwrap();
        assert_eq!(
            (steering, follow_up),
            (vec!["by text".to_owned(), "twin".into()], vec!["see [image-1]".into(), "drop".into(), "steer".into(), "twin".into()])
        );
        let [_, twin_steer, image_follow_up, drop, steer, twin_follow_up] = ids.try_into().unwrap();

        let (text_back, images_back) = session.take_queued(&image_follow_up).unwrap();
        assert_eq!((text_back.as_str(), &images_back[0]), ("see [image-1]", &image));
        let Some(AttachedFile::Saved(path)) = &images_back[1].file else { panic!("{images_back:?}") };
        assert_eq!((std::fs::read(path).unwrap(), images_back[1].data.as_str()), (vec![0; 3], ""));
        assert_eq!(session.take_queued(&image_follow_up), None);
        assert!(session.take_queued(&drop).is_some());
        assert!(session.cancel_queued("by text"));
        assert_eq!(session.take_queued(&twin_follow_up), Some(("twin".into(), vec![])));
        assert!(session.steer_queued(&steer));
        assert!(!session.steer_queued(&drop));
        let steered = (vec!["twin".to_owned(), "steer".into()], vec![], vec![twin_steer.clone(), steer.clone()]);
        host.until(|outs| queue(outs).is_some_and(|q| q == steered)).await;
        let sent = |outs: &[Out]| outs.iter().filter(|o| matches!(o, Out::Event(Event::Queue { .. }))).count();
        let before = sent(&host.outs.lock().unwrap());
        session.resend_queue();
        host.until(|outs| sent(outs) == before + 1 && queue(outs).is_some_and(|q| q == steered)).await;
        host.settled(1).await;
        assert!(!session.steer_queued(&steer) && session.take_queued(&twin_steer).is_none());
        assert_eq!(
            host.transcript(),
            [
                "user: go",
                r#"assistant: bash({"command":"sleep 1"})"#,
                "result: (no output)",
                "user: twin",
                "user: steer",
                "assistant: steered"
            ]
        );
    }

    #[tokio::test]
    async fn a_stopped_run_keeps_what_it_had_and_drops_what_waited() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Hang, Step::Say(vec![text("fresh")])]);
        let (host, session) = session(dir.path(), script.clone());
        session.prompt(prompt("go")).await.unwrap();
        session.prompt(Prompt { mode: Some(PromptMode::FollowUp), ..prompt("never mind") }).await.unwrap();
        session.abort();
        host.settled(1).await;
        let refused = session.prompt(Prompt { model: Some("unserved".into()), ..prompt("x") }).await;
        assert_eq!(refused.unwrap_err().to_string(), "unserved is not a model the proxy serves");
        session.prompt(prompt("again")).await.unwrap();
        host.settled(2).await;
        assert_eq!(host.transcript(), ["user: go", "assistant: half a [aborted]", "user: again", "assistant: fresh"]);
        assert!(!script.requests.lock().unwrap()[1].0.contains("half a"));
    }

    #[tokio::test]
    async fn a_client_that_opens_the_thread_mid_reply_gets_what_streamed_so_far() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Hang, Step::Say(vec![text("fresh")])]);
        let (host, session) = session(dir.path(), script);
        session.prompt(prompt("go")).await.unwrap();
        let deltas = |outs: &[Out]| outs.iter().filter(|o| matches!(o, Out::Event(Event::Text { .. }))).count();
        host.until(|outs| deltas(outs) == 2).await;
        let before = host.outs.lock().unwrap().len();
        session.resend_stream();
        host.until(|outs| outs.len() == before + 3).await;
        assert_eq!(
            host.outs.lock().unwrap()[before..],
            [
                Out::Event(Event::MessageStart),
                Out::Event(Event::Thinking { index: 0, delta: "hm, so".into() }),
                Out::Event(Event::Text { index: 1, delta: "half a".into() }),
            ]
        );
        let before = host.outs.lock().unwrap().len();
        session.resend_queue();
        host.until(|outs| outs.len() == before + 1).await;
        let empty = Event::Queue { steering: vec![], follow_up: vec![], ids: vec![] };
        assert_eq!(host.outs.lock().unwrap()[before], Out::Event(empty), "the client may have kept one that has since emptied");
        session.abort();
        host.settled(1).await;
        let before = host.outs.lock().unwrap().len();
        session.resend_queue();
        session.resend_stream();
        session.prompt(prompt("again")).await.unwrap();
        host.settled(2).await;
        let user = |o: &Out| matches!(o, Out::Entry(Entry { body: Body::User { .. }, .. }));
        assert!(user(&host.outs.lock().unwrap()[before]), "no run, so nothing is resent");
    }

    #[tokio::test]
    async fn a_client_that_opens_the_thread_while_tools_run_hears_which_are_done() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Say(vec![bash("c1", "true"), bash("c2", "sleep 1")]), Step::Say(vec![text("done")])]);
        let (host, session) = session(dir.path(), script);
        session.prompt(prompt("go")).await.unwrap();
        let done = Out::Event(Event::ToolEnd { id: "c1".into() });
        host.until(|outs| outs.contains(&done)).await;
        let before = host.outs.lock().unwrap().len();
        session.resend_stream();
        host.until(|outs| outs.len() > before).await;
        assert_eq!(host.outs.lock().unwrap()[before..], [done]);
        host.settled(1).await;
    }

    #[tokio::test]
    async fn a_run_stopped_while_a_tool_runs_closes_its_turn() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Say(vec![bash("c1", "sleep 30")]), Step::Say(vec![text("fresh")])]);
        let (host, session) = session(dir.path(), script.clone());
        session.prompt(prompt("go")).await.unwrap();
        host.until(|outs| outs.iter().any(|o| matches!(o, Out::Event(Event::ToolStart { .. })))).await;
        session.abort();
        host.settled(1).await;
        session.prompt(prompt("again")).await.unwrap();
        host.settled(2).await;
        assert_eq!(
            host.transcript(),
            [
                "user: go",
                r#"assistant: bash({"command":"sleep 30"})"#,
                "result!: Command aborted",
                "assistant: [aborted]",
                "user: again",
                "assistant: fresh"
            ]
        );
        let request = &script.requests.lock().unwrap()[1].0;
        assert!(request.contains("Command aborted") && request.matches("Assistant {").count() == 1, "{request}");
    }

    #[tokio::test]
    async fn a_notice_that_waited_for_a_stopped_run_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Hang, Step::Say(vec![text("fresh")])]);
        let (host, session) = session(dir.path(), script.clone());
        session.prompt(prompt("go")).await.unwrap();
        session.deliver(Notice::Info { text: "the tests passed".into() }, Notify::WhenIdle);
        session.abort();
        host.settled(1).await;
        assert_eq!(host.transcript(), ["user: go", "assistant: half a [aborted]", "notice: the tests passed"]);
        assert!(!session.busy());
        session.prompt(prompt("again")).await.unwrap();
        host.settled(2).await;
        assert_eq!(host.transcript()[3..], ["user: again", "assistant: fresh"]);
        assert!(script.requests.lock().unwrap()[1].0.contains("the tests passed"));
    }

    #[tokio::test]
    async fn a_panic_ends_the_session_and_a_panicking_tool_only_its_call() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Say(vec![call("c1", "boom", json!({}))]), Step::Panic("the reply made no sense")]);
        let boom = Does("boom", || async { panic!("no such key") });
        let (host, session) = session_with(dir.path(), script, vec![Arc::new(boom)]);
        session.prompt(prompt("go")).await.unwrap();
        host.until(|outs| outs.contains(&Out::Died("the reply made no sense".into()))).await;
        assert!(!session.busy());
        assert_eq!(host.transcript(), ["user: go", "assistant: boom({})", "result!: Tool boom hit a bug in the agent: no such key"]);
    }

    #[tokio::test]
    async fn the_images_of_a_tool_result_are_made_fit_to_send() {
        let dir = tempfile::tempdir().unwrap();
        let pictures = Does("pictures", || async {
            let mut png = std::io::Cursor::new(vec![]);
            image::DynamicImage::new_rgb8(4000, 1000).write_to(&mut png, image::ImageFormat::Png).unwrap();
            let big = Content::Image { mime: "image/png".into(), data: png.into_inner() };
            let odd = Content::Image { mime: "image/tiff".into(), data: b"II*".to_vec() };
            let mut jpeg = std::io::Cursor::new(vec![]);
            image::DynamicImage::new_rgb8(2, 2).write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
            let mislabelled = Content::Image { mime: "image/png".into(), data: jpeg.into_inner() };
            ToolOutput { content: vec![big, odd, mislabelled], ..ToolOutput::default() }
        });
        let script = Script::new(vec![Step::Say(vec![call("c1", "pictures", json!({}))]), Step::Say(vec![text("seen")])]);
        let (host, session) = session_with(dir.path(), script, vec![Arc::new(pictures)]);
        session.prompt(prompt("go")).await.unwrap();
        host.settled(1).await;
        let Body::ToolResult(result) = &host.entries()[2].body else { panic!("no result") };
        let [
            Block::Image { blob, original: Some(original), .. },
            Block::Text { text: scaled, .. },
            Block::Text { text: omitted, .. },
            Block::Image { mime, original: None, .. },
        ] = result.content.as_slice()
        else {
            panic!("{:?}", result.content)
        };
        let size = |blob: &str| {
            let image = image::load_from_memory(&crate::Host::blob(&*host, blob).unwrap().1).unwrap();
            (image.width(), image.height())
        };
        assert_eq!((size(blob), size(original)), ((2000, 500), (4000, 1000)));
        assert!(scaled.starts_with("[Image: original 4000x1000, displayed at 2000x500."), "{scaled}");
        assert!(omitted.starts_with("[Image omitted: it could not be decoded"), "{omitted}");
        assert_eq!(mime, "image/jpeg");
    }

    #[tokio::test]
    async fn a_call_whose_arguments_are_no_json_is_answered_and_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let came = format!(r#"{{"command": "touch ran; echo {}"#, "x".repeat(400));
        let script = Script::new(vec![Step::Say(vec![call("c1", "bash", json!(came))]), Step::Say(vec![text("done")])]);
        let (host, session) = session(dir.path(), script);
        session.prompt(prompt("go")).await.unwrap();
        host.settled(1).await;
        let answer = format!(
            "result!: Tool call \"bash\" was not executed: its arguments were not valid JSON. Re-issue the tool call with valid JSON \
             arguments.\n\nReceived: {}",
            &came[..300]
        );
        assert_eq!(host.transcript()[2], answer);
        assert!(!dir.path().join("ran").exists());
    }

    #[tokio::test]
    async fn a_passing_failure_is_tried_again_and_a_lasting_one_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let soon = Failure::Transient { retry_after: Some(Duration::from_millis(1)) };
        let script =
            Script::new(vec![Step::Fail(soon, "overloaded"), Step::Say(vec![text("there")]), Step::Fail(Failure::Other, "no such thing")]);
        let (host, session) = session(dir.path(), script);
        session.prompt(prompt("go")).await.unwrap();
        host.settled(1).await;
        session.prompt(prompt("more")).await.unwrap();
        host.settled(2).await;
        assert_eq!(host.transcript(), ["user: go", "assistant: there", "user: more", "assistant: [no such thing]"]);
        let retries = host.outs.lock().unwrap().iter().filter(|o| matches!(o, Out::Event(Event::Retry { attempt: 1, .. }))).count();
        assert_eq!(retries, 1);
    }

    #[tokio::test]
    async fn a_context_near_the_window_is_compacted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/agent.toml"), "[compaction]\nreserve = 50\nkeep_recent = 1\n").unwrap();
        let script = Script::with_window(
            vec![Step::Say(vec![bash("c1", "echo out")]), Step::Say(vec![text("what was asked")]), Step::Say(vec![text("done")])],
            150,
        );
        let (host, session) = session(dir.path(), script.clone());
        session.prompt(prompt("the first question")).await.unwrap();
        host.settled(1).await;
        let transcript = host.transcript();
        let kept = &host.entries()[1].id;
        assert_eq!(transcript.len(), 5, "{transcript:#?}");
        assert_eq!(
            transcript[3],
            format!("compaction: No prior history.\n\n---\n\n**Turn Context (split turn):**\n\nwhat was asked (kept from {kept})")
        );
        let requests = script.requests.lock().unwrap();
        assert!(requests[1].1.contains("context summarization assistant") && requests[1].0.contains("[User]: the first question"));
        assert!(requests[2].0.contains("compacted into the following summary") && !requests[2].0.contains("the first question"));
        assert!(requests[2].0.contains("echo out"));
    }

    #[tokio::test]
    async fn claude_compacts_on_its_side_when_the_thread_lets_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/agent.toml"), "[compaction]\nreserve = 50\n").unwrap();
        let steps = vec![
            Step::Say(vec![bash("c1", "echo out")]),
            Step::Compact("so far"),
            Step::Say(vec![text("done")]),
            Step::Say(vec![text("next")]),
        ];
        let script = Script::with_window(steps, 150);
        let (host, session) = session(dir.path(), script.clone());
        let on = Some(vec![SERVER_COMPACTION.to_owned()]);
        session.prompt(Prompt { tools: on, ..prompt("the first question") }).await.unwrap();
        host.settled(1).await;
        session.prompt(prompt("and then?")).await.unwrap();
        host.settled(2).await;
        assert_eq!(
            host.transcript()[2..],
            ["result: out\n", "compaction: so far (kept from )", "assistant: done", "user: and then?", "assistant: next"]
        );
        assert_eq!(*script.compact_at.lock().unwrap(), [Some(100), Some(100), None, Some(100)], "a turn compacts once");
        for after in &script.requests.lock().unwrap()[2..] {
            let after = &after.0;
            assert!(after.contains("compacted into the following summary") && after.contains("so far"), "{after}");
            assert!(!after.contains("the first question"), "{after}");
        }
    }

    #[tokio::test]
    async fn a_summary_outlives_the_failure_of_the_reply_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let steps = vec![Step::Compact("so far"), Step::Fail(Failure::Other, "refused"), Step::Say(vec![text("next")])];
        let script = Script::new(steps);
        let (host, session) = session(dir.path(), script.clone());
        let on = Some(vec![SERVER_COMPACTION.to_owned()]);
        session.prompt(Prompt { tools: on, ..prompt("the first question") }).await.unwrap();
        host.settled(1).await;
        assert_eq!(host.transcript()[1..], ["compaction: so far (kept from )", "assistant: [refused]"]);
        session.prompt(prompt("and then?")).await.unwrap();
        host.settled(2).await;
        let next = &script.requests.lock().unwrap()[2].0;
        assert!(next.contains("so far") && next.contains("and then?") && !next.contains("the first question"), "{next}");
    }

    #[tokio::test]
    async fn a_model_that_does_not_compact_on_its_side_is_compacted_here() {
        let refused = || Step::Fail(Failure::NoServerCompaction, "does not support compact_20260112");
        for (tried, spent) in [(refused(), 0), (Step::Compact(""), 1)] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("config")).unwrap();
            std::fs::write(dir.path().join("config/agent.toml"), "[compaction]\nreserve = 50\nkeep_recent = 1\n").unwrap();
            let steps = vec![
                Step::Say(vec![bash("c1", "echo out")]),
                tried,
                Step::Say(vec![text("what was asked")]),
                Step::Say(vec![text("done")]),
                Step::Say(vec![text("what was asked since")]),
                Step::Say(vec![text("next")]),
            ];
            let script = Script::with_window(steps, 150);
            let (host, session) = session(dir.path(), script.clone());
            let on = Some(vec![SERVER_COMPACTION.to_owned()]);
            session.prompt(Prompt { tools: on, ..prompt("the first question") }).await.unwrap();
            host.settled(1).await;
            session.prompt(prompt("and then?")).await.unwrap();
            host.settled(2).await;
            let transcript = host.transcript();
            let compacted = transcript[3].starts_with("compaction: ") && transcript[3].contains("what was asked");
            assert!(compacted && transcript[4] == "assistant: done", "{transcript:#?}");
            assert!(!transcript.iter().any(|line| line.contains("does not support")), "{transcript:#?}");
            assert_eq!(*script.compact_at.lock().unwrap(), [Some(100), Some(100), None, None, None, None]);
            let paid =
                host.outs.lock().unwrap().iter().filter(|out| matches!(out, Out::Spent { usage, .. } if usage.cost.input == 0.25)).count();
            assert_eq!(paid, spent, "a try that wrote no summary is paid for all the same");
        }
    }

    #[tokio::test]
    async fn a_context_too_long_for_claude_is_compacted_here() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/agent.toml"), "[compaction]\nreserve = 50\nkeep_recent = 1\n").unwrap();
        let steps = vec![
            Step::Say(vec![bash("c1", "echo out")]),
            Step::Fail(Failure::Overflow, "prompt is too long"),
            Step::Say(vec![text("what was asked")]),
            Step::Say(vec![text("done")]),
        ];
        let script = Script::with_window(steps, 150);
        let (host, session) = session(dir.path(), script.clone());
        let on = Some(vec![SERVER_COMPACTION.to_owned()]);
        session.prompt(Prompt { tools: on, ..prompt("the first question") }).await.unwrap();
        host.settled(1).await;
        let (transcript, kept) = (host.transcript(), host.entries()[1].id.clone());
        assert!(transcript[3].starts_with("compaction: ") && transcript[3].ends_with(&format!("(kept from {kept})")), "{transcript:#?}");
        assert_eq!(transcript[4..], ["assistant: done"]);
        assert_eq!(*script.compact_at.lock().unwrap(), [Some(100), Some(100), None, None]);
    }

    #[tokio::test]
    async fn the_other_wire_is_compacted_here_whatever_the_switch_says() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/agent.toml"), "[compaction]\nreserve = 50\nkeep_recent = 1\n").unwrap();
        let steps = vec![Step::Say(vec![bash("c1", "echo out")]), Step::Say(vec![text("what was asked")]), Step::Say(vec![text("done")])];
        let script = Script::with_window(steps, 150);
        let (host, session) = session(dir.path(), script.clone());
        let on = Some(vec![SERVER_COMPACTION.to_owned()]);
        session.prompt(Prompt { tools: on, model: Some("gpt".into()), ..prompt("the first question") }).await.unwrap();
        host.settled(1).await;
        assert!(host.transcript()[3].starts_with("compaction: "), "{:#?}", host.transcript());
        assert_eq!(*script.compact_at.lock().unwrap(), [None, None, None]);
    }

    #[tokio::test]
    async fn a_failed_compaction_is_told_and_the_run_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/agent.toml"), "[compaction]\nreserve = 50\nkeep_recent = 1\n").unwrap();
        let steps = vec![Step::Say(vec![bash("c1", "echo out")]), Step::Fail(Failure::Other, "overloaded"), Step::Say(vec![text("done")])];
        let script = Script::with_window(steps, 150);
        let (host, session) = session(dir.path(), script.clone());
        session.prompt(prompt("the first question")).await.unwrap();
        host.settled(1).await;
        assert_eq!(host.transcript()[3..], ["Compaction failed: overloaded", "assistant: done"]);
        assert!(script.requests.lock().unwrap()[2].0.contains("the first question"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mcp_tools_are_the_models_or_its_scripts() {
        use crate::mcp::tests::{STDIO_SERVER, sh};
        let dir = tempfile::tempdir().unwrap();
        let dirs = crate::config::Dirs { config: dir.path().join("config"), data: dir.path().join("data") };
        Config::update(&dirs, |config| {
            config.mcp.insert("files".into(), sh(STDIO_SERVER));
            Ok(())
        })
        .unwrap();
        let script = Script::new(vec![Step::Say(vec![text("a")]), Step::Say(vec![text("b")])]);
        let (host, session) = session(dir.path(), script.clone());
        session.prompt(prompt("go")).await.unwrap();
        host.settled(1).await;
        session.prompt(Prompt { tools: Some(vec!["codemode".into()]), ..prompt("again") }).await.unwrap();
        host.settled(2).await;
        let requests = script.requests.lock().unwrap();
        let declared = |request: usize| requests[request].2.iter().any(|name| name == "mcp__files__echo");
        assert!(declared(0) && !requests[0].1.contains("<mcp_servers>"), "{:?}", requests[0].2);
        assert!(!declared(1) && requests[1].1.contains("\n- mcp__files\n"), "{:?}", requests[1].2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_connects_when_a_script_names_it_and_the_model_hears_why_it_cant() {
        use crate::mcp::tests::{STDIO_SERVER, sh};
        use crate::mcp::{Exposure, Server};
        let dir = tempfile::tempdir().unwrap();
        let dirs = crate::config::Dirs { config: dir.path().join("config"), data: dir.path().join("data") };
        Config::update(&dirs, |config| {
            config.mcp.insert("files".into(), sh(STDIO_SERVER));
            config.mcp.insert("broken".into(), sh("echo 'no license' >&2; exit 3"));
            config.mcp.insert("down".into(), Server { exposure: Exposure::Direct, ..sh("echo 'no license' >&2; exit 3") });
            Ok(())
        })
        .unwrap();
        let code = r#"return [(await describeNamespace("files")).tools, await describeNamespace("broken").catch((e) => e.message)]"#;
        let script = Script::new(vec![
            Step::Say(vec![text("a")]),
            Step::Say(vec![call("c1", "codemode", json!({ "code": code }))]),
            Step::Say(vec![text("b")]),
        ]);
        let (host, session) = session(dir.path(), script.clone());
        let with_scripts = || Prompt { tools: Some(vec!["codemode".into()]), ..prompt("go") };
        session.prompt(with_scripts()).await.unwrap();
        host.settled(1).await;
        assert!(session.mcp.tools().is_empty(), "a run without a script connects none");
        session.prompt(with_scripts()).await.unwrap();
        host.settled(2).await;
        let result = &host.transcript()[4];
        let said = r#"[["mcp__files__echo","mcp__files__where_am_i"],"MCP server \"broken\" failed to connect: The connection to the server closed\nno license"]"#;
        assert!(result.ends_with(said), "{result}");
        assert!(!host.outs.lock().unwrap().iter().any(|out| matches!(out, Out::Event(Event::Warning { .. }))));
        let system = &script.requests.lock().unwrap()[0].1;
        let down = "- MCP server \"down\" failed to connect: The connection to the server closed no license\n</mcp_servers>";
        assert!(system.contains(down), "{system}");
    }

    #[tokio::test]
    async fn an_edit_takes_the_thread_back_to_before_the_message() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Say(vec![text("one")]), Step::Say(vec![text("two")]), Step::Say(vec![text("three")])]);
        let (host, session) = session(dir.path(), script.clone());
        session.prompt(prompt("first")).await.unwrap();
        host.settled(1).await;
        session.prompt(prompt("second")).await.unwrap();
        host.settled(2).await;
        let second = host.entries()[2].clone();
        assert!(session.prompt(Prompt { edit: Some(host.entries()[1].id.clone()), ..prompt("x") }).await.is_err());
        session.prompt(Prompt { edit: Some(second.id.clone()), ..prompt("second, reworded") }).await.unwrap();
        host.settled(3).await;
        let entries = host.entries();
        assert_eq!(entries[4].parent_id, second.parent_id);
        let last = &script.requests.lock().unwrap()[2].0;
        assert!(last.contains("first") && last.contains("second, reworded") && !last.contains("two"));
    }

    #[tokio::test]
    async fn scripts_call_tools_and_keep_values() {
        let dir = tempfile::tempdir().unwrap();
        let first = r#"const out = await tools.bash({ command: "echo hi" }); store("seen", out.output.trim()); return out.exit_code;"#;
        let script = Script::new(vec![
            Step::Say(vec![call("c1", "codemode", json!({ "code": first }))]),
            Step::Say(vec![call("c2", "codemode", json!({ "code": "return load('seen') + '!'" }))]),
            Step::Say(vec![text("done")]),
        ]);
        let (host, session) = session(dir.path(), script.clone());
        session.prompt(Prompt { tools: Some(vec!["codemode".into()]), ..prompt("go") }).await.unwrap();
        host.settled(1).await;
        let transcript = host.transcript();
        assert_eq!(transcript.len(), 7, "{transcript:#?}");
        assert_eq!(transcript[2], r#"store: {"seen":"hi"}"#);
        assert!(transcript[3].starts_with("result: Script completed") && transcript[3].ends_with("\n0"), "{}", transcript[3]);
        assert!(transcript[5].ends_with("\nhi!"), "{}", transcript[5]);
        let requests = script.requests.lock().unwrap();
        assert!(requests[0].2.iter().any(|t| t == "codemode"), "{:?}", requests[0].2);
        assert!(requests[1].0.ends_with(r#"Output:\n0")], is_error: false }]"#), "{}", requests[1].0);
    }
}
