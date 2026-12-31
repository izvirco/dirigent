use crate::codemode::{Namespace, ScriptHost};
use crate::mcp::Servers;
use crate::prompt::Prompt as SystemPrompt;
use crate::proxy::MessageThread;
use crate::tool::{Call, Tool, ToolOutput, ToolSpec};
use crate::tools::bash::{AskUser, AsyncBash, Bash};
use crate::tools::computer::{COMPUTER, Computer};
use crate::tools::files::{Edit, Read, Write};
use crate::tools::shell::{Job, Jobs};
use crate::tools::{Env, images};
use crate::{Host, Llm, Out};
use anyhow::{Result, anyhow, bail, ensure};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use dirigent_protocol::transcript::{Assistant, Block, Body, Entry, Event, Notice, Stop, ToolResult, Usage, branch, open_run};
use dirigent_protocol::{Ask, AttachedFile, Attachment, Notify, PromptMode};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

const SWITCHED: [&str; 5] = ["async_bash", "ask_user", "dirigent", COMPUTER, CODEMODE];
pub(crate) const CODEMODE: &str = "codemode";
pub(crate) const SERVER_COMPACTION: &str = "server_compaction";
pub(crate) const MESSAGE_THREADS: &str = "message_threads";
const SERVERS_WAIT: Duration = Duration::from_secs(10);
pub(crate) const MAX_KEPT_IMAGE: u64 = 16 * 1024 * 1024;
const INTERRUPTED: &str = "The run was interrupted when Dirigent stopped";

#[derive(Debug, Clone, Default)]
pub struct Thread {
    pub id: String,
    pub cwd: String,
    /// Every entry of the thread, in `seq` order.
    pub entries: Vec<Entry>,
    /// The model (its id) and reasoning effort it last ran with, if it ran.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The tool switches that are on (of `SWITCHED`) and the options `bash_background`,
    /// `server_compaction` and `message_threads`.
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<Attachment>,
    /// How it reaches a model that is working; one that isn't gets it as a prompt whatever this says.
    pub mode: Option<PromptMode>,
    /// The model and effort from now on; `None` leaves them.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The tool switches from now on; `None` leaves them.
    pub tools: Option<Vec<String>>,
    /// The id of a user message this one replaces: the thread goes back to just before it.
    pub edit: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Queued {
    User { id: String, text: String, images: Vec<Attachment>, content: Vec<Block> },
    Notice(Notice),
}

pub(crate) struct State {
    pub branch: Vec<Entry>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub switches: Vec<String>,
    pub steering: VecDeque<Queued>,
    pub follow_up: VecDeque<Queued>,
    pub run: Option<CancellationToken>,
}

pub(crate) struct Counted<'a>(&'a watch::Sender<usize>);

impl<'a> Counted<'a> {
    pub(crate) fn new(count: &'a watch::Sender<usize>) -> Self {
        count.send_modify(|n| *n += 1);
        Self(count)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

#[derive(Default)]
struct Streaming {
    blocks: BTreeMap<usize, Event>,
    ended_calls: Vec<String>,
}

impl Streaming {
    fn follow(&mut self, out: &Out) {
        let blocks = &mut self.blocks;
        match out {
            Out::Event(Event::MessageStart | Event::RunEnd) => *self = Self::default(),
            Out::Entry(Entry { body: Body::Assistant(_), .. }) => blocks.clear(),
            Out::Event(Event::ToolEnd { id }) => self.ended_calls.push(id.clone()),
            Out::Event(event @ (Event::Text { index, .. } | Event::Thinking { index, .. } | Event::ToolCall { index, .. })) => {
                match (blocks.get_mut(index), event) {
                    (
                        Some(Event::Text { delta: all, .. } | Event::Thinking { delta: all, .. }),
                        Event::Text { delta, .. } | Event::Thinking { delta, .. },
                    ) => all.push_str(delta),
                    _ => {
                        blocks.insert(*index, event.clone());
                    }
                }
            }
            _ => {}
        }
    }

    fn replay(&self) -> Vec<Event> {
        let start = (!self.blocks.is_empty()).then_some(Event::MessageStart);
        let ended = self.ended_calls.iter().map(|id| Event::ToolEnd { id: id.clone() });
        start.into_iter().chain(self.blocks.values().cloned()).chain(ended).collect()
    }
}

struct Waiting<'a> {
    session: &'a Session,
    waiter: mpsc::UnboundedSender<String>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.session.waiters.lock().unwrap().retain(|w| !w.same_channel(&self.waiter));
    }
}

struct AwaitsShell<'a>(&'a Session);

impl<'a> AwaitsShell<'a> {
    fn new(session: &'a Session) -> Self {
        let mut commands = session.await_shell.lock().unwrap();
        *commands += 1;
        if *commands == 1 {
            session.emit(Out::NixShell(true));
        }
        Self(session)
    }
}

impl Drop for AwaitsShell<'_> {
    fn drop(&mut self) {
        let mut commands = self.0.await_shell.lock().unwrap();
        *commands -= 1;
        if *commands == 0 {
            self.0.emit(Out::NixShell(false));
        }
    }
}

pub struct Session {
    pub env: Arc<Env>,
    pub(crate) llm: Arc<dyn Llm>,
    system_prompt: OnceLock<SystemPrompt>,
    tools: Vec<(String, Arc<dyn Tool>)>,
    pub mcp: Servers,
    computer: Arc<Computer>,
    host_tools: Vec<String>,
    pub jobs: Jobs,
    pub(crate) state: Mutex<State>,
    streaming: Mutex<Streaming>,
    waiters: Mutex<Vec<mpsc::UnboundedSender<String>>>,
    shell_ready: watch::Sender<bool>,
    shell_failed: Mutex<Option<String>>,
    await_shell: Mutex<usize>,
    pub(crate) unloaded: AtomicBool,
    images: Mutex<HashMap<String, (String, String)>>,
    pub(crate) requested: watch::Sender<()>,
    pub(crate) may_leave_work: watch::Sender<usize>,
    prompts: watch::Sender<usize>,
    active: Mutex<std::time::Instant>,
    pub(crate) no_server_compaction: Mutex<HashSet<String>>,
    pub(crate) message_thread: MessageThread,
}

impl Session {
    pub(crate) fn new(
        dirs: &crate::config::Dirs,
        host: Arc<dyn Host>,
        llm: Arc<dyn Llm>,
        out: mpsc::UnboundedSender<(String, Out)>,
        thread: Thread,
    ) -> Arc<Self> {
        let cwd = std::path::PathBuf::from(&thread.cwd);
        let env = Arc::new(Env {
            thread_id: thread.id.clone(),
            cwd: cwd.clone(),
            dirs: dirs.clone(),
            host: host.clone(),
            out,
            shell_env: Default::default(),
        });
        let mut entries = thread.entries;
        if let Some(last) = entries.last() {
            let on_branch: HashSet<String> = branch(&entries, &last.id).into_iter().map(|e| e.id.clone()).collect();
            entries.retain(|e| on_branch.contains(&e.id));
        }
        let state = State {
            branch: entries,
            model: thread.model,
            effort: thread.effort,
            switches: thread.tools,
            steering: VecDeque::new(),
            follow_up: VecDeque::new(),
            run: None,
        };
        let nix = !cfg!(windows) && cwd.join("flake.nix").exists();
        let mcp = Servers::start(dirs, &cwd);
        let session = Arc::new_cyclic(|this: &Weak<Session>| {
            let mut tools: Vec<Arc<dyn Tool>> = vec![
                Arc::new(Read::new(env.clone())),
                Arc::new(Bash::new(this.clone())),
                Arc::new(Edit::new(env.clone())),
                Arc::new(Write::new(env.clone())),
                Arc::new(AsyncBash::new(this.clone())),
                Arc::new(AskUser::new(this.clone())),
                crate::codemode::tool(Arc::new(Scripts(this.clone()))),
            ];
            let host_tools = host.tools(&thread.id);
            let named = |tools: &[Arc<dyn Tool>]| -> Vec<String> { tools.iter().map(|t| t.spec().name).collect() };
            let host_names = named(&host_tools);
            tools.extend(host_tools);
            let computer = Arc::new(Computer::new(this.clone()));
            tools.push(computer.clone());
            let tools = named(&tools).into_iter().zip(tools).collect();
            Session {
                computer,
                host_tools: host_names,
                active: Mutex::new(std::time::Instant::now()),
                system_prompt: OnceLock::new(),
                env,
                llm,
                tools,
                mcp,
                jobs: Jobs::default(),
                state: Mutex::new(state),
                streaming: Mutex::default(),
                waiters: Mutex::default(),
                shell_ready: watch::channel(true).0,
                shell_failed: Mutex::default(),
                await_shell: Mutex::default(),
                unloaded: AtomicBool::new(false),
                images: Mutex::default(),
                requested: watch::channel(()).0,
                may_leave_work: watch::channel(0).0,
                prompts: watch::channel(0).0,
                no_server_compaction: Mutex::default(),
                message_thread: MessageThread::default(),
            }
        });
        tokio::spawn(crate::warm::keep(Arc::downgrade(&session), session.requested.subscribe()));
        if nix {
            session.capture_dev_shell();
        }
        session
    }

    fn capture_dev_shell(self: &Arc<Self>) {
        self.shell_ready.send_replace(false);
        let this = self.clone();
        tokio::spawn(async move {
            match nix_env(&this.env.cwd).await {
                Ok(env) => *this.env.shell_env.write().unwrap() = env,
                Err(e) => *this.shell_failed.lock().unwrap() = Some(e.to_string()),
            }
            this.shell_ready.send_replace(true);
        });
    }

    pub(crate) fn emit(&self, out: Out) {
        if !self.unloaded.load(Ordering::Relaxed) {
            *self.active.lock().unwrap() = std::time::Instant::now();
            // Held over the send, as `resend_stream` replays under it: a replay then goes out
            // between two deltas, never holding one that is also sent after it.
            let mut streaming = self.streaming.lock().unwrap();
            streaming.follow(&out);
            let _ = self.env.out.send((self.env.thread_id.clone(), out));
        }
    }

    pub(crate) fn idle_for(&self) -> Duration {
        self.active.lock().unwrap().elapsed()
    }

    pub(crate) fn is_host_tool(&self, name: &str) -> bool {
        self.host_tools.iter().any(|t| t == name)
    }

    pub(crate) fn warn(&self, message: String) {
        self.emit(Out::Event(Event::Warning { message }));
    }

    pub fn is_on(&self, name: &str) -> bool {
        self.state.lock().unwrap().switches.iter().any(|s| s == name)
    }

    fn specs(&self, scripts: bool) -> Vec<ToolSpec> {
        let switches = self.state.lock().unwrap().switches.clone();
        let on = |name: &str| !SWITCHED.contains(&name) || switches.iter().any(|s| s == name);
        let own = self.tools.iter().filter(|(name, _)| on(name) && (scripts || name != CODEMODE)).map(|(_, tool)| tool.spec());
        own.chain(self.mcp.tools().iter().map(|tool| tool.spec())).collect()
    }

    pub(crate) fn tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        match self.tools.iter().find(|(n, _)| n == name) {
            Some((_, tool)) => (!SWITCHED.contains(&name) || self.is_on(name)).then(|| tool.clone()),
            None => self.mcp.tools().into_iter().find(|tool| tool.spec().name == name),
        }
    }

    pub(crate) fn system_prompt(&self) -> &SystemPrompt {
        self.system_prompt.get_or_init(|| SystemPrompt::load(&self.env.dirs, &self.env.cwd))
    }

    /// The user writes a message to the thread: have at hand what its run would wait for.
    /// `switches` are the tool switches the message will come with.
    pub async fn prepare(&self, switches: &[String]) {
        *self.active.lock().unwrap() = std::time::Instant::now();
        for blob in blobs(&self.window()) {
            self.image(blob);
        }
        self.mcp.ready(switches.iter().any(|switch| switch == CODEMODE), SERVERS_WAIT).await;
        let sent_no_request_yet = self.system_prompt.get().is_none();
        if sent_no_request_yet {
            self.mcp.forget_failures();
        }
    }

    pub(crate) async fn servers_ready(&self) {
        self.mcp.ready(self.is_on(CODEMODE), SERVERS_WAIT).await;
    }

    pub(crate) fn scripted_servers(&self) -> &[(String, Option<String>)] {
        if self.is_on(CODEMODE) { self.mcp.scripted() } else { &[] }
    }

    pub(crate) fn unconnected_servers(&self) -> Vec<String> {
        self.mcp.unconnected(self.is_on(CODEMODE))
    }

    pub(crate) fn declared(&self) -> Vec<ToolSpec> {
        let scripts = self.is_on(CODEMODE);
        self.specs(true).into_iter().filter(|spec| !(scripts && spec.deferred)).collect()
    }

    pub(crate) async fn spawn(&self, command: &str, timeout: Option<Duration>, cancel: &CancellationToken) -> Result<Arc<Job>> {
        let ready = async {
            if !*self.shell_ready.borrow() {
                let _awaits = AwaitsShell::new(self);
                let _ = self.shell_ready.subscribe().wait_for(|ready| *ready).await;
            }
            crate::desktop::newer_than_ours().await
        };
        let desktop = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Command aborted"),
            desktop = ready => desktop,
        };
        if let Some(e) = self.shell_failed.lock().unwrap().take() {
            self.warn(format!("nix develop failed: {e}"));
        }
        self.jobs.spawn(&self.env, desktop.as_ref(), command, &self.env.cwd, timeout)
    }

    pub(crate) fn append(&self, state: &mut State, body: Body) -> Entry {
        self.append_at(state, body, crate::unix_ms())
    }

    fn append_at(&self, state: &mut State, body: Body, at: i64) -> Entry {
        let parent_id = state.branch.last().map(|e| e.id.clone());
        let entry = Entry { seq: 0, id: crate::short_id(16), parent_id, at, body };
        state.branch.push(entry.clone());
        self.emit(Out::Entry(entry.clone()));
        entry
    }

    /// Give the model a message. Returns once it has it: its run started, or the message is
    /// queued behind the run in progress. An error means it has nothing of it (the model
    /// isn't served, the thread runs and can't be edited), and why.
    pub async fn prompt(self: &Arc<Self>, mut prompt: Prompt) -> Result<()> {
        let _on_its_way = Counted::new(&self.prompts);
        *self.active.lock().unwrap() = std::time::Instant::now();
        let model = prompt.model.clone().or_else(|| self.state.lock().unwrap().model.clone()).ok_or_else(|| anyhow!("no model picked"))?;
        self.llm.model(&model).await?;
        let content = self.attach(&prompt.text, &mut prompt.images).await;
        let mut state = self.state.lock().unwrap();
        ensure!(!self.unloaded.load(Ordering::Relaxed), "the thread was unloaded");
        ensure!(prompt.edit.is_none() || state.run.is_none(), "the thread is running; stop it first");
        state.model = Some(model);
        state.effort = prompt.effort.or(state.effort.take());
        if let Some(tools) = prompt.tools {
            if !tools.iter().any(|tool| tool == COMPUTER) {
                let (computer, mcp) = (self.computer.clone(), self.mcp.clone());
                tokio::spawn(async move { computer.close_all(&mcp).await });
            }
            state.switches = tools;
        }
        if state.run.is_some() {
            let steer = prompt.mode == Some(PromptMode::Steer);
            let queue = if steer { &mut state.steering } else { &mut state.follow_up };
            queue.push_back(Queued::User { id: crate::short_id(16), text: prompt.text, images: prompt.images, content });
            self.emit_queue(&state);
            if steer {
                self.wake("a message came in");
            }
            return Ok(());
        }
        if let Some(edit) = &prompt.edit {
            let at = state.branch.iter().position(|e| e.id == *edit && matches!(e.body, Body::User { .. }));
            state.branch.truncate(at.ok_or_else(|| anyhow!("not a user message: {edit}"))?);
        }
        self.start(&mut state, Body::User { content });
        Ok(())
    }

    fn start(self: &Arc<Self>, state: &mut State, first: Body) {
        if let Some((end, at)) = end_of_dead_run(&state.branch) {
            self.append_at(state, Body::Assistant(end), at);
        }
        self.append(state, first);
        if self.unloaded.load(Ordering::Relaxed) {
            return;
        }
        let failed_before_the_message_came = self.shell_failed.lock().unwrap().take().is_some();
        if failed_before_the_message_came {
            self.capture_dev_shell();
        }
        let cancel = CancellationToken::new();
        state.run = Some(cancel.clone());
        self.emit(Out::Event(Event::RunStart));
        tokio::spawn(crate::run::run(self.clone(), cancel));
    }

    /// Tell the model something nobody typed: queued for the run in progress (after its
    /// current tool calls, or `WhenIdle` once it would stop), else it starts a run.
    pub fn notify(self: &Arc<Self>, notice: Notice, when: Notify) -> Result<()> {
        ensure!(self.state.lock().unwrap().model.is_some(), "the thread has no model yet");
        ensure!(self.deliver(notice, when), "the thread was unloaded");
        Ok(())
    }

    pub(crate) fn deliver(self: &Arc<Self>, notice: Notice, when: Notify) -> bool {
        let mut state = self.state.lock().unwrap();
        if self.unloaded.load(Ordering::Relaxed) {
            return false;
        }
        if state.run.is_none() {
            self.start(&mut state, Body::Notice(notice));
            return true;
        }
        let model_waits = !self.waiters.lock().unwrap().is_empty();
        if when == Notify::Asap || model_waits {
            let line = first_line(notice.text());
            state.steering.push_back(Queued::Notice(notice));
            self.wake(&line);
        } else {
            state.follow_up.push_back(Queued::Notice(notice));
        }
        true
    }

    /// The user's answers to an `ask_user` call (one list per question, the picked options
    /// and / or typed text), or `None` when they dismissed it: tell the model.
    pub fn answer(self: &Arc<Self>, ask: Ask, answers: Option<Vec<Vec<String>>>) -> Result<()> {
        let text = match &answers {
            Some(answers) => {
                let lines: Vec<String> = ask
                    .questions
                    .iter()
                    .enumerate()
                    .map(|(i, q)| {
                        let got: Vec<String> = answers.get(i).into_iter().flatten().map(|a| format!("  → {a}")).collect();
                        format!("- {}\n{}", q.text, if got.is_empty() { "  (no answer)".into() } else { got.join("\n") })
                    })
                    .collect();
                format!("The user answered ask {}:\n{}", ask.id, lines.join("\n"))
            }
            None => format!("The user dismissed ask {} without answering.", ask.id),
        };
        self.notify(Notice::Answer { text, ask_id: ask.id, questions: ask.questions, answers }, Notify::Asap)
    }

    /// The user stopped the run. The jobs the model waits on go with it: left running, the
    /// end of one would start a new run, and the user would have to stop that too.
    pub fn abort(&self) {
        if let Some(run) = &self.state.lock().unwrap().run {
            run.cancel();
        }
        self.jobs.kill(true);
        self.report_jobs();
    }

    /// Take the user's queued message `id` (`Event::Queue` names them) out of the queue,
    /// and give it back as they sent it: its text and attachments. `None` once it left the queue.
    pub fn take_queued(&self, id: &str) -> Option<(String, Vec<Attachment>)> {
        self.unqueue(|q_id, _| q_id == id)
    }

    /// Drop the first of the user's queued messages with `text`: how a client from before
    /// `Event::Queue`'s ids names one. False once it left the queue.
    pub fn cancel_queued(&self, text: &str) -> bool {
        self.unqueue(|_, q_text| q_text == text).is_some()
    }

    fn unqueue(&self, is: impl Fn(&str, &str) -> bool) -> Option<(String, Vec<Attachment>)> {
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        let is = |q: &Queued| matches!(q, Queued::User { id, text, .. } if is(id, text));
        let taken = [&mut state.steering, &mut state.follow_up].into_iter().find_map(|queue| queue.remove(queue.iter().position(is)?));
        let Some(Queued::User { text, images, .. }) = taken else { return None };
        self.emit_queue(state);
        Some((text, images))
    }

    /// Hand the user's queued follow-up `id` to the model as a steer: after its current tool
    /// calls, not once it would stop. False once it left the queue.
    pub fn steer_queued(&self, id: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        let is = |q: &Queued| matches!(q, Queued::User { id: q_id, .. } if q_id == id);
        let Some(at) = state.follow_up.iter().position(is) else { return state.steering.iter().any(is) };
        let queued = state.follow_up.remove(at).expect("position is in the queue");
        state.steering.push_back(queued);
        self.emit_queue(&state);
        self.wake("a message came in");
        true
    }

    /// Sends the queue of the run in progress again, for a client that opens the thread. An
    /// empty one too: a client may hold one it kept from before, whose last change it missed.
    /// Call it before reading the thread's entries, so that it doesn't wait on a long thread.
    pub fn resend_queue(&self) {
        let state = self.state.lock().unwrap();
        if state.run.is_some() {
            self.emit_queue(&state);
        }
    }

    /// Sends the reply streaming so far again, for a client that opens the thread: a
    /// `MessageStart`, then each of its blocks whole. While its tool calls run, a `ToolEnd` for
    /// each that is done. Call it after reading the thread's entries: a client takes a reply it
    /// lacked for the end of what streamed.
    pub fn resend_stream(&self) {
        let streaming = self.streaming.lock().unwrap();
        if !self.unloaded.load(Ordering::Relaxed) {
            for event in streaming.replay() {
                let _ = self.env.out.send((self.env.thread_id.clone(), Out::Event(event)));
            }
        }
    }

    pub(crate) fn emit_queue(&self, state: &State) {
        fn users(queue: &VecDeque<Queued>) -> impl Iterator<Item = (&String, &String)> {
            queue.iter().filter_map(|q| if let Queued::User { id, text, .. } = q { Some((id, text)) } else { None })
        }
        let texts = |queue| users(queue).map(|(_, text)| text.clone()).collect();
        let ids = users(&state.steering).chain(users(&state.follow_up)).map(|(id, _)| id.clone()).collect();
        self.emit(Out::Event(Event::Queue { steering: texts(&state.steering), follow_up: texts(&state.follow_up), ids }));
    }

    pub(crate) fn unload(self: &Arc<Self>) {
        self.end(false);
        let this = self.clone();
        tokio::spawn(async move { this.close().await });
    }

    pub(crate) fn end(&self, now: bool) {
        {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            self.unloaded.store(true, Ordering::Relaxed);
            if let Some(run) = &state.run {
                run.cancel();
            }
        }
        if now { self.jobs.kill_now() } else { self.jobs.kill(false) }
    }

    pub(crate) async fn close(&self) {
        self.mcp.close().await;
        self.computer.close_all(&self.mcp).await;
    }

    pub fn running(&self) -> bool {
        self.state.lock().unwrap().run.is_some()
    }

    /// Whether the session has to stay loaded: it has a run, jobs or a message on its way to
    /// the model.
    pub fn busy(&self) -> bool {
        *self.prompts.borrow() > 0 || self.state.lock().unwrap().run.is_some() || self.jobs.running() != (0, 0)
    }

    pub(crate) fn report_jobs(&self) {
        let (running, free) = self.jobs.running();
        self.emit(Out::Jobs { running, free });
    }

    fn wake(&self, why: &str) {
        for waiter in self.waiters.lock().unwrap().iter() {
            let _ = waiter.send(why.to_owned());
        }
    }

    pub(crate) async fn wait(&self, timeout: Duration, cancel: &CancellationToken) -> String {
        let (waiter, mut woken) = mpsc::unbounded_channel();
        self.waiters.lock().unwrap().push(waiter.clone());
        let _waiting = Waiting { session: self, waiter };
        let started = std::time::Instant::now();
        let waited = || crate::tools::shell::duration(started.elapsed().as_millis() as i64);
        let outcome = async {
            let mut may_leave_work = self.may_leave_work.subscribe();
            tokio::select! {
                _ = may_leave_work.wait_for(|n| *n == 0) => {}
                _ = woken.recv() => {}
            }
            let busy = !self.jobs.awaited().is_empty() || self.env.host.children_busy(&self.env.thread_id);
            let (now, later) = {
                let state = self.state.lock().unwrap();
                let line = |q: &Queued| match q {
                    Queued::Notice(n) => first_line(n.text()),
                    Queued::User { .. } => "a message came in".to_owned(),
                };
                let now: Vec<String> = state.steering.iter().map(line).collect();
                let later: Vec<String> = state.follow_up.iter().filter(|q| matches!(q, Queued::Notice(_))).map(line).collect();
                (now, later)
            };
            if !now.is_empty() || !later.is_empty() {
                let mut out = vec![];
                if !now.is_empty() {
                    out.push("Already queued for you (in full in the next message):".to_owned());
                    out.extend(now);
                }
                if !later.is_empty() {
                    out.push("Queued for when your turn ends (end it to get them):".to_owned());
                    out.extend(later);
                }
                return out.join("\n");
            }
            if !busy {
                return "Nothing to wait for: no jobs or sub-agents running that would wake you.".to_owned();
            }
            let why = woken.recv().await.unwrap_or_default();
            format!("Woke after {} on this (in full in the next message):\n{why}", waited())
        };
        tokio::select! {
            biased;
            text = outcome => text,
            _ = cancel.cancelled() => format!("wait stopped after {}", waited()),
            _ = tokio::time::sleep(timeout) => {
                let running: Vec<String> = self.jobs.awaited().iter().map(|j| j.describe(false)).collect();
                let still = if running.is_empty() { String::new() } else { format!(" Still running:\n{}", running.join("\n")) };
                format!("Nothing came in {}.{still}", waited())
            }
        }
    }

    async fn attach(&self, text: &str, attachments: &mut [Attachment]) -> Vec<Block> {
        if attachments.is_empty() {
            return vec![Block::text(text)];
        }
        let mut tokens: Vec<u32> = text.split("[image-").skip(1).filter_map(|rest| rest.split_once(']')?.0.parse().ok()).collect();
        tokens.sort_unstable();
        tokens.dedup();
        let dir = self.env.dirs.data.join("attachments");
        let (mut refs, mut notes, mut blocks) = (vec![], vec![], vec![]);
        for (i, attachment) in attachments.iter_mut().enumerate() {
            let n = attachment.n.or(tokens.get(i).copied()).unwrap_or(i as u32 + 1);
            if let Some(file) = &attachment.file {
                match save_file(&dir, file, &attachment.data).await {
                    Ok(path) => {
                        refs.push(link("file", n, &path));
                        attachment.file = Some(AttachedFile::Saved(path));
                        attachment.data.clear();
                    }
                    Err(e) => {
                        self.warn(format!("saving an attached file failed: {e:#}"));
                        notes.push(format!("[File omitted: file-{n} could not be saved.]"));
                    }
                }
                continue;
            }
            let Ok(bytes) = BASE64.decode(&attachment.data) else {
                notes.push("[Image omitted: it did not arrive whole.]".to_owned());
                continue;
            };
            let original = bytes.clone();
            let image = match tokio::task::spawn_blocking(move || images::process(&bytes)).await {
                Ok(Ok(image)) => image,
                Ok(Err(why)) => {
                    notes.push(why);
                    continue;
                }
                Err(e) => {
                    notes.push(format!("[Image omitted: {e}.]"));
                    continue;
                }
            };
            let blob = self.env.host.put_blob(&image.mime, &image.data);
            let ext = match attachment.mime_type.as_str() {
                "image/jpeg" => "jpg",
                "image/svg+xml" => "svg",
                other => other.rsplit('/').next().unwrap_or("bin"),
            };
            let path = dir.join(format!("{blob}.{ext}"));
            match std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &original)) {
                Ok(()) => refs.push(link("image", n, &path.to_string_lossy())),
                Err(e) => self.warn(format!("saving an attached image failed: {e}")),
            }
            notes.extend(image.notes);
            blocks.push(Block::image(image.mime, blob));
        }
        let paragraphs = [text.to_owned(), refs.join("\n"), notes.join("\n")];
        let text = paragraphs.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
        blocks.insert(0, Block::text(&text));
        blocks
    }

    pub(crate) fn image(&self, blob: &str) -> Option<(String, String)> {
        if let Some(image) = self.images.lock().unwrap().get(blob) {
            return Some(image.clone());
        }
        let (mime, bytes) = self.env.host.blob(blob)?;
        let image = (mime, BASE64.encode(bytes));
        self.images.lock().unwrap().insert(blob.to_owned(), image.clone());
        Some(image)
    }

    pub(crate) fn keep_images(&self, entries: &[Entry]) {
        let seen: HashSet<&str> = blobs(entries).collect();
        self.images.lock().unwrap().retain(|blob, _| seen.contains(blob.as_str()));
    }

    pub(crate) fn link_images(&self, content: &mut [Block]) {
        for block in content {
            let Block::Text { text, blobs } = block else { continue };
            for target in dirigent_protocol::images::image_targets(text) {
                let target = &text[target];
                if blobs.contains_key(target) {
                    continue;
                }
                if let Some((mime, bytes)) = linked_image(&self.env.cwd, target) {
                    blobs.insert(target.to_owned(), self.env.host.put_blob(mime, &bytes));
                }
            }
        }
    }

    pub(crate) fn stored(&self) -> BTreeMap<String, serde_json::Value> {
        let mut values = BTreeMap::new();
        for entry in &self.state.lock().unwrap().branch {
            let Body::Store { values: changed } = &entry.body else { continue };
            for (key, value) in changed {
                match value {
                    serde_json::Value::Null => values.remove(key),
                    value => values.insert(key.clone(), value.clone()),
                };
            }
        }
        values
    }
}

struct Scripts(Weak<Session>);

#[async_trait]
impl ScriptHost for Scripts {
    fn tools(&self) -> Vec<ToolSpec> {
        self.0.upgrade().map(|session| session.specs(false)).unwrap_or_default()
    }

    async fn call(&self, name: &str, input: serde_json::Value, call: &Call) -> ToolOutput {
        let Some(session) = self.0.upgrade() else { return ToolOutput::error("the thread was unloaded") };
        match session.tool(name).filter(|_| name != CODEMODE) {
            Some(tool) => session.call_tool(&tool, name, input, call).await,
            None => ToolOutput::error(format!("Tool {name} not found")),
        }
    }

    fn namespace(&self, name: &str) -> Option<Namespace> {
        self.0.upgrade()?.mcp.namespace(name)
    }

    async fn connect(&self, name: &str) -> Result<Option<(Namespace, Vec<ToolSpec>)>, String> {
        let session = self.0.upgrade().ok_or("the thread was unloaded")?;
        let Some(group) = session.mcp.connect(name, SERVERS_WAIT).await? else { return Ok(None) };
        let tools = session.mcp.tools().iter().map(|tool| tool.spec()).filter(|spec| spec.namespace.as_ref() == Some(&group)).collect();
        Ok(session.mcp.namespace(&group).map(|namespace| (namespace, tools)))
    }

    fn stored(&self) -> BTreeMap<String, serde_json::Value> {
        self.0.upgrade().map(|session| session.stored()).unwrap_or_default()
    }

    fn store(&self, values: BTreeMap<String, serde_json::Value>) {
        if let Some(session) = self.0.upgrade() {
            session.append(&mut session.state.lock().unwrap(), Body::Store { values });
        }
    }
}

fn blobs(entries: &[Entry]) -> impl Iterator<Item = &str> {
    let content = entries.iter().flat_map(|entry| match &entry.body {
        Body::User { content } | Body::ToolResult(ToolResult { content, .. }) => content.as_slice(),
        _ => &[],
    });
    content.filter_map(|block| if let Block::Image { blob, .. } = block { Some(blob.as_str()) } else { None })
}

fn link(kind: &str, n: u32, path: &str) -> String {
    let path = if path.contains([' ', '(', ')']) { format!("<{path}>") } else { path.to_owned() };
    format!("[{kind}-{n}]: {path}")
}

async fn save_file(attachments: &Path, file: &AttachedFile, data: &str) -> Result<String> {
    let name = match file {
        AttachedFile::Saved(path) => return Ok(path.clone()),
        AttachedFile::Named(name) => name,
    };
    let name = name.replace(char::is_whitespace, " ").replace(|c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c), "_");
    let dir = attachments.join(crate::short_id(16));
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join(name);
    tokio::fs::write(&path, BASE64.decode(data)?).await?;
    Ok(path.to_string_lossy().into_owned())
}

fn linked_image(cwd: &Path, target: &str) -> Option<(&'static str, Vec<u8>)> {
    if target.is_empty() || target.contains("://") || target.starts_with("blob:") || target.starts_with("data:") {
        return None;
    }
    let path = cwd.join(target);
    let mime = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => return None,
    };
    if std::fs::metadata(&path).ok()?.len() > MAX_KEPT_IMAGE {
        return None;
    }
    Some((mime, std::fs::read(&path).ok()?))
}

fn end_of_dead_run(branch: &[Entry]) -> Option<(Assistant, i64)> {
    let last = open_run(branch)?;
    let end = Assistant {
        content: vec![],
        model: last.model.clone(),
        provider: String::new(),
        api: last.api,
        effort: last.effort.clone(),
        usage: Usage::default(),
        stop: Stop::Error,
        error: Some(INTERRUPTED.to_owned()),
        duration_ms: 0,
    };
    Some((end, branch.last()?.at))
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("");
    match line.char_indices().nth(200) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_owned(),
    }
}

async fn nix_env(cwd: &Path) -> Result<HashMap<String, String>> {
    let out = tokio::process::Command::new("nix").arg("develop").arg(cwd).args(["--command", "env", "-0"]).current_dir(cwd).output().await;
    let out = match out {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("flake.nix found but nix is not on PATH"),
        out => out?,
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // nix exits 1 for every error: only its message tells a flake with no dev shell (nor default package) apart.
        // `'devShell` keeps a shellHook's own `nix build` of a missing attribute a warning.
        if stderr.contains("does not provide attribute 'devShell") {
            return Ok(HashMap::new());
        }
        bail!("{}", stderr.trim().lines().last().unwrap_or("it failed"));
    }
    let vars = out.stdout.split(|b| *b == 0).filter_map(|kv| {
        let kv = String::from_utf8_lossy(kv);
        let (key, value) = kv.split_once('=')?;
        (!key.is_empty()).then(|| (key.to_owned(), value.to_owned()))
    });
    Ok(vars.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Does, Script, Step, agent, call, prompt, session, session_with, text, thread};
    use dirigent_protocol::transcript::Api;
    use serde_json::json;

    fn stored(bodies: Vec<Body>) -> Vec<Entry> {
        let mut entries: Vec<Entry> = vec![];
        for (seq, body) in bodies.into_iter().enumerate() {
            let parent_id = entries.last().map(|e| e.id.clone());
            entries.push(Entry { seq: seq as u64, id: format!("e{seq}"), parent_id, at: 1000 * (seq as i64 + 1), body });
        }
        entries
    }

    fn said(text: &str) -> Body {
        Body::User { content: vec![Block::text(text)] }
    }

    fn replied(content: Vec<Block>, stop: Stop) -> Body {
        let usage = Usage { input: 100, output: 10, ..Usage::default() };
        let effort = Some("high".into());
        Body::Assistant(Assistant {
            content,
            model: "old".into(),
            provider: "test".into(),
            api: Api::Anthropic,
            effort,
            usage,
            stop,
            error: None,
            duration_ms: 0,
        })
    }

    fn answered(call_id: &str) -> Body {
        let content = vec![Block::text("ok")];
        Body::ToolResult(ToolResult { call_id: call_id.into(), tool: "bash".into(), content, is_error: false, duration_ms: 0 })
    }

    fn bash(id: &str) -> Block {
        call(id, "bash", json!({ "command": "sleep 600" }))
    }

    fn loaded(dir: &Path, entries: Vec<Entry>) -> (Arc<crate::testing::Memory>, Arc<Session>, Arc<Script>) {
        let script = Script::new(vec![Step::Say(vec![text("fresh")])]);
        let (host, agent) = agent(dir, script.clone(), vec![]);
        (host, agent.load(Thread { entries, ..thread(dir) }), script)
    }

    #[tokio::test]
    async fn a_run_that_died_is_ended_before_the_next_one_starts() {
        let script = call("c1", "codemode", json!({ "code": "store('k', 1)" }));
        let dead_bodies = || {
            let notice = Body::Notice(Notice::Info { text: "a job ended".into() });
            let store = Body::Store { values: [("k".to_owned(), json!(1))].into() };
            vec![said("go"), replied(vec![script.clone()], Stop::ToolUse), store, answered("c1"), notice, said("this way")]
        };
        let dead = stored(dead_bodies());
        let continued_by_an_older_agent = stored([&dead_bodies()[..], &[said("more"), replied(vec![text("done")], Stop::End)]].concat());
        let edit = Prompt { edit: Some("e6".into()), ..prompt("more, reworded") };
        let starts = [
            (&dead, Some(prompt("again")), "user: again"),
            (&dead, None, "notice: moved"),
            (&continued_by_an_older_agent, Some(edit), "user: more, reworded"),
        ];
        for (entries, prompted, first) in starts {
            let dir = tempfile::tempdir().unwrap();
            let (host, session, model) = loaded(dir.path(), entries.clone());
            match prompted {
                Some(prompted) => session.prompt(prompted).await.unwrap(),
                None => assert!(session.deliver(Notice::Info { text: "moved".into() }, Notify::Asap)),
            }
            host.settled(1).await;
            assert_eq!(host.transcript(), ["assistant: [The run was interrupted when Dirigent stopped]", first, "assistant: fresh"]);
            let (end, last_heard) = (&host.entries()[0], &entries[5]);
            assert_eq!((end.parent_id.as_deref(), end.at), (Some(last_heard.id.as_str()), last_heard.at));
            let Body::Assistant(end) = &end.body else { panic!("{end:?}") };
            assert_eq!((end.stop, end.model.as_str(), end.effort.as_deref()), (Stop::Error, "old", Some("high")));
            assert!(end.provider.is_empty() && end.usage == Usage::default(), "no request to count: {end:?}");
            let request = &model.requests.lock().unwrap()[0].0;
            assert!(request.contains("this way") && !request.contains("Dirigent stopped"), "{request}");
        }
    }

    #[tokio::test]
    async fn a_branch_that_ends_outside_a_run_starts_the_next_one_as_it_is() {
        let compaction = Body::Compaction {
            summary: "so far".into(),
            first_kept: "e1".into(),
            tokens_before: 0,
            model: "old".into(),
            usage: Usage::default(),
        };
        let ran = || vec![said("go"), replied(vec![bash("c1")], Stop::ToolUse), answered("c1")];
        let branches = [
            vec![said("go")],
            vec![said("go"), replied(vec![text("done")], Stop::End), said("next")],
            [ran(), vec![replied(vec![text("half"), bash("c2")], Stop::Aborted)]].concat(),
            [ran(), vec![replied(vec![bash("c2")], Stop::Error)]].concat(),
            [ran(), vec![Body::CompactionFailed { error: "Compaction failed: 529".into() }]].concat(),
            [ran(), vec![compaction]].concat(),
        ];
        for bodies in branches {
            let dir = tempfile::tempdir().unwrap();
            let (host, session, _) = loaded(dir.path(), stored(bodies));
            session.prompt(prompt("again")).await.unwrap();
            host.settled(1).await;
            assert_eq!(host.transcript(), ["user: again", "assistant: fresh"]);
        }
    }

    fn capturing(session: &Session) {
        session.shell_ready.send_replace(false);
    }

    fn captured(session: &Session) {
        *session.env.shell_env.write().unwrap() = [("FROM_THE_FLAKE".to_owned(), "yes".to_owned())].into();
        session.shell_ready.send_replace(true);
    }

    fn awaits_shell(outs: &[Out]) -> Vec<bool> {
        outs.iter().filter_map(|out| if let Out::NixShell(waits) = out { Some(*waits) } else { None }).collect()
    }

    #[tokio::test]
    async fn the_model_answers_before_the_dev_shell_is_there_and_its_commands_wait_for_it() {
        let print = "echo from the flake: $FROM_THE_FLAKE";
        let script = format!("return (await tools.bash({{ command: '{print}' }})).output");
        let commands = [
            ("bash", json!({ "command": print })),
            ("async_bash", json!({ "command": print, "timeout": 60 })),
            ("codemode", json!({ "code": script })),
        ];
        for (tool, input) in commands {
            let dir = tempfile::tempdir().unwrap();
            let steps = vec![Step::Say(vec![text("hi")]), Step::Say(vec![call("c1", tool, input)]), Step::Say(vec![text("done")])];
            let (host, session) = session(dir.path(), Script::new(steps));
            capturing(&session);
            session.prompt(prompt("hello")).await.unwrap();
            host.settled(1).await;
            assert_eq!(host.transcript(), ["user: hello", "assistant: hi"]);
            assert!(awaits_shell(&host.outs.lock().unwrap()).is_empty(), "nothing waits for the shell yet");

            let tools = Some(vec!["async_bash".into(), CODEMODE.into()]);
            session.prompt(Prompt { tools, ..prompt("go") }).await.unwrap();
            host.until(|outs| awaits_shell(outs) == [true]).await;
            session.prompt(Prompt { mode: Some(PromptMode::Steer), ..prompt("this way") }).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(host.transcript().len(), 4, "{tool} did not wait: {:#?}", host.transcript());
            captured(&session);
            host.settled(2).await;
            let transcript = host.transcript();
            assert!(transcript[4].contains("from the flake: yes"), "{transcript:#?}");
            assert_eq!(transcript[5..], ["user: this way", "assistant: done"]);
            assert_eq!(awaits_shell(&host.outs.lock().unwrap()), [true, false]);
        }
    }

    #[tokio::test]
    async fn a_dev_shell_that_fails_is_tried_again_with_the_message_and_told_of_with_a_command() {
        if std::process::Command::new("nix").arg("--version").output().is_err() {
            return;
        }
        for repaired in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let flake = |text: &str| std::fs::write(dir.path().join("flake.nix"), text).unwrap();
            flake("half a fla");
            let echo = |id: &str| call(id, "bash", json!({ "command": "echo ran" }));
            let steps = vec![Step::Say(vec![text("hi")]), Step::Say(vec![echo("c1"), echo("c2")]), Step::Say(vec![text("done")])];
            let (host, session) = session(dir.path(), Script::new(steps));
            session.shell_ready.subscribe().wait_for(|ready| *ready).await.unwrap();
            if repaired {
                flake("{ outputs = { self }: { lib.x = 1; }; }");
            }
            let warnings = || host.outs.lock().unwrap().iter().filter(|out| matches!(out, Out::Event(Event::Warning { .. }))).count();
            session.prompt(prompt("hello")).await.unwrap();
            host.settled(1).await;
            assert_eq!(warnings(), 0, "no command went without it yet");
            session.prompt(prompt("go")).await.unwrap();
            host.settled(2).await;
            assert_eq!(warnings(), usize::from(!repaired));
            assert_eq!(host.transcript()[4..6], ["result: ran\n", "result: ran\n"]);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_prepared_thread_has_its_servers_and_reads_its_instructions_only_with_the_message() {
        use crate::mcp::tests::{STDIO_SERVER, sh};
        let dir = tempfile::tempdir().unwrap();
        let dirs = crate::config::Dirs { config: dir.path().join("config"), data: dir.path().join("data") };
        crate::config::Config::update(&dirs, |config| {
            config.mcp.insert("files".into(), sh(STDIO_SERVER));
            config.mcp.insert("late".into(), sh(&format!("test -e up || exit 3; {STDIO_SERVER}")));
            Ok(())
        })
        .unwrap();
        let script = Script::new(vec![Step::Say(vec![text("done")])]);
        let (host, session) = session(dir.path(), script.clone());
        session.prepare(&[CODEMODE.to_owned()]).await;
        assert!(session.mcp.tools().is_empty(), "with codemode a server connects when a script names it");
        session.prepare(&[]).await;
        assert!(!session.mcp.tools().is_empty());
        assert!(host.outs.lock().unwrap().is_empty() && !session.busy(), "nothing shows");
        std::fs::write(dir.path().join("AGENTS.md"), "Written while the user typed.").unwrap();
        std::fs::write(dir.path().join("up"), "").unwrap();
        session.prompt(prompt("go")).await.unwrap();
        host.settled(1).await;
        let (_, system, tools) = &script.requests.lock().unwrap()[0];
        assert!(system.contains("Written while the user typed."));
        assert!(tools.iter().any(|tool| tool == "mcp__late__echo"), "a server that came up meanwhile is missing: {tools:?}");
    }

    #[tokio::test]
    async fn a_command_that_waits_for_the_dev_shell_ends_with_its_run_or_its_session() {
        for unload in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let touch = |id: &str, file: &str| call(id, "bash", json!({ "command": format!("touch {file}") }));
            let script = Script::new(vec![Step::Say(vec![touch("c1", "one"), touch("c2", "two")])]);
            let (host, session) = session(dir.path(), script);
            capturing(&session);
            session.prompt(prompt("go")).await.unwrap();
            host.until(|outs| awaits_shell(outs) == [true]).await;
            if unload {
                session.unload();
            } else {
                session.abort();
                host.settled(1).await;
                assert_eq!(host.transcript()[2..], ["result!: Command aborted", "result!: Command aborted", "assistant: [aborted]"]);
                assert_eq!(awaits_shell(&host.outs.lock().unwrap()), [true, false]);
            }
            captured(&session);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!dir.path().join("one").exists() && !dir.path().join("two").exists());
        }
    }

    #[tokio::test]
    async fn a_wait_beside_a_command_that_waits_for_the_dev_shell_is_for_that_command() {
        let command = call("c1", "async_bash", json!({ "command": "sleep 2.5; echo late", "timeout": 60 }));
        let wait = call("c2", "async_bash", json!({ "action": "wait" }));
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![Step::Say(vec![command, wait]), Step::Say(vec![text("done")])]);
        let (host, session) = session(dir.path(), script);
        capturing(&session);
        session.prompt(prompt("go")).await.unwrap();
        host.until(|outs| awaits_shell(outs) == [true]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        captured(&session);
        host.settled(1).await;
        assert!(host.transcript()[3].starts_with("result: Woke after "), "{:#?}", host.transcript());
    }

    #[tokio::test]
    async fn a_message_ends_a_wait_while_a_call_beside_it_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let slow = Does("slow", || async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            ToolOutput::text("ok")
        });
        let wait = call("c2", "async_bash", json!({"action": "wait", "timeout": 1}));
        let script = Script::new(vec![Step::Say(vec![call("c1", "slow", json!({})), wait]), Step::Say(vec![text("done")])]);
        let (host, session) = session_with(dir.path(), script, vec![Arc::new(slow)]);
        session.prompt(prompt("go")).await.unwrap();
        host.until(|outs| outs.contains(&Out::Event(Event::ToolStart { id: "c2".into() }))).await;
        session.prompt(Prompt { mode: Some(PromptMode::Steer), ..prompt("this way") }).await.unwrap();
        host.settled(1).await;
        let said = "result: Already queued for you (in full in the next message):\na message came in";
        assert_eq!(host.transcript()[2..], ["result: ok", said, "user: this way", "assistant: done"]);
    }

    #[tokio::test]
    async fn a_wait_is_not_held_by_the_hosts_calls_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let hang = Does("hang", std::future::pending::<ToolOutput>);
        let (_, session) = session_with(dir.path(), Script::new(vec![]), vec![Arc::new(hang)]);
        let calling = tokio::spawn({
            let session = session.clone();
            let call = Call { id: "c".into(), cancel: CancellationToken::new(), script: true };
            async move { session.call_tool(&session.tool("hang").unwrap(), "hang", json!({}), &call).await }
        });
        session.may_leave_work.subscribe().wait_for(|n| *n == 1).await.unwrap();
        let (soon, late) = (Duration::from_millis(50), Duration::from_secs(60));
        let end = |timeout, cancel: CancellationToken| {
            let session = session.clone();
            async move { tokio::time::timeout(Duration::from_secs(5), session.wait(timeout, &cancel)).await.expect("the wait hangs") }
        };
        assert!(end(soon, CancellationToken::new()).await.starts_with("Nothing came in "));
        let stopped = CancellationToken::new();
        stopped.cancel();
        assert!(end(late, stopped).await.starts_with("wait stopped after "));
        assert!(tokio::time::timeout(soon, session.wait(late, &CancellationToken::new())).await.is_err());
        assert!(session.waiters.lock().unwrap().is_empty());
        calling.abort();
        let _ = calling.await;
        assert_eq!(end(late, CancellationToken::new()).await, "Nothing to wait for: no jobs or sub-agents running that would wake you.");
    }

    #[tokio::test]
    async fn a_flake_without_a_dev_shell_gives_no_environment_and_no_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("flake.nix"), "{ outputs = { self }: { lib.x = 1; }; }").unwrap();
        match nix_env(dir.path()).await {
            Err(e) if e.to_string().contains("nix is not on PATH") => {}
            got => assert!(got.unwrap().is_empty()),
        }
    }

    #[tokio::test]
    async fn nothing_starts_in_a_session_that_was_unloaded() {
        let dir = tempfile::tempdir().unwrap();
        let (host, session) = session(dir.path(), Script::new(vec![]));
        session.unload();
        assert!(!session.deliver(Notice::Info { text: "late".into() }, Notify::Asap));
        assert_eq!(session.prompt(prompt("go")).await.unwrap_err().to_string(), "the thread was unloaded");
        assert!(!session.busy() && host.outs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_compaction_forgets_the_images_it_summarized() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/agent.toml"), "[compaction]\nreserve = 50\nkeep_recent = 1\n").unwrap();
        let steps = vec![
            Step::Say(vec![call("c1", "bash", json!({ "command": "echo out" }))]),
            Step::Say(vec![text("a picture was shown")]),
            Step::Say(vec![text("done")]),
        ];
        let script = Script::with_window(steps, 150);
        let (host, session) = session(dir.path(), script.clone());
        let mut png = std::io::Cursor::new(vec![]);
        image::DynamicImage::new_rgb8(2, 2).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let image = Attachment { mime_type: "image/png".into(), data: BASE64.encode(png.into_inner()), n: None, file: None };
        session.prompt(Prompt { images: vec![image], ..prompt("look") }).await.unwrap();
        host.settled(1).await;
        let requests = script.requests.lock().unwrap();
        assert!(requests[0].0.contains("Image {") && !requests[2].0.contains("Image {"), "{requests:#?}");
        assert!(session.images.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_attached_file_is_saved_under_its_name_and_the_model_gets_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let (host, session) = session(dir.path(), Script::new(vec![Step::Say(vec![text("read")])]));
        let file = |n, data: &[u8], file| Attachment { mime_type: "x/y".into(), data: BASE64.encode(data), n: Some(n), file: Some(file) };
        let images = vec![
            file(1, b"hi", AttachedFile::Named("my:\u{3000}../notes.txt".into())),
            file(2, b"", AttachedFile::Saved("/d/b.pdf".into())),
            file(3, b"", AttachedFile::Named("..".into())),
        ];
        session.prompt(Prompt { images, ..prompt("[file-1] [file-2] [file-3]") }).await.unwrap();
        host.settled(1).await;
        let transcript = host.transcript();
        let (sent, refs) = transcript[0].split_once("\n\n").unwrap();
        assert_eq!(sent, "user: [file-1] [file-2] [file-3]");
        let saved = refs.strip_prefix("[file-1]: <").and_then(|rest| rest.split_once(">\n")).unwrap();
        assert_eq!(saved.1, "[file-2]: /d/b.pdf\n\n[File omitted: file-3 could not be saved.]");
        let path = Path::new(saved.0);
        assert_eq!(path.file_name().unwrap(), "my_ .._notes.txt");
        assert!(path.starts_with(session.env.dirs.data.join("attachments")));
        assert_eq!(std::fs::read(path).unwrap(), b"hi");
    }
}
