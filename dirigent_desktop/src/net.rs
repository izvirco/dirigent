use crate::cache::Cache;
use crate::hosts::{Host, LOCAL};
use anyhow::Result;
use dirigent_protocol::wire::{self, Decoder, Encoder, Pushes, Wire};
use dirigent_protocol::{ClientMessage, MAX_MESSAGE, ServerMessage};
use futures::future::BoxFuture;
use futures::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{error, info, warn};

pub const CONNECT_LIST_ID: u64 = 0;

const RELIST_ID: u64 = u64::MAX;

const UNFIT_RETRY: Duration = Duration::from_secs(60);

const STOPPED_SERVICE_RETRY: Duration = Duration::from_secs(60);

const HELLO_WAIT: Duration = Duration::from_secs(20);

/// systemd takes this long at the most to start its unit again: `RestartSec=5` (`packaging/linux/install.sh`), and the start.
const STANDALONE_LOCAL_SERVICE_RESTART_GRACE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStatus {
    Disconnected,
    Connecting,
    Connected,
}

pub enum Incoming {
    Status { host: String, status: HostStatus, error: Option<String> },
    Message { host: String, msg: Box<ServerMessage> },
}

pub type UiSender = futures::channel::mpsc::UnboundedSender<Incoming>;

pub struct Net {
    hosts: HashMap<String, mpsc::UnboundedSender<ClientMessage>>,
    control: mpsc::UnboundedSender<Control>,
}

type Service = fn() -> BoxFuture<'static, Result<()>>;

fn embedded_service() -> BoxFuture<'static, Result<()>> {
    Box::pin(dirigent_service::run(dirigent_service::port(), dirigent_service::RunAs::Desktop))
}

struct EmbeddedService {
    run: Service,
    task: Option<tokio::task::JoinHandle<Result<()>>>,
    stopped: Option<String>,
    started: Option<Instant>,
    standalone_lost: Option<Instant>,
}

impl EmbeddedService {
    async fn start_if_due(&mut self) {
        if self.standalone_lost.is_some_and(|at| at.elapsed() < STANDALONE_LOCAL_SERVICE_RESTART_GRACE)
            || self.task.as_ref().is_some_and(|h| !h.is_finished())
        {
            return;
        }
        if let Some(ended) = self.task.take() {
            let why = match ended.await {
                Ok(Ok(())) => "its listeners closed".to_owned(),
                Ok(Err(e)) => format!("{e:#}"),
                Err(e) => e.to_string(),
            };
            if self.stopped.as_ref() != Some(&why) {
                error!("embedded service stopped: {why}");
            }
            self.stopped = Some(why);
        }
        if self.stopped.is_none() || self.started.is_none_or(|at| at.elapsed() >= STOPPED_SERVICE_RETRY) {
            if self.stopped.is_none() {
                info!("starting embedded service on :{}", dirigent_service::port());
            }
            self.task = Some(tokio::spawn((self.run)()));
            self.started = Some(Instant::now());
        }
    }
}

enum Control {
    Add { name: String, host: Host, rx: mpsc::UnboundedReceiver<ClientMessage> },
    Remove(String),
}

impl Net {
    pub fn start(hosts: Vec<(String, Host)>, cache: Arc<Mutex<Cache>>, ui: UiSender) -> Self {
        let (control, mut control_rx) = mpsc::unbounded_channel::<Control>();
        std::thread::Builder::new()
            .name("net".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                rt.block_on(async move {
                    let mut tasks: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
                    while let Some(cmd) = control_rx.recv().await {
                        match cmd {
                            Control::Add { name, host, rx } => {
                                let service = (name == LOCAL).then_some(embedded_service as Service);
                                let task = tokio::spawn(host_loop(name.clone(), host, service, rx, cache.clone(), ui.clone()));
                                tasks.insert(name, task);
                            }
                            Control::Remove(name) => {
                                if let Some(task) = tasks.remove(&name) {
                                    task.abort();
                                }
                            }
                        }
                    }
                });
            })
            .expect("spawn net thread");
        let mut net = Self { hosts: HashMap::new(), control };
        for (name, host) in hosts {
            net.add(name, host);
        }
        net
    }

    pub fn add(&mut self, name: String, host: Host) {
        info!(host = %name, url = %host.url, "host added");
        let (tx, rx) = mpsc::unbounded_channel();
        self.hosts.insert(name.clone(), tx);
        let _ = self.control.send(Control::Add { name, host, rx });
    }

    pub fn remove(&mut self, name: &str) {
        info!(host = %name, "host removed");
        self.hosts.remove(name);
        let _ = self.control.send(Control::Remove(name.to_owned()));
    }

    pub fn send(&self, host: &str, msg: ClientMessage) {
        if let Some(tx) = self.hosts.get(host) {
            let _ = tx.send(msg);
        }
    }
}

fn over_a_network(host: &Host) -> bool {
    let rest = host.url.split_once("://").map_or(host.url.as_str(), |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or_default();
    let name = authority.rsplit_once(':').map_or(authority, |(name, _)| name).trim_matches(['[', ']']);
    let loopback = name == "localhost" || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    host.url.starts_with("ssh://") || !loopback
}

async fn connect(host: &Host) -> Result<WebSocket> {
    let endpoint = host.endpoint().await?;
    let mut request = endpoint.url.as_str().into_client_request()?;
    request.headers_mut().insert(wire::HEADER, Wire { pushes: Pushes::Changes, zstd: over_a_network(host) }.header().parse()?);
    if let Some(bearer) = &endpoint.bearer {
        request.headers_mut().insert(AUTHORIZATION, format!("Bearer {bearer}").parse()?);
    }
    let config = WebSocketConfig::default().max_frame_size(Some(MAX_MESSAGE)).max_message_size(Some(MAX_MESSAGE));
    match tokio_tungstenite::connect_async_with_config(request, Some(config), true).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(res)) => {
            let body = res.body().as_deref().map(String::from_utf8_lossy).unwrap_or_default();
            let why: String = body.trim().chars().take(300).collect();
            match res.status() {
                StatusCode::UNAUTHORIZED if !why.is_empty() => anyhow::bail!("refused: {why}"),
                status if why.is_empty() => anyhow::bail!("{status}"),
                status => anyhow::bail!("{status}: {why}"),
            }
        }
        Err(e) => Err(e.into()),
    }
}

type WebSocket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Codec {
    decoder: Decoder,
    encoder: Option<Encoder>,
}

impl Codec {
    fn new() -> Result<Self> {
        Ok(Self { decoder: Decoder::new()?, encoder: None })
    }

    fn pack(&mut self, request: &ClientMessage) -> Result<Message> {
        let text = serde_json::to_string(request)?;
        Ok(match &mut self.encoder {
            Some(encoder) => Message::Binary(encoder.frame(&text)?.into()),
            None => Message::Text(text.into()),
        })
    }

    fn unpack(&mut self, host: &str, frame: Message) -> Result<Vec<ServerMessage>> {
        let text = match frame {
            Message::Text(text) => text.to_string(),
            Message::Binary(frame) => self.decoder.text(&frame)?,
            _ => return Ok(vec![]),
        };
        let read = |text: &str| {
            let bad = |e| warn!(%host, "bad message ({e}): {}", &text[..text.floor_char_boundary(200)]);
            serde_json::from_str(text).map_err(bad).ok()
        };
        Ok(text.lines().filter_map(read).collect())
    }
}

async fn talk(
    name: &str,
    ws: WebSocket,
    rx: &mut mpsc::UnboundedReceiver<ClientMessage>,
    cache: &Mutex<Cache>,
    ui: &UiSender,
) -> Option<String> {
    let (mut sink, mut stream) = ws.split();
    let mut codec = Codec::new().inspect_err(|e| error!(host = %name, "zstd: {e:#}")).ok()?;
    let (mut greeted, mut knows_leaving) = (false, false);
    let silent = tokio::time::sleep(HELLO_WAIT);
    tokio::pin!(silent);
    loop {
        let mut requests = vec![];
        tokio::select! {
            () = &mut silent, if !greeted => return Some("It took the connection and said nothing".to_owned()),
            Some(req) = rx.recv(), if greeted => {
                if knows_leaving || !matches!(req, ClientMessage::LeaveThread { .. }) {
                    requests.push(req);
                }
            }
            frame = stream.next() => {
                let messages = match frame? {
                    Ok(frame) => codec.unpack(name, frame),
                    Err(e) => Err(e.into()),
                };
                for msg in messages.inspect_err(|e| warn!(host = %name, "read: {e:#}")).ok()? {
                    if let ServerMessage::Hello { host_name, version, protocol, wire, .. } = &msg {
                        info!(host = %name, machine = %host_name, %version, protocol, "connected");
                        if *protocol != dirigent_protocol::PROTOCOL {
                            let ours = dirigent_protocol::release::VERSION;
                            let which = if *protocol < dirigent_protocol::PROTOCOL { "that host" } else { "this app" };
                            return Some(format!("It runs Dirigent {version}, which {ours} here can't talk to: update {which}"));
                        }
                        knows_leaving = wire.is_some();
                        if wire.is_some_and(|wire| wire.zstd) {
                            codec.encoder = Encoder::new().ok();
                        }
                    }
                    if !std::mem::replace(&mut greeted, true) {
                        drop_unsent_requests(rx);
                        let _ = ui.unbounded_send(Incoming::Status { host: name.to_owned(), status: HostStatus::Connected, error: None });
                        let since = cache.lock().unwrap().list_point(name);
                        requests.extend([
                            ClientMessage::ListProjects { id: CONNECT_LIST_ID },
                            ClientMessage::ListThreads { id: CONNECT_LIST_ID, since, only: None },
                            ClientMessage::ListModels { id: CONNECT_LIST_ID },
                        ]);
                    }
                    match keep(cache, name, msg) {
                        Ok(msg) => {
                            let _ = ui.unbounded_send(Incoming::Message { host: name.to_owned(), msg: Box::new(msg) });
                        }
                        Err(id) => requests.push(ClientMessage::ListThreads { id, since: None, only: None }),
                    }
                }
            }
        }
        for req in requests {
            let sent = match codec.pack(&req) {
                Ok(frame) => sink.send(frame).await.map_err(Into::into),
                Err(e) => Err(e),
            };
            sent.inspect_err(|e: &anyhow::Error| warn!(host = %name, "send: {e:#}")).ok()?;
        }
    }
}

async fn host_loop(
    name: String,
    host: Host,
    service: Option<Service>,
    mut rx: mpsc::UnboundedReceiver<ClientMessage>,
    cache: Arc<Mutex<Cache>>,
    ui: UiSender,
) {
    let url = &host.url;
    let status = |s: HostStatus, error: Option<String>| {
        let _ = ui.unbounded_send(Incoming::Status { host: name.clone(), status: s, error });
    };
    let mut backoff = Duration::from_millis(300);
    let mut embedded = service.map(|run| EmbeddedService { run, task: None, stopped: None, started: None, standalone_lost: None });
    let mut failing = false;
    loop {
        status(HostStatus::Connecting, None);
        match connect(&host).await {
            Ok(ws) => {
                backoff = Duration::from_millis(300);
                failing = false;
                if let Some(embedded) = &mut embedded {
                    embedded.stopped = None;
                }
                let unfit = talk(&name, ws, &mut rx, &cache, &ui).await;
                drop_unsent_requests(&mut rx);
                info!(host = %name, "disconnected");
                if let Some(embedded) = &mut embedded
                    && embedded.task.is_none()
                {
                    embedded.standalone_lost = Some(Instant::now());
                }
                let wait = unfit.as_ref().map(|why| {
                    warn!(host = %name, "{why}");
                    UNFIT_RETRY
                });
                status(HostStatus::Disconnected, unfit);
                if let Some(wait) = wait {
                    tokio::time::sleep(wait).await;
                }
            }
            Err(e) => {
                let starting = embedded.as_ref().is_some_and(|s| s.task.is_none() && s.stopped.is_none());
                if !starting && !std::mem::replace(&mut failing, true) {
                    warn!(host = %name, "connect {url}: {e:#} (retrying)");
                }
                if let Some(embedded) = &mut embedded {
                    embedded.start_if_due().await;
                }
                drop_unsent_requests(&mut rx);
                let error = match embedded.as_ref().and_then(|s| s.stopped.as_ref()) {
                    Some(why) => format!("Its service stopped: {why}"),
                    None => format!("{e:#}"),
                };
                status(HostStatus::Disconnected, (!starting).then_some(error));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
        }
    }
}

fn drop_unsent_requests(rx: &mut mpsc::UnboundedReceiver<ClientMessage>) {
    while rx.try_recv().is_ok() {}
}

fn keep(cache: &Mutex<Cache>, host: &str, msg: ServerMessage) -> Result<ServerMessage, u64> {
    let mut cache = cache.lock().unwrap();
    if let ServerMessage::ThreadsChanged { reply_to, threads, gone, from, at } = msg {
        let threads = cache.change_threads(host, threads, &gone, from, at).unwrap_or_else(|e| {
            error!(%host, "cache: {e:#}");
            None
        });
        return match threads {
            Some(threads) => Ok(ServerMessage::Threads { reply_to, threads, at: None }),
            None => Err(reply_to.unwrap_or(RELIST_ID)),
        };
    }
    if let Err(e) = update_cache(&mut cache, host, &msg) {
        error!(%host, "cache: {e:#}");
    }
    Ok(msg)
}

fn update_cache(cache: &mut Cache, host: &str, msg: &ServerMessage) -> Result<()> {
    match msg {
        ServerMessage::Projects { projects, .. } => cache.set_projects(host, projects),
        ServerMessage::Models { models, .. } => cache.set_models(host, models),
        ServerMessage::Threads { threads, at, .. } => cache.set_threads(host, threads, at.clone()),
        ServerMessage::Thread { thread_id, entries, after, sizes, .. } => {
            cache.put_image_sizes(sizes)?;
            cache.set_entries(host, thread_id, *after, entries)
        }
        ServerMessage::Entry { thread_id, entry, sizes } => {
            cache.put_image_sizes(sizes)?;
            cache.add_entry(host, thread_id, entry)
        }
        ServerMessage::Blob { blob_id, mime_type, data, .. } => {
            let bytes = base64::Engine::decode(&base64::prelude::BASE64_STANDARD, data)?;
            cache.put_blob(blob_id, mime_type, &bytes)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::mpsc::UnboundedReceiver;
    use tokio::net::TcpListener;

    fn start(name: &str, url: String, service: Option<Service>) -> (UnboundedReceiver<Incoming>, mpsc::UnboundedSender<ClientMessage>) {
        let (ui, ui_rx) = futures::channel::mpsc::unbounded();
        let (tx, rx) = mpsc::unbounded_channel();
        let cache = Arc::new(Mutex::new(Cache::in_memory().unwrap()));
        tokio::spawn(host_loop(name.to_owned(), Host::new(url), service, rx, cache, ui));
        (ui_rx, tx)
    }

    async fn status(ui: &mut UnboundedReceiver<Incoming>) -> (HostStatus, Option<String>) {
        loop {
            if let Incoming::Status { status, error, .. } = ui.next().await.expect("the host's loop ended") {
                return (status, error);
            }
        }
    }

    async fn host(hello: String, count: usize) -> (String, tokio::task::JoinHandle<Vec<ClientMessage>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let asked = tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap();
            ws.send(Message::Text(hello.into())).await.unwrap();
            let mut asked = vec![];
            while asked.len() < count
                && let Some(Ok(Message::Text(text))) = ws.next().await
            {
                asked.push(serde_json::from_str(&text).unwrap());
            }
            asked
        });
        (url, asked)
    }

    #[tokio::test]
    async fn host_is_asked_nothing_before_its_hello_is_read() {
        let queued = ClientMessage::ListDirs { id: 7, path: "asked while it was down".into() };
        let (url, asked) = host(r#"{"type":"hello","host_name":"h","version":"0.0.9"}"#.into(), 1).await;
        let (mut ui, tx) = start("old", url, None);
        tx.send(queued.clone()).unwrap();
        assert_eq!(status(&mut ui).await, (HostStatus::Connecting, None));
        let (state, why) = status(&mut ui).await;
        assert_eq!(state, HostStatus::Disconnected);
        assert!(why.unwrap().ends_with("update that host"));
        assert_eq!(asked.await.unwrap(), []);

        let (host_name, version, service_id) = ("h".into(), "0".into(), "s".into());
        let hello = ServerMessage::Hello { host_name, version, service_id, protocol: dirigent_protocol::PROTOCOL, wire: None };
        let (url, asked) = host(serde_json::to_string(&hello).unwrap(), 4).await;
        let (mut ui, tx) = start("new", url, None);
        tx.send(queued).unwrap();
        assert_eq!(status(&mut ui).await, (HostStatus::Connecting, None));
        assert_eq!(status(&mut ui).await, (HostStatus::Connected, None));
        tx.send(ClientMessage::ListModels { id: 8 }).unwrap();
        let refresh = CONNECT_LIST_ID;
        assert_eq!(
            asked.await.unwrap(),
            [
                ClientMessage::ListProjects { id: refresh },
                ClientMessage::ListThreads { id: refresh, since: None, only: None },
                ClientMessage::ListModels { id: refresh },
                ClientMessage::ListModels { id: 8 }
            ]
        );
    }

    #[tokio::test]
    async fn standalone_local_service_gets_a_moment_to_come_back() {
        static EMBEDDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn embedded() -> BoxFuture<'static, Result<()>> {
            EMBEDDED.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::pending())
        }
        let started = || EMBEDDED.load(std::sync::atomic::Ordering::SeqCst);
        let (host_name, version, service_id) = ("h".into(), "0".into(), "s".into());
        let hello = ServerMessage::Hello { host_name, version, service_id, protocol: dirigent_protocol::PROTOCOL, wire: None };
        let (url, asked) = host(serde_json::to_string(&hello).unwrap(), 3).await;
        let (mut ui, _tx) = start(LOCAL, url, Some(embedded));
        assert_eq!(status(&mut ui).await, (HostStatus::Connecting, None));
        assert_eq!(status(&mut ui).await, (HostStatus::Connected, None));
        asked.await.unwrap();
        assert_eq!(status(&mut ui).await, (HostStatus::Disconnected, None));
        assert_eq!(status(&mut ui).await, (HostStatus::Connecting, None));
        assert_eq!(status(&mut ui).await, (HostStatus::Disconnected, None));
        assert!(!started(), "the embedded service took the place of one that may be restarting");
        while !started() {
            status(&mut ui).await;
        }
    }

    #[tokio::test]
    async fn local_service_that_does_not_start_is_the_hosts_error() {
        fn broken() -> BoxFuture<'static, Result<()>> {
            Box::pin(async { anyhow::bail!("open service.db: disk full") })
        }
        let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        let (mut ui, _tx) = start(LOCAL, format!("ws://127.0.0.1:{port}/ws"), Some(broken));
        assert_eq!(status(&mut ui).await, (HostStatus::Connecting, None));
        assert_eq!(status(&mut ui).await, (HostStatus::Disconnected, None));
        assert_eq!(status(&mut ui).await, (HostStatus::Connecting, None));
        let why = "Its service stopped: open service.db: disk full";
        assert_eq!(status(&mut ui).await, (HostStatus::Disconnected, Some(why.to_owned())));
    }
}
