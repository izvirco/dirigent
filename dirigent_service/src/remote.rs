use crate::Service;
use crate::storage::{Awaited, RemoteChild};
use anyhow::{Result, bail};
use dirigent_protocol::transcript::Notice;
use dirigent_protocol::wire::{self, Decoder, Pushes, Wire};
use dirigent_protocol::{ClientMessage, HostInfo, ServerMessage, Settled};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tracing::{error, info, warn};

/// A host that doesn't answer a connect this fast is reported unreachable (an offline
/// tailscale peer never refuses).
pub(crate) const CONNECT: Duration = Duration::from_secs(3);
const REQUEST: Duration = Duration::from_secs(30);
const PING: Duration = Duration::from_secs(20);
const SILENCE: Duration = Duration::from_secs(60);
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) struct Remote {
    link: tokio::sync::Mutex<Link>,
}

struct Link {
    ws: Ws,
    decoder: Decoder,
}

impl Link {
    async fn next(&mut self) -> Result<String> {
        match self.ws.next().await {
            Some(Ok(Message::Text(text))) => Ok(text.to_string()),
            Some(Ok(Message::Binary(frame))) => Ok(self.decoder.text(&frame)?),
            Some(Ok(_)) => Ok(String::new()),
            Some(Err(e)) => Err(e.into()),
            None => bail!("connection closed"),
        }
    }
}

impl Remote {
    pub(crate) async fn connect(host: &HostInfo) -> Result<Self> {
        if let Some(error) = &host.error {
            bail!("{error}");
        }
        let mut request = host.url.as_str().into_client_request()?;
        request.headers_mut().insert(wire::HEADER, Wire { pushes: Pushes::None, zstd: true, ..Default::default() }.header().parse()?);
        if let Some(bearer) = &host.bearer {
            request.headers_mut().insert(AUTHORIZATION, format!("Bearer {bearer}").parse()?);
        }
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(dirigent_protocol::MAX_MESSAGE))
            .max_frame_size(Some(dirigent_protocol::MAX_MESSAGE));
        let connect = async {
            let (ws, _) = tokio_tungstenite::connect_async_with_config(request, Some(config), true).await?;
            let mut link = Link { ws, decoder: Decoder::new()? };
            loop {
                let text = link.next().await?;
                let hello = text.lines().find_map(|m| serde_json::from_str(m).ok());
                let Some(ServerMessage::Hello { version, protocol, .. }) = hello else { continue };
                if protocol != dirigent_protocol::PROTOCOL {
                    let (ours, which) =
                        (dirigent_protocol::release::VERSION, if protocol < dirigent_protocol::PROTOCOL { "it" } else { "this host" });
                    bail!("it runs dirigent {version}, which {ours} here can't talk to: update {which}");
                }
                return Ok(link);
            }
        };
        match tokio::time::timeout(CONNECT, connect).await {
            Ok(Ok(link)) => Ok(Self { link: tokio::sync::Mutex::new(link) }),
            Ok(Err(e)) => bail!("cannot reach {}: {e:#}", host.url),
            Err(_) => bail!("cannot reach {} (no answer in {}s)", host.url, CONNECT.as_secs()),
        }
    }

    pub(crate) async fn request(&self, request: ClientMessage, id: u64) -> Result<ServerMessage> {
        tokio::time::timeout(REQUEST, self.exchange(request, id)).await.map_err(|_| NoReply)?
    }

    async fn exchange(&self, request: ClientMessage, id: u64) -> Result<ServerMessage> {
        let mut link = self.link.lock().await;
        link.ws.send(Message::Text(serde_json::to_string(&request)?.into())).await?;
        let mut ping = tokio::time::interval(PING);
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                text = link.next() => {
                    let text = text?;
                    heard = Instant::now();
                    #[derive(serde::Deserialize)]
                    struct Peek {
                        reply_to: Option<u64>,
                    }
                    let ours = |m: &&str| serde_json::from_str::<Peek>(m).ok().and_then(|p| p.reply_to) == Some(id);
                    if let Some(reply) = text.lines().find(ours) {
                        return Ok(serde_json::from_str(reply)?);
                    }
                }
                _ = ping.tick() => {
                    if heard.elapsed() > SILENCE {
                        bail!("the link went quiet: nothing in {}s", SILENCE.as_secs());
                    }
                    link.ws.send(Message::Ping(Default::default())).await?;
                }
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct NoReply;

impl std::fmt::Display for NoReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no reply in {}s", REQUEST.as_secs())
    }
}

impl std::error::Error for NoReply {}

#[derive(Default)]
pub(crate) struct Watchers(Mutex<HashMap<String, Watcher>>);

#[derive(Default)]
struct Watcher {
    messaged_since_asked: bool,
}

pub(crate) fn watch(svc: &Arc<Service>, thread_id: &str) {
    let mut watching = svc.watchers.0.lock().unwrap();
    if watching.contains_key(thread_id) {
        return;
    }
    watching.insert(thread_id.to_owned(), Watcher::default());
    let (svc, thread_id) = (svc.clone(), thread_id.to_owned());
    tokio::spawn(async move { follow(svc, thread_id).await });
}

pub(crate) fn sent(svc: &Arc<Service>, thread_id: &str) {
    let mut watching = svc.watchers.0.lock().unwrap();
    let marked = svc.storage.lock().unwrap().set_remote_state(thread_id, Awaited::Working);
    match marked {
        Ok(true) => svc.push_threads_soon(),
        Ok(false) => return,
        Err(e) => return error!(thread = %thread_id, "remote sub-agent: {e:#}"),
    }
    match watching.get_mut(thread_id) {
        Some(watcher) => watcher.messaged_since_asked = true,
        None => {
            watching.insert(thread_id.to_owned(), Watcher::default());
            let (svc, thread_id) = (svc.clone(), thread_id.to_owned());
            tokio::spawn(async move { follow(svc, thread_id).await });
        }
    }
}

pub(crate) fn resume(svc: &Arc<Service>) {
    let rows = svc.storage.lock().unwrap().awaited_remote_children();
    match rows {
        Ok(rows) => rows.iter().for_each(|row| watch(svc, &row.thread_id)),
        Err(e) => error!("remote sub-agents: {e:#}"),
    }
}

async fn follow(svc: Arc<Service>, thread_id: String) {
    let stop = |svc: &Service| {
        svc.watchers.0.lock().unwrap().remove(&thread_id);
    };
    let first = svc.storage.lock().unwrap().remote_child(&thread_id);
    let Ok(Some(row)) = first else { return stop(&svc) };
    info!(thread = %thread_id, parent = %row.parent_id, host = %row.host, "watching remote sub-agent");
    let mut cursor = row.seen;
    let mut retry = RETRY_FIRST;
    loop {
        let row = svc.storage.lock().unwrap().remote_child(&thread_id);
        let row = match row {
            Ok(Some(row)) => row,
            Ok(None) => return stop(&svc),
            Err(e) => {
                error!(thread = %thread_id, "remote sub-agent: {e:#}");
                return stop(&svc);
            }
        };
        let answer = match ask(&row.host, &thread_id, cursor.clone()).await {
            Ok(answer) => {
                retry = RETRY_FIRST;
                answer
            }
            Err(e) => {
                warn!(thread = %thread_id, host = %row.host, "remote sub-agent: {e:#}; asking again in {}s", retry.as_secs());
                tokio::time::sleep(retry).await;
                retry = (retry * 2).min(RETRY_MAX);
                continue;
            }
        };
        let settled = match answer {
            Answer::Settled(settled) => settled,
            Answer::Gone => {
                info!(thread = %thread_id, host = %row.host, "remote sub-agent gone");
                return let_go(&svc, &row, format!("is gone: its thread was deleted on {}", row.host)).await;
            }
            Answer::NoSuchHost => {
                info!(thread = %thread_id, host = %row.host, "remote sub-agent's host left hosts.toml");
                let why = format!("can't be reached: {} is no longer in {}", row.host, crate::hosts::path().display());
                return let_go(&svc, &row, why).await;
            }
        };
        if settled.last != row.seen {
            let notice = crate::child_notice(&thread_id, Some(&row.host), &settled, row.report);
            tell_parent(&svc, &row, notice).await;
        }
        let mut watching = svc.watchers.0.lock().unwrap();
        let again = watching.get_mut(&thread_id).is_some_and(|w| std::mem::take(&mut w.messaged_since_asked));
        let state = match (again, settled.asks.is_empty()) {
            (true, _) => Awaited::Working,
            (false, false) => Awaited::Asking,
            (false, true) => Awaited::Settled,
        };
        let stored = svc.storage.lock().unwrap().set_remote_settled(&thread_id, settled.last.as_deref(), settled.name.as_deref(), state);
        if let Err(e) = stored {
            error!(thread = %thread_id, "remote sub-agent: {e:#}");
        }
        svc.push_threads_soon();
        if state == Awaited::Settled {
            watching.remove(&thread_id);
            return;
        }
        if !again {
            cursor = settled.last;
        }
    }
}

async fn let_go(svc: &Service, row: &RemoteChild, why: String) {
    let (thread_id, name) = (row.thread_id.clone(), row.name.clone().unwrap_or_else(|| "untitled".into()));
    let text = format!("Sub-agent \"{name}\" (thread {thread_id}, on {}) {why}.", row.host);
    tell_parent(svc, row, Notice::Child { text, thread_id, name, asking: false, failed: true }).await;
    let removed = svc.storage.lock().unwrap().remove_remote_child(&row.thread_id);
    if let Err(e) = removed {
        error!(thread = %row.thread_id, "remote sub-agent: {e:#}");
    }
    svc.push_threads_soon();
    svc.watchers.0.lock().unwrap().remove(&row.thread_id);
}

async fn tell_parent(svc: &Service, row: &RemoteChild, notice: Notice) {
    svc.wake_parent(&row.parent_id);
    svc.notify_parent(&row.parent_id, &row.thread_id, notice, row.notify).await;
}

enum Answer {
    Settled(Settled),
    Gone,
    NoSuchHost,
}

async fn ask(name: &str, thread_id: &str, seen: Option<String>) -> Result<Answer> {
    let Some(host) = crate::hosts::load()?.remove(name) else { return Ok(Answer::NoSuchHost) };
    let endpoint = host.endpoint().await?;
    let remote = Remote::connect(&HostInfo { name: name.to_owned(), url: endpoint.url, bearer: endpoint.bearer, error: None }).await?;
    match remote.exchange(ClientMessage::WaitThread { id: 1, thread_id: thread_id.to_owned(), seen }, 1).await? {
        ServerMessage::ThreadSettled { settled: Some(settled), .. } => Ok(Answer::Settled(settled)),
        ServerMessage::ThreadSettled { settled: None, .. } => Ok(Answer::Gone),
        ServerMessage::Error { message, .. } => bail!("{message}"),
        _ => bail!("{name} answered something else than WaitThread's reply"),
    }
}
