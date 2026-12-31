mod agent;
mod auth;
mod dirigent;
mod dirs;
pub mod forge;
mod git;
pub mod hosts;
pub mod images;
mod listing;
mod live;
mod logging;
mod mcp;
pub mod platform;
mod proxy;
mod remote;
mod resume;
mod screen;
mod server;
mod storage;
mod title;
pub mod tunnel;
pub mod update;
mod upload;
pub mod vcs;

use anyhow::{Result, anyhow};
use dirigent_agent::config::Dirs as AgentDirs;
pub use dirigent_agent::config::declared;
use dirigent_agent::proxy::Proxy;
use dirigent_agent::session::{Prompt, Session, Thread};
use dirigent_agent::{Agent, Out};
use dirigent_protocol::transcript::{Assistant, Body, Entry, Event, Notice, Stop};
use dirigent_protocol::{
    ClientMessage, FirstPrompt, HostInfo, ImageSizes, ModelInfo, Notify, PromptMode, Report, ServerMessage, Settled, Setup, ThreadSummary,
    TitleGen, Vcs,
};
use listing::Listing;
use live::Live;
use server::Conn;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::time::Duration;
use storage::{ForClients, Storage};
use tokio::sync::broadcast;
use tracing::{debug, error, info, warn};

pub use auth::{KEY_USAGE, key_command};
pub use logging::init_logging;

const DB: &str = "service.db";
static READS_AT_ONCE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
const IDLE_UNLOAD: Duration = Duration::from_secs(30 * 60);
const LIST_EVERY: Duration = Duration::from_millis(100);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);
pub const DEFAULT_PORT: u16 = 7777;
const MAX_DEPTH: usize = 3;
const NOTICE_CHARS: usize = 6000;
const NOT_QUEUED: &str = "the message is no longer in the queue";

/// The local service's port: `DIRIGENT_PORT`, else 7777, or 7776 in a nightly build. The
/// desktop uses it both to reach and to embed the local service, so a test instance with its
/// own port never touches the real one, and a nightly desktop never finds a stable one's
/// service (it would use it as its own).
pub fn port() -> u16 {
    let default = if dirigent_protocol::release::nightly() { DEFAULT_PORT - 1 } else { DEFAULT_PORT };
    std::env::var("DIRIGENT_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(default)
}

pub struct Service {
    storage: Mutex<Storage>,
    agent: Arc<Agent>,
    models: Arc<Proxy>,
    live: Live,
    listing: Mutex<Listing>,
    missing: Mutex<Missing>,
    starting: Mutex<HashMap<String, Starting>>,
    logins: mcp::Logins,
    proxy: proxy::Poller,
    screens: screen::Screens,
    watchers: remote::Watchers,
    pub push: broadcast::Sender<Arc<ServerMessage>>,
    list_due: tokio::sync::Notify,
    lists_pushed: tokio::sync::watch::Sender<u64>,
    pub host_name: String,
    pub service_id: String,
}

#[derive(Default)]
struct Missing {
    threads: std::collections::HashSet<String>,
    relocations: u64,
}

enum Starting {
    MakingWorkspace,
    Prompting,
}

#[derive(PartialEq)]
enum Moving {
    NewThread,
    ExistingThread,
}

impl Service {
    fn new(dirs: AgentDirs, storage: Storage) -> Result<Arc<Self>> {
        let service_id = storage.service_id()?;
        let models = Arc::new(Proxy::new(dirs.clone()));
        let svc = Arc::new_cyclic(|this| Self {
            storage: Mutex::new(storage),
            agent: Agent::new(dirs, Arc::new(AgentHost(this.clone())), models.clone()),
            models,
            live: Live::default(),
            listing: Default::default(),
            missing: Default::default(),
            starting: Default::default(),
            logins: Default::default(),
            proxy: Default::default(),
            screens: Default::default(),
            watchers: Default::default(),
            push: broadcast::channel(1024).0,
            list_due: Default::default(),
            lists_pushed: tokio::sync::watch::channel(0).0,
            host_name: platform::host_name(),
            service_id,
        });
        drop(svc.refresh_listing()?);
        Ok(svc)
    }

    async fn read<T: Send + 'static>(&self, read: impl FnOnce(&Storage) -> Result<T> + Send + 'static) -> Result<T> {
        let _one_of_few = READS_AT_ONCE.acquire().await?;
        let db = self.agent.dirs.data.join(DB);
        tokio::task::spawn_blocking(move || read(&Storage::open_to_read(&db)?)).await?
    }

    fn push(&self, msg: ServerMessage) {
        let _ = self.push.send(Arc::new(msg));
    }

    fn image_sizes<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> ImageSizes {
        const UNREADABLE: [u32; 2] = [0, 0];
        let (mut sizes, mut measured) = (ImageSizes::new(), ImageSizes::new());
        for id in ids {
            if sizes.contains_key(id) {
                continue;
            }
            let known = self.storage.lock().unwrap().image_size(id);
            let size = match known {
                Ok(Some(size)) => size,
                _ => {
                    let blob = self.storage.lock().unwrap().blob(id);
                    let Ok(Some((_, bytes))) = blob else { continue };
                    let size = images::upright_size(&bytes).unwrap_or(UNREADABLE);
                    measured.insert(id.to_owned(), size);
                    size
                }
            };
            sizes.insert(id.to_owned(), size);
        }
        if !measured.is_empty()
            && let Err(e) = self.storage.lock().unwrap().put_image_sizes(&measured)
        {
            error!("keep image sizes: {e:#}");
        }
        sizes.retain(|_, size| *size != UNREADABLE);
        sizes
    }

    fn unload(&self, thread_id: &str) {
        self.screens.clear(thread_id);
        let loaded = self.agent.session(thread_id).is_some();
        self.agent.unload(thread_id);
        if loaded {
            self.live.settle(thread_id);
        }
        self.live.unloaded(thread_id);
    }

    pub(crate) fn thread_tools(&self, thread_id: &str) -> Result<Vec<String>> {
        self.storage.lock().unwrap().thread_tools(thread_id)
    }

    fn refresh_listing(&self) -> Result<MutexGuard<'_, Listing>> {
        let mut listing = self.listing.lock().unwrap();
        let (awaiting, (stored, gone)) = {
            let storage = self.storage.lock().unwrap();
            (storage.awaiting_remote()?, storage.take_changed_threads()?)
        };
        let missing = self.missing.lock().unwrap();
        let starting = self.starting.lock().unwrap();
        let runtime = |t: &mut ThreadSummary| {
            t.running_since = self.live.running_since(&t.id).or(t.prompted_at.filter(|_| starting.contains_key(&t.id)));
            let jobs = self.live.jobs(&t.id);
            (t.jobs, t.free_jobs) = (jobs.waited_on, jobs.left_running);
            t.awaits_remote = awaiting.contains(&t.id);
            t.workspace_missing = missing.threads.contains(&t.id);
            t.setup = match starting.get(&t.id) {
                Some(Starting::MakingWorkspace) => Some(Setup::Workspace),
                _ => self.live.nix_shell(&t.id).then_some(Setup::NixShell),
            };
            t.compacting_since = self.live.compacting_since(&t.id);
            t.screen = t.running_since.is_some() && self.screens.has(&t.id);
        };
        let from = listing.at().rev;
        listing.update(stored, gone, runtime);
        if listing.at().rev > from {
            self.push(listing.changes(None, from));
        }
        Ok(listing)
    }

    fn push_threads(&self) {
        if let Err(e) = self.refresh_listing() {
            error!("list threads: {e:#}");
        }
        self.lists_pushed.send_modify(|n| *n += 1);
    }

    fn push_threads_soon(&self) {
        self.list_due.notify_one();
    }

    async fn push_due_lists(&self) {
        loop {
            self.list_due.notified().await;
            self.push_threads();
            tokio::time::sleep(LIST_EVERY).await;
        }
    }

    fn sweep_workspaces(&self) {
        let relocations = self.missing.lock().unwrap().relocations;
        let Ok(workspaces) = self.storage.lock().unwrap().workspaces() else { return };
        let now: std::collections::HashSet<String> =
            workspaces.into_iter().filter(|(_, workspace)| !vcs::is_workspace(Path::new(workspace))).map(|(id, _)| id).collect();
        {
            let mut missing = self.missing.lock().unwrap();
            let relocated_meanwhile = missing.relocations != relocations;
            if relocated_meanwhile || missing.threads == now {
                return;
            }
            for id in now.difference(&missing.threads) {
                debug!(thread = %id, "workspace missing");
            }
            missing.threads = now;
        }
        self.push_threads_soon();
    }

    fn wake_due_threads(&self) {
        let woke = self.storage.lock().unwrap().wake_due_as_unread(now());
        match woke {
            Ok(0) => {}
            Ok(n) => {
                info!("snoozed threads whose timer ended: {n}");
                self.push_threads_soon();
            }
            Err(e) => error!("wake snoozed threads: {e:#}"),
        }
    }

    fn push_projects(&self) {
        match self.storage.lock().unwrap().list_projects() {
            Ok(projects) => self.push(ServerMessage::Projects { reply_to: None, projects }),
            Err(e) => error!("list projects: {e:#}"),
        }
    }

    pub async fn handle(self: &Arc<Self>, req: ClientMessage, conn: &Conn) -> ServerMessage {
        let id = match &req {
            ClientMessage::ListProjects { id }
            | ClientMessage::AddProject { id, .. }
            | ClientMessage::ListDirs { id, .. }
            | ClientMessage::RemoveProject { id, .. }
            | ClientMessage::ListThreads { id, .. }
            | ClientMessage::GetThread { id, .. }
            | ClientMessage::LeaveThread { id }
            | ClientMessage::PrepareThread { id, .. }
            | ClientMessage::CreateThread { id, .. }
            | ClientMessage::MoveToWorkspace { id, .. }
            | ClientMessage::RemoveWorkspace { id, .. }
            | ClientMessage::VcsStatus { id, .. }
            | ClientMessage::Prompt { id, .. }
            | ClientMessage::EditMessage { id, .. }
            | ClientMessage::ForkThread { id, .. }
            | ClientMessage::Answer { id, .. }
            | ClientMessage::Abort { id, .. }
            | ClientMessage::CancelQueued { id, .. }
            | ClientMessage::TakeQueued { id, .. }
            | ClientMessage::SteerQueued { id, .. }
            | ClientMessage::ArchiveThread { id, .. }
            | ClientMessage::RenameThread { id, .. }
            | ClientMessage::RetitleThread { id, .. }
            | ClientMessage::SnoozeThread { id, .. }
            | ClientMessage::PinThread { id, .. }
            | ClientMessage::PinMessage { id, .. }
            | ClientMessage::MarkSeen { id, .. }
            | ClientMessage::FocusThread { id, .. }
            | ClientMessage::SearchThreads { id, .. }
            | ClientMessage::DeleteThread { id, .. }
            | ClientMessage::WaitThread { id, .. }
            | ClientMessage::ListModels { id }
            | ClientMessage::LoginAnswer { id, .. }
            | ClientMessage::LoginCancel { id, .. }
            | ClientMessage::ListMcpServers { id }
            | ClientMessage::CheckMcpServer { id, .. }
            | ClientMessage::SaveMcpServer { id, .. }
            | ClientMessage::RemoveMcpServer { id, .. }
            | ClientMessage::McpLogin { id, .. }
            | ClientMessage::McpLogout { id, .. }
            | ClientMessage::ListHosts { id }
            | ClientMessage::GenerateTitle { id, .. }
            | ClientMessage::GetBlob { id, .. }
            | ClientMessage::GetScreen { id, .. }
            | ClientMessage::ListUsage { id, .. }
            | ClientMessage::ListProxy { id, .. }
            | ClientMessage::SetProxy { id, .. }
            | ClientMessage::CheckUpdate { id }
            | ClientMessage::InstallUpdate { id } => *id,
        };
        match self.try_handle(req, conn).await {
            Ok(reply) => reply,
            Err(e) => {
                warn!("request {id} failed: {e:#}");
                ServerMessage::Error { reply_to: Some(id), message: format!("{e:#}") }
            }
        }
    }

    async fn try_handle(self: &Arc<Self>, req: ClientMessage, conn: &Conn) -> Result<ServerMessage> {
        Ok(match req {
            ClientMessage::ListProjects { id } => {
                ServerMessage::Projects { reply_to: Some(id), projects: self.storage.lock().unwrap().list_projects()? }
            }
            ClientMessage::AddProject { id, path } => {
                let path = dirs::expand(&path)?;
                anyhow::ensure!(path.is_dir(), "not a directory on this host: {}", path.display());
                let origin = git::origin(&path);
                let project_id = uuid::Uuid::now_v7().to_string();
                let project =
                    self.storage.lock().unwrap().get_or_add_project(&project_id, &path.to_string_lossy(), origin.as_deref(), now())?;
                if project.id == project_id {
                    info!(project = %project_id, path = %path.display(), "project added");
                    self.push_projects();
                }
                ServerMessage::ProjectAdded { reply_to: id, project }
            }
            ClientMessage::ListDirs { id, path } => {
                let dir = dirs::expand(&path)?;
                ServerMessage::Dirs { reply_to: id, dirs: tokio::task::spawn_blocking(move || dirs::list(&dir)).await?? }
            }
            ClientMessage::RemoveProject { id, project_id } => {
                self.storage.lock().unwrap().remove_project(&project_id, now())?;
                info!(project = %project_id, "project removed");
                self.push_projects();
                self.push_threads();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::ListThreads { id, only, .. } => {
                let listing = self.refresh_listing()?;
                match only {
                    Some(only) => {
                        ServerMessage::Threads { reply_to: Some(id), threads: listing.get(&only).cloned().into_iter().collect(), at: None }
                    }
                    None => listing.whole(Some(id)),
                }
            }
            ClientMessage::GetThread { id, thread_id, turns: true, .. } => {
                let of = thread_id.clone();
                let turns = self.read(move |storage| Ok(storage.get_thread(&of)?.map(dirigent::turns))).await?;
                let entries = turns.ok_or_else(|| anyhow!("no such thread"))?;
                ServerMessage::Thread { reply_to: id, thread_id, entries, after: None, sizes: Default::default() }
            }
            ClientMessage::GetThread { id, thread_id, after, piece: true, .. } => {
                let of = thread_id.clone();
                let read = self.read(move |storage| storage.for_clients(&of, after.as_ref(), storage::PIECE)).await?;
                let ForClients { entries, after, images } = read.ok_or_else(|| anyhow!("no such thread"))?;
                let sizes = self.image_sizes(images.iter().map(String::as_str));
                ServerMessage::StoredThread { reply_to: id, thread_id, entries, after, sizes }
            }
            ClientMessage::GetThread { id, thread_id, after, turns: false, sizes_of, piece: false } => {
                if let Some(session) = self.agent.session(&thread_id) {
                    session.resend_queue();
                }
                let of = thread_id.clone();
                let read = self.read(move |storage| storage.for_clients(&of, after.as_ref(), usize::MAX)).await?;
                let ForClients { entries, after, images } = read.ok_or_else(|| anyhow!("no such thread"))?;
                let sizes = self.image_sizes(images.iter().chain(&sizes_of).map(String::as_str));
                if let Some(session) = self.agent.session(&thread_id) {
                    session.resend_stream();
                }
                ServerMessage::StoredThread { reply_to: id, thread_id, entries, after, sizes }
            }
            ClientMessage::LeaveThread { id } => ServerMessage::Ok { reply_to: id },
            ClientMessage::PrepareThread { id, thread_id, project_id, tools } => {
                let this = self.clone();
                tokio::spawn(async move {
                    match this.load_before_its_message(&thread_id, project_id.as_deref()).await {
                        Ok(session) => session.prepare(&tools).await,
                        Err(e) => debug!(thread = %thread_id, "not prepared: {e:#}"),
                    }
                });
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::CreateThread {
                id,
                thread_id,
                project_id,
                workspace,
                base,
                parent,
                parent_service,
                name,
                report,
                notify,
                prompt,
            } => {
                let thread_id = new_thread_id(thread_id)?;
                anyhow::ensure!(parent_service.is_none() || parent.is_some(), "`parent_service` without a `parent`");
                let local_parent = parent.as_deref().filter(|_| parent_service.is_none());
                let thread = {
                    let storage = self.storage.lock().unwrap();
                    let mut cwd = storage.project_path(&project_id)?.ok_or_else(|| anyhow!("no such project"))?;
                    if let Some(p) = local_parent {
                        let parent_cwd = storage.thread_cwd(p)?.ok_or_else(|| anyhow!("no such parent thread"))?;
                        anyhow::ensure!(storage.depth(p)? + 1 < MAX_DEPTH, "sub-agents can't nest deeper than {MAX_DEPTH} levels");
                        if !workspace {
                            cwd = parent_cwd;
                        }
                    }
                    let thread = storage.create_thread(&thread_id, &project_id, &cwd, parent.as_deref(), name.as_deref(), now())?;
                    if let Some(host) = &parent_service {
                        storage.set_parent_service(&thread_id, host)?;
                    }
                    if let Some(p) = local_parent {
                        storage.set_tools(&thread_id, &storage.thread_tools(p)?)?;
                        storage.set_report(&thread_id, report, notify)?;
                    }
                    if workspace {
                        self.agent.unload(&thread_id);
                    }
                    if let Some(p) = &prompt {
                        storage.set_prompted(&thread_id, p.model.as_deref(), p.effort.as_deref(), now())?;
                        storage.set_prompt_title_unless_named(&thread_id, &p.text)?;
                        self.live.begin_run(&thread_id);
                        let step = if workspace { Starting::MakingWorkspace } else { Starting::Prompting };
                        self.starting.lock().unwrap().insert(thread_id.clone(), step);
                    }
                    thread
                };
                info!(
                    thread = %thread_id,
                    project = %project_id,
                    parent = parent.as_deref().map(tracing::field::display),
                    parent_service = parent_service.as_deref().map(tracing::field::display),
                    workspace,
                    "thread created"
                );
                if workspace {
                    if prompt.is_some() {
                        self.push_threads();
                    }
                    let (this, id, fetch) = (self.clone(), thread_id.clone(), parent_service.is_some());
                    let made = tokio::task::spawn_blocking(move || {
                        if fetch {
                            this.fetch_project(&id);
                        }
                        this.move_to_workspace(&id, Moving::NewThread, base.as_deref())
                    })
                    .await
                    .unwrap_or_else(|e| Err(anyhow!("making the workspace failed: {e}")));
                    if let Err(e) = made {
                        return Err(self.abandon(&thread_id, e));
                    }
                }
                if let Some(p) = &prompt {
                    if let Some(step) = self.starting.lock().unwrap().get_mut(&thread_id) {
                        *step = Starting::Prompting;
                    }
                    self.push_threads();
                    if let Err(e) = self.deliver(&thread_id, PromptMode::Prompt, p, None).await {
                        return Err(self.abandon(&thread_id, e));
                    }
                    self.starting.lock().unwrap().remove(&thread_id);
                    self.push_threads_soon();
                }
                let thread = self.refresh_listing()?.get(&thread_id).cloned().unwrap_or(thread);
                ServerMessage::ThreadCreated { reply_to: id, thread: Box::new(thread) }
            }
            ClientMessage::MoveToWorkspace { id, thread_id, base } => {
                self.move_to_workspace(&thread_id, Moving::ExistingThread, base.as_deref())?;
                self.push_threads();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::RemoveWorkspace { id, thread_id, detach } => {
                anyhow::ensure!(self.live.running_since(&thread_id).is_none(), "the thread is running");
                self.remove_workspace(&thread_id, detach)?;
                self.push_threads();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::VcsStatus { id, path } => {
                let dir = PathBuf::from(&path);
                let (vcs, status) = tokio::task::spawn_blocking(move || vcs::status(&dir)).await?.unzip();
                let vcs::Status { dirty, branch, refs } = status.unwrap_or_default();
                ServerMessage::VcsStatus { reply_to: id, path, vcs, dirty, branch, refs }
            }
            ClientMessage::Prompt { id, thread_id, text, mode, model, effort, images, title, tools } => {
                anyhow::ensure!(!self.starting(&thread_id), "the thread is still starting; try again in a moment");
                self.prompt(&thread_id, mode, &FirstPrompt { text, model, effort, images, title, tools }, None).await?;
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::EditMessage { id, thread_id, entry_id, text, model, effort, images, tools } => {
                anyhow::ensure!(!self.starting(&thread_id), "the thread is still starting; try again in a moment");
                anyhow::ensure!(self.live.running_since(&thread_id).is_none(), "the thread is running; stop it first");
                anyhow::ensure!(
                    self.storage.lock().unwrap().is_user_message(&thread_id, &entry_id)?,
                    "only a message the user sent can be edited"
                );
                let p = FirstPrompt { text, model, effort, images, title: None, tools };
                self.prompt(&thread_id, PromptMode::Prompt, &p, Some(&entry_id)).await?;
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::ForkThread { id, thread_id, entry_id, fork_id } => {
                let fork_id = new_thread_id(fork_id)?;
                let fork = self.storage.lock().unwrap().fork_thread(&thread_id, &entry_id, &fork_id, now())?;
                info!(thread = %fork_id, source = %thread_id, entry = %entry_id, "thread forked");
                self.push_threads();
                ServerMessage::ThreadCreated { reply_to: id, thread: Box::new(fork) }
            }
            ClientMessage::Answer { id, thread_id, ask_id, answers, silent } => {
                self.takes_messages(&thread_id)?;
                let ask = self.storage.lock().unwrap().take_ask(&thread_id, &ask_id)?.ok_or_else(|| anyhow!("already answered"))?;
                info!(thread = %thread_id, dismissed = answers.is_none(), silent, "ask answered");
                if silent {
                    self.push_threads();
                    return Ok(ServerMessage::Ok { reply_to: id });
                }
                self.storage.lock().unwrap().unarchive(&thread_id)?;
                self.live.begin_run(&thread_id);
                self.push_threads();
                let sent = match self.ensure_loaded(&thread_id).await {
                    Ok(session) => session.answer(ask, answers),
                    Err(e) => Err(e),
                };
                if sent.is_err() && self.live.settle(&thread_id).is_some() {
                    self.push_threads();
                }
                sent?;
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::ListModels { id } => {
                let set_up = !dirigent_agent::config::Proxy::load(&self.agent.dirs)?.url.is_empty();
                let models = if set_up { self.models.models().await? } else { vec![] };
                let info = |m: dirigent_agent::proxy::Model| ModelInfo {
                    id: m.id,
                    name: m.name,
                    owner: m.owner,
                    context_window: m.context_window,
                    efforts: m.efforts,
                };
                ServerMessage::Models { reply_to: id, models: models.into_iter().map(info).collect() }
            }
            ClientMessage::McpLogin { id, name } => self.mcp_login(conn, id, &name).await,
            ClientMessage::LoginAnswer { id, login, prompt, value } => {
                self.logins.answer(conn.id, login, prompt, value)?;
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::LoginCancel { id, login } => {
                self.logins.cancel(conn.id, login);
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::ListMcpServers { id } => {
                let (servers, path) = dirigent_agent::mcp::list(&self.agent.dirs)?;
                ServerMessage::McpServers { reply_to: id, servers, path, declared: declared(&self.agent.dirs.config_file()) }
            }
            ClientMessage::CheckMcpServer { id, name } => {
                ServerMessage::McpStatus { reply_to: id, status: dirigent_agent::mcp::check(&self.agent.dirs, &name).await? }
            }
            ClientMessage::SaveMcpServer { id, name, config } => {
                dirigent_agent::mcp::save(&self.agent.dirs, &name, config)?;
                info!(server = %name, "MCP server saved");
                self.unload_idle_sessions();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::RemoveMcpServer { id, name } => {
                dirigent_agent::mcp::remove(&self.agent.dirs, &name)?;
                info!(server = %name, "MCP server removed");
                self.unload_idle_sessions();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::McpLogout { id, name } => {
                dirigent_agent::mcp::sign_out(&self.agent.dirs, &name)?;
                info!(server = %name, "signed out of MCP server");
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::ListHosts { id } => {
                let listed = hosts::load()?;
                tunnel::retain(listed.values().map(|h| h.url.as_str()));
                let reached = futures_util::future::join_all(listed.into_iter().map(|(name, host)| async move {
                    if tokio::time::timeout(remote::CONNECT, host.is_local()).await.unwrap_or(false) {
                        return Err(name);
                    }
                    Ok(match host.endpoint().await {
                        Ok(e) => HostInfo { name, url: e.url, bearer: e.bearer, error: None },
                        Err(e) => HostInfo { name, url: host.url, bearer: None, error: Some(format!("{e:#}")) },
                    })
                }))
                .await;
                let (mut hosts, mut own) = (vec![], vec![]);
                for host in reached {
                    match host {
                        Ok(host) => hosts.push(host),
                        Err(name) => own.push(name),
                    }
                }
                ServerMessage::Hosts { reply_to: id, hosts, own }
            }
            ClientMessage::GenerateTitle { id, title, text } => title::generate(&*self.models, &title, &text, None).await?.reply(id),
            ClientMessage::RetitleThread { id, thread_id, model, reasoning } => {
                let of = thread_id.clone();
                let (prompts, reply) = self.read(move |storage| storage.conversation(&of)).await?;
                anyhow::ensure!(!prompts.is_empty(), "the thread has no messages to name it from");
                let settings = TitleGen { model, reasoning, prompt: title::PROMPT.into() };
                let r = title::generate(&*self.models, &settings, &title::digest(&prompts, reply.as_deref()), None).await?;
                self.storage.lock().unwrap().set_name(&thread_id, &r.title)?;
                info!(thread = %thread_id, "thread retitled");
                self.push_threads();
                r.reply(id)
            }
            ClientMessage::GetBlob { id, blob_id } => {
                let read = move |storage: &Storage| {
                    let (mime_type, bytes) = storage.blob(&blob_id)?.ok_or_else(|| anyhow!("no such blob"))?;
                    let data = base64::Engine::encode(&base64::prelude::BASE64_STANDARD, bytes);
                    Ok(ServerMessage::Blob { reply_to: id, blob_id, mime_type, data })
                };
                self.read(read).await?
            }
            ClientMessage::GetScreen { id, thread_id, frame, offset } => {
                let piece = self.screens.piece(&conn.reading, &thread_id, frame, usize::try_from(offset)?).await;
                ServerMessage::Screen {
                    reply_to: id,
                    thread_id,
                    frame: piece.frame,
                    mime_type: "image/jpeg".into(),
                    total: piece.total as u64,
                    offset,
                    data: piece.data,
                }
            }
            ClientMessage::ListUsage { id, since, until, bucket_ms } => {
                ServerMessage::Usage { reply_to: id, buckets: self.read(move |storage| storage.usage(since, until, bucket_ms)).await? }
            }
            ClientMessage::ListProxy { id, since, until, bucket_ms } => {
                self.poll_proxy(proxy::FRESH_MS).await;
                let samples = if until > since { self.storage.lock().unwrap().proxy_samples(since, until, bucket_ms)? } else { vec![] };
                ServerMessage::Proxy { reply_to: id, proxy: self.proxy(samples, false).await }
            }
            ClientMessage::SetProxy { id, url, key, management_key } => {
                self.set_proxy(&url, &key, &management_key).await?;
                ServerMessage::Proxy { reply_to: id, proxy: self.proxy(vec![], true).await }
            }
            ClientMessage::CheckUpdate { id } => {
                ServerMessage::Update { reply_to: id, version: tokio::task::spawn_blocking(update::available).await?? }
            }
            ClientMessage::InstallUpdate { id } => {
                tokio::task::spawn_blocking(update::install).await??;
                tokio::spawn(async {
                    tokio::time::sleep(update::REPLY_FLUSH_GRACE_BEFORE_RESTART).await;
                    tokio::task::spawn_blocking(|| update::restart());
                });
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::Abort { id, thread_id } => {
                info!(thread = %thread_id, "abort");
                self.storage.lock().unwrap().set_archive_when_done(&thread_id, false)?;
                match self.agent.session(&thread_id).filter(|session| session.busy()) {
                    Some(session) => {
                        session.abort();
                        self.storage.lock().unwrap().set_working(&thread_id, false)?;
                    }
                    None if self.storage.lock().unwrap().set_working(&thread_id, false)? => {
                        self.run_ended(&thread_id);
                        self.push_threads();
                    }
                    None if self.live.settle(&thread_id).is_some() => self.push_threads(),
                    None => {}
                }
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::CancelQueued { id, thread_id, text, queued_id } => {
                let session = self.agent.session(&thread_id);
                let dropped = session.is_some_and(|s| match &queued_id {
                    Some(queued_id) => s.take_queued(queued_id).is_some(),
                    None => s.cancel_queued(&text),
                });
                anyhow::ensure!(dropped, NOT_QUEUED);
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::TakeQueued { id, thread_id, queued_id } => {
                let taken = self.agent.session(&thread_id).and_then(|s| s.take_queued(&queued_id));
                let (text, images) = taken.ok_or_else(|| anyhow!(NOT_QUEUED))?;
                ServerMessage::Unqueued { reply_to: id, thread_id, text, images }
            }
            ClientMessage::SteerQueued { id, thread_id, queued_id } => {
                anyhow::ensure!(self.agent.session(&thread_id).is_some_and(|s| s.steer_queued(&queued_id)), NOT_QUEUED);
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::ArchiveThread { id, thread_id, archived } => {
                {
                    let storage = self.storage.lock().unwrap();
                    if archived {
                        let family = storage.family(&thread_id)?;
                        let busy = self.live.any_working(&family);
                        anyhow::ensure!(!busy, "the thread or one of its sub-agents is still working; archive it once they are done");
                        self.archive(&storage, &thread_id, &family)?;
                    } else {
                        storage.set_archived(&thread_id, false, now())?;
                    }
                }
                self.push_threads();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::RenameThread { id, thread_id, name } => {
                let name = name.trim();
                anyhow::ensure!(!name.is_empty(), "a thread's name can't be empty");
                self.storage.lock().unwrap().set_name(&thread_id, name)?;
                info!(thread = %thread_id, "thread renamed");
                self.push_threads();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::SnoozeThread { id, thread_id, snoozed, until } => {
                {
                    let storage = self.storage.lock().unwrap();
                    if snoozed { storage.snooze(&thread_id, until)? } else { storage.wake(&thread_id)? }
                }
                self.push_threads();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::PinThread { id, thread_id, pinned } => {
                self.storage.lock().unwrap().set_pinned(&thread_id, pinned)?;
                self.push_threads();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::PinMessage { id, thread_id, entry_id, pinned } => {
                self.storage.lock().unwrap().set_message_pin(&thread_id, &entry_id, pinned)?;
                self.push_threads();
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::MarkSeen { id, thread_id, updated_at } => {
                if self.storage.lock().unwrap().set_seen(&thread_id, updated_at)? {
                    self.push_threads();
                }
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::FocusThread { id, thread_id } => {
                anyhow::ensure!(self.storage.lock().unwrap().thread_cwd(&thread_id)?.is_some(), "no such thread");
                self.push(ServerMessage::Focus { thread_id });
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::SearchThreads { id, query, limit } => {
                let hits = self.read(move |storage| storage.search(&query, limit.clamp(1, 100))).await?;
                ServerMessage::Search { reply_to: id, hits }
            }
            ClientMessage::DeleteThread { id, thread_id } => {
                anyhow::ensure!(!self.starting(&thread_id), "the thread is still starting; try again in a moment");
                self.delete_thread(&thread_id)?;
                ServerMessage::Ok { reply_to: id }
            }
            ClientMessage::WaitThread { id, thread_id, seen } => {
                let mut lists = self.lists_pushed.subscribe();
                loop {
                    if let Poll::Ready(settled) = self.settled_past(&thread_id, seen.as_deref())? {
                        return Ok(ServerMessage::ThreadSettled { reply_to: id, thread_id, settled });
                    }
                    tokio::select! {
                        _ = conn.out.closed() => anyhow::bail!("the connection closed"),
                        pushed = lists.changed() => pushed?,
                    }
                }
            }
        })
    }

    fn settled_past(&self, thread_id: &str, seen: Option<&str>) -> Result<Poll<Option<Settled>>> {
        let storage = self.storage.lock().unwrap();
        if storage.thread_cwd(thread_id)?.is_none() {
            return Ok(Poll::Ready(None));
        }
        let family = storage.family(thread_id)?;
        let works = self.live.any_working(&family) || family.iter().any(|t| self.starting(t));
        if works || storage.last_entry_id(thread_id)?.as_deref() == seen {
            return Ok(Poll::Pending);
        }
        let Some(mut settled) = settled(&storage, thread_id)? else { return Ok(Poll::Ready(None)) };
        for sub_agent in family.iter().filter(|t| *t != thread_id) {
            settled.asks.extend(storage.thread(sub_agent)?.iter().flat_map(questions));
        }
        Ok(Poll::Ready(Some(settled)))
    }

    fn unload_idle_sessions(&self) {
        for id in self.unload_idle(Duration::ZERO) {
            info!(thread = %id, "unloaded idle session: the MCP servers changed");
        }
    }

    fn unload_idle(&self, max_idle: Duration) -> Vec<String> {
        let idle = self.agent.unload_idle(max_idle);
        for id in &idle {
            self.screens.clear(id);
            self.live.settle(id);
            self.live.unloaded(id);
        }
        idle
    }

    fn disconnected(&self, conn: u64) {
        self.logins.disconnected(conn);
    }

    fn takes_messages(&self, thread_id: &str) -> Result<()> {
        anyhow::ensure!(
            !self.storage.lock().unwrap().thread_locked(thread_id)?,
            "This thread could not be converted from pi whole: it can be read and forked, but takes no message"
        );
        Ok(())
    }

    async fn prompt(self: &Arc<Self>, thread_id: &str, mode: PromptMode, p: &FirstPrompt, edit: Option<&str>) -> Result<()> {
        self.takes_messages(thread_id)?;
        let idle = self.live.running_since(thread_id).is_none();
        let new_turn = idle || mode == PromptMode::Prompt;
        let unarchived = {
            let storage = self.storage.lock().unwrap();
            storage.set_archive_when_done(thread_id, false)?;
            storage.unarchive(thread_id)?
        };
        let before = self.storage.lock().unwrap().thread_model(thread_id)?;
        if new_turn {
            {
                let storage = self.storage.lock().unwrap();
                storage.set_prompted(thread_id, p.model.as_deref(), p.effort.as_deref(), now())?;
                storage.set_prompt_title_unless_named(thread_id, &p.text)?;
            }
            self.live.begin_run(thread_id);
        }
        if new_turn || unarchived {
            self.push_threads();
        }
        let sent = self.deliver(thread_id, mode, p, edit).await;
        let (model, effort) = before;
        let runs_on = match &sent {
            Ok(()) if !new_turn && p.model.is_some() => Some((p.model.clone(), p.effort.clone().or(effort))),
            Err(_) if idle && self.live.settle(thread_id).is_some() => Some((model, effort)),
            _ => None,
        };
        if let Some((model, effort)) = runs_on {
            self.storage.lock().unwrap().set_model(thread_id, model.as_deref(), effort.as_deref())?;
            self.push_threads();
        }
        sent
    }

    async fn deliver(self: &Arc<Self>, thread_id: &str, mode: PromptMode, p: &FirstPrompt, edit: Option<&str>) -> Result<()> {
        info!(thread = %thread_id, ?mode, model = p.model.as_deref().map(tracing::field::display), "prompt");
        if let Some(tools) = &p.tools {
            self.storage.lock().unwrap().set_tools(thread_id, tools)?;
        }
        let session = self.ensure_loaded(thread_id).await?;
        let prompt = Prompt {
            text: p.text.clone(),
            images: p.images.clone(),
            mode: Some(mode),
            model: p.model.clone(),
            effort: p.effort.clone(),
            tools: p.tools.clone(),
            edit: edit.map(str::to_owned),
        };
        session.prompt(prompt).await?;
        if let Some(settings) = p.title.clone() {
            let (this, thread_id, text) = (self.clone(), thread_id.to_owned(), p.text.clone());
            tokio::spawn(async move { this.name_thread(&thread_id, &settings, &text).await });
        }
        Ok(())
    }

    async fn name_thread(&self, thread_id: &str, settings: &TitleGen, text: &str) {
        let own = self.storage.lock().unwrap().thread_model(thread_id).ok().and_then(|(model, _)| model);
        let title = title::generate(&*self.models, settings, text, own.as_deref()).await;
        let named = title.and_then(|title| self.storage.lock().unwrap().set_title_unless_renamed(thread_id, &title.title));
        match named {
            Ok(()) => {
                self.push(ServerMessage::Event { thread_id: thread_id.to_owned(), event: Event::Titled });
                self.push_threads();
            }
            Err(e) => {
                warn!(thread = %thread_id, "title generation failed: {e:#}");
                let event = Event::Warning { message: format!("title generation failed: {e:#}") };
                self.push(ServerMessage::Event { thread_id: thread_id.to_owned(), event });
            }
        }
    }

    fn starting(&self, thread_id: &str) -> bool {
        self.starting.lock().unwrap().contains_key(thread_id)
    }

    fn abandon(&self, thread_id: &str, e: anyhow::Error) -> anyhow::Error {
        if let Err(e) = self.delete_thread(thread_id) {
            error!(thread = %thread_id, "delete unstarted thread: {e:#}");
        }
        self.live.settle(thread_id);
        self.starting.lock().unwrap().remove(thread_id);
        e
    }

    fn delete_thread(&self, thread_id: &str) -> Result<()> {
        self.unload(thread_id);
        if self.storage.lock().unwrap().thread_workspace(thread_id)?.is_some()
            && let Err(e) = self.remove_workspace(thread_id, false)
        {
            error!(thread = %thread_id, "remove workspace: {e:#}");
        }
        self.storage.lock().unwrap().delete_thread(thread_id)?;
        info!(thread = %thread_id, "thread deleted");
        let _ = std::fs::remove_dir_all(data_dir().join("jobs").join(thread_id));
        self.push_threads();
        Ok(())
    }

    async fn notify_thread(&self, thread_id: &str, notice: Notice, when: Notify) -> Result<()> {
        let sent = match self.ensure_loaded(thread_id).await {
            Ok(session) => session.notify(notice, when),
            Err(e) => Err(e),
        };
        if sent.is_err() && self.live.settle(thread_id).is_some() {
            self.store_working(thread_id);
            self.push_threads();
        }
        sent
    }

    async fn on_child_settled(&self, thread_id: &str, parent: &str) {
        let (settled, (report, notify)) = {
            let storage = self.storage.lock().unwrap();
            (settled(&storage, thread_id).ok().flatten().unwrap_or_default(), storage.report(thread_id).unwrap_or_default())
        };
        self.notify_parent(parent, thread_id, child_notice(thread_id, None, &settled, report), notify).await;
    }

    fn wake_parent(&self, parent: &str) {
        if let Err(e) = self.storage.lock().unwrap().unarchive(parent) {
            error!(thread = %parent, "unarchive: {e:#}");
        }
        self.live.begin_run(parent);
        self.store_working(parent);
        self.live.notice_coming(parent);
        self.push_threads_soon();
    }

    async fn notify_parent(&self, parent: &str, child: &str, notice: Notice, notify: Notify) {
        info!(thread = %parent, child = %child, "notifying parent of sub-agent");
        if let Err(e) = self.notify_thread(parent, notice, notify).await {
            error!(thread = %parent, child = %child, "notify parent: {e:#}");
        }
        self.live.notice_arrived(parent);
        self.push_threads_soon();
    }

    fn fetch_project(&self, thread_id: &str) {
        let fetched = self.thread_repo(thread_id).and_then(|(repo, vcs)| vcs::fetch(vcs, &repo));
        match fetched {
            Ok(()) => info!(thread = %thread_id, "fetched the project for a remote parent"),
            Err(e) => warn!(thread = %thread_id, "fetch for a remote parent: {e:#}"),
        }
    }

    fn workspace_dir(&self, thread_id: &str) -> PathBuf {
        data_dir().join("workspaces").join(dirigent_protocol::workspace_name(thread_id))
    }

    fn thread_repo(&self, thread_id: &str) -> Result<(PathBuf, Vcs)> {
        let repo = self.storage.lock().unwrap().thread_project_path_incl_deleted(thread_id)?.ok_or_else(|| anyhow!("no such thread"))?;
        let repo = PathBuf::from(repo);
        let vcs = vcs::detect(&repo).ok_or_else(|| anyhow!("{} is not a git or jj repository", repo.display()))?;
        Ok((repo, vcs))
    }

    fn move_to_workspace(&self, thread_id: &str, moving: Moving, base: Option<&str>) -> Result<()> {
        anyhow::ensure!(moving == Moving::NewThread || self.live.running_since(thread_id).is_none(), "the thread is running");
        let (repo, vcs) = self.thread_repo(thread_id)?;
        let recreating = self.storage.lock().unwrap().thread_workspace(thread_id)?.is_some();
        anyhow::ensure!(
            recreating || moving == Moving::NewThread || !vcs::status_of(vcs, &repo)?.dirty,
            "the working copy has uncommitted changes; commit them first"
        );
        let dest = self.workspace_dir(thread_id);
        if recreating && dest.exists() && !vcs::is_workspace(&dest) {
            std::fs::remove_dir_all(&dest)?;
        }
        vcs::add_workspace(vcs, &repo, &dest, thread_id, base)?;
        info!(thread = %thread_id, path = %dest.display(), base = base.map(tracing::field::display), "workspace added");
        let dest = dest.to_string_lossy().into_owned();
        let kind = match vcs {
            Vcs::Git => "git worktree",
            Vcs::Jj => "jj workspace",
        };
        self.relocate(
            thread_id,
            &dest,
            Some(&dest),
            &format!("Working directory is now {dest}, an isolated {kind} of {}; use paths under it from now on.", repo.display()),
        )
    }

    fn remove_workspace(&self, thread_id: &str, detach: bool) -> Result<()> {
        let ws = self.storage.lock().unwrap().thread_workspace(thread_id)?.ok_or_else(|| anyhow!("the thread has no workspace"))?;
        let repo = self.storage.lock().unwrap().thread_project_path_incl_deleted(thread_id)?.ok_or_else(|| anyhow!("no such thread"))?;
        if !detach {
            delete_workspace(&repo, &ws, thread_id)?;
        }
        self.leave_workspace(thread_id, &repo)?;
        info!(thread = %thread_id, path = %ws, detach, "workspace removed");
        Ok(())
    }

    fn leave_workspace(&self, thread_id: &str, repo: &str) -> Result<()> {
        self.relocate(thread_id, repo, None, &format!("Working directory is now {repo} again; use paths under it from now on."))
    }

    fn archive(&self, storage: &Storage, thread_id: &str, family: &[String]) -> Result<()> {
        storage.set_archived(thread_id, true, now())?;
        for t in family.iter().filter(|t| self.live.jobs(t).left_running > 0) {
            info!(thread = %t, "archived: stopping the jobs it left running");
            self.unload(t);
        }
        Ok(())
    }

    fn archive_if_it_asked_to(self: &Arc<Self>, thread_id: &str) -> Result<()> {
        let (workspace, repo, family) = {
            let storage = self.storage.lock().unwrap();
            if !storage.archive_when_done(thread_id)? {
                return Ok(());
            }
            let failed_or_stopped = storage.last_answer(thread_id)?.is_none_or(|answer| answer.stop != Stop::End);
            if failed_or_stopped {
                return storage.set_archive_when_done(thread_id, false);
            }
            let family = storage.family(thread_id)?;
            let mut asks = false;
            for t in &family {
                asks |= storage.thread(t)?.is_some_and(|t| !t.asks.is_empty());
            }
            let started_again = self.agent.session(thread_id).is_some_and(|session| session.running());
            let awaits_remote = storage.awaited_remote_children()?.iter().any(|child| family.contains(&child.parent_id));
            if asks || started_again || awaits_remote || self.live.any_working(&family) {
                return Ok(());
            }
            storage.set_archive_when_done(thread_id, false)?;
            self.archive(&storage, thread_id, &family)?;
            info!(thread = %thread_id, "archived itself");
            (storage.thread_workspace(thread_id)?, storage.thread_project_path_incl_deleted(thread_id)?, family)
        };
        let Some((workspace, repo)) = workspace.zip(repo) else { return Ok(()) };
        let a_fork_works_there = self.refresh_listing()?.threads().any(|t| t.cwd == workspace && !t.archived && !family.contains(&t.id));
        if a_fork_works_there {
            return Ok(());
        }
        self.leave_workspace(thread_id, &repo)?;
        let (this, id) = (self.clone(), thread_id.to_owned());
        tokio::task::spawn_blocking(move || {
            if let Err(e) = delete_workspace(&repo, &workspace, &id) {
                error!(thread = %id, "delete the workspace of a thread that archived itself: {e:#}");
                let event = Event::Warning { message: format!("its workspace was not deleted: {e:#}") };
                this.push(ServerMessage::Event { thread_id: id, event });
            }
        });
        Ok(())
    }

    fn relocate(&self, thread_id: &str, cwd: &str, workspace: Option<&str>, notice: &str) -> Result<()> {
        let storage = self.storage.lock().unwrap();
        storage.set_cwd(thread_id, cwd, workspace)?;
        if let Some(parent) = storage.last_entry_id(thread_id)? {
            let entry = Entry {
                seq: 0,
                id: uuid::Uuid::new_v4().simple().to_string()[..16].to_owned(),
                parent_id: Some(parent),
                at: now(),
                body: Body::Notice(Notice::Info { text: notice.to_owned() }),
            };
            let entry = storage.append_entry(thread_id, entry, now())?;
            self.push(ServerMessage::Entry { thread_id: thread_id.to_owned(), entry, sizes: Default::default() });
        }
        drop(storage);
        {
            let mut missing = self.missing.lock().unwrap();
            missing.threads.remove(thread_id);
            missing.relocations += 1;
        }
        self.unload(thread_id);
        self.store_working(thread_id);
        Ok(())
    }

    async fn load_before_its_message(&self, thread_id: &str, project_id: Option<&str>) -> Result<Arc<Session>> {
        {
            // Held until the session is there: a `CreateThread` that puts the thread in a
            // workspace unloads it, and does so only after this.
            let storage = self.storage.lock().unwrap();
            if storage.thread_cwd(thread_id)?.is_none() {
                let id = new_thread_id(Some(thread_id.to_owned()))?;
                let project = project_id.ok_or_else(|| anyhow!("no such thread"))?;
                let cwd = storage.project_path(project)?.ok_or_else(|| anyhow!("no such project"))?;
                info!(thread = %thread_id, project = %project, "session loaded for a thread to come");
                return Ok(self.agent.load(Thread { id, cwd, ..Thread::default() }));
            }
        }
        anyhow::ensure!(!self.starting(thread_id), "it is starting");
        self.takes_messages(thread_id)?;
        self.ensure_loaded(thread_id).await
    }

    async fn ensure_loaded(&self, thread_id: &str) -> Result<Arc<Session>> {
        if let Some(session) = self.agent.session(thread_id) {
            return Ok(session);
        }
        let workspace = self.storage.lock().unwrap().thread_workspace(thread_id)?;
        if let Some(workspace) = workspace {
            tokio::task::spawn_blocking(move || vcs::update_stale(Path::new(&workspace))).await?;
        }
        loop {
            let relocations = self.missing.lock().unwrap().relocations;
            let id = thread_id.to_owned();
            let load = move |storage: &Storage| {
                let cwd = storage.thread_cwd(&id)?.ok_or_else(|| anyhow!("no such thread"))?;
                let (model, effort) = storage.thread_model(&id)?;
                let (entries, tools) = (storage.get_thread(&id)?.unwrap_or_default(), storage.thread_tools(&id)?);
                Ok(Thread { id, cwd, entries, model, effort, tools })
            };
            let thread = self.read(load).await?;
            let missing = self.missing.lock().unwrap();
            let relocated_meanwhile = missing.relocations != relocations;
            if !relocated_meanwhile {
                self.screens.clear(thread_id);
                info!(thread = %thread_id, "session loaded");
                return Ok(self.agent.load(thread));
            }
        }
    }

    fn run_ended(self: &Arc<Self>, thread_id: &str) {
        self.screens.clear(thread_id);
        let parent = self.storage.lock().unwrap().local_parent(thread_id).ok().flatten();
        if let Some(parent) = &parent {
            self.wake_parent(parent);
        }
        let ms = self.live.settle(thread_id);
        self.store_working(thread_id);
        info!(thread = %thread_id, secs = ms.map(|ms| ms / 1000), "run ended");
        if let Some(ms) = ms
            && let Err(e) = self.storage.lock().unwrap().set_last_run(thread_id, ms)
        {
            error!(thread = %thread_id, "set last run: {e:#}");
        }
        if let Err(e) = self.archive_if_it_asked_to(thread_id) {
            error!(thread = %thread_id, "archive a thread that asked for it: {e:#}");
        }
        if let Some(parent) = parent {
            let (this, id) = (self.clone(), thread_id.to_owned());
            tokio::spawn(async move { this.on_child_settled(&id, &parent).await });
        }
    }

    fn on_out(self: &Arc<Self>, thread_id: &str, out: Out) {
        let thread_id = thread_id.to_owned();
        match out {
            Out::Entry(entry) => {
                if let Body::Assistant(Assistant { error: Some(error), .. }) = &entry.body {
                    warn!(thread = %thread_id, "run failed: {error}");
                }
                let stored = self.storage.lock().unwrap().append_entry(&thread_id, entry, now());
                match stored {
                    Ok(entry) => {
                        let sizes = self.image_sizes(entry.message_images());
                        self.push(ServerMessage::Entry { thread_id, entry: entry.for_clients(), sizes });
                    }
                    Err(e) => error!(thread = %thread_id, "append entry: {e:#}"),
                }
                self.push_threads_soon();
            }
            Out::Event(event) => {
                let lifecycle = matches!(event, Event::RunStart | Event::RunEnd | Event::CompactionStart | Event::CompactionEnd);
                match &event {
                    Event::RunStart => {
                        info!(thread = %thread_id, "run started");
                        self.live.begin_run(&thread_id);
                        self.store_working(&thread_id);
                        if let Err(e) = self.storage.lock().unwrap().unarchive(&thread_id) {
                            error!(thread = %thread_id, "unarchive: {e:#}");
                        }
                    }
                    Event::RunEnd => self.run_ended(&thread_id),
                    Event::CompactionStart => self.live.set_compacting(&thread_id, true),
                    Event::CompactionEnd => self.live.set_compacting(&thread_id, false),
                    Event::Warning { message } => warn!(thread = %thread_id, "{message}"),
                    _ => {}
                }
                self.push(ServerMessage::Event { thread_id, event });
                if lifecycle {
                    self.push_threads_soon();
                }
            }
            Out::Died(bug) => drop(tokio::spawn(self.clone().revive(thread_id, bug))),
            Out::Spent { provider, model, usage } => {
                if let Err(e) = self.storage.lock().unwrap().spend(&thread_id, now(), &provider, &model, &usage) {
                    error!(thread = %thread_id, "count a request: {e:#}");
                }
                self.push_threads_soon();
            }
            Out::Ask(ask) => {
                info!(thread = %thread_id, "asking the user");
                if let Err(e) = self.storage.lock().unwrap().add_ask(&thread_id, &ask, now()) {
                    error!(thread = %thread_id, "add ask: {e:#}");
                }
                self.push_threads_soon();
            }
            Out::Jobs { running, free } => {
                self.live.set_jobs(&thread_id, running, free);
                if self.live.running_since(&thread_id).is_none() {
                    self.store_working(&thread_id);
                }
                self.push_threads_soon();
            }
            Out::NixShell(active) => {
                self.live.set_nix_shell(&thread_id, active);
                self.push_threads_soon();
            }
            Out::Screen(screen) => {
                let (frame, new) = self.screens.update(&thread_id, screen.image);
                let event = Event::Screen { frame, action: screen.action, cursor: screen.cursor, desktop: screen.desktop };
                self.push(ServerMessage::Event { thread_id, event });
                if new {
                    self.push_threads_soon();
                }
            }
        }
    }
}

struct AgentHost(std::sync::Weak<Service>);

impl dirigent_agent::Host for AgentHost {
    fn emit(&self, thread_id: &str, out: Out) {
        if let Some(svc) = self.0.upgrade() {
            svc.on_out(thread_id, out);
        }
    }

    fn put_blob(&self, mime: &str, bytes: &[u8]) -> String {
        let Some(svc) = self.0.upgrade() else { return String::new() };
        let kept = svc.storage.lock().unwrap().put_blob(mime, bytes);
        kept.unwrap_or_else(|e| {
            error!("keep a blob: {e:#}");
            String::new()
        })
    }

    fn blob(&self, id: &str) -> Option<(String, Vec<u8>)> {
        self.0.upgrade()?.storage.lock().unwrap().blob(id).ok().flatten()
    }

    fn children_busy(&self, thread_id: &str) -> bool {
        let Some(svc) = self.0.upgrade() else { return false };
        svc.refresh_listing().map_or(true, |listing| {
            listing.threads().any(|t| {
                (t.id == thread_id && t.awaits_remote) || (t.parent_id.as_deref() == Some(thread_id) && (t.running() || t.jobs > 0))
            })
        })
    }

    fn tools(&self, thread_id: &str) -> Vec<Arc<dyn dirigent_agent::tool::Tool>> {
        vec![Arc::new(dirigent::Dirigent::new(self.0.clone(), thread_id))]
    }
}

fn delete_workspace(repo: &str, workspace: &str, thread_id: &str) -> Result<()> {
    let (repo, workspace) = (Path::new(repo), Path::new(workspace));
    match vcs::detect(repo) {
        Some(vcs) => vcs::remove_workspace(vcs, repo, workspace, thread_id)?,
        None if workspace.exists() => std::fs::remove_dir_all(workspace)?,
        None => {}
    }
    Ok(())
}

fn child_notice(thread_id: &str, host: Option<&str>, settled: &Settled, report: Report) -> Notice {
    let name = settled.name.clone().unwrap_or_else(|| "untitled".into());
    let on = host.map(|h| format!(", on {h}")).unwrap_or_default();
    let who = format!("Sub-agent \"{name}\" (thread {thread_id}{on})");
    let (asks, reply) = (&settled.asks, &settled.reply);
    let text = if !asks.is_empty() {
        let asks = asks.iter().map(|q| format!("- {q}")).collect::<Vec<_>>().join("\n");
        let failure = settled.error.as_ref().map(|error| format!("\n\nIts run failed: {error}")).unwrap_or_default();
        format!("{who} is waiting on the user's answer to:\n{asks}{failure}")
    } else {
        match (reply, &settled.error) {
            (Some(_), _) if report == Report::Done => format!("{who} finished. Use `read` for its reply."),
            (Some(r), _) => format!("{who} finished. Its reply:\n\n{}", truncate(r, NOTICE_CHARS)),
            (None, Some(error)) => format!("{who} failed: {error}"),
            (None, None) => format!("{who} stopped without a reply."),
        }
    };
    Notice::Child { text, thread_id: thread_id.to_owned(), name, asking: !asks.is_empty(), failed: asks.is_empty() && reply.is_none() }
}

fn settled(storage: &Storage, thread_id: &str) -> Result<Option<Settled>> {
    let Some(thread) = storage.thread(thread_id)? else { return Ok(None) };
    let answer = storage.last_answer(thread_id)?;
    Ok(Some(Settled {
        asks: questions(&thread),
        name: thread.name,
        reply: answer.as_ref().and_then(storage::final_reply).filter(|text| !text.trim().is_empty()),
        error: answer.and_then(|a| a.error),
        last: storage.last_entry_id(thread_id)?,
    }))
}

fn questions(thread: &ThreadSummary) -> Vec<String> {
    thread.asks.iter().flat_map(|a| a.questions.iter().map(|q| q.text.clone())).collect()
}

pub(crate) fn now() -> i64 {
    std::time::UNIX_EPOCH.elapsed().map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn new_thread_id(pick: Option<String>) -> Result<String> {
    match pick {
        Some(t) => {
            anyhow::ensure!(uuid::Uuid::parse_str(&t).is_ok_and(|u| u.to_string() == t), "not a lowercase uuid: {t}");
            Ok(t)
        }
        None => Ok(uuid::Uuid::now_v7().to_string()),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let cut = (0..=max).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
    format!("{}…", &s[..cut])
}

#[derive(Debug, Default, PartialEq)]
struct Dirs {
    data: Option<PathBuf>,
    config: Option<PathBuf>,
}

static DIRS: std::sync::OnceLock<Dirs> = std::sync::OnceLock::new();

pub const USAGE: &str = "options: --data-dir DIR (dbs, proxy.json, workspaces, jobs, logs; default $XDG_DATA_HOME/dirigent, \
                         %LOCALAPPDATA%\\dirigent on Windows) --config-dir DIR (agent.toml, AGENTS.md, skills, hosts.toml, config.toml, themes; \
                         default $XDG_CONFIG_HOME/dirigent, %APPDATA%\\dirigent on Windows); a nightly build's \
                         are dirigent-nightly";

static RUNNING: Mutex<Option<(Arc<Agent>, tokio::runtime::Handle)>> = Mutex::new(None);

/// The process is about to exit (the desktop quits, the service was told to stop): what the
/// agent's sessions started goes with it, where it would live on by itself: their commands
/// (killed at once), MCP servers and screens (`Agent::shutdown`). Blocks, for
/// `SHUTDOWN_WAIT` at the most: not for a thread of the service's runtime to call.
pub fn shutdown() {
    let Some((agent, runtime)) = RUNNING.lock().unwrap().take() else { return };
    let (done, wait) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        agent.shutdown().await;
        let _ = done.send(());
    });
    match wait.recv_timeout(SHUTDOWN_WAIT) {
        Ok(()) => info!("the agent shut down"),
        Err(e) => warn!("the agent did not shut down in time: {e}"),
    }
}

pub(crate) fn open_storage(data: &Path) -> Result<Storage> {
    Storage::open(&data.join(DB))
}

/// Take `--data-dir DIR` / `--config-dir DIR` from the command line, every binary's only
/// options, and return the operands (the desktop takes a folder to open, `dirigent` and the
/// service a command).
/// Call it first thing in `main`, before anything asks for a directory. A test instance
/// points both elsewhere so it never touches the real dbs or config (and, unlike overriding
/// `XDG_*`, nothing it spawns sees a changed environment).
pub fn init_dirs() -> Result<Vec<String>> {
    let (dirs, operands) = parse_dirs(std::env::args().skip(1))?;
    let _ = DIRS.set(dirs);
    Ok(operands)
}

/// `init_dirs` for Android, where an app has no command line. Call it as early.
pub fn set_dirs(data: PathBuf, config: PathBuf) {
    let _ = DIRS.set(Dirs { data: Some(data), config: Some(config) });
}

/// The options `init_dirs` took, as arguments again: what a restarted instance gets.
pub fn dir_args() -> Vec<String> {
    let Some(dirs) = DIRS.get() else { return vec![] };
    let flag = |name: &str, dir: &Option<PathBuf>| dir.iter().flat_map(|d| [name.to_owned(), d.display().to_string()]).collect::<Vec<_>>();
    [flag("--data-dir", &dirs.data), flag("--config-dir", &dirs.config)].concat()
}

fn parse_dirs(args: impl Iterator<Item = String>) -> Result<(Dirs, Vec<String>)> {
    let mut dirs = Dirs::default();
    let mut operands = vec![];
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if !arg.starts_with("--") {
            operands.push(arg);
            operands.extend(args);
            break;
        }
        let (flag, value) = match arg.split_once('=') {
            Some((f, v)) => (f.to_owned(), Some(v.to_owned())),
            None => (arg, None),
        };
        let slot = match flag.as_str() {
            "--data-dir" => &mut dirs.data,
            "--config-dir" => &mut dirs.config,
            _ => return Err(anyhow!("unknown argument {flag}\n{USAGE}")),
        };
        let value = value.or_else(|| args.next()).ok_or_else(|| anyhow!("{flag} needs a directory\n{USAGE}"))?;
        *slot = Some(std::path::absolute(&value)?);
    }
    Ok((dirs, operands))
}

/// `--config-dir`, else the platform's (`platform::config_dir`): the desktop's
/// `config.toml`, the machine's `hosts.toml` and the agent's files (`agent.rs`).
pub fn config_dir() -> PathBuf {
    DIRS.get().and_then(|d| d.config.clone()).unwrap_or_else(platform::config_dir)
}

/// `--data-dir`, else the platform's (`platform::data_dir`): the service's and the
/// desktop's dbs, workspaces, job logs, attached files (`attachments/`) and logs.
pub fn data_dir() -> PathBuf {
    DIRS.get().and_then(|d| d.data.clone()).unwrap_or_else(platform::data_dir)
}

fn bind_addrs(port: u16) -> Vec<SocketAddr> {
    let ips: Vec<IpAddr> = match std::env::var("DIRIGENT_BIND") {
        Ok(list) => list.split(',').filter_map(|s| s.trim().parse().ok()).collect(),
        Err(_) => std::iter::once(hosts::SERVICE_LOOPBACK).chain(tailscale_ips()).collect(),
    };
    ips.into_iter().map(|ip| SocketAddr::new(ip, port)).collect()
}

fn tailscale_ips() -> Vec<IpAddr> {
    platform::command("tailscale")
        .arg("ip")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect())
        .unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RunAs {
    Standalone,
    Desktop,
}

fn isolate_commands(run_as: RunAs) -> Result<()> {
    if run_as == RunAs::Desktop {
        platform::enter_own_scope()?;
    }
    dirigent_agent::oom::isolate_commands()
}

/// Run the service until a listener fails. For the desktop, an `AddrInUse` error means another
/// service already owns this host.
pub async fn run(port: u16, run_as: RunAs) -> Result<()> {
    let dirs = AgentDirs { config: config_dir(), data: data_dir() };
    let mut addrs: Vec<(SocketAddr, Option<Arc<auth::Gate>>)> = bind_addrs(port).into_iter().map(|a| (a, None)).collect();
    if let Some(public) = auth::load()?.public {
        info!(url = public.url.as_deref().unwrap_or("?"), "public listener on {}", public.listen);
        let gate = auth::Gate::new(&public);
        if let Err(why) = gate.audience() {
            warn!("public listener: API keys only, no forge tokens: {why}");
        }
        addrs.push((public.listen, Some(Arc::new(gate))));
    }
    let listeners = server::bind(addrs, run_as == RunAs::Standalone).await?;
    agent::prepare(&dirs);
    let storage = open_storage(&dirs.data)?;
    let cut_off = storage.cut_off_unless_copied(&dirs.data)?;
    upload::remove_parts_of_a_crash(&dirs.data.join("attachments"));
    info!(host = %platform::host_name(), data = %data_dir().display(), version = dirigent_protocol::release::VERSION, "service started");
    if cfg!(target_os = "linux")
        && let Err(e) = tokio::task::spawn_blocking(move || isolate_commands(run_as)).await?
    {
        warn!("agents' commands get no cgroup of their own (a systemd unit needs `Delegate=yes` and `OOMPolicy=continue`): {e:#}");
    }
    let svc = Service::new(dirs, storage)?;
    *RUNNING.lock().unwrap() = Some((svc.agent.clone(), tokio::runtime::Handle::current()));

    tokio::spawn({
        let svc = svc.clone();
        async move { svc.push_due_lists().await }
    });
    svc.resume_cut_off(cut_off);
    remote::resume(&svc);
    tokio::spawn({
        let svc = svc.clone();
        async move {
            let mut n = 0u64;
            loop {
                let sweeper = svc.clone();
                if let Err(e) = tokio::task::spawn_blocking(move || sweeper.sweep_workspaces()).await {
                    error!("sweep workspaces: {e}");
                }
                svc.wake_due_threads();
                n += 1;
                if n.is_multiple_of(6) {
                    for id in svc.unload_idle(IDLE_UNLOAD) {
                        info!(thread = %id, "unloaded idle session");
                    }
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    });
    tokio::spawn({
        let svc = svc.clone();
        async move {
            loop {
                svc.poll_proxy(0).await;
                tokio::time::sleep(Duration::from_millis(proxy::SAMPLE_MS as u64)).await;
            }
        }
    });

    server::serve(svc, listeners).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Dirs> {
        let (dirs, operands) = parse_dirs(args.iter().map(|s| s.to_string()))?;
        assert!(operands.is_empty());
        Ok(dirs)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_that_loads_while_its_thread_moves_works_where_it_moved_to() {
        use dirigent_protocol::transcript::Block;
        let dir = tempfile::tempdir().unwrap();
        let [old, new] = ["old", "new"].map(|name| dir.path().join(name).to_string_lossy().into_owned());
        [&old, &new].iter().for_each(|path| std::fs::create_dir(path).unwrap());
        let dirs = AgentDirs { config: dir.path().join("config"), data: dir.path().join("data") };
        let storage = open_storage(&dirs.data).unwrap();
        storage.get_or_add_project("p", &old, None, 1).unwrap();
        storage.create_thread("t", "p", &old, None, None, 1).unwrap();
        let takes_long_to_read = Body::User { content: vec![Block::text("word ".repeat(4 << 20))] };
        storage.append_entry("t", Entry { seq: 0, id: "e".into(), parent_id: None, at: 1, body: takes_long_to_read }, 1).unwrap();
        let svc = Service::new(dirs, storage).unwrap();
        for wait_ms in 0..12 {
            svc.unload("t");
            svc.storage.lock().unwrap().set_cwd("t", &old, None).unwrap();
            let loader = svc.clone();
            let loading = tokio::spawn(async move { loader.ensure_loaded("t").await.map(drop) });
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            svc.relocate("t", &new, Some(&new), "moved").unwrap();
            loading.await.unwrap().unwrap();
            let works_in = svc.agent.session("t").map(|session| session.env.cwd.clone());
            assert!(works_in.is_none_or(|cwd| cwd == Path::new(&new)), "moved after {wait_ms} ms");
        }
    }

    #[tokio::test]
    async fn a_thread_loaded_before_it_exists_works_where_it_is_then_made() {
        let dir = tempfile::tempdir().unwrap();
        let [project, workspace] = ["project", "workspace"].map(|name| dir.path().join(name).to_string_lossy().into_owned());
        [&project, &workspace].iter().for_each(|path| std::fs::create_dir(path).unwrap());
        let storage = open_storage(&dir.path().join("data")).unwrap();
        storage.get_or_add_project("p", &project, None, 1).unwrap();
        let svc = Service::new(AgentDirs { config: dir.path().join("config"), data: dir.path().join("data") }, storage).unwrap();
        let works_in = |session: Arc<Session>| session.env.cwd.to_string_lossy().into_owned();
        let t = "01a182e2-9989-7681-9439-c15c752508f6";
        assert!(svc.load_before_its_message(t, None).await.is_err());
        assert!(svc.load_before_its_message("not an id", Some("p")).await.is_err());

        let early = svc.load_before_its_message(t, Some("p")).await.unwrap();
        assert_eq!(works_in(early.clone()), project);
        svc.storage.lock().unwrap().create_thread(t, "p", &project, None, None, 1).unwrap();
        assert!(Arc::ptr_eq(&early, &svc.ensure_loaded(t).await.unwrap()), "its message finds the session there");

        svc.relocate(t, &workspace, Some(&workspace), "moved").unwrap();
        assert_eq!(works_in(svc.load_before_its_message(t, Some("p")).await.unwrap()), workspace);

        svc.unload(t);
        svc.starting.lock().unwrap().insert(t.into(), Starting::MakingWorkspace);
        assert!(svc.load_before_its_message(t, Some("p")).await.is_err(), "its workspace is still being made");
    }

    #[tokio::test]
    async fn a_thread_that_waits_to_be_resumed_is_stopped_with_or_without_a_session() {
        for typed_into in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().to_string_lossy().into_owned();
            let storage = open_storage(&dir.path().join("data")).unwrap();
            storage.get_or_add_project("p", &cwd, None, 1).unwrap();
            storage.create_thread("t", "p", &cwd, None, None, 1).unwrap();
            let svc = Service::new(AgentDirs { config: dir.path().join("config"), data: dir.path().join("data") }, storage).unwrap();
            svc.live.begin_run("t");
            if typed_into {
                svc.load_before_its_message("t", None).await.unwrap();
            }
            let conn = Conn { id: 1, out: tokio::sync::mpsc::unbounded_channel().0, reading: Default::default(), open: Default::default() };
            svc.handle(ClientMessage::Abort { id: 1, thread_id: "t".into() }, &conn).await;
            assert!(svc.live.running_since("t").is_none(), "still shown as working, typed into: {typed_into}");
        }
    }

    #[tokio::test]
    async fn a_message_to_a_running_thread_changes_the_model_it_is_stored_with() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = AgentDirs { config: dir.path().join("config"), data: dir.path().join("data") };
        let cwd = dir.path().to_string_lossy().into_owned();
        let storage = open_storage(&dirs.data).unwrap();
        storage.get_or_add_project("p", &cwd, None, 1).unwrap();
        storage.create_thread("t", "p", &cwd, None, None, 1).unwrap();
        let url = "http://127.0.0.1:9";
        let model = |id: &str| {
            serde_json::json!({"id": id, "name": id, "owner": "anthropic", "api": "anthropic", "context_window": 200_000,
                "max_output": 1000, "efforts": ["low", "high"], "images": false, "price": dirigent_agent::proxy::Price::default()})
        };
        let models = serde_json::json!({"url": url, "fetched_at": now(), "models": [model("first"), model("second")]});
        std::fs::write(dirs.data.join("models.json"), models.to_string()).unwrap();
        std::fs::write(dirs.data.join("proxy.json"), serde_json::json!({"url": url, "api_key": "key"}).to_string()).unwrap();
        let svc = Service::new(dirs, storage).unwrap();
        let send = async |mode, model: Option<&str>, effort: Option<&str>| {
            let [model, effort] = [model, effort].map(|picked| picked.map(str::to_owned));
            let prompt = FirstPrompt { text: "go".into(), model, effort, images: vec![], title: None, tools: None };
            svc.prompt("t", mode, &prompt, None).await
        };
        let stored = || {
            let (model, effort) = svc.storage.lock().unwrap().thread_model("t").unwrap();
            (model.unwrap(), effort.unwrap())
        };
        send(PromptMode::Prompt, Some("first"), Some("low")).await.unwrap();
        assert_eq!(stored(), ("first".into(), "low".into()));
        send(PromptMode::Steer, Some("second"), Some("high")).await.unwrap();
        assert!(svc.live.running_since("t").is_some());
        assert_eq!(stored(), ("second".into(), "high".into()));
        send(PromptMode::Steer, None, None).await.unwrap();
        assert_eq!(stored(), ("second".into(), "high".into()), "an agent's message picks no model");
    }

    #[test]
    fn dir_flags() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(parse(&[]).unwrap(), Dirs::default());
        let abs = std::env::temp_dir().join("d");
        let d = parse(&["--data-dir", abs.to_str().unwrap(), "--config-dir=rel/c"]).unwrap();
        assert_eq!(d.data, Some(abs));
        assert_eq!(d.config, Some(cwd.join("rel/c")));
        assert!(parse(&["--data-dir"]).is_err());
        assert!(parse(&["--port", "1"]).is_err());
        let (_, operands) = parse_dirs(["--data-dir=d", "/some/dir"].map(String::from).into_iter()).unwrap();
        assert_eq!(operands, ["/some/dir"]);
        let (_, operands) = parse_dirs(["key", "add", "--data-dir"].map(String::from).into_iter()).unwrap();
        assert_eq!(operands, ["key", "add", "--data-dir"]);
    }
}
