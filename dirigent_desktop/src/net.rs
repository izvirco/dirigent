use crate::cache::{Cache, EntryRow, Gap};
use crate::hosts::{Host, LOCAL};
use crate::uploads;
use anyhow::{Context, Result};
use dirigent_protocol::wire::{self, Decoder, Encoder, Pushes, Wire};
use dirigent_protocol::{ClientMessage, EntryRef, MAX_MESSAGE, ServerMessage};
use futures::future::BoxFuture;
use futures::{SinkExt, StreamExt};
use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::Instant;
use tokio::time::error::Elapsed;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, CONTENT_TYPE};
use tokio_tungstenite::tungstenite::http::{StatusCode, Uri};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::io::InspectReader;
use tracing::{error, info, warn};

pub const RUNS_A_SERVICE: bool = !cfg!(target_os = "android");

pub const CONNECT_LIST_ID: u64 = 0;

const RELIST_ID: u64 = u64::MAX;

const PIECE_ID: u64 = u64::MAX - 1;

const UNFIT_RETRY: Duration = Duration::from_secs(60);

const STOPPED_SERVICE_RETRY: Duration = Duration::from_secs(60);

const HELLO_WAIT: Duration = Duration::from_secs(10);

const CONNECT_WAIT: Duration = Duration::from_secs(3);

const FIRST_RETRY: Duration = Duration::from_millis(300);

const LAST_RETRY: Duration = Duration::from_secs(10);

const UPLOADS_AT_ONCE: usize = 4;

const EMBEDDED_SERVICE_START: Duration = Duration::from_millis(1);

const PING_IDLE: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 15_000 });

const ANSWER_WAIT: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 1000 });

const PONG_WAIT: Duration = Duration::from_millis(if cfg!(test) { 1000 } else { 5000 });

const MID_MESSAGE_STALL: Duration = PONG_WAIT;

const SLOW_LINK_BYTES_PER_S: u64 = 8 << 10;

/// systemd takes this long at the most to start its unit again: `RestartSec=5` (`packaging/linux/install.sh`), and the start.
const STANDALONE_LOCAL_SERVICE_RESTART_GRACE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStatus {
    Disconnected,
    Connecting,
    Connected,
}

pub enum Incoming {
    IsLocal { host: String, config: Host },
    Status { host: String, status: HostStatus, error: Option<String> },
    Message { host: String, msg: Box<ServerMessage> },
}

pub type UiSender = futures::channel::mpsc::UnboundedSender<Incoming>;

pub struct Net {
    hosts: HashMap<String, (mpsc::UnboundedSender<ClientMessage>, Host)>,
    control: mpsc::UnboundedSender<Control>,
    wake: watch::Sender<()>,
    runtime: tokio::runtime::Handle,
    upload_slots: Arc<Semaphore>,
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
    async fn start_if_due(&mut self) -> Option<Duration> {
        if self.standalone_lost.is_some_and(|at| at.elapsed() < STANDALONE_LOCAL_SERVICE_RESTART_GRACE) {
            return Some(FIRST_RETRY);
        }
        if self.task.as_ref().is_some_and(|h| !h.is_finished()) {
            return None;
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
            return Some(EMBEDDED_SERVICE_START);
        }
        None
    }
}

enum Control {
    Add { name: String, host: Host, rx: mpsc::UnboundedReceiver<ClientMessage> },
    Remove(String),
}

pub struct Started {
    pub net: Net,
    pub incoming: futures::channel::mpsc::UnboundedReceiver<Incoming>,
    pub hosts: Vec<(String, Host)>,
    pub hosts_error: Option<String>,
}

pub fn start(cache: Arc<Mutex<Cache>>) -> Started {
    let mut hosts = vec![];
    if RUNS_A_SERVICE {
        hosts.push((LOCAL.to_owned(), Host::new(format!("ws://127.0.0.1:{}/ws", dirigent_service::port()))));
    }
    let hosts_error = match crate::hosts::load() {
        Ok(remote) => {
            hosts.extend(remote);
            None
        }
        Err(e) => Some(format!("{e:#}")),
    };
    let (ui, incoming) = futures::channel::mpsc::unbounded();
    Started { net: Net::start(hosts.clone(), cache, ui), incoming, hosts, hosts_error }
}

impl Net {
    fn start(hosts: Vec<(String, Host)>, cache: Arc<Mutex<Cache>>, ui: UiSender) -> Self {
        let (control, mut control_rx) = mpsc::unbounded_channel::<Control>();
        let (wake, woken) = watch::channel(());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let runtime = rt.handle().clone();
        std::thread::Builder::new()
            .name("net".into())
            .spawn(move || {
                rt.block_on(async move {
                    let mut tasks: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
                    while let Some(cmd) = control_rx.recv().await {
                        match cmd {
                            Control::Add { name, host, rx } => {
                                let service = (name == LOCAL).then_some(embedded_service as Service);
                                let task =
                                    tokio::spawn(host_loop(name.clone(), host, service, rx, woken.clone(), cache.clone(), ui.clone()));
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
        let mut net = Self { hosts: HashMap::new(), control, wake, runtime, upload_slots: Arc::new(Semaphore::new(UPLOADS_AT_ONCE)) };
        for (name, host) in hosts {
            net.add(name, host);
        }
        net
    }

    pub fn add(&mut self, name: String, host: Host) {
        info!(host = %name, url = %host.url, "host added");
        let (tx, rx) = mpsc::unbounded_channel();
        self.hosts.insert(name.clone(), (tx, host.clone()));
        let _ = self.control.send(Control::Add { name, host, rx });
    }

    pub fn remove(&mut self, name: &str) {
        info!(host = %name, "host removed");
        self.hosts.remove(name);
        let _ = self.control.send(Control::Remove(name.to_owned()));
    }

    pub fn send(&self, host: &str, msg: ClientMessage) {
        if let Some((tx, _)) = self.hosts.get(host) {
            let _ = tx.send(msg);
        }
    }

    pub fn upload(&self, host: &str, name: String, source: uploads::Source) -> Option<mpsc::UnboundedReceiver<uploads::Progress>> {
        let (_, host) = self.hosts.get(host)?;
        let (tx, rx) = mpsc::unbounded_channel();
        self.runtime.spawn(uploads::run(host.clone(), name, source, self.upload_slots.clone(), tx));
        Some(rx)
    }

    pub fn fetch_ahead(&self, host: &str, thread_id: &str) {
        self.send(host, piece(thread_id.to_owned(), None));
    }

    pub fn wake(&self) {
        self.wake.send_replace(());
    }
}

fn over_a_network(host: &Host) -> bool {
    let rest = host.url.split_once("://").map_or(host.url.as_str(), |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or_default();
    let name = authority.rsplit_once(':').map_or(authority, |(name, _)| name).trim_matches(['[', ']']);
    let loopback = name == "localhost" || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    host.url.starts_with("ssh://") || !loopback
}

pub struct Link {
    pub ws: WebSocket,
    heard: Arc<Mutex<Heard>>,
}

/// Noted as the socket is read: tungstenite hands a message over only once it is whole.
#[derive(Clone, Copy)]
struct Heard {
    at: Instant,
    mid_message: bool,
}

pub type WebSocket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<InspectReader<TcpStream, OnRead>>>;

pub type OnRead = Box<dyn FnMut(&[u8]) + Send>;

async fn connect(host: &Host) -> Result<Link> {
    open(host, None).await
}

pub async fn open(host: &Host, query: Option<&str>) -> Result<Link> {
    let endpoint = host.endpoint().await?;
    let separator = if endpoint.url.contains('?') { '&' } else { '?' };
    let url = query.map_or(endpoint.url.clone(), |query| format!("{}{separator}{query}", endpoint.url));
    let mut request = url.as_str().into_client_request()?;
    request.headers_mut().insert(
        wire::HEADER,
        Wire { pushes: Pushes::Changes, zstd: over_a_network(host), pieces: true, prepares: true, uploads: true }.header().parse()?,
    );
    if let Some(bearer) = &endpoint.bearer {
        request.headers_mut().insert(AUTHORIZATION, format!("Bearer {bearer}").parse()?);
    }
    let through_ssh = host.url.starts_with("ssh://");
    let tcp = reach(request.uri()).await.map_err(|e| if through_ssh { anyhow::anyhow!("The ssh tunnel closed") } else { e })?;
    tcp.set_nodelay(true)?;
    let heard = Arc::new(Mutex::new(Heard { at: Instant::now(), mid_message: false }));
    let on_read: OnRead = Box::new({
        let heard = heard.clone();
        move |_| *heard.lock().unwrap() = Heard { at: Instant::now(), mid_message: true }
    });
    let config = WebSocketConfig::default().max_frame_size(Some(MAX_MESSAGE)).max_message_size(Some(MAX_MESSAGE));
    let upgrade = tokio_tungstenite::client_async_tls_with_config(request, InspectReader::new(tcp, on_read), Some(config), None);
    let upgraded = tokio::time::timeout(HELLO_WAIT, upgrade).await.context("It took the connection and said nothing")?;
    match upgraded {
        Ok((ws, _)) => Ok(Link { ws, heard }),
        Err(tokio_tungstenite::tungstenite::Error::Http(res)) => {
            let web_page = res.headers().get(CONTENT_TYPE).is_some_and(|t| t.as_bytes().starts_with(b"text/html"));
            let body = res.body().as_deref().filter(|_| !web_page).map(String::from_utf8_lossy).unwrap_or_default();
            let why: String = body.trim().chars().take(300).collect();
            match res.status() {
                StatusCode::UNAUTHORIZED if !why.is_empty() => anyhow::bail!("Refused: {why}"),
                status if why.is_empty() => anyhow::bail!("No Dirigent answered there: {status}"),
                status => anyhow::bail!("It answered {status}: {why}"),
            }
        }
        Err(tokio_tungstenite::tungstenite::Error::Io(e)) if e.kind() == ErrorKind::InvalidData => {
            anyhow::bail!("Can't open a secure connection: {e}")
        }
        Err(e) => anyhow::bail!("No Dirigent answered there: {e}"),
    }
}

/// An address on a dead network never refuses, and Linux gives up on it only after two minutes.
async fn reach(uri: &Uri) -> Result<TcpStream> {
    let name = uri.host().unwrap_or_default().trim_matches(['[', ']']);
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
    let mut failed = anyhow::anyhow!("{name} has no address");
    for address in tokio::net::lookup_host((name, port)).await.with_context(|| format!("Can't find {name}"))? {
        match tokio::time::timeout(CONNECT_WAIT, TcpStream::connect(address)).await {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => {
                failed = anyhow::anyhow!("Nothing listens at that address: is Dirigent running there?")
            }
            Ok(Err(e)) => failed = anyhow::anyhow!("Can't reach it: {e}"),
            Err(_) => failed = anyhow::anyhow!("No answer in {} s: is that machine on, and reachable from here?", CONNECT_WAIT.as_secs()),
        }
    }
    Err(failed)
}

struct Pulse {
    heard: Arc<Mutex<Heard>>,
    unanswered_since: Option<Instant>,
    ping: Option<Ping>,
    second_try: Option<Instant>,
    bytes_sent: u64,
    bytes_arrived: u64,
}

struct Ping {
    at: Instant,
    sent_before: u64,
}

enum Due {
    Ping,
    SecondTry,
    Death,
}

impl Pulse {
    fn new(heard: Arc<Mutex<Heard>>) -> Self {
        Self { heard, unanswered_since: None, ping: None, second_try: None, bytes_sent: 0, bytes_arrived: 0 }
    }

    fn message_is_whole(&self) {
        self.heard.lock().unwrap().mid_message = false;
    }

    fn sent(&mut self, bytes: usize) {
        self.bytes_sent += bytes as u64;
        let heard = self.heard.lock().unwrap().at;
        self.unanswered_since = self.unanswered_since.filter(|at| *at > heard).or(Some(Instant::now()));
    }

    fn pinged(&mut self) {
        self.ping = Some(Ping { at: Instant::now(), sent_before: self.bytes_sent });
    }

    fn ponged(&mut self) {
        if let Some(ping) = self.ping.take() {
            self.bytes_arrived = ping.sent_before;
        }
    }

    fn silent_since_second_try(&self) -> bool {
        self.second_try.is_some_and(|at| at > self.heard.lock().unwrap().at)
    }

    fn next(&self) -> (Instant, Due) {
        let heard = *self.heard.lock().unwrap();
        let Some(ping) = &self.ping else {
            let asked = self.unanswered_since.filter(|at| *at > heard.at);
            return (asked.map_or(heard.at + PING_IDLE, |at| at + ANSWER_WAIT), Due::Ping);
        };
        let on_its_way = Duration::from_secs((ping.sent_before - self.bytes_arrived) / SLOW_LINK_BYTES_PER_S);
        let from = ping.at.max(heard.at) + on_its_way;
        if self.silent_since_second_try() {
            return (from + PONG_WAIT, Due::Death);
        }
        (from + if heard.mid_message { MID_MESSAGE_STALL } else { ANSWER_WAIT }, Due::SecondTry)
    }
}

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

#[derive(Default)]
struct Ahead {
    pointed_at: Option<String>,
    threads: VecDeque<String>,
    asked: Option<Piece>,
    open: Option<String>,
}

struct Piece {
    thread_id: String,
    after: Option<EntryRef>,
}

fn piece(thread_id: String, after: Option<EntryRef>) -> ClientMessage {
    ClientMessage::GetThread { id: PIECE_ID, thread_id, after, turns: false, sizes_of: vec![], piece: true }
}

impl Ahead {
    fn forget(&mut self, thread_id: &str) {
        self.pointed_at.take_if(|t| t == thread_id);
        self.threads.retain(|t| t != thread_id);
    }

    fn sent(&mut self, request: &ClientMessage) {
        match request {
            ClientMessage::GetThread { thread_id, piece: false, .. } => self.open = Some(thread_id.clone()),
            ClientMessage::LeaveThread { .. } => self.open = None,
            _ => {}
        }
    }

    fn received(&mut self, msg: &ServerMessage, host: &str, cache: &Cache) -> Result<()> {
        let (after, last) = match msg {
            ServerMessage::Threads { reply_to: Some(CONNECT_LIST_ID), .. } => {
                self.threads = cache.threads_behind(host)?.into();
                return Ok(());
            }
            ServerMessage::Thread { reply_to: PIECE_ID, after, entries, .. } => (after, entries.last()),
            ServerMessage::Error { reply_to: Some(PIECE_ID), .. } => (&None, None),
            _ => return Ok(()),
        };
        let Some(piece) = self.asked.take() else { return Ok(()) };
        let host_has_another_history = piece.after.is_some() && after.is_none();
        if let Some(last) = last.filter(|_| host_has_another_history) {
            cache.remove_entries(host, &piece.thread_id, Some(last.seq), i64::MAX as u64)?;
        }
        let same_gap = Some(Gap { after: piece.after });
        if last.is_none() || cache.first_gap(host, &piece.thread_id)? == same_gap {
            self.forget(&piece.thread_id);
        }
        Ok(())
    }

    fn next(&mut self, host: &str, cache: &Mutex<Cache>) -> Option<ClientMessage> {
        while self.asked.is_none()
            && let Some(thread_id) = self.pointed_at.as_ref().or(self.threads.front()).cloned()
        {
            let gap = cache.lock().unwrap().first_gap(host, &thread_id);
            let gap = gap.inspect_err(|e| error!(%host, "cache: {e:#}")).ok().flatten();
            if let Some(Gap { after }) = gap.filter(|_| self.open.as_ref() != Some(&thread_id)) {
                self.asked = Some(Piece { thread_id: thread_id.clone(), after: after.clone() });
                return Some(piece(thread_id, after));
            }
            self.forget(&thread_id);
        }
        None
    }
}

enum Ended {
    Closed,
    Silent(Option<Box<Link>>),
    Unfit(String),
}

async fn talk(
    name: &str,
    host: &Host,
    Link { ws, heard }: Link,
    rx: &mut mpsc::UnboundedReceiver<ClientMessage>,
    woken: &mut watch::Receiver<()>,
    cache: &Mutex<Cache>,
    ui: &UiSender,
) -> Ended {
    let (mut sink, mut stream) = ws.split();
    let Ok(mut codec) = Codec::new().inspect_err(|e| error!(host = %name, "zstd: {e:#}")) else { return Ended::Closed };
    let (frames, mut unsent) = mpsc::unbounded_channel();
    let write = async move {
        while let Some(frame) = unsent.recv().await {
            sink.send(frame).await?;
        }
        anyhow::Ok(())
    };
    tokio::pin!(write);
    let mut pulse = Pulse::new(heard);
    let ping = |pulse: &mut Pulse| {
        pulse.pinged();
        let _ = frames.send(Message::Ping(Default::default()));
    };
    let shares_this_thread = name == LOCAL;
    let mut second_link: Option<BoxFuture<Result<Link>>> = None;
    let (mut greeted, mut knows_leaving, mut prepares) = (false, false, false);
    let mut ahead: Option<Ahead> = None;
    let silent = tokio::time::sleep(HELLO_WAIT);
    tokio::pin!(silent);
    loop {
        let mut requests = vec![];
        tokio::select! {
            biased;
            Some(req) = rx.recv(), if greeted => match req {
                ClientMessage::LeaveThread { .. } if !knows_leaving => {}
                ClientMessage::PrepareThread { .. } if !prepares => {}
                ClientMessage::GetThread { thread_id, piece: true, .. } => {
                    if let Some(ahead) = &mut ahead {
                        ahead.pointed_at = Some(thread_id);
                    }
                }
                req => requests.push(req),
            },
            Err(e) = &mut write => {
                warn!(host = %name, "send: {e:#}");
                return Ended::Closed;
            }
            frame = stream.next() => {
                pulse.message_is_whole();
                second_link = None;
                let messages = match frame {
                    Some(Ok(Message::Pong(_))) => {
                        pulse.ponged();
                        continue;
                    }
                    Some(Ok(frame)) => codec.unpack(name, frame),
                    Some(Err(e)) => Err(e.into()),
                    None => return Ended::Closed,
                };
                let Ok(messages) = messages.inspect_err(|e| warn!(host = %name, "read: {e:#}")) else { return Ended::Closed };
                for msg in messages {
                    if let ServerMessage::Hello { host_name, version, protocol, wire, .. } = &msg {
                        info!(host = %name, machine = %host_name, %version, protocol, "connected");
                        if *protocol != dirigent_protocol::PROTOCOL {
                            let ours = dirigent_protocol::release::VERSION;
                            let which = if *protocol < dirigent_protocol::PROTOCOL { "that host" } else { "this app" };
                            return Ended::Unfit(format!("It runs Dirigent {version}, which {ours} here can't talk to: update {which}"));
                        }
                        knows_leaving = wire.is_some();
                        prepares = wire.is_some_and(|wire| wire.prepares);
                        ahead = wire.is_some_and(|wire| wire.pieces).then(Ahead::default);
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
                            if let Some(ahead) = &mut ahead
                                && let Err(e) = ahead.received(&msg, name, &cache.lock().unwrap())
                            {
                                error!(host = %name, "cache: {e:#}");
                            }
                            let nobody_asked_for_it = matches!(msg, ServerMessage::Error { reply_to: Some(PIECE_ID), .. });
                            if !nobody_asked_for_it {
                                let _ = ui.unbounded_send(Incoming::Message { host: name.to_owned(), msg: Box::new(msg) });
                            }
                        }
                        Err(id) => requests.push(ClientMessage::ListThreads { id, since: None, only: None }),
                    }
                }
            }
            () = &mut silent, if !greeted => return Ended::Unfit("It took the connection and said nothing".to_owned()),
            Ok(()) = woken.changed(), if greeted && !shares_this_thread => {
                if pulse.ping.is_none() {
                    ping(&mut pulse);
                }
            }
            link = async { second_link.as_mut().expect("the branch's condition").await }, if second_link.is_some() => {
                second_link = None;
                if let Ok(link) = link
                    && pulse.silent_since_second_try()
                {
                    return Ended::Silent(Some(Box::new(link)));
                }
            }
            () = tokio::time::sleep_until(pulse.next().0), if greeted && !shares_this_thread && second_link.is_none() => match pulse.next() {
                (due, _) if due > Instant::now() => {}
                (_, Due::Ping) => ping(&mut pulse),
                (_, Due::SecondTry) => {
                    pulse.second_try = Some(Instant::now());
                    second_link = Some(Box::pin(connect(host)));
                }
                (_, Due::Death) => return Ended::Silent(None),
            }
        }
        if let Some(ahead) = &mut ahead {
            requests.iter().for_each(|request| ahead.sent(request));
            requests.extend(ahead.next(name, cache));
        }
        for req in requests {
            let Ok(frame) = codec.pack(&req).inspect_err(|e| warn!(host = %name, "send: {e:#}")) else { return Ended::Closed };
            let long = frame.len() as u64 > SLOW_LINK_BYTES_PER_S;
            pulse.sent(frame.len());
            let _ = frames.send(frame);
            if long && pulse.ping.is_none() {
                ping(&mut pulse);
            }
        }
    }
}

async fn rest(wait: Duration, woken: &mut watch::Receiver<()>) -> bool {
    tokio::select! {
        () = tokio::time::sleep(wait) => false,
        Ok(()) = woken.changed() => true,
    }
}

async fn host_loop(
    name: String,
    host: Host,
    service: Option<Service>,
    mut rx: mpsc::UnboundedReceiver<ClientMessage>,
    mut woken: watch::Receiver<()>,
    cache: Arc<Mutex<Cache>>,
    ui: UiSender,
) {
    let url = &host.url;
    let status = |s: HostStatus, error: Option<String>| {
        let _ = ui.unbounded_send(Incoming::Status { host: name.clone(), status: s, error });
    };
    let mut retry = FIRST_RETRY;
    let mut embedded = service.map(|run| EmbeddedService { run, task: None, stopped: None, started: None, standalone_lost: None });
    let mut failing = false;
    let mut second_link: Option<Box<Link>> = None;
    let may_be_local = RUNS_A_SERVICE && embedded.is_none();
    loop {
        status(HostStatus::Connecting, None);
        if may_be_local && second_link.is_none() && host.is_local().await {
            info!(host = %name, "this machine's own service: not connecting to it twice");
            let _ = ui.unbounded_send(Incoming::IsLocal { host: name.clone(), config: host });
            return;
        }
        let link = match second_link.take() {
            Some(link) => Ok(*link),
            None => connect(&host).await,
        };
        match link {
            Ok(link) => {
                retry = FIRST_RETRY;
                failing = false;
                if let Some(embedded) = &mut embedded {
                    embedded.stopped = None;
                }
                let ended = talk(&name, &host, link, &mut rx, &mut woken, &cache, &ui).await;
                drop_unsent_requests(&mut rx);
                info!(host = %name, "disconnected");
                if let Some(embedded) = &mut embedded
                    && embedded.task.is_none()
                {
                    embedded.standalone_lost = Some(Instant::now());
                }
                match ended {
                    Ended::Closed => status(HostStatus::Disconnected, None),
                    Ended::Silent(link) => {
                        warn!(host = %name, "the link went dead");
                        if link.is_none() {
                            dirigent_service::tunnel::close(url);
                        }
                        second_link = link;
                        status(HostStatus::Disconnected, None);
                    }
                    Ended::Unfit(why) => {
                        warn!(host = %name, "{why}");
                        status(HostStatus::Disconnected, Some(why));
                        rest(UNFIT_RETRY, &mut woken).await;
                    }
                }
            }
            Err(e) => {
                let why = if e.is::<Elapsed>() {
                    dirigent_service::tunnel::close(url);
                    e.to_string()
                } else {
                    format!("{e:#}")
                };
                let starting = embedded.as_ref().is_some_and(|s| s.task.is_none() && s.stopped.is_none());
                if !starting && !std::mem::replace(&mut failing, true) {
                    warn!(host = %name, "connect {url}: {why} (retrying)");
                }
                if let Some(embedded) = &mut embedded
                    && let Some(soon) = embedded.start_if_due().await
                {
                    retry = soon;
                }
                drop_unsent_requests(&mut rx);
                let error = match embedded.as_ref().and_then(|s| s.stopped.as_ref()) {
                    Some(why) => format!("Its service stopped: {why}"),
                    None => why,
                };
                status(HostStatus::Disconnected, (!starting).then_some(error));
                let wanted = rest(retry, &mut woken).await;
                retry = if wanted { FIRST_RETRY } else { (retry * 2).min(LAST_RETRY) };
            }
        }
    }
}

fn drop_unsent_requests(rx: &mut mpsc::UnboundedReceiver<ClientMessage>) {
    while rx.try_recv().is_ok() {}
}

fn keep(cache: &Mutex<Cache>, host: &str, msg: ServerMessage) -> Result<ServerMessage, u64> {
    if let ServerMessage::ThreadsChanged { reply_to, threads, gone, from, at } = msg {
        let threads = cache.lock().unwrap().change_threads(host, threads, &gone, from, at).unwrap_or_else(|e| {
            error!(%host, "cache: {e:#}");
            None
        });
        return match threads {
            Some(threads) => Ok(ServerMessage::Threads { reply_to, threads, at: None }),
            None => Err(reply_to.unwrap_or(RELIST_ID)),
        };
    }
    if let Err(e) = update_cache(cache, host, &msg) {
        error!(%host, "cache: {e:#}");
    }
    Ok(msg)
}

const ENTRIES_PER_LOCK: usize = 200;

fn update_cache(cache: &Mutex<Cache>, host: &str, msg: &ServerMessage) -> Result<()> {
    let locked = || cache.lock().unwrap();
    match msg {
        ServerMessage::Projects { projects, .. } => locked().set_projects(host, projects),
        ServerMessage::Models { models, .. } => locked().set_models(host, models),
        ServerMessage::Threads { threads, at, .. } => locked().set_threads(host, threads, at.clone()),
        ServerMessage::Thread { thread_id, entries, after, sizes, .. } => {
            locked().put_image_sizes(sizes)?;
            let mut after = *after;
            for entries in entries.chunks(ENTRIES_PER_LOCK) {
                let rows = entries.iter().map(EntryRow::of).collect::<Result<Vec<_>>>()?;
                locked().set_entries(host, thread_id, after, &rows)?;
                after = entries.last().map(|e| e.seq);
            }
            Ok(())
        }
        ServerMessage::Entry { thread_id, entry, sizes } => {
            let cache = locked();
            cache.put_image_sizes(sizes)?;
            cache.add_entry(host, thread_id, entry)
        }
        ServerMessage::Blob { blob_id, mime_type, data, .. } => {
            let bytes = base64::Engine::decode(&base64::prelude::BASE64_STANDARD, data)?;
            locked().put_blob(blob_id, mime_type, &bytes)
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
        let started = start_loop(name, url, service);
        (started.ui, started.tx)
    }

    struct Started {
        ui: UnboundedReceiver<Incoming>,
        tx: mpsc::UnboundedSender<ClientMessage>,
        wake: watch::Sender<()>,
        cache: Arc<Mutex<Cache>>,
    }

    fn start_loop(name: &str, url: String, service: Option<Service>) -> Started {
        let (ui, ui_rx) = futures::channel::mpsc::unbounded();
        let (tx, rx) = mpsc::unbounded_channel();
        let (wake, woken) = watch::channel(());
        let cache = Arc::new(Mutex::new(Cache::in_memory().unwrap()));
        tokio::spawn(host_loop(name.to_owned(), Host::new(url), service, rx, woken, cache.clone(), ui));
        Started { ui: ui_rx, tx, wake, cache }
    }

    async fn status(ui: &mut UnboundedReceiver<Incoming>) -> (HostStatus, Option<String>) {
        loop {
            if let Incoming::Status { status, error, .. } = ui.next().await.expect("the host's loop ended") {
                return (status, error);
            }
        }
    }

    fn hello(wire: Option<Wire>) -> String {
        let (host_name, version, service_id) = ("h".into(), "0".into(), "s".into());
        let hello = ServerMessage::Hello { host_name, version, service_id, protocol: dirigent_protocol::PROTOCOL, wire };
        serde_json::to_string(&hello).unwrap()
    }

    type Served = tokio_tungstenite::WebSocketStream<TcpStream>;

    async fn greet(listener: &TcpListener) -> Served {
        let mut ws = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap();
        let pieces = Some(Wire { pieces: true, ..Default::default() });
        ws.send(Message::Text(hello(pieces).into())).await.unwrap();
        ws
    }

    async fn connected_to(listener: &TcpListener) -> (Started, Served) {
        let mut started = start_loop("remote", format!("ws://{}/ws", listener.local_addr().unwrap()), None);
        let served = greet(listener).await;
        while status(&mut started.ui).await.0 != HostStatus::Connected {}
        (started, served)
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

        let (url, asked) = host(hello(None), 4).await;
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
    async fn only_a_host_that_prepares_threads_hears_that_the_user_writes_to_one() {
        let prepare = ClientMessage::PrepareThread { id: 7, thread_id: "t".into(), project_id: None, tools: vec![] };
        let next = ClientMessage::ListModels { id: 8 };
        for prepares in [false, true] {
            let sent_on_connect = 3;
            let wire = Wire { prepares, ..Default::default() };
            let (url, asked) = host(hello(Some(wire)), sent_on_connect + 1 + usize::from(prepares)).await;
            let (mut ui, tx) = start("host", url, None);
            while status(&mut ui).await.0 != HostStatus::Connected {}
            tx.send(prepare.clone()).unwrap();
            tx.send(next.clone()).unwrap();
            let expected = if prepares { vec![prepare.clone(), next.clone()] } else { vec![next.clone()] };
            assert_eq!(asked.await.unwrap()[sent_on_connect..], expected);
        }
    }

    #[tokio::test]
    async fn an_entry_for_this_machines_own_service_is_not_connected_to() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let dir = std::env::temp_dir().join(format!("dirigent-own-entry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let public = format!("[public]\nlisten = \"127.0.0.1:0\"\nurl = \"{url}\"\n");
        std::fs::write(dir.join("service.toml"), public).unwrap();
        dirigent_service::set_dirs(dir.join("data"), dir.clone());
        let mut app = start_loop("me", url, None);
        assert_eq!(status(&mut app.ui).await, (HostStatus::Connecting, None));
        assert!(matches!(app.ui.next().await, Some(Incoming::IsLocal { host, .. }) if host == "me"));
        assert!(app.ui.next().await.is_none(), "it goes on");
        assert!(tokio::time::timeout(2 * FIRST_RETRY, listener.accept()).await.is_err(), "it connected");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_host_that_fails_says_why() {
        use tokio::io::AsyncWriteExt;
        let answers = async |scheme: &str, response: &str| {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (mut ui, _tx) = start("remote", format!("{scheme}://{}/ws", listener.local_addr().unwrap()), None);
            let (mut tcp, _) = listener.accept().await.unwrap();
            tcp.write_all(response.as_bytes()).await.unwrap();
            assert_eq!(status(&mut ui).await, (HostStatus::Connecting, None));
            status(&mut ui).await.1.unwrap()
        };
        let refusal = "HTTP/1.1 401 Unauthorized\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: 13\r\n\r\nunknown token";
        assert_eq!(answers("ws", refusal).await, "Refused: unknown token");
        let web_page = "HTTP/1.1 502 Bad Gateway\r\ncontent-type: text/html\r\ncontent-length: 13\r\n\r\n<html></html>";
        assert_eq!(answers("ws", web_page).await, "No Dirigent answered there: 502 Bad Gateway");
        assert!(answers("wss", web_page).await.starts_with("Can't open a secure connection: "));

        let down = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let (mut ui, _tx) = start("remote", format!("ws://{down}/ws"), None);
        assert_eq!(status(&mut ui).await, (HostStatus::Connecting, None));
        let why = "Nothing listens at that address: is Dirigent running there?";
        assert_eq!(status(&mut ui).await, (HostStatus::Disconnected, Some(why.to_owned())));
    }

    #[tokio::test]
    async fn a_host_that_falls_silent_is_connected_to_anew() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut app, _open_but_never_read) = connected_to(&listener).await;
        let _answers = greet(&listener).await;
        for expected in [HostStatus::Disconnected, HostStatus::Connecting, HostStatus::Connected] {
            assert_eq!(status(&mut app.ui).await, (expected, None));
        }
    }

    #[tokio::test]
    async fn a_host_out_of_reach_is_offline() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut app, _open_but_never_read) = connected_to(&listener).await;
        drop(listener);
        assert_eq!(status(&mut app.ui).await, (HostStatus::Disconnected, None));
    }

    #[tokio::test]
    async fn a_host_too_busy_to_answer_anyone_stays_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut app, _not_read_yet) = connected_to(&listener).await;
        assert!(tokio::time::timeout(PING_IDLE + 2 * PONG_WAIT, status(&mut app.ui)).await.is_err());
    }

    #[tokio::test]
    async fn a_host_that_answers_pings_stays_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut app, mut served) = connected_to(&listener).await;
        let mut pings = 0;
        while pings < 5 {
            pings += served.next().await.unwrap().unwrap().is_ping() as u32;
        }
        assert!(tokio::time::timeout(PONG_WAIT, status(&mut app.ui)).await.is_err());
    }

    #[tokio::test]
    async fn a_message_that_takes_long_to_arrive_keeps_the_link() {
        use tokio::io::AsyncWriteExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut app, mut served) = connected_to(&listener).await;
        let message = serde_json::to_string(&ServerMessage::Focus { thread_id: "t".repeat(40_000) }).unwrap();
        let mut frame = vec![0x81, 126];
        frame.extend((message.len() as u16).to_be_bytes());
        frame.extend(message.bytes());
        let _answers_anyone_new = tokio::spawn(async move { greet(&listener).await });
        while !served.next().await.unwrap().unwrap().is_ping() {}
        let pieces = 15;
        for piece in frame.chunks(frame.len().div_ceil(pieces)) {
            served.get_mut().write_all(piece).await.unwrap();
            tokio::time::sleep(PONG_WAIT / 10).await;
        }
        loop {
            match app.ui.next().await.unwrap() {
                Incoming::Status { status, .. } => panic!("{status:?} before the message was whole"),
                Incoming::Message { msg, .. } if matches!(*msg, ServerMessage::Focus { .. }) => return,
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn a_ping_behind_a_long_request_gets_the_time_that_takes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut app, _not_read_yet) = connected_to(&listener).await;
        app.tx.send(ClientMessage::ListDirs { id: 1, path: "x".repeat(10 * SLOW_LINK_BYTES_PER_S as usize) }).unwrap();
        let _answers_anyone_new = tokio::spawn(async move { greet(&listener).await });
        assert!(tokio::time::timeout(2 * PONG_WAIT, status(&mut app.ui)).await.is_err());
    }

    #[tokio::test]
    async fn threads_the_cache_is_behind_on_are_fetched_in_pieces() {
        use dirigent_protocol::transcript::{Body, Entry};
        use dirigent_protocol::{ListPoint, ThreadSummary};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut app, mut served) = connected_to(&listener).await;
        let thread = |id: &str, updated_at| ThreadSummary { id: id.into(), updated_at, entry_count: 3, ..Default::default() };
        let mut asked_for = async |answer: ServerMessage| {
            served.send(Message::Text(serde_json::to_string(&answer).unwrap().into())).await.unwrap();
            loop {
                let Message::Text(text) = served.next().await.unwrap().unwrap() else { continue };
                if let ClientMessage::GetThread { id, thread_id, after, piece, .. } = serde_json::from_str(&text).unwrap() {
                    return (id, thread_id, after.map(|a| a.seq), piece);
                }
            }
        };
        let piece = |thread_id: &str, after: Option<u64>, seqs: std::ops::Range<u64>| {
            let body = || Body::User { content: vec![] };
            let entry = |seq| Entry { seq, id: format!("{thread_id}{seq}"), parent_id: None, at: 0, body: body() };
            let (thread_id, entries) = (thread_id.to_owned(), seqs.map(entry).collect());
            ServerMessage::Thread { reply_to: PIECE_ID, thread_id, entries, after, sizes: Default::default() }
        };
        let t = |id: &str| id.to_owned();

        let threads = vec![thread("latest", 3), thread("gone", 2), thread("older", 1)];
        let at = Some(ListPoint { list: "l".into(), rev: 1 });
        let list = ServerMessage::Threads { reply_to: Some(CONNECT_LIST_ID), threads, at };
        assert_eq!(asked_for(list).await, (PIECE_ID, t("latest"), None, true));
        assert_eq!(asked_for(piece("latest", None, 0..2)).await, (PIECE_ID, t("latest"), Some(1), true));
        app.tx.send(super::piece(t("older"), None)).unwrap();
        assert_eq!(asked_for(piece("latest", Some(1), 2..3)).await, (PIECE_ID, t("older"), None, true));
        let another_history = piece("older", None, 0..1);
        assert_eq!(asked_for(another_history).await, (PIECE_ID, t("older"), Some(0), true));
        assert_eq!(asked_for(piece("older", Some(0), 1..3)).await, (PIECE_ID, t("gone"), None, true));
        let deleted = ServerMessage::Error { reply_to: Some(PIECE_ID), message: "no such thread".into() };
        assert!(tokio::time::timeout(2 * ANSWER_WAIT, asked_for(deleted)).await.is_err(), "it asks on, with nothing left to ask");

        for id in ["latest", "older"] {
            assert_eq!(app.cache.lock().unwrap().first_gap("remote", id).unwrap(), None);
        }
        let mut handed_on = 0;
        while let Ok(Incoming::Message { msg, .. }) = app.ui.try_recv() {
            match *msg {
                ServerMessage::Thread { entries, .. } => handed_on += entries.len(),
                ServerMessage::Error { .. } => panic!("the app has not asked for that"),
                _ => {}
            }
        }
        assert_eq!(handed_on, 6, "a thread the app keeps at hand goes on with them");
    }

    #[tokio::test]
    async fn a_piece_that_cannot_be_kept_is_asked_for_once() {
        use dirigent_protocol::ThreadSummary;
        use dirigent_protocol::transcript::{Block, Body, Entry};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, mut served) = connected_to(&listener).await;
        let mut answer = async |answer: ServerMessage| {
            served.send(Message::Text(serde_json::to_string(&answer).unwrap().into())).await.unwrap();
            loop {
                let Message::Text(text) = served.next().await.unwrap().unwrap() else { continue };
                if let ClientMessage::GetThread { thread_id, after, .. } = serde_json::from_str(&text).unwrap() {
                    return (thread_id, after);
                }
            }
        };
        let threads = vec![ThreadSummary { id: "t".into(), entry_count: 9, ..Default::default() }];
        let list = ServerMessage::Threads { reply_to: Some(CONNECT_LIST_ID), threads, at: None };
        assert_eq!(answer(list).await, ("t".into(), None));
        app.cache.lock().unwrap().fill_the_disk();
        let body = Body::User { content: vec![Block::text("x".repeat(1 << 20))] };
        let entries = vec![Entry { seq: 0, id: "e".into(), parent_id: None, at: 0, body }];
        let piece = ServerMessage::Thread { reply_to: PIECE_ID, thread_id: "t".into(), entries, after: None, sizes: Default::default() };
        assert!(tokio::time::timeout(4 * ANSWER_WAIT, answer(piece)).await.is_err(), "again");
    }

    #[tokio::test]
    async fn a_long_request_that_was_answered_does_not_hide_a_link_that_dies_later() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut app, mut served) = connected_to(&listener).await;
        let long = 60 * SLOW_LINK_BYTES_PER_S as usize;
        app.tx.send(ClientMessage::ListDirs { id: 1, path: "x".repeat(long) }).unwrap();
        while served.next().await.unwrap().unwrap().len() < long {}
        served.send(Message::Text(serde_json::to_string(&ServerMessage::Ok { reply_to: 1 }).unwrap().into())).await.unwrap();
        let _ping_right_behind_it = tokio::time::timeout(ANSWER_WAIT, served.next()).await;
        served.flush().await.unwrap();
        let _answers_anyone_new = tokio::spawn(async move { greet(&listener).await });
        let noticed = tokio::time::timeout(PING_IDLE + 2 * PONG_WAIT, status(&mut app.ui)).await;
        assert_eq!(noticed.expect("not noticed").0, HostStatus::Disconnected);
    }

    #[tokio::test]
    async fn a_host_that_is_wanted_is_tried_at_once() {
        let down = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let mut app = start_loop("remote", format!("ws://{down}/ws"), None);
        for _failed in 0..4 {
            while status(&mut app.ui).await.0 != HostStatus::Disconnected {}
        }
        let next_try = FIRST_RETRY * 8;
        let listener = TcpListener::bind(down).await.unwrap();
        app.wake.send_replace(());
        tokio::time::timeout(next_try / 2, greet(&listener)).await.expect("it waited for its next try");
    }

    #[tokio::test]
    async fn standalone_local_service_gets_a_moment_to_come_back() {
        static EMBEDDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn embedded() -> BoxFuture<'static, Result<()>> {
            EMBEDDED.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::pending())
        }
        let started = || EMBEDDED.load(std::sync::atomic::Ordering::SeqCst);
        let (url, asked) = host(hello(None), 3).await;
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
