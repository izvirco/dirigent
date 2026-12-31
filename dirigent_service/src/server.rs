use crate::Service;
use crate::auth::Gate;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use dirigent_protocol::wire::{self, Decoder, Encoder, Pushes, Wire};
use dirigent_protocol::{ClientMessage, ListPoint, MAX_MESSAGE, ServerMessage, upload};
use futures_util::stream::SplitSink;
use futures_util::{FutureExt, SinkExt, StreamExt};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};

const PORT_RETRY: Duration = Duration::from_secs(5);

const BATCH_TEXT: usize = 64 << 10;

pub async fn bind(
    addrs: Vec<(SocketAddr, Option<Arc<Gate>>)>,
    wait_for_port: bool,
) -> anyhow::Result<Vec<(TcpListener, Option<Arc<Gate>>)>> {
    let mut listeners = Vec::new();
    for (addr, gate) in addrs {
        let public = gate.is_some();
        let mut told = false;
        let listener = loop {
            match TcpListener::bind(addr).await {
                Err(e) if wait_for_port && e.kind() == std::io::ErrorKind::AddrInUse => {
                    if !std::mem::replace(&mut told, true) {
                        warn!("{addr} is in use, most likely by a desktop that serves this host: waiting until it is free");
                    }
                    tokio::time::sleep(PORT_RETRY).await;
                }
                bound => break bound?,
            }
        };
        listeners.push((listener, gate));
        info!("listening on ws://{addr}/ws{}", if public { " (public: bearer token required)" } else { "" });
    }
    Ok(listeners)
}

#[derive(Clone)]
struct Listener {
    svc: Arc<Service>,
    gate: Option<Arc<Gate>>,
}

pub async fn serve(svc: Arc<Service>, listeners: Vec<(TcpListener, Option<Arc<Gate>>)>) -> anyhow::Result<()> {
    let serve = |(l, gate): (TcpListener, Option<Arc<Gate>>)| {
        let app = Router::new().route("/ws", get(upgrade)).with_state(Listener { svc: svc.clone(), gate });
        axum::serve(l.tap_io(tune), app.into_make_service_with_connect_info::<SocketAddr>()).into_future()
    };
    futures_util::future::try_join_all(listeners.into_iter().map(serve)).await?;
    Ok(())
}

/// Keep at most this much unsent data in a connection's kernel send buffer. Left alone,
/// Linux grows the buffer to megabytes and fills it with images, and what is in it goes out
/// first: on a slow link a reply would wait seconds behind them however `connection` orders
/// its writes. Only unsent data counts, not data in flight, so throughput is the same.
#[cfg(target_os = "linux")]
const NOTSENT_LOWAT: u32 = 128 << 10;

/// A client that acknowledges nothing for this long is gone: its connection fails, instead of
/// holding on to every push for the kernel's quarter of an hour.
#[cfg(target_os = "linux")]
const UNACKNOWLEDGED: Duration = Duration::from_secs(180);

fn tune(tcp: &mut TcpStream) {
    if let Err(e) = tcp.set_nodelay(true) {
        warn!("set TCP_NODELAY: {e}");
    }
    #[cfg(target_os = "linux")]
    if let Err(e) = socket2::SockRef::from(&*tcp).set_tcp_notsent_lowat(NOTSENT_LOWAT) {
        warn!("set TCP_NOTSENT_LOWAT: {e}");
    }
    #[cfg(target_os = "linux")]
    if let Err(e) = socket2::SockRef::from(&*tcp).set_tcp_user_timeout(Some(UNACKNOWLEDGED)) {
        warn!("set TCP_USER_TIMEOUT: {e}");
    }
}

#[derive(Clone)]
pub struct Conn {
    pub id: u64,
    pub out: mpsc::UnboundedSender<ServerMessage>,
    pub reading: Arc<Mutex<Option<crate::screen::Reading>>>,
    pub open: Arc<Mutex<Option<String>>>,
}

async fn upgrade(
    ws: WebSocketUpgrade,
    State(Listener { svc, gate }): State<Listener>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let wire = headers.get(wire::HEADER).and_then(|h| h.to_str().ok()).map(Wire::parse).unwrap_or_default();
    match crate::auth::admit(gate, svc.clone(), headers).await {
        Ok(Some(who)) => debug!(%peer, %who, "authorized"),
        Ok(None) => {}
        Err(why) => {
            warn!(%peer, "refused: {why}");
            return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], why).into_response();
        }
    }
    if query.is_some_and(|query| query.split('&').any(|part| part == upload::QUERY)) {
        let attachments = svc.agent.dirs.data.join("attachments");
        return ws.on_upgrade(move |socket| crate::upload::receive(socket, attachments));
    }
    // axum's 16 MiB frame default would cut off big requests far below its message limit.
    ws.max_frame_size(MAX_MESSAGE).max_message_size(MAX_MESSAGE).on_upgrade(move |socket| connection(socket, svc, wire, peer))
}

struct Lists {
    svc: Arc<Service>,
    pushes: Pushes,
    sent: Option<u64>,
}

impl Lists {
    fn reply(&mut self, id: u64, since: Option<ListPoint>) -> ServerMessage {
        if let Err(e) = self.svc.refresh_listing() {
            self.sent.get_or_insert(0);
            return ServerMessage::Error { reply_to: Some(id), message: format!("{e:#}") };
        }
        let listing = self.svc.listing.lock().unwrap();
        let at = listing.at();
        self.sent = Some(at.rev);
        match since.filter(|s| self.pushes == Pushes::Changes && s.list == at.list && s.rev <= at.rev) {
            Some(since) => listing.changes(Some(id), since.rev),
            None => listing.whole(Some(id)),
        }
    }

    fn in_step(&mut self, push: Arc<ServerMessage>) -> Option<Arc<ServerMessage>> {
        let ServerMessage::ThreadsChanged { from, at, .. } = &*push else { return Some(push) };
        let sent = self.sent?;
        if at.rev <= sent {
            return None;
        }
        if self.pushes == Pushes::Lists || *from > sent {
            return self.catch_up();
        }
        self.sent = Some(at.rev);
        Some(push)
    }

    fn catch_up(&mut self) -> Option<Arc<ServerMessage>> {
        let listing = self.svc.listing.lock().unwrap();
        let sent = self.sent.filter(|sent| *sent < listing.at().rev)?;
        self.sent = Some(listing.at().rev);
        let list = if self.pushes == Pushes::Lists { listing.whole(None) } else { listing.changes(None, sent) };
        Some(list.into())
    }
}

struct Feed {
    rx: broadcast::Receiver<Arc<ServerMessage>>,
    held: Option<Arc<ServerMessage>>,
    open: Arc<Mutex<Option<String>>>,
    lists: Lists,
    peer: SocketAddr,
}

struct Lagged(u64);

impl Feed {
    async fn next(&mut self) -> Option<Arc<ServerMessage>> {
        let mut first = self.held.take();
        while first.is_none() {
            let push = match self.rx.recv().await {
                Ok(push) => Ok(push),
                Err(broadcast::error::RecvError::Lagged(n)) => Err(Lagged(n)),
                Err(broadcast::error::RecvError::Closed) => return None,
            };
            first = self.for_client(push);
        }
        let first = first?;
        if !matches!(&*first, ServerMessage::Event { event, .. } if event.is_delta()) {
            return Some(first);
        }
        let mut whole = Arc::unwrap_or_clone(first);
        while self.held.is_none() {
            let push = match self.rx.try_recv() {
                Ok(push) => Ok(push),
                Err(broadcast::error::TryRecvError::Lagged(n)) => Err(Lagged(n)),
                Err(_) => break,
            };
            if let (ServerMessage::Event { thread_id, event }, Ok(push)) = (&mut whole, &push)
                && let ServerMessage::Event { thread_id: same, event: next } = &**push
                && thread_id == same
                && event.extend(next)
            {
                continue;
            }
            self.held = self.for_client(push);
        }
        Some(whole.into())
    }

    fn list(&mut self, id: u64, since: Option<ListPoint>) -> ServerMessage {
        self.held.take_if(|push| matches!(**push, ServerMessage::Threads { .. } | ServerMessage::ThreadsChanged { .. }));
        self.lists.reply(id, since)
    }

    fn for_client(&mut self, push: Result<Arc<ServerMessage>, Lagged>) -> Option<Arc<ServerMessage>> {
        match push {
            Ok(push) if self.streams_in_another_thread(&push) => None,
            Ok(push) => self.lists.in_step(push),
            Err(Lagged(n)) => {
                warn!(peer = %self.peer, "client lagged, dropped {n} pushes");
                self.lists.catch_up()
            }
        }
    }

    fn streams_in_another_thread(&self, push: &ServerMessage) -> bool {
        let ServerMessage::Event { thread_id, event } = push else { return false };
        let everything = self.lists.pushes == Pushes::Lists;
        !everything && event.only_for_open_thread() && self.open.lock().unwrap().as_ref() != Some(thread_id)
    }
}

struct Urgent {
    lists_asked: mpsc::UnboundedReceiver<(u64, Option<ListPoint>)>,
    replies: mpsc::UnboundedReceiver<ServerMessage>,
    feed: Feed,
}

impl Urgent {
    async fn next(&mut self) -> Option<Arc<ServerMessage>> {
        let pushes = self.feed.lists.pushes != Pushes::None;
        tokio::select! {
            biased;
            Some((id, since)) = self.lists_asked.recv() => Some(self.feed.list(id, since).into()),
            Some(reply) = self.replies.recv() => Some(reply.into()),
            Some(push) = self.feed.next(), if pushes => Some(push),
            else => None,
        }
    }
}

struct Outgoing {
    urgent: Urgent,
    screens: mpsc::UnboundedReceiver<ServerMessage>,
    blobs: mpsc::UnboundedReceiver<ServerMessage>,
}

impl Outgoing {
    async fn next(&mut self) -> Option<Arc<ServerMessage>> {
        tokio::select! {
            biased;
            Some(message) = self.urgent.next() => Some(message),
            Some(screen) = self.screens.recv() => Some(screen.into()),
            Some(blob) = self.blobs.recv() => Some(blob.into()),
            else => None,
        }
    }
}

async fn write(mut outgoing: Outgoing, mut ws: SplitSink<WebSocket, Message>, mut encoder: Option<Encoder>) -> anyhow::Result<()> {
    let mut too_big_for_the_last_frame = None;
    loop {
        let mut text = match too_big_for_the_last_frame.take() {
            Some(text) => text,
            None => match outgoing.next().await {
                Some(message) => serde_json::to_string(&*message)?,
                None => return Ok(()),
            },
        };
        let frame = match &mut encoder {
            None => Message::Text(text.into()),
            Some(encoder) => {
                while let Some(Some(message)) = outgoing.urgent.next().now_or_never() {
                    let more = serde_json::to_string(&*message)?;
                    if text.len() + more.len() > BATCH_TEXT {
                        too_big_for_the_last_frame = Some(more);
                        break;
                    }
                    text.push('\n');
                    text.push_str(&more);
                }
                Message::Binary(encoder.frame(&text)?.into())
            }
        };
        ws.send(frame).await?;
    }
}

async fn connection(socket: WebSocket, svc: Arc<Service>, wire: Wire, peer: SocketAddr) {
    debug!(%peer, ?wire, "client connected");
    let zstd = wire.zstd.then(|| anyhow::Ok((Encoder::new()?, Decoder::new()?))).transpose();
    let (encoder, mut decoder) = match zstd {
        Ok(zstd) => zstd.unzip(),
        Err(e) => return warn!(%peer, "zstd: {e:#}"),
    };
    let (ws_tx, mut ws_rx) = socket.split();
    let (out, replies) = mpsc::unbounded_channel::<ServerMessage>();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let conn = Conn { id, out: out.clone(), reading: Default::default(), open: Default::default() };
    let (blobs, blobs_rx) = mpsc::unbounded_channel::<ServerMessage>();
    let (screens, screens_rx) = mpsc::unbounded_channel::<ServerMessage>();
    let (asked, lists_asked) = mpsc::unbounded_channel::<(u64, Option<ListPoint>)>();
    let sent = (wire.pushes == Pushes::Lists).then(|| svc.listing.lock().unwrap().at().rev);
    let lists = Lists { svc: svc.clone(), pushes: wire.pushes, sent };
    let feed = Feed { rx: svc.push.subscribe(), held: None, open: conn.open.clone(), lists, peer };
    let outgoing = Outgoing { urgent: Urgent { lists_asked, replies, feed }, screens: screens_rx, blobs: blobs_rx };

    let _ = out.send(ServerMessage::Hello {
        host_name: svc.host_name.clone(),
        version: dirigent_protocol::release::VERSION.into(),
        service_id: svc.service_id.clone(),
        protocol: dirigent_protocol::PROTOCOL,
        wire: Some(wire),
    });

    let mut writer = tokio::spawn(write(outgoing, ws_tx, encoder));
    let error = loop {
        let msg = tokio::select! {
            ended = &mut writer => match ended {
                Ok(Ok(())) => break None,
                Ok(Err(e)) => break Some(format!("{e:#}")),
                Err(e) => break Some(e.to_string()),
            },
            msg = ws_rx.next() => match msg {
                Some(Ok(msg)) => msg,
                Some(Err(e)) => break Some(e.to_string()),
                None => break None,
            },
        };
        let unpacked;
        let requests: Vec<&str> = match (&msg, &mut decoder) {
            (Message::Text(text), _) => vec![text],
            (Message::Binary(frame), Some(decoder)) => match decoder.text(frame) {
                Ok(text) => {
                    unpacked = text;
                    unpacked.lines().collect()
                }
                Err(e) => break Some(e.to_string()),
            },
            (Message::Close(_), _) => break None,
            _ => continue,
        };
        for text in requests {
            match serde_json::from_str::<ClientMessage>(text) {
                Ok(ClientMessage::ListThreads { id, since, only: None }) => drop(asked.send((id, since))),
                Ok(req) => {
                    let ahead = matches!(req, ClientMessage::GetThread { piece: true, .. });
                    match &req {
                        ClientMessage::GetThread { thread_id, turns: false, piece: false, .. } => {
                            *conn.open.lock().unwrap() = Some(thread_id.clone())
                        }
                        ClientMessage::LeaveThread { .. } => *conn.open.lock().unwrap() = None,
                        _ => {}
                    }
                    let (svc, conn, blobs, screens) = (svc.clone(), conn.clone(), blobs.clone(), screens.clone());
                    tokio::spawn(async move {
                        let reply = svc.handle(req, &conn).await;
                        let queue = match reply {
                            ServerMessage::Blob { .. } => &blobs,
                            _ if ahead => &blobs,
                            ServerMessage::Screen { .. } => &screens,
                            _ => &conn.out,
                        };
                        let _ = queue.send(reply);
                    });
                }
                Err(e) => {
                    warn!(%peer, "bad request: {e}");
                    let reply_to = serde_json::from_str::<serde_json::Value>(text).ok().and_then(|v| v.get("id")?.as_u64());
                    let _ = out.send(ServerMessage::Error { reply_to, message: format!("bad request: {e}") });
                }
            }
        }
    };
    writer.abort();
    svc.disconnected(conn.id);
    match error {
        Some(e) => warn!(%peer, "connection dropped: {e}"),
        None => debug!(%peer, "client disconnected"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirigent_protocol::Notify;
    use dirigent_protocol::transcript::{Body, Entry, Event, Notice};
    use serde_json::json;
    use tokio_tungstenite::tungstenite;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    struct Host {
        svc: Arc<Service>,
        url: String,
        _dirs: tempfile::TempDir,
    }

    async fn host(threads: &[&str]) -> Host {
        let dirs = tempfile::tempdir().unwrap();
        let agent_dirs = crate::AgentDirs { config: dirs.path().join("config"), data: dirs.path().join("data") };
        let storage = crate::open_storage(&agent_dirs.data).unwrap();
        storage.get_or_add_project("p", "/p", None, 1).unwrap();
        for id in threads {
            storage.create_thread(id, "p", "/p", None, Some(id), 1).unwrap();
        }
        let svc = Service::new(agent_dirs, storage).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        tokio::spawn(serve(svc.clone(), vec![(listener, None)]));
        Host { svc, url, _dirs: dirs }
    }

    struct Client {
        ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
        decoder: Decoder,
        waiting: std::collections::VecDeque<ServerMessage>,
    }

    impl Client {
        async fn connect(host: &Host, wire: Option<Wire>) -> Self {
            let mut request = host.url.as_str().into_client_request().unwrap();
            if let Some(wire) = wire {
                request.headers_mut().insert(wire::HEADER, wire.header().parse().unwrap());
            }
            let ws = tokio_tungstenite::connect_async(request).await.unwrap().0;
            let mut client = Self { ws, decoder: Decoder::new().unwrap(), waiting: Default::default() };
            let ServerMessage::Hello { wire: told, .. } = client.next().await else { panic!("no hello") };
            assert_eq!(told, Some(wire.unwrap_or_default()));
            client
        }

        async fn send(&mut self, request: ClientMessage) {
            self.ws.send(tungstenite::Message::Text(serde_json::to_string(&request).unwrap().into())).await.unwrap();
        }

        async fn next(&mut self) -> ServerMessage {
            while self.waiting.is_empty() {
                let frame = tokio::time::timeout(Duration::from_secs(10), self.ws.next()).await.expect("nothing came").unwrap().unwrap();
                let text = match frame {
                    tungstenite::Message::Binary(frame) => self.decoder.text(&frame).unwrap(),
                    frame => frame.into_text().unwrap().to_string(),
                };
                self.waiting.extend(text.lines().map(|m| serde_json::from_str::<ServerMessage>(m).unwrap()));
            }
            self.waiting.pop_front().unwrap()
        }

        async fn list(&mut self, since: Option<ListPoint>) -> ServerMessage {
            self.send(ClientMessage::ListThreads { id: 1, since, only: None }).await;
            self.next().await
        }
    }

    fn wire(pushes: Pushes) -> Option<Wire> {
        Some(Wire { pushes, ..Default::default() })
    }

    fn sorted<'a>(ids: impl Iterator<Item = &'a String>) -> Vec<&'a str> {
        let mut ids: Vec<&str> = ids.map(String::as_str).collect();
        ids.sort();
        ids
    }

    fn pin(host: &Host, id: &str) {
        host.svc.storage.lock().unwrap().set_pinned(id, true).unwrap();
        host.svc.push_threads();
    }

    #[tokio::test]
    async fn a_changed_thread_is_pushed_the_way_the_client_takes_it() {
        let host = host(&["t", "u"]).await;
        let mut changes = Client::connect(&host, wire(Pushes::Changes)).await;
        let mut not_asked_yet = Client::connect(&host, wire(Pushes::Changes)).await;
        let mut quiet = Client::connect(&host, wire(Pushes::None)).await;
        let mut older = Client::connect(&host, None).await;
        for client in [&mut changes, &mut quiet, &mut older] {
            let ServerMessage::Threads { reply_to: Some(1), threads, .. } = client.list(None).await else { panic!("not the list") };
            assert_eq!(sorted(threads.iter().map(|t| &t.id)), ["t", "u"]);
        }

        pin(&host, "t");
        let ServerMessage::ThreadsChanged { reply_to: None, threads, gone, .. } = changes.next().await else { panic!("not a change") };
        assert_eq!(threads.iter().map(|t| (t.id.as_str(), t.pinned)).collect::<Vec<_>>(), [("t", true)]);
        assert!(gone.is_empty());
        let ServerMessage::Threads { reply_to: None, threads, .. } = older.next().await else { panic!("not a list") };
        assert_eq!(threads.len(), 2);
        for client in [&mut not_asked_yet, &mut quiet] {
            client.send(ClientMessage::ListProjects { id: 2 }).await;
            assert!(matches!(client.next().await, ServerMessage::Projects { reply_to: Some(2), .. }), "a push it did not ask for");
        }

        host.svc.push_threads();
        for client in [&mut changes, &mut older] {
            client.send(ClientMessage::ListProjects { id: 2 }).await;
            assert!(matches!(client.next().await, ServerMessage::Projects { .. }), "a push though nothing changed");
        }
    }

    #[tokio::test]
    async fn what_a_thread_does_is_pushed_with_what_is_stored_of_it() {
        let host = host(&["t", "u"]).await;
        let mut client = Client::connect(&host, wire(Pushes::Changes)).await;
        client.list(None).await;
        let step = async |client: &mut Client, change: &dyn Fn(&Service)| {
            change(&host.svc);
            host.svc.push_threads();
            let ServerMessage::ThreadsChanged { threads, .. } = client.next().await else { panic!("not a change") };
            let [t] = &threads[..] else { panic!("not the one thread that changed: {threads:?}") };
            (t.id.clone(), t.running(), t.jobs, t.pinned)
        };
        let t = |running, jobs, pinned| ("t".to_owned(), running, jobs, pinned);
        assert_eq!(step(&mut client, &|svc| svc.live.begin_run("t")).await, t(true, 0, false));
        assert_eq!(step(&mut client, &|svc| svc.storage.lock().unwrap().set_pinned("t", true).unwrap()).await, t(true, 0, true));
        assert_eq!(step(&mut client, &|svc| svc.live.set_jobs("t", 2, 0)).await, t(true, 2, true));
        let settled = step(&mut client, &|svc| {
            svc.live.settle("t");
        });
        assert_eq!(settled.await, t(false, 2, true));
        client.send(ClientMessage::ListThreads { id: 2, since: None, only: Some("t".into()) }).await;
        let ServerMessage::Threads { reply_to: Some(2), threads, .. } = client.next().await else { panic!("not the thread") };
        assert_eq!(threads.iter().map(|t| (t.id.as_str(), t.jobs, t.pinned)).collect::<Vec<_>>(), [("t", 2, true)]);
    }

    #[tokio::test]
    async fn what_streams_goes_to_the_clients_that_show_the_thread() {
        let host = host(&["t", "u"]).await;
        let mut client = Client::connect(&host, wire(Pushes::Changes)).await;
        let mut older = Client::connect(&host, None).await;
        let event = |thread_id: &str, event: Event| host.svc.push(ServerMessage::Event { thread_id: thread_id.into(), event });
        let text = |delta: &str| Event::Text { index: 0, delta: delta.into() };
        let got = async |client: &mut Client| {
            event("t", Event::RunStart);
            let mut got = vec![];
            loop {
                match client.next().await {
                    ServerMessage::Event { event: Event::RunStart, .. } => return got,
                    ServerMessage::Event { thread_id, event: Event::Text { delta, .. } } => got.push(thread_id + ": " + &delta),
                    _ => {}
                }
            }
        };

        event("t", text("a"));
        assert!(got(&mut client).await.is_empty(), "no thread is open");
        assert_eq!(got(&mut older).await, ["t: a"]);

        for (id, thread) in [(1, "u"), (2, "t")] {
            client
                .send(ClientMessage::GetThread { id, thread_id: thread.into(), after: None, turns: false, sizes_of: vec![], piece: false })
                .await;
        }
        while !matches!(client.next().await, ServerMessage::Thread { reply_to: 2, .. }) {}
        event("t", text("a"));
        event("u", text("b"));
        event("t", text("c"));
        assert_eq!(got(&mut client).await.join("").replace("t: ", ""), "ac");

        client.send(ClientMessage::LeaveThread { id: 3 }).await;
        while !matches!(client.next().await, ServerMessage::Ok { reply_to: 3 }) {}
        event("t", text("a"));
        assert!(got(&mut client).await.is_empty(), "the thread was left");
    }

    #[tokio::test]
    async fn zstd_goes_both_ways() {
        let host = host(&["t"]).await;
        let mut client = Client::connect(&host, Some(Wire { pushes: Pushes::Changes, zstd: true, ..Default::default() })).await;
        let requests = [ClientMessage::ListProjects { id: 1 }, ClientMessage::ListThreads { id: 2, since: None, only: None }];
        let text = requests.each_ref().map(|r| serde_json::to_string(r).unwrap()).join("\n");
        client.ws.send(tungstenite::Message::Binary(Encoder::new().unwrap().frame(&text).unwrap().into())).await.unwrap();
        for _ in requests {
            match client.next().await {
                ServerMessage::Projects { reply_to: Some(1), projects } => assert_eq!(projects[0].path, "/p"),
                ServerMessage::Threads { reply_to: Some(2), threads, .. } => assert_eq!(threads[0].id, "t"),
                other => panic!("{other:?}"),
            }
        }
        pin(&host, "t");
        assert!(matches!(client.next().await, ServerMessage::ThreadsChanged { .. }));
    }

    #[tokio::test]
    async fn a_list_keeps_its_place_among_the_other_pushes() {
        let host = host(&["t"]).await;
        let mut client = Client::connect(&host, wire(Pushes::Changes)).await;
        client.list(None).await;
        for pushed in 0..20 {
            host.svc.push(ServerMessage::Focus { thread_id: format!("before {pushed}") });
            host.svc.storage.lock().unwrap().set_name("t", &format!("name {pushed}")).unwrap();
            host.svc.push_threads();
        }
        for pushed in 0..20 {
            let ServerMessage::Focus { thread_id } = client.next().await else { panic!("the list came first") };
            assert_eq!(thread_id, format!("before {pushed}"));
            let ServerMessage::ThreadsChanged { threads, .. } = client.next().await else { panic!("a list was left out") };
            assert_eq!(threads[0].name, Some(format!("name {pushed}")));
        }
    }

    #[tokio::test]
    async fn a_client_that_missed_pushes_still_gets_every_change() {
        let host = host(&["busy", "changed once"]).await;
        let mut client = Client::connect(&host, wire(Pushes::Changes)).await;
        client.list(None).await;
        pin(&host, "changed once");
        let more_than_the_channel_holds = 1100;
        for n in 0..more_than_the_channel_holds {
            host.svc.storage.lock().unwrap().set_name("busy", &format!("name {n}")).unwrap();
            host.svc.push_threads();
        }
        loop {
            let ServerMessage::ThreadsChanged { threads, .. } = client.next().await else { panic!("not a change") };
            if threads.iter().any(|t| t.id == "changed once" && t.pinned) {
                return;
            }
        }
    }

    async fn told_of_a_failed_run_after_a_reply(asks: Option<&str>) -> Notice {
        let host = host(&["root"]).await;
        let answered = json!({
            "type": "assistant", "content": [{"type": "text", "text": "The tests run, I will look at them."}],
            "model": "m", "provider": "anthropic", "api": "anthropic", "effort": null, "usage": {}, "stop": "end", "error": null,
            "duration_ms": 1,
        });
        {
            let storage = host.svc.storage.lock().unwrap();
            storage.create_thread("kid", "p", host._dirs.path().to_str().unwrap(), Some("root"), Some("Review"), 1).unwrap();
            for id in ["root", "kid"] {
                storage.set_model(id, Some("m"), None).unwrap();
            }
            let entry = Entry { seq: 0, id: "a".into(), parent_id: None, at: 1, body: serde_json::from_value(answered).unwrap() };
            storage.append_entry("kid", entry, 1).unwrap();
            if let Some(question) = asks {
                let ask = serde_json::from_value(json!({"id": "q", "questions": [{"text": question}]})).unwrap();
                storage.add_ask("kid", &ask, 1).unwrap();
            }
        }
        host.svc.notify_thread("kid", Notice::Info { text: "the tests ended".into() }, Notify::Asap).await.unwrap();
        let told = async {
            loop {
                let entries = host.svc.storage.lock().unwrap().get_thread("root").unwrap().unwrap();
                let notice = entries.into_iter().find_map(|e| if let Body::Notice(notice) = e.body { Some(notice) } else { None });
                if let Some(notice) = notice {
                    return notice;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), told).await.expect("the parent was told nothing")
    }

    #[tokio::test]
    async fn a_parent_is_told_why_its_sub_agent_failed() {
        let Notice::Child { text, asking, failed, .. } = told_of_a_failed_run_after_a_reply(None).await else { panic!("not of its child") };
        assert!(failed && !asking && text.contains("No model proxy is set up"), "{text}");

        let told = told_of_a_failed_run_after_a_reply(Some("Which db?")).await;
        let Notice::Child { text, asking, .. } = told else { panic!("not of its child") };
        assert!(asking && text.contains("Which db?") && text.contains("No model proxy is set up"), "{text}");
    }

    #[tokio::test]
    async fn images_come_with_their_sizes() {
        use dirigent_protocol::transcript::{Block, Body, Entry};
        let host = host(&["t"]).await;
        let mut png = Vec::new();
        image::RgbImage::new(7, 5).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let [sized, broken] = [&png[..], b"no png"].map(|b| host.svc.storage.lock().unwrap().put_blob("image/png", b).unwrap());
        let image = |blob: &str| Block::image("image/png", blob);
        let body = Body::User { content: vec![image(&sized), image(&broken), image("never kept")] };
        let entry = Entry { seq: 0, id: "e".into(), parent_id: None, at: 1, body };
        let mut client = Client::connect(&host, wire(Pushes::Changes)).await;
        let sizes: dirigent_protocol::ImageSizes = [(sized.clone(), [7, 5])].into();

        host.svc.on_out("t", dirigent_agent::Out::Entry(entry));
        let ServerMessage::Entry { sizes: pushed, .. } = client.next().await else { panic!("not the entry") };
        assert_eq!(pushed, sizes);
        let held = Some(dirigent_protocol::EntryRef { seq: 0, id: "e".into() });
        for (after, sizes_of) in [(None, vec![]), (held, vec![sized, broken])] {
            client.send(ClientMessage::GetThread { id: 1, thread_id: "t".into(), after, turns: false, sizes_of, piece: false }).await;
            loop {
                if let ServerMessage::Thread { sizes: replied, .. } = client.next().await {
                    assert_eq!(replied, sizes);
                    break;
                }
            }
        }
    }

    #[tokio::test]
    async fn a_thread_comes_in_pieces_and_stays_unopened() {
        use dirigent_protocol::EntryRef;
        use dirigent_protocol::transcript::{Block, Body, Entry};
        let host = host(&["t", "open"]).await;
        let long = "long ".repeat(8 << 10);
        for n in 0..12 {
            let body = Body::User { content: vec![Block::text(long.clone())] };
            let entry = Entry { seq: 0, id: format!("e{n}"), parent_id: None, at: 1, body };
            host.svc.storage.lock().unwrap().append_entry("t", entry, 1).unwrap();
        }
        let mut client = Client::connect(&host, wire(Pushes::Changes)).await;
        let mut get = async |thread_id: &str, after: Option<EntryRef>, piece| {
            let request = ClientMessage::GetThread { id: 1, thread_id: thread_id.into(), after, turns: false, sizes_of: vec![], piece };
            client.send(request).await;
            let ServerMessage::Thread { entries, after, .. } = client.next().await else { panic!("not the thread") };
            (entries, after)
        };
        get("open", None, false).await;

        let mut held: Vec<Entry> = vec![];
        while held.len() < 12 {
            let last = held.last().map(|e| EntryRef { seq: e.seq, id: e.id.clone() });
            let (piece, after) = get("t", last, true).await;
            assert!((1..12).contains(&piece.len()), "{} entries", piece.len());
            assert_eq!(after, held.last().map(|e| e.seq));
            held.extend(piece);
        }
        assert_eq!(held.iter().map(|e| e.seq).collect::<Vec<_>>(), (0..12).collect::<Vec<_>>());
        let another = Some(EntryRef { seq: 3, id: "another".into() });
        let (from_the_start, after) = get("t", another, true).await;
        assert_eq!((from_the_start[0].seq, after), (0, None));

        for (thread_id, delta) in [("t", "a"), ("open", "b")] {
            let event = Event::Text { index: 0, delta: delta.into() };
            host.svc.push(ServerMessage::Event { thread_id: thread_id.into(), event });
        }
        let ServerMessage::Event { thread_id, .. } = client.next().await else { panic!("not what streams") };
        assert_eq!(thread_id, "open");
    }

    #[tokio::test]
    async fn a_client_that_comes_back_gets_what_it_missed() {
        let host = host(&["same", "pinned", "deleted"]).await;
        let mut client = Client::connect(&host, wire(Pushes::Changes)).await;
        let ServerMessage::Threads { at: Some(at), .. } = client.list(None).await else { panic!("not the list") };
        drop(client);
        pin(&host, "pinned");
        host.svc.delete_thread("deleted").unwrap();

        let mut client = Client::connect(&host, wire(Pushes::Changes)).await;
        let ServerMessage::ThreadsChanged { reply_to: Some(1), threads, gone, at: now, .. } = client.list(Some(at)).await else {
            panic!("not the changes")
        };
        assert_eq!(threads.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["pinned"]);
        assert_eq!(gone, ["deleted"]);

        let before_a_restart = ListPoint { list: "another".into(), rev: now.rev };
        let ServerMessage::Threads { threads, .. } = client.list(Some(before_a_restart)).await else { panic!("not the whole list") };
        assert_eq!(sorted(threads.iter().map(|t| &t.id)), ["pinned", "same"]);
    }

    async fn upload(host: &Host, name: &str, chunks: &[&[u8]], end: bool) -> Vec<upload::Reply> {
        let mut ws = tokio_tungstenite::connect_async(format!("{}?{}", host.url, upload::QUERY)).await.unwrap().0;
        let text = |request| tungstenite::Message::Text(serde_json::to_string(&request).unwrap().into());
        ws.send(text(upload::Request::Start { name: name.into() })).await.unwrap();
        for chunk in chunks {
            ws.send(tungstenite::Message::Binary(chunk.to_vec().into())).await.unwrap();
        }
        if end {
            ws.send(text(upload::Request::End)).await.unwrap();
        } else {
            ws.send(tungstenite::Message::Close(None)).await.unwrap();
        }
        let mut replies = vec![];
        while let Some(Ok(tungstenite::Message::Text(reply))) = ws.next().await {
            replies.push(serde_json::from_str(&reply).unwrap());
            if !matches!(replies.last(), Some(upload::Reply::Received(_))) {
                break;
            }
        }
        replies
    }

    #[tokio::test]
    async fn an_upload_is_saved_whole_under_its_name_in_a_directory_of_its_own() {
        let host = host(&[]).await;
        let attachments = host.svc.agent.dirs.data.join("attachments");
        let mut paths = vec![];
        for _ in 0..2 {
            let replies = upload(&host, "my notes.txt", &[b"he", b"llo"], true).await;
            let [upload::Reply::Received(2), upload::Reply::Received(5), upload::Reply::Saved(path)] = &replies[..] else {
                panic!("{replies:?}")
            };
            let path = std::path::PathBuf::from(path);
            assert_eq!(path.parent().unwrap().parent().unwrap(), attachments);
            assert_eq!((path.ends_with("my notes.txt"), std::fs::read(&path).unwrap()), (true, b"hello".to_vec()));
            paths.push(path);
        }
        assert_ne!(paths[0], paths[1]);

        assert!(!upload(&host, "cut.txt", &[b"off"], false).await.iter().any(|reply| matches!(reply, upload::Reply::Saved(_))));
        tokio::time::timeout(Duration::from_secs(5), async {
            while std::fs::read_dir(&attachments).unwrap().count() > 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a cut off upload left something");

        std::fs::create_dir(attachments.join("x.part")).unwrap();
        crate::upload::remove_parts_of_a_crash(&attachments);
        assert_eq!(std::fs::read_dir(&attachments).unwrap().count(), 2);
    }
}
