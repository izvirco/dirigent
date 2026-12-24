use crate::Service;
use crate::auth::Gate;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use dirigent_protocol::wire::{self, Pushes, Wire};
use dirigent_protocol::{ClientMessage, ListPoint, MAX_MESSAGE, ServerMessage};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};

const PORT_RETRY: Duration = Duration::from_secs(5);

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

fn tune(tcp: &mut TcpStream) {
    if let Err(e) = tcp.set_nodelay(true) {
        warn!("set TCP_NODELAY: {e}");
    }
    #[cfg(target_os = "linux")]
    if let Err(e) = socket2::SockRef::from(&*tcp).set_tcp_notsent_lowat(NOTSENT_LOWAT) {
        warn!("set TCP_NOTSENT_LOWAT: {e}");
    }
}

#[derive(Clone)]
pub struct Conn {
    pub id: u64,
    pub out: mpsc::UnboundedSender<ServerMessage>,
    pub reading: Arc<std::sync::Mutex<Option<crate::screen::Reading>>>,
}

async fn upgrade(
    ws: WebSocketUpgrade,
    State(Listener { svc, gate }): State<Listener>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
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

async fn connection(socket: WebSocket, svc: Arc<Service>, wire: Wire, peer: SocketAddr) {
    debug!(%peer, "client connected");
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out, mut out_rx) = mpsc::unbounded_channel::<ServerMessage>();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let conn = Conn { id: NEXT.fetch_add(1, Ordering::Relaxed), out: out.clone(), reading: Default::default() };
    let (blobs, mut blobs_rx) = mpsc::unbounded_channel::<ServerMessage>();
    let (screens, mut screens_rx) = mpsc::unbounded_channel::<ServerMessage>();
    let (asked, mut asked_rx) = mpsc::unbounded_channel::<(u64, Option<ListPoint>)>();
    let mut push_rx = svc.push.subscribe();
    let sent = (wire.pushes == Pushes::Lists).then(|| svc.listing.lock().unwrap().at().rev);
    let mut lists = Lists { svc: svc.clone(), pushes: wire.pushes, sent };
    let pushes = wire.pushes != Pushes::None;

    let _ = out.send(ServerMessage::Hello {
        host_name: svc.host_name.clone(),
        version: dirigent_protocol::release::VERSION.into(),
        service_id: svc.service_id.clone(),
        protocol: dirigent_protocol::PROTOCOL,
    });

    let writer = tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                biased;
                Some((id, since)) = asked_rx.recv() => lists.reply(id, since).into(),
                Some(m) = out_rx.recv() => m.into(),
                p = push_rx.recv(), if pushes => match p {
                    Ok(m) => match lists.in_step(m) {
                        Some(m) => m,
                        None => continue,
                    },
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!(%peer, "client lagged, dropped {n} pushes");
                        match lists.catch_up() {
                            Some(m) => m,
                            None => continue,
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                Some(m) = screens_rx.recv() => m.into(),
                Some(m) = blobs_rx.recv() => m.into(),
                else => break,
            };
            let text = serde_json::to_string(&*msg).unwrap();
            if ws_tx.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });

    let mut error = None;
    while let Some(msg) = ws_rx.next().await {
        let msg = match msg {
            Ok(msg) => msg,
            Err(e) => {
                error = Some(e);
                break;
            }
        };
        let text = match msg {
            Message::Text(text) => text,
            Message::Close(_) => break,
            _ => continue,
        };
        match serde_json::from_str::<ClientMessage>(&text) {
            Ok(ClientMessage::ListThreads { id, since }) => drop(asked.send((id, since))),
            Ok(req) => {
                let (svc, conn, blobs, screens) = (svc.clone(), conn.clone(), blobs.clone(), screens.clone());
                tokio::spawn(async move {
                    let reply = svc.handle(req, &conn).await;
                    let queue = match reply {
                        ServerMessage::Blob { .. } => &blobs,
                        ServerMessage::Screen { .. } => &screens,
                        _ => &conn.out,
                    };
                    let _ = queue.send(reply);
                });
            }
            Err(e) => {
                warn!(%peer, "bad request: {e}");
                let reply_to = serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|v| v.get("id")?.as_u64());
                let _ = out.send(ServerMessage::Error { reply_to, message: format!("bad request: {e}") });
            }
        }
    }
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
    use crate::storage::Storage;
    use tokio_tungstenite::tungstenite;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    struct Host {
        svc: Arc<Service>,
        url: String,
        _dirs: tempfile::TempDir,
    }

    async fn host(threads: &[&str]) -> Host {
        let dirs = tempfile::tempdir().unwrap();
        let storage = Storage::in_memory().unwrap();
        storage.get_or_add_project("p", "/p", None, 1).unwrap();
        for id in threads {
            storage.create_thread(id, "p", "/p", None, Some(id), 1).unwrap();
        }
        let agent_dirs = crate::AgentDirs { config: dirs.path().join("config"), data: dirs.path().join("data") };
        let svc = Service::new(agent_dirs, storage).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        tokio::spawn(serve(svc.clone(), vec![(listener, None)]));
        Host { svc, url, _dirs: dirs }
    }

    struct Client(tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>);

    impl Client {
        async fn connect(host: &Host, wire: Option<Wire>) -> Self {
            let mut request = host.url.as_str().into_client_request().unwrap();
            if let Some(wire) = wire {
                request.headers_mut().insert(wire::HEADER, wire.header().parse().unwrap());
            }
            let mut client = Self(tokio_tungstenite::connect_async(request).await.unwrap().0);
            assert!(matches!(client.next().await, ServerMessage::Hello { .. }));
            client
        }

        async fn send(&mut self, request: ClientMessage) {
            self.0.send(tungstenite::Message::Text(serde_json::to_string(&request).unwrap().into())).await.unwrap();
        }

        async fn next(&mut self) -> ServerMessage {
            let message = tokio::time::timeout(Duration::from_secs(10), self.0.next()).await.expect("nothing came").unwrap().unwrap();
            serde_json::from_str(message.to_text().unwrap()).unwrap()
        }

        async fn list(&mut self, since: Option<ListPoint>) -> ServerMessage {
            self.send(ClientMessage::ListThreads { id: 1, since }).await;
            self.next().await
        }
    }

    fn wire(pushes: Pushes) -> Option<Wire> {
        Some(Wire { pushes })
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
}
