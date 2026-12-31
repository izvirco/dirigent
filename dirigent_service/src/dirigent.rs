use crate::Service;
use crate::remote::{self, NoReply, Remote};
use crate::server::Conn;
use crate::storage::{Awaited, RemoteChild};
use crate::vcs;
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use dirigent_agent::tool::{Call, Tool, ToolOutput, ToolSpec};
use dirigent_protocol::transcript::{Body, Entry, Stop, branch, text_of};
use dirigent_protocol::{
    ClientMessage, FirstPrompt, HostInfo, ModelInfo, Notify, Project, PromptMode, Report, SearchHit, ServerMessage, ThreadSummary, Vcs,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

const LOCAL: &str = "local";
const LINK: &str = "dirigent://thread/";

static OWNERS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn owner(thread_id: &str) -> Option<String> {
    OWNERS.lock().unwrap().as_ref()?.get(thread_id).cloned()
}

fn learn(thread_id: &str, host: Option<&str>) {
    let mut owners = OWNERS.lock().unwrap();
    let owners = owners.get_or_insert_default();
    match host {
        Some(host) => owners.insert(thread_id.to_owned(), host.to_owned()),
        None => owners.remove(thread_id),
    };
}

pub struct Dirigent {
    svc: Weak<Service>,
    thread_id: String,
}

impl Dirigent {
    pub fn new(svc: Weak<Service>, thread_id: &str) -> Self {
        Self { svc, thread_id: thread_id.to_owned() }
    }
}

#[derive(Deserialize)]
struct Input {
    action: String,
    thread_id: Option<String>,
    task: Option<String>,
    host: Option<String>,
    project: Option<String>,
    report: Option<Report>,
    notify: Option<Notify>,
    text: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    workspace: Option<bool>,
    base: Option<String>,
    query: Option<String>,
    limit: Option<u64>,
    full: Option<bool>,
    archived: Option<bool>,
    snoozed: Option<bool>,
    pinned: Option<bool>,
    name: Option<String>,
}

#[async_trait]
impl Tool for Dirigent {
    fn spec(&self) -> ToolSpec {
        let string = |description: &str| json!({ "type": "string", "description": description });
        let boolean = |description: &str| json!({ "type": "boolean", "description": description });
        ToolSpec {
            snippet: Some("Spawn sub-agents, start threads, manage other threads, or add projects, when the user asks".into()),
            ..ToolSpec::new(
                "dirigent",
                "Work with dirigent threads and projects when the user asks you to: spawn sub-agents, start a top-level thread \
                 (`new`), find, read, message and manage other threads, or add a project.",
                json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["spawn", "new", "send", "read", "status", "list", "search", "projects", "models", "add_project", "archive", "snooze", "pin", "abort", "open"],
                            "description": "spawn: a sub-agent called `name` for `task`, here or on another `host`. \
                                new: a top-level thread for the user (not a sub-agent) called `name` for `task`, in any project on any host. \
                                send: message `thread_id` with `text`. \
                                read: a thread's final reply (`full`: the whole conversation). \
                                status: you (your model and effort) and your sub-agents, or one `thread_id`. \
                                list: the latest top-level threads on every host. \
                                search: threads on every host whose name or messages contain `query`. \
                                projects: every host's projects. \
                                models: every host's models, with the reasoning efforts each takes, if any. \
                                add_project: make the directory a project in dirigent. \
                                archive / snooze / pin / abort / open (in the user's desktop): act on `thread_id`. \
                                archive without `thread_id`: your own thread, once you are done, and its workspace is deleted. Only \
                                when the user asked for that and everything worked, as your last call.",
                        },
                        "thread_id": string("A thread id, or its dirigent://thread/<id> link."),
                        "task": string("spawn / new: the thread's full prompt. A `new` thread knows nothing of you or this conversation: make it self-contained."),
                        "host": string("spawn / new / add_project: a host name from `projects` (default \"local\", the host you run on; `projects` says what else it is called). A sub-agent on another host sees that host's checkout of the project, not your files: push the commits it needs and pass a commit id as `base` (a commit id resolves in git and jj alike, a branch name doesn't after a fetch); it returns its work as pushed commits or in its reply."),
                        "project": string("new, or spawn on another host: a project id or path on that host (default: your project; on another host, the one with the same git origin). add_project: the directory's path there, absolute or under `~/`."),
                        "report": {
                            "type": "string",
                            "enum": ["reply", "done"],
                            "description": "spawn: what you are told when it finishes: \"reply\" (default) its final reply, \"done\" only that it finished (use `read` for the replies you need; keeps many sub-agents' replies out of your context).",
                        },
                        "notify": {
                            "type": "string",
                            "enum": ["asap", "when_idle"],
                            "description": "When the result reaches you: \"asap\" (default) after your current tool calls, \"when_idle\" once your turn has ended.",
                        },
                        "text": string("send: the message."),
                        "model": string("spawn / new: a model's id, from `models`; default: your own model."),
                        "effort": string("spawn / new: a reasoning effort the model takes, from `models`; default: your own, or the model's default if it doesn't take yours."),
                        "workspace": boolean("spawn / new: give it its own git worktree / jj workspace (from `base`, default HEAD) instead of your directory (spawn) or the project's (new). Use it when it edits files while others work in the same checkout. On by default for a spawn on another host in a repo."),
                        "base": { "type": "string" },
                        "query": { "type": "string" },
                        "limit": { "type": "number" },
                        "full": { "type": "boolean" },
                        "archived": boolean("archive: false to unarchive."),
                        "snoozed": boolean("snooze: false to wake."),
                        "pinned": boolean("pin: false to unpin."),
                        "name": string("spawn / new (required): the thread's name, a few words on what it is for."),
                    },
                    "required": ["action"],
                }),
            )
        }
    }

    async fn call(&self, input: Value, _call: &Call) -> Result<ToolOutput> {
        let p: Input = serde_json::from_value(input)?;
        let svc = self.svc.upgrade().ok_or_else(|| anyhow!("the service is shutting down"))?;
        let mut d = Hosts::new(svc, &self.thread_id);
        let need = |value: &Option<String>, what: &str| -> Result<String> {
            value.clone().filter(|v| !v.is_empty()).ok_or_else(|| anyhow!("`{what}` is required for {}", p.action))
        };
        let text = match p.action.as_str() {
            "spawn" => {
                let name = need(&p.name, "name")?;
                let task = need(&p.task, "task")?;
                let host = match p.host.as_deref().filter(|h| *h != LOCAL) {
                    None => d.this.clone(),
                    Some(host) => d.host(host).await?,
                };
                let (id, on) = if host.name == LOCAL {
                    (d.spawn(&p, &name, &task).await?, String::new())
                } else {
                    let spawned = d.spawn_remote(&p, &host, &name, &task).await?;
                    let place = if spawned.workspace { ", in a workspace of its own" } else { "" };
                    (spawned.thread_id, format!(" It runs on {}{place}.", host.name))
                };
                let what = if p.report == Some(Report::Done) { "that it finished" } else { "its reply" };
                let when = if p.notify == Some(Notify::WhenIdle) { " (once your turn has ended)" } else { "" };
                // MUST KILL: type: the desktop parses this reply's "Spawned sub-agent thread " prefix; return the id as structured output
                format!(
                    "Spawned sub-agent thread {id}.{on} You will get a message with {what} when it finishes{when}; use status / read \
                     to look in on it, send to steer it. Put {} in your reply so the user can open it.",
                    link(&id, Some(&name))
                )
            }
            "new" => {
                let f = d.create(&p, &need(&p.name, "name")?, &need(&p.task, "task")?).await?;
                let path = f.project.as_ref().map_or("?", |p| p.path.as_str());
                format!(
                    "Started {} on {} in {path}. It is the user's now: you won't hear from it. Put that link in your reply so the \
                     user can open it.",
                    f.link(),
                    f.on
                )
            }
            "send" => {
                let f = d.send(&need(&p.thread_id, "thread_id")?, &need(&p.text, "text")?).await?;
                format!("Sent to {}.", f.link())
            }
            "read" => {
                let full = p.full.unwrap_or(false);
                let (f, reply, transcript) = d.read(&need(&p.thread_id, "thread_id")?).await?;
                let body = match full {
                    true if transcript.is_empty() => "(empty)".to_owned(),
                    true => transcript,
                    false => reply.unwrap_or_else(|| "(no final reply yet)".into()),
                };
                format!("{}\n\n{body}", f.describe())
            }
            "status" => match &p.thread_id {
                Some(id) => d.locate(id).await?.describe(),
                None => {
                    let local = d.this.clone();
                    let mut kids: Vec<ThreadSummary> =
                        d.threads(&local).await?.into_iter().filter(|t| t.parent_id.as_deref() == Some(&self.thread_id)).collect();
                    kids.sort_by(|a, b| {
                        (a.prompted_at.unwrap_or(a.created_at), a.created_at, &a.id).cmp(&(
                            b.prompted_at.unwrap_or(b.created_at),
                            b.created_at,
                            &b.id,
                        ))
                    });
                    let mut lines = vec![];
                    for kid in kids {
                        lines.push(d.found(&local, kid, None).await.describe());
                    }
                    let remote = d.svc.storage.lock().unwrap().remote_children(&self.thread_id)?;
                    for kid in remote {
                        lines.push(d.remote_kid(&kid).await);
                    }
                    let kids = if lines.is_empty() { "No sub-agents.".to_owned() } else { format!("Sub-agents:\n{}", lines.join("\n")) };
                    let me = d.me().await?;
                    format!("You:\n{}\n{kids}", d.found(&local, me, None).await.describe())
                }
            },
            "list" => listing(d.list(p.limit.unwrap_or(20) as usize).await?, "No threads."),
            "search" => listing(d.search(&need(&p.query, "query")?, p.limit.unwrap_or(10) as usize).await?, "No thread matches."),
            what @ ("projects" | "models") => {
                let origin = |p: &Project| p.origin.as_ref().map(|o| format!(" ({o})")).unwrap_or_default();
                let project = |p: Project| format!("  - {}{} id={}", p.path, origin(&p), p.id);
                let efforts =
                    |m: &ModelInfo| if m.efforts.is_empty() { String::new() } else { format!(" efforts={}", m.efforts.join(",")) };
                let model = |m: ModelInfo| format!("  - {}{}", m.id, efforts(&m));
                let mut lines = vec![];
                for host in d.hosts().await {
                    let listed: Result<Vec<String>> = match what {
                        "models" => d.models(&host).await.map(|models| models.into_iter().map(model).collect()),
                        _ => d.projects(&host).await.map(|projects| projects.into_iter().map(project).collect()),
                    };
                    lines.push(match listed {
                        Err(e) => format!("{}: not reached ({e:#})", d.names(&host)),
                        Ok(listed) if listed.is_empty() => format!("{}:\n  (no {what})", d.names(&host)),
                        Ok(listed) => format!("{}:\n{}", d.names(&host), listed.join("\n")),
                    });
                }
                lines.extend(d.unlisted().map(|why| format!("hosts.toml: not read ({why})")));
                lines.join("\n")
            }
            "add_project" => {
                let host = d.host(p.host.as_deref().unwrap_or(LOCAL)).await?;
                let project = d.add_project(&host, &need(&p.project, "project")?).await?;
                format!(
                    "{} is a project on {} (id={}): on the user's Projects page, not pinned to their sidebar. `new` starts threads in it.",
                    project.path,
                    d.names(&host),
                    project.id
                )
            }
            "archive" if p.thread_id.as_deref().is_none_or(|id| bare(id) == self.thread_id) => {
                d.archive_myself(p.archived.unwrap_or(true)).await?.to_owned()
            }
            action @ ("archive" | "snooze" | "pin" | "abort" | "open") => {
                let f = d.locate(&need(&p.thread_id, "thread_id")?).await?;
                let thread_id = f.thread.id.clone();
                let (done, request): (&str, Box<dyn FnOnce(u64) -> ClientMessage + Send>) = match action {
                    "archive" => {
                        let archived = p.archived.unwrap_or(true);
                        (
                            if archived { "Archived" } else { "Unarchived" },
                            Box::new(move |id| ClientMessage::ArchiveThread { id, thread_id, archived }),
                        )
                    }
                    "snooze" => {
                        let snoozed = p.snoozed.unwrap_or(true);
                        (
                            if snoozed { "Snoozed" } else { "Woke" },
                            Box::new(move |id| ClientMessage::SnoozeThread { id, thread_id, snoozed, until: None }),
                        )
                    }
                    "pin" => {
                        let pinned = p.pinned.unwrap_or(true);
                        (if pinned { "Pinned" } else { "Unpinned" }, Box::new(move |id| ClientMessage::PinThread { id, thread_id, pinned }))
                    }
                    "abort" => ("Aborted", Box::new(move |id| ClientMessage::Abort { id, thread_id })),
                    _ => ("open", Box::new(move |id| ClientMessage::FocusThread { id, thread_id })),
                };
                d.request(&f.host, request).await?;
                match done {
                    "open" => format!(
                        "Asked the desktops connected to {0} to open {1} (a desktop that doesn't connect to {0} won't).",
                        f.on,
                        f.link()
                    ),
                    done => format!("{done} {}.", f.link()),
                }
            }
            other => bail!("unknown action \"{other}\""),
        };
        Ok(ToolOutput::text(text))
    }
}

fn listing((found, failed): (Vec<Found>, Vec<String>), none: &str) -> String {
    let mut out = if found.is_empty() { none.to_owned() } else { found.iter().map(Found::describe).collect::<Vec<_>>().join("\n") };
    if !failed.is_empty() {
        out.push_str(&format!("\nNot reached: {}", failed.join("; ")));
    }
    out
}

fn pick_model(p: &Input, me: &ThreadSummary, host: &str, served: &[ModelInfo]) -> Result<(String, Option<String>)> {
    let id = p.model.as_ref().or(me.model.as_ref()).ok_or_else(|| anyhow!("no model: pass `model`"))?;
    let Some(model) = served.iter().find(|m| m.id == *id) else {
        bail!("{host} doesn't serve {id}; it has: {}", served.iter().map(|m| m.id.as_str()).collect::<Vec<_>>().join(", "));
    };
    let effort = p.effort.as_ref().or(me.effort.as_ref()).filter(|e| model.efforts.contains(e));
    if let Some(asked) = p.effort.as_ref().filter(|_| effort.is_none()) {
        bail!("{id} doesn't take the effort {asked}: leave it out, or pass one of [{}]", model.efforts.join(", "));
    }
    Ok((id.clone(), effort.cloned()))
}

struct Found {
    host: HostInfo,
    on: String,
    thread: ThreadSummary,
    project: Option<Project>,
    snippet: Option<String>,
}

impl Found {
    fn link(&self) -> String {
        link(&self.thread.id, self.thread.name.as_deref())
    }

    fn describe(&self) -> String {
        let (t, now) = (&self.thread, crate::now());
        let status = match t.running_since {
            Some(since) => format!("working {}", ago(now - since)),
            None if !t.asks.is_empty() => "asking the user".into(),
            None if t.archived => "archived".into(),
            None if t.snoozed => "snoozed".into(),
            None => "done".into(),
        };
        let count = |n: u32, what: &str| if n > 0 { format!(", {n} job{} {what}", if n == 1 { "" } else { "s" }) } else { String::new() };
        let jobs = count(t.jobs, "running") + &count(t.free_jobs, "left running");
        let parent = t.parent_id.as_ref().map(|p| format!(" parent={p}")).unwrap_or_default();
        let project = self.project.as_ref().map_or(" project=(removed)".to_owned(), |p| format!(" project={}", p.path));
        let cwd = if self.project.as_ref().is_some_and(|p| p.path == t.cwd) { String::new() } else { format!(" cwd={}", t.cwd) };
        let effort = t.effort.as_ref().map(|e| format!(" effort={e}")).unwrap_or_default();
        let snippet = self.snippet.as_ref().map(|s| format!("\n    …{s}…")).unwrap_or_default();
        format!(
            "- {} [{status}{jobs}] host={}{project}{cwd} model={}{effort}{parent} updated {} ago{snippet}",
            self.link(),
            self.on,
            t.model.as_deref().unwrap_or("?"),
            ago(now - t.updated_at)
        )
    }
}

fn bare(id: &str) -> &str {
    id.trim().strip_prefix(LINK).unwrap_or(id.trim())
}

fn link(id: &str, name: Option<&str>) -> String {
    format!("[{}]({LINK}{id})", name.unwrap_or("untitled").replace(['[', ']'], ""))
}

fn ago(ms: i64) -> String {
    match (ms.max(0) as f64 / 1000.).round() as i64 {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

struct RemoteSpawn {
    thread_id: String,
    workspace: bool,
}

#[derive(Default)]
struct Listed {
    hosts: Vec<HostInfo>,
    own_names: Vec<String>,
    error: Option<String>,
}

struct Hosts {
    svc: Arc<Service>,
    me: String,
    this: HostInfo,
    hosts: Option<Listed>,
    remotes: HashMap<String, Arc<Remote>>,
    projects: HashMap<String, Vec<Project>>,
    next: u64,
}

impl Hosts {
    fn new(svc: Arc<Service>, me: &str) -> Self {
        let this = HostInfo { name: LOCAL.into(), url: String::new(), bearer: None, error: None };
        Self { svc, me: me.to_owned(), this, hosts: None, remotes: HashMap::new(), projects: HashMap::new(), next: 0 }
    }

    async fn request(&mut self, host: &HostInfo, request: impl FnOnce(u64) -> ClientMessage) -> Result<ServerMessage> {
        match self.any_reply(host, request).await? {
            ServerMessage::Error { message, .. } => bail!("{message}"),
            reply => Ok(reply),
        }
    }

    async fn any_reply(&mut self, host: &HostInfo, request: impl FnOnce(u64) -> ClientMessage) -> Result<ServerMessage> {
        self.next += 1;
        let id = self.next;
        if host.name == LOCAL {
            Ok(self.local(request(id)).await)
        } else {
            self.remote(host).await?.request(request(id), id).await.with_context(|| host.name.clone())
        }
    }

    async fn local(&self, request: ClientMessage) -> ServerMessage {
        let svc = self.svc.clone();
        let detached = tokio::spawn(async move {
            let out = tokio::sync::mpsc::unbounded_channel().0;
            let conn = Conn { id: u64::MAX, out, reading: Default::default(), open: Default::default() };
            svc.handle(request, &conn).await
        });
        detached.await.unwrap_or_else(|e| ServerMessage::Error { reply_to: None, message: format!("the request was not finished: {e}") })
    }

    async fn remote(&mut self, host: &HostInfo) -> Result<Arc<Remote>> {
        if let Some(remote) = self.remotes.get(&host.name) {
            return Ok(remote.clone());
        }
        let remote = match Remote::connect(host).await {
            Ok(remote) => remote,
            Err(e) => {
                self.hosts = None;
                let fresh = self.hosts().await.into_iter().find(|h| h.name == host.name);
                match fresh.filter(|f| f.error.is_none() && (f.url != host.url || f.bearer != host.bearer)) {
                    Some(fresh) => Remote::connect(&fresh).await?,
                    None => return Err(e),
                }
            }
        };
        let remote = Arc::new(remote);
        self.remotes.insert(host.name.clone(), remote.clone());
        Ok(remote)
    }

    async fn hosts(&mut self) -> Vec<HostInfo> {
        if self.hosts.is_none() {
            let mut listed = match self.local(ClientMessage::ListHosts { id: 0 }).await {
                ServerMessage::Hosts { hosts, own, .. } => Listed { hosts, own_names: own, error: None },
                ServerMessage::Error { message, .. } => Listed { error: Some(message), ..Default::default() },
                _ => Listed { error: Some("the service didn't list its hosts".into()), ..Default::default() },
            };
            listed.hosts.insert(0, self.this.clone());
            self.hosts = Some(listed);
        }
        self.hosts.as_ref().map(|listed| listed.hosts.clone()).unwrap_or_default()
    }

    async fn host(&mut self, name: &str) -> Result<HostInfo> {
        let hosts = self.hosts().await;
        if self.own_names().iter().any(|own| own == name) {
            return Ok(self.this.clone());
        }
        let names = hosts.iter().map(|h| self.names(h)).collect::<Vec<_>>().join(", ");
        hosts.into_iter().find(|h| h.name == name).ok_or_else(|| anyhow!("no host \"{name}\"; hosts: {names}"))
    }

    fn own_names(&self) -> &[String] {
        self.hosts.as_ref().map(|listed| listed.own_names.as_slice()).unwrap_or_default()
    }

    fn names(&self, host: &HostInfo) -> String {
        match self.own_names() {
            own if host.name == LOCAL && !own.is_empty() => format!("{LOCAL} ({})", own.join(", ")),
            _ => host.name.clone(),
        }
    }

    fn unlisted(&self) -> Option<String> {
        self.hosts.as_ref()?.error.clone()
    }

    async fn threads(&mut self, host: &HostInfo) -> Result<Vec<ThreadSummary>> {
        self.list_threads(host, None).await
    }

    async fn thread(&mut self, host: &HostInfo, thread_id: &str) -> Result<Option<ThreadSummary>> {
        Ok(self.list_threads(host, Some(thread_id.to_owned())).await?.into_iter().find(|t| t.id == thread_id))
    }

    async fn list_threads(&mut self, host: &HostInfo, only: Option<String>) -> Result<Vec<ThreadSummary>> {
        let ServerMessage::Threads { threads, .. } = self.request(host, |id| ClientMessage::ListThreads { id, since: None, only }).await?
        else {
            bail!("{} didn't list its threads", host.name)
        };
        for t in &threads {
            learn(&t.id, Some(&host.name));
        }
        Ok(threads)
    }

    async fn projects(&mut self, host: &HostInfo) -> Result<Vec<Project>> {
        match self.request(host, |id| ClientMessage::ListProjects { id }).await? {
            ServerMessage::Projects { projects, .. } => Ok(projects),
            _ => bail!("{} didn't list its projects", host.name),
        }
    }

    async fn add_project(&mut self, host: &HostInfo, path: &str) -> Result<Project> {
        match self.request(host, |id| ClientMessage::AddProject { id, path: path.to_owned() }).await? {
            ServerMessage::ProjectAdded { project, .. } => Ok(project),
            _ => bail!("{} didn't add the project", host.name),
        }
    }

    async fn found(&mut self, host: &HostInfo, thread: ThreadSummary, snippet: Option<String>) -> Found {
        if !self.projects.contains_key(&host.name) {
            let projects = self.projects(host).await.unwrap_or_default();
            self.projects.insert(host.name.clone(), projects);
        }
        let project = self.projects[&host.name].iter().find(|p| Some(&p.id) == thread.project_id.as_ref()).cloned();
        Found { host: host.clone(), on: self.names(host), thread, project, snippet }
    }

    async fn locate(&mut self, id: &str) -> Result<Found> {
        let id = bare(id).to_owned();
        let mut hosts = self.hosts().await;
        if let Some(known) = owner(&id) {
            hosts.sort_by_key(|h| h.name != known);
        }
        let mut errors = vec![];
        for host in hosts {
            match self.thread(&host, &id).await {
                Ok(Some(thread)) => return Ok(self.found(&host, thread, None).await),
                Ok(None) => {}
                Err(e) => errors.push(format!("{}: {e:#}", host.name)),
            }
        }
        learn(&id, None);
        match errors.is_empty() {
            true => bail!("no thread {id}"),
            false => bail!("no thread {id} (not asked: {})", errors.join("; ")),
        }
    }

    async fn me(&mut self) -> Result<ThreadSummary> {
        let local = self.this.clone();
        let me = self.me.clone();
        self.thread(&local, &me).await?.ok_or_else(|| anyhow!("no thread {me} here"))
    }

    async fn models(&mut self, host: &HostInfo) -> Result<Vec<ModelInfo>> {
        match self.request(host, |id| ClientMessage::ListModels { id }).await? {
            ServerMessage::Models { models, .. } => Ok(models),
            _ => bail!("{} didn't list its models", host.name),
        }
    }

    async fn spawn(&mut self, p: &Input, name: &str, task: &str) -> Result<String> {
        let me = self.me().await?;
        let project_id = me.project_id.clone().ok_or_else(|| anyhow!("no project to spawn in"))?;
        let local = self.this.clone();
        if let Some(want) = p.project.as_deref().filter(|_| p.host.as_deref().is_some_and(|h| h != LOCAL)) {
            let there = self.pick_project(&local, Some(want), &me).await?;
            anyhow::ensure!(there.id == project_id, "you run on this host, where a sub-agent works in your project: use `new` for {want}");
        }
        let (model, effort) = pick_model(p, &me, LOCAL, &self.models(&local).await?)?;
        let tail = match p.report {
            Some(Report::Done) => "When you finish, it is told that you did and may read your final reply",
            _ => "When you finish, your final reply is reported to it",
        };
        let thread_id = uuid::Uuid::now_v7().to_string();
        let text = format!(
            "{}\n\n---\nYou are a sub-agent (thread {thread_id}) spawned by thread {}. {tail}, so make that reply a complete, \
             self-contained summary of what you did, found and left undone.",
            task.trim(),
            self.me
        );
        let prompt = FirstPrompt { text, model: Some(model), effort, images: vec![], title: None, tools: None };
        let parent = self.me.clone();
        let create = |id| ClientMessage::CreateThread {
            id,
            thread_id: Some(thread_id.clone()),
            project_id,
            workspace: p.workspace.unwrap_or(false),
            base: p.base.clone(),
            parent: Some(parent),
            parent_service: None,
            name: Some(name.to_owned()),
            report: p.report.unwrap_or_default(),
            notify: p.notify.unwrap_or_default(),
            prompt: Some(prompt),
        };
        let sent = self.request(&local, create).await;
        match sent.map_err(|e| may_have(e, &format!("it may have started anyway, as thread {thread_id}")))? {
            ServerMessage::ThreadCreated { thread, .. } => Ok(thread.id),
            _ => bail!("the thread wasn't created"),
        }
    }

    async fn spawn_remote(&mut self, p: &Input, host: &HostInfo, name: &str, task: &str) -> Result<RemoteSpawn> {
        let local = self.this.clone();
        let threads = self.threads(&local).await?;
        let by_id = |id: &str| threads.iter().find(|t| t.id == id);
        let me = by_id(&self.me).cloned().ok_or_else(|| anyhow!("no thread {} here", self.me))?;
        let mut lineage = std::iter::successors(Some(&me), |t| t.parent_id.as_deref().and_then(by_id)).take(64);
        anyhow::ensure!(!lineage.any(|t| t.parent_service.is_some()), "a sub-agent of another host's thread spawns on its own host only");
        let project = self.pick_project(host, p.project.as_deref(), &me).await?;
        let (model, effort) = pick_model(p, &me, &host.name, &self.models(host).await?)?;
        let thread_id = uuid::Uuid::now_v7().to_string();
        let probe = |id| ClientMessage::WaitThread { id, thread_id: thread_id.clone(), seen: None };
        match self.any_reply(host, probe).await? {
            ServerMessage::ThreadSettled { settled: None, .. } => {}
            ServerMessage::Error { message, .. } => {
                bail!("{0} can't report a sub-agent's end ({message}): update {0} to spawn there", host.name)
            }
            _ => bail!("{} already has a thread {thread_id}", host.name),
        }
        let workspace = match p.workspace {
            Some(workspace) => workspace,
            None => {
                let status = self.request(host, |id| ClientMessage::VcsStatus { id, path: project.path.clone() }).await?;
                matches!(status, ServerMessage::VcsStatus { vcs: Some(_), .. })
            }
        };
        let (report, notify) = (p.report.unwrap_or_default(), p.notify.unwrap_or_default());
        let tail = match report {
            Report::Done => "When you finish, it is told that you did and may read your final reply",
            Report::Reply => "When you finish, your final reply is reported to it",
        };
        let text = format!(
            "{}\n\n---\nYou are a sub-agent (thread {thread_id}) spawned by thread {}. {tail}, so make that reply a complete, \
             self-contained summary of what you did, found and left undone. You run on another host than that thread: it \
             sees none of your files, so your results go in that reply, or in commits you push.",
            task.trim(),
            self.me
        );
        let tools = self.svc.thread_tools(&self.me)?;
        let prompt = FirstPrompt { text, model: Some(model), effort, images: vec![], title: None, tools: Some(tools) };
        let row = RemoteChild {
            thread_id: thread_id.clone(),
            parent_id: self.me.clone(),
            host: host.name.clone(),
            name: Some(name.to_owned()),
            report,
            notify,
            seen: None,
            state: Awaited::Working,
        };
        let remote = self.remote(host).await?;
        self.next += 1;
        let create = ClientMessage::CreateThread {
            id: self.next,
            thread_id: Some(thread_id.clone()),
            project_id: project.id.clone(),
            workspace,
            base: p.base.clone(),
            parent: Some(self.me.clone()),
            parent_service: Some(self.svc.service_id.clone()),
            name: Some(name.to_owned()),
            report,
            notify,
            prompt: Some(prompt),
        };
        self.svc.storage.lock().unwrap().add_remote_child(&row)?;
        let (svc, id, host_name, request) = (self.svc.clone(), thread_id.clone(), host.name.clone(), self.next);
        let detached = tokio::spawn(async move {
            let created = match remote.request(create, request).await {
                Ok(ServerMessage::ThreadCreated { .. }) => Ok(()),
                Err(e) if e.is::<NoReply>() => Ok(()),
                Ok(ServerMessage::Error { message, .. }) => Err(anyhow!("{message}")),
                Ok(_) => Err(anyhow!("the thread wasn't created")),
                Err(e) => Err(e.context(host_name)),
            };
            match created {
                Ok(()) => remote::watch(&svc, &id),
                Err(_) => svc.storage.lock().unwrap().remove_remote_child(&id)?,
            }
            created
        });
        detached.await.map_err(|e| anyhow!("the spawn was not finished: {e}"))??;
        learn(&thread_id, Some(&host.name));
        Ok(RemoteSpawn { thread_id, workspace })
    }

    async fn remote_kid(&mut self, kid: &RemoteChild) -> String {
        let fallback = link(&kid.thread_id, kid.name.as_deref());
        let host = match self.host(&kid.host).await {
            Ok(host) => host,
            Err(e) => return format!("- {fallback} host={}: not reached ({e:#})", kid.host),
        };
        match self.thread(&host, &kid.thread_id).await {
            Ok(Some(thread)) => self.found(&host, thread, None).await.describe(),
            Ok(None) => format!("- {fallback} host={}: gone (deleted there)", kid.host),
            Err(e) => format!("- {fallback} host={}: not reached ({e:#})", kid.host),
        }
    }

    async fn create(&mut self, p: &Input, name: &str, task: &str) -> Result<Found> {
        let me = self.me().await?;
        let host = self.host(p.host.as_deref().unwrap_or(LOCAL)).await?;
        let project = self.pick_project(&host, p.project.as_deref(), &me).await?;
        let (model, effort) = pick_model(p, &me, &host.name, &self.models(&host).await?)?;
        let tools = self.svc.thread_tools(&self.me)?;
        let prompt =
            FirstPrompt { text: task.trim().to_owned(), model: Some(model), effort, images: vec![], title: None, tools: Some(tools) };
        let create = |id| ClientMessage::CreateThread {
            id,
            thread_id: None,
            project_id: project.id.clone(),
            workspace: p.workspace.unwrap_or(false),
            base: p.base.clone(),
            parent: None,
            parent_service: None,
            name: Some(name.to_owned()),
            report: Report::default(),
            notify: Notify::default(),
            prompt: Some(prompt),
        };
        let sent = self.request(&host, create).await;
        let ServerMessage::ThreadCreated { thread, .. } =
            sent.map_err(|e| may_have(e, "the thread may have started anyway: `list` shows it if it has"))?
        else {
            bail!("the thread wasn't created")
        };
        learn(&thread.id, Some(&host.name));
        Ok(Found { on: self.names(&host), host, thread: *thread, project: Some(project), snippet: None })
    }

    async fn pick_project(&mut self, host: &HostInfo, want: Option<&str>, me: &ThreadSummary) -> Result<Project> {
        let projects = self.projects(host).await?;
        let listing = || match projects.is_empty() {
            true => "; it has no projects".to_owned(),
            false => format!("; its projects: {}", projects.iter().map(|p| p.path.as_str()).collect::<Vec<_>>().join(", ")),
        };
        if let Some(want) = want {
            let path = want.trim_end_matches('/');
            let found = projects.iter().find(|p| p.id == want || p.path.trim_end_matches('/') == path);
            return found.cloned().ok_or_else(|| anyhow!("{} has no project \"{want}\"{}", host.name, listing()));
        }
        let local = self.this.clone();
        let mine = self.projects(&local).await?.into_iter().find(|p| Some(&p.id) == me.project_id.as_ref());
        match mine {
            Some(mine) if host.name == LOCAL => Ok(mine),
            mine => {
                let origin = mine.and_then(|p| p.origin);
                let mut same = projects.iter().filter(|p| origin.is_some() && p.origin == origin);
                match (same.next(), same.next()) {
                    (Some(only), None) => Ok(only.clone()),
                    _ => bail!("pass `project`: no single project on {} matches yours{}", host.name, listing()),
                }
            }
        }
    }

    async fn archive_myself(&self, archive: bool) -> Result<&'static str> {
        let workspace = self.svc.storage.lock().unwrap().thread_workspace(&self.me)?;
        if let Some(workspace) = workspace.filter(|_| archive) {
            let would_be_lost = move || {
                let workspace = Path::new(&workspace);
                let Some(vcs) = vcs::detect(workspace) else { return Ok(false) };
                let dirty = vcs::status_of(vcs, workspace)?.dirty;
                // jj has just put them in a commit, which outlives the workspace.
                anyhow::Ok(dirty && vcs == Vcs::Git)
            };
            let would_be_lost = tokio::task::spawn_blocking(would_be_lost).await??;
            anyhow::ensure!(
                !would_be_lost,
                "your workspace has uncommitted changes, and is deleted with the thread: commit or discard them"
            );
        }
        self.svc.storage.lock().unwrap().set_archive_when_done(&self.me, archive)?;
        Ok(match archive {
            true => {
                "This thread is archived once you are done, and its workspace, if it has one, is deleted. Finish with your reply. A \
                 message from the user before that cancels it, and so does `archived: false`."
            }
            false => "This thread is not archived when you are done.",
        })
    }

    async fn send(&mut self, id: &str, text: &str) -> Result<Found> {
        let f = self.locate(id).await?;
        let (thread_id, text) = (f.thread.id.clone(), text.to_owned());
        let prompt = |id| ClientMessage::Prompt {
            id,
            thread_id,
            text,
            mode: PromptMode::Steer,
            model: None,
            effort: None,
            images: vec![],
            title: None,
            tools: None,
        };
        let sent = self.request(&f.host, prompt).await;
        if sent.as_ref().is_ok() || sent.as_ref().is_err_and(|e| e.is::<NoReply>()) {
            remote::sent(&self.svc, &f.thread.id);
        }
        sent.map_err(|e| may_have(e, "the thread may have got the message anyway: `read` it before sending again"))?;
        Ok(f)
    }

    async fn read(&mut self, id: &str) -> Result<(Found, Option<String>, String)> {
        let f = self.locate(id).await?;
        let thread_id = f.thread.id.clone();
        let ServerMessage::Thread { entries, .. } = self
            .request(&f.host, |id| ClientMessage::GetThread { id, thread_id, after: None, turns: true, sizes_of: vec![], piece: false })
            .await?
        else {
            bail!("{} didn't hand over the thread", f.host.name)
        };
        let current = entries.last().map(|last| branch(&entries, &last.id)).unwrap_or_default();
        let turns: Vec<(&str, String)> = current
            .iter()
            .filter_map(|e| match &e.body {
                Body::User { content } => Some(("user", text_of(content))),
                Body::Assistant(a) if a.stop != Stop::ToolUse => Some(match &a.error {
                    Some(error) => ("assistant", format!("(no final reply: the run failed: {error})")),
                    None => ("assistant", text_of(&a.content)),
                }),
                _ => None,
            })
            .collect();
        let reply = turns.iter().rev().find(|(who, _)| *who == "assistant").map(|(_, text)| text.clone());
        let transcript = turns.iter().map(|(who, text)| format!("{who}: {text}")).collect::<Vec<_>>().join("\n\n");
        Ok((f, reply, transcript))
    }

    async fn search(&mut self, query: &str, limit: usize) -> Result<(Vec<Found>, Vec<String>)> {
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_owned).collect();
        if words.is_empty() {
            bail!("`query` is empty");
        }
        let (mut lists, mut failed) = (vec![], vec![]);
        for host in self.hosts().await {
            match self.search_host(&host, query, &words, limit).await {
                Ok(found) => lists.push(found),
                Err(e) => failed.push(format!("{} ({e:#})", host.name)),
            }
        }
        failed.extend(self.unlisted().map(|why| format!("hosts.toml ({why})")));
        let mut found = vec![];
        while found.len() < limit && lists.iter().any(|l| !l.is_empty()) {
            for list in &mut lists {
                if !list.is_empty() && found.len() < limit {
                    found.push(list.remove(0));
                }
            }
        }
        Ok((found, failed))
    }

    async fn search_host(&mut self, host: &HostInfo, query: &str, words: &[String], limit: usize) -> Result<Vec<Found>> {
        let search = |id| ClientMessage::SearchThreads { id, query: query.to_owned(), limit: limit as u64 };
        let hits: Vec<SearchHit> = match self.request(host, search).await? {
            ServerMessage::Search { hits, .. } => hits,
            _ => vec![],
        };
        let threads = self.threads(host).await?;
        let named = |t: &&ThreadSummary| t.name.as_ref().is_some_and(|n| words.iter().all(|w| n.to_lowercase().contains(w)));
        let mut matches: Vec<(ThreadSummary, Option<String>)> = threads.iter().filter(named).map(|t| (t.clone(), None)).collect();
        for hit in hits {
            if let Some(t) = threads.iter().find(|t| t.id == hit.thread_id).filter(|t| !matches.iter().any(|(m, _)| m.id == t.id)) {
                matches.push((t.clone(), Some(hit.snippet)));
            }
        }
        let mut found = vec![];
        for (thread, snippet) in matches.into_iter().take(limit) {
            found.push(self.found(host, thread, snippet).await);
        }
        Ok(found)
    }

    async fn list(&mut self, limit: usize) -> Result<(Vec<Found>, Vec<String>)> {
        let (mut found, mut failed) = (vec![], vec![]);
        for host in self.hosts().await {
            match self.threads(&host).await {
                Ok(threads) => {
                    for thread in threads.into_iter().filter(|t| t.parent_id.is_none() && !t.archived).take(limit) {
                        found.push(self.found(&host, thread, None).await);
                    }
                }
                Err(e) => failed.push(format!("{} ({e:#})", host.name)),
            }
        }
        failed.extend(self.unlisted().map(|why| format!("hosts.toml ({why})")));
        found.sort_by_key(|f| std::cmp::Reverse(f.thread.updated_at));
        found.truncate(limit);
        Ok((found, failed))
    }
}

pub fn turns(entries: Vec<Entry>) -> Vec<Entry> {
    let current = entries.last().map(|last| branch(&entries, &last.id)).unwrap_or_default();
    let turn = |e: &&&Entry| match &e.body {
        Body::User { .. } => true,
        Body::Assistant(reply) => reply.stop != Stop::ToolUse,
        _ => false,
    };
    let ids: HashSet<String> = current.iter().filter(turn).map(|e| e.id.clone()).collect();
    let mut before = None;
    let turns = entries.into_iter().filter(|e| ids.contains(&e.id));
    turns.map(|e| Entry { parent_id: before.replace(e.id.clone()), ..e.for_clients() }).collect()
}

fn may_have(e: anyhow::Error, maybe: &str) -> anyhow::Error {
    if e.is::<NoReply>() { anyhow!("{e:#}; {maybe}") } else { e }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirigent_agent::Out;
    use dirigent_protocol::transcript::Event;

    struct InWorkspace {
        _dir: tempfile::TempDir,
        svc: Arc<Service>,
        workspace: std::path::PathBuf,
    }

    const T: &str = "t";

    impl InWorkspace {
        fn at_work() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (repo, workspace) = (dir.path().join("repo"), dir.path().join("workspace"));
            std::fs::create_dir(&repo).unwrap();
            for args in [&["init", "-q"][..], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]]
            {
                assert!(crate::platform::command("git").current_dir(&repo).args(args).status().unwrap().success());
            }
            vcs::add_workspace(Vcs::Git, &repo, &workspace, T, None).unwrap();
            let dirs = dirigent_agent::config::Dirs { config: dir.path().join("config"), data: dir.path().join("data") };
            let storage = crate::open_storage(&dirs.data).unwrap();
            let [project, cwd] = [&repo, &workspace].map(|path| path.to_string_lossy().into_owned());
            storage.get_or_add_project("p", &project, None, 1).unwrap();
            storage.create_thread(T, "p", &project, None, None, 1).unwrap();
            storage.set_cwd(T, &cwd, Some(&cwd)).unwrap();
            let svc = Service::new(dirs, storage).unwrap();
            svc.live.begin_run(T);
            Self { _dir: dir, svc, workspace }
        }

        async fn calls(&self, input: Value) -> Result<ToolOutput> {
            let call = Call { id: "c".into(), cancel: Default::default(), script: false };
            Dirigent::new(Arc::downgrade(&self.svc), T).call(input, &call).await
        }

        async fn asks_to_be_archived(&self) -> Result<ToolOutput> {
            self.calls(json!({"action": "archive"})).await
        }

        fn run_ends(&self, stop: &str) {
            self.says(json!({"type": "assistant", "content": [], "model": "m", "api": "anthropic", "stop": stop}));
            self.svc.on_out(T, Out::Event(Event::RunEnd));
        }

        fn says(&self, body: Value) {
            let id = uuid::Uuid::new_v4().to_string();
            let entry = Entry { seq: 0, id, parent_id: None, at: 1, body: serde_json::from_value(body).unwrap() };
            self.svc.on_out(T, Out::Entry(entry));
        }

        fn thread(&self) -> ThreadSummary {
            self.svc.storage.lock().unwrap().thread(T).unwrap().unwrap()
        }
    }

    #[tokio::test]
    async fn a_thread_that_asked_to_be_archived_is_once_nothing_of_it_works_or_asks() {
        let t = InWorkspace::at_work();
        t.asks_to_be_archived().await.unwrap();
        assert!(!t.thread().archived, "it still works");

        t.svc.on_out(T, Out::Jobs { running: 1, free: 0 });
        t.run_ends("end");
        assert!(!t.thread().archived, "it waits for a job");
        t.svc.on_out(T, Out::Jobs { running: 0, free: 0 });

        t.svc.storage.lock().unwrap().create_thread("child", "p", "/", Some(T), None, 1).unwrap();
        t.svc.on_out("child", Out::Ask(dirigent_protocol::Ask { id: "a".into(), questions: vec![] }));
        t.run_ends("end");
        assert!(!t.thread().archived, "its sub-agent asks the user");
        t.svc.storage.lock().unwrap().take_ask("child", "a").unwrap();

        t.run_ends("end");
        assert!(t.thread().archived);
        assert_eq!(t.thread().workspace, None);
        let deleted = async {
            while t.workspace.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), deleted).await.expect("its workspace is still there");
    }

    #[tokio::test]
    async fn a_thread_that_failed_or_heard_from_the_user_is_not_archived() {
        let t = InWorkspace::at_work();
        for stop in ["error", "aborted"] {
            t.asks_to_be_archived().await.unwrap();
            t.svc.on_out(T, Out::Jobs { running: 1, free: 0 });
            t.run_ends(stop);
            t.svc.on_out(T, Out::Jobs { running: 0, free: 0 });
            t.run_ends("end");
            assert!(!t.thread().archived, "{stop}, then its job ended");
        }

        t.asks_to_be_archived().await.unwrap();
        let conn = Conn { id: 1, out: tokio::sync::mpsc::unbounded_channel().0, reading: Default::default(), open: Default::default() };
        t.svc.handle(ClientMessage::Abort { id: 1, thread_id: T.into() }, &conn).await;
        t.run_ends("end");
        assert!(!t.thread().archived, "the user stopped it between two runs");

        t.asks_to_be_archived().await.unwrap();
        let message = FirstPrompt { text: "wait".into(), model: None, effort: None, images: vec![], title: None, tools: None };
        let _no_model_to_send_it_to = t.svc.prompt(T, PromptMode::Steer, &message, None).await;
        t.run_ends("end");
        assert!(!t.thread().archived, "the user sent a message");

        t.asks_to_be_archived().await.unwrap();
        t.says(json!({"type": "user", "content": []}));
        t.run_ends("end");
        assert!(!t.thread().archived, "it got to a message the user had queued before");
        assert!(t.workspace.exists());
    }

    #[tokio::test]
    async fn a_workspace_that_a_fork_works_in_is_kept() {
        let t = InWorkspace::at_work();
        t.says(json!({"type": "user", "content": []}));
        let said = t.svc.storage.lock().unwrap().last_entry_id(T).unwrap().unwrap();
        t.svc.storage.lock().unwrap().fork_thread(T, &said, "fork", 1).unwrap();
        t.asks_to_be_archived().await.unwrap();
        t.run_ends("end");
        assert!(t.thread().archived);
        assert!(t.thread().workspace.is_some());
    }

    #[tokio::test]
    async fn a_thread_does_not_archive_itself_over_uncommitted_changes() {
        let t = InWorkspace::at_work();
        std::fs::write(t.workspace.join("new"), "work").unwrap();
        assert!(t.asks_to_be_archived().await.is_err());
        t.run_ends("end");
        assert!(!t.thread().archived);
    }

    #[tokio::test]
    async fn the_host_an_agent_runs_on_is_one_host_by_either_name() {
        let (here, there) = (InWorkspace::at_work(), InWorkspace::at_work());
        for (host, name) in [(&here, "Mine"), (&there, "Theirs")] {
            let storage = host.svc.storage.lock().unwrap();
            storage.set_name(T, name).unwrap();
            storage.set_model(T, Some("m"), None).unwrap();
        }
        let elsewhere = here._dir.path().to_string_lossy().into_owned();
        here.svc.storage.lock().unwrap().get_or_add_project("elsewhere", &elsewhere, None, 1).unwrap();
        let url = "http://127.0.0.1:9";
        let model = json!({"id": "m", "name": "m", "owner": "anthropic", "api": "anthropic", "context_window": 200_000,
            "max_output": 1000, "efforts": [], "images": false, "price": dirigent_agent::proxy::Price::default()});
        let data = &here.svc.agent.dirs.data;
        std::fs::write(data.join("models.json"), json!({"url": url, "fetched_at": crate::now(), "models": [model]}).to_string()).unwrap();
        std::fs::write(data.join("proxy.json"), json!({"url": url, "api_key": "key"}).to_string()).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = tempfile::tempdir().unwrap();
        let hosts = format!(
            "[hosts]\nhere = {{ url = \"wss://here.invalid/ws\", auth = \"forge\" }}\nthere = \"{}\"\n",
            listener.local_addr().unwrap()
        );
        std::fs::write(config.path().join("hosts.toml"), hosts).unwrap();
        let public = "[public]\nlisten = \"127.0.0.1:0\"\nurl = \"wss://here.invalid\"\n";
        std::fs::write(config.path().join("service.toml"), public).unwrap();
        crate::set_dirs(config.path().join("data"), config.path().to_owned());
        tokio::spawn(crate::server::serve(there.svc.clone(), vec![(listener, None)]));

        let says = async |input: Value| here.calls(input).await.unwrap().as_text();
        let projects = says(json!({"action": "projects"})).await;
        let hosts: Vec<&str> = projects.lines().filter(|line| !line.starts_with(' ')).collect();
        assert_eq!(hosts, ["local (here):", "there:"]);
        for lists in [json!({"action": "list"}), json!({"action": "search", "query": "mine"})] {
            let threads = says(lists).await;
            assert_eq!(threads.matches("[Mine]").count(), 1, "{threads}");
            assert!(threads.contains("host=local (here)") && !threads.contains("Not reached"), "{threads}");
        }
        assert!(says(json!({"action": "list"})).await.contains("[Theirs]"));

        let spawn = |project: &str| json!({"action": "spawn", "host": "here", "name": "Kid", "task": "go", "project": project});
        assert!(here.calls(spawn("elsewhere")).await.is_err(), "it would have worked in another project than asked");
        says(spawn("p")).await;
        let threads = here.svc.refresh_listing().unwrap().whole(None);
        let ServerMessage::Threads { threads, .. } = threads else { panic!("not the threads") };
        let kid = threads.iter().find(|t| t.name.as_deref() == Some("Kid")).expect("not spawned here");
        assert_eq!((kid.parent_id.as_deref(), &kid.parent_service), (Some(T), &None));
        assert!(here.svc.storage.lock().unwrap().remote_children(T).unwrap().is_empty());

        let unknown = here.calls(json!({"action": "add_project", "host": "nowhere", "project": "/"})).await.unwrap_err();
        assert!(unknown.to_string().contains("local (here), there"), "{unknown}");
    }

    #[test]
    fn a_new_threads_effort_is_one_its_model_takes() {
        let model = |id: &str, efforts: &[&str]| ModelInfo {
            id: id.into(),
            name: id.into(),
            owner: "anthropic".into(),
            context_window: 200_000,
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
        };
        let served = [model("new", &["low", "high", "xhigh"]), model("old", &["low", "high"]), model("plain", &[])];
        let me = ThreadSummary { model: Some("new".into()), effort: Some("xhigh".into()), ..Default::default() };
        let pick = |asked: Value| {
            let mut input = json!({"action": "spawn"});
            input.as_object_mut().unwrap().extend(asked.as_object().unwrap().clone());
            pick_model(&serde_json::from_value(input).unwrap(), &me, "box", &served).map_err(|e| e.to_string())
        };
        let picked = |model: &str, effort: Option<&str>| Ok((model.to_owned(), effort.map(str::to_owned)));
        assert_eq!(pick(json!({})), picked("new", Some("xhigh")));
        assert_eq!(pick(json!({"effort": "low"})), picked("new", Some("low")));
        assert_eq!(pick(json!({"model": "old"})), picked("old", None), "the parent's effort is not one it takes");
        assert_eq!(
            pick(json!({"model": "old", "effort": "xhigh"})),
            Err("old doesn't take the effort xhigh: leave it out, or pass one of [low, high]".into())
        );
        assert_eq!(
            pick(json!({"model": "plain", "effort": "low"})),
            Err("plain doesn't take the effort low: leave it out, or pass one of []".into())
        );
        assert_eq!(pick(json!({"model": "gone"})), Err("box doesn't serve gone; it has: new, old, plain".into()));
    }

    #[test]
    fn turns_are_the_current_branch_without_its_work() {
        let entry = |id: &str, parent: Option<&str>, body: Value| Entry {
            seq: 0,
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            at: 1,
            body: serde_json::from_value(body).unwrap(),
        };
        let user = json!({"type": "user", "content": []});
        let reply = |stop: &str| json!({"type": "assistant", "content": [], "model": "m", "api": "anthropic", "stop": stop});
        let result = json!({"type": "tool_result", "call_id": "c", "tool": "bash", "content": []});
        let entries = vec![
            entry("ask", None, user.clone()),
            entry("works", Some("ask"), reply("tool_use")),
            entry("result", Some("works"), result),
            entry("answers", Some("result"), reply("end")),
            entry("edited away", Some("answers"), user.clone()),
            entry("asks again", Some("answers"), user),
            entry("fails", Some("asks again"), reply("error")),
        ];
        let turns = turns(entries);
        assert_eq!(turns.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["ask", "answers", "asks again", "fails"]);
        assert_eq!(branch(&turns, "fails").len(), 4, "a branch by itself");
    }
}
