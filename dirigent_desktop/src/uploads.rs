use crate::app::Dirigent;
use crate::attachments::{Attachment, Saved};
use crate::hosts::Host;
use crate::island::Part;
use crate::net::{self, Link};
use anyhow::{Result, bail};
use dirigent_protocol::upload::{QUERY, Reply, Request};
use futures::{SinkExt, StreamExt};
use gpui::{Context, Task};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedSender;
use tokio_tungstenite::tungstenite::Message;
use tracing::warn;
use uuid::Uuid;

const CHUNK: usize = 16 << 10;
const LEAST_IN_FLIGHT: f64 = 2. * CHUNK as f64;
const QUEUED: Duration = Duration::from_millis(100);
const STALLED: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
const RETRY: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 3000 });
const SHOWN_EVERY: Duration = Duration::from_millis(100);

pub enum Source {
    Image(Arc<gpui::Image>),
    File(PathBuf),
}

pub enum Progress {
    Sent(f32),
    Done(Result<String>),
}

pub struct Upload {
    host: String,
    name: String,
    state: State,
    _followed: Task<()>,
}

enum State {
    Sending(f32),
    Saved(Saved),
    Failed,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Shown {
    Uploaded,
    Uploading(f32),
    Failed,
}

pub struct HeldSend {
    text: String,
    queued: bool,
}

struct Pace {
    sent: u64,
    received: u64,
    in_flight: VecDeque<InFlight>,
    fastest: Duration,
    window: f64,
}

struct InFlight {
    at: Instant,
    up_to: u64,
    received_before: u64,
}

impl Pace {
    fn new() -> Self {
        Self { sent: 0, received: 0, in_flight: VecDeque::new(), fastest: Duration::MAX, window: LEAST_IN_FLIGHT }
    }

    fn has_room(&self) -> bool {
        ((self.sent - self.received) as f64) < self.window
    }

    fn sent(&mut self, bytes: usize, at: Instant) {
        self.sent += bytes as u64;
        self.in_flight.push_back(InFlight { at, up_to: self.sent, received_before: self.received });
    }

    fn received(&mut self, up_to: u64, now: Instant) {
        self.received = up_to;
        let mut last = None;
        while self.in_flight.front().is_some_and(|f| f.up_to <= up_to) {
            last = self.in_flight.pop_front();
        }
        let Some(InFlight { at, received_before, .. }) = last else { return };
        let took = now - at;
        self.fastest = self.fastest.min(took);
        let per_second = (up_to - received_before) as f64 / took.as_secs_f64().max(1e-6);
        self.window = (per_second * (self.fastest + QUEUED).as_secs_f64()).max(LEAST_IN_FLIGHT);
    }
}

async fn send(host: &Host, name: &str, source: &Source, sent: impl Fn(f32)) -> Result<Option<String>> {
    let (mut from, size): (Box<dyn AsyncRead + Send + Unpin>, u64) = match source {
        Source::Image(image) => (Box::new(std::io::Cursor::new(image.bytes.clone())), image.bytes.len() as u64),
        Source::File(path) => {
            let file = tokio::fs::File::open(path).await?;
            let size = file.metadata().await?.len();
            (Box::new(file), size)
        }
    };
    let link = net::open(host, Some(QUERY)).await;
    let Ok(Link { mut ws, .. }) = link.inspect_err(|e| warn!(file = %name, "upload: {e:#}")) else { return Ok(None) };
    let text = |request: Request| anyhow::Ok(Message::Text(serde_json::to_string(&request)?.into()));
    let mut frame = Some(text(Request::Start { name: name.to_owned() })?);
    let (mut pace, mut chunk, mut ended) = (Pace::new(), vec![0; CHUNK], false);
    loop {
        if let Some(frame) = frame.take()
            && ws.send(frame).await.is_err()
        {
            return Ok(None);
        }
        tokio::select! {
            reply = tokio::time::timeout(STALLED, ws.next()), if ended || !pace.in_flight.is_empty() => {
                let Ok(Some(Ok(reply))) = reply else { return Ok(None) };
                let Message::Text(reply) = reply else { continue };
                match serde_json::from_str(&reply)? {
                    Reply::Received(bytes) => {
                        pace.received(bytes, Instant::now());
                        sent((bytes as f32 / size.max(1) as f32).min(1.));
                    }
                    Reply::Saved(path) => return Ok(Some(path)),
                    Reply::Failed(why) => bail!("{why}"),
                }
            }
            read = from.read(&mut chunk), if !ended && pace.has_room() => {
                let n = read?;
                ended = n == 0;
                if !ended {
                    pace.sent(n, Instant::now());
                }
                frame = Some(if ended { text(Request::End)? } else { Message::Binary(chunk[..n].to_vec().into()) });
            }
        }
    }
}

pub async fn run(host: Host, name: String, source: Source, slots: Arc<Semaphore>, tx: UnboundedSender<Progress>) {
    let shown = Mutex::new(Instant::now());
    let sent = |fraction| {
        let mut shown = shown.lock().unwrap();
        if shown.elapsed() >= SHOWN_EVERY {
            *shown = Instant::now();
            let _ = tx.send(Progress::Sent(fraction));
        }
    };
    let upload = async {
        loop {
            let slot = slots.acquire().await?;
            if let Some(path) = send(&host, &name, &source, &sent).await? {
                return Ok(path);
            }
            drop(slot);
            tokio::time::sleep(RETRY).await;
        }
    };
    let removed = tx.closed();
    tokio::select! {
        () = removed => {}
        done = upload => drop(tx.send(Progress::Done(done))),
    }
}

impl Dirigent {
    fn takes_uploads(&self, host: &str) -> bool {
        self.host(host).is_some_and(|h| h.uploads)
    }

    pub fn set_attachments(&mut self, attachments: Vec<Attachment>) {
        self.attachments = attachments;
        self.held_send = None;
        self.take_saved();
    }

    pub fn drop_attachments(&mut self) {
        for a in self.attachments.drain(..) {
            self.uploads.remove(&a.id);
        }
    }

    fn take_saved(&mut self) -> bool {
        let mut any = false;
        for a in &mut self.attachments {
            if let Some(Upload { state: State::Saved(saved), .. }) = self.uploads.get(&a.id) {
                a.saved = Some(saved.clone());
                self.uploads.remove(&a.id);
                any = true;
            }
        }
        any
    }

    pub fn sync_uploads(&mut self, cx: &mut Context<Self>) {
        if self.attachments.is_empty() {
            return;
        }
        let wanted = self.attachments(cx);
        for a in &self.attachments {
            if !wanted.iter().any(|w| w.id == a.id) {
                self.uploads.remove(&a.id);
            }
        }
        let Some(host) = self.composer_host().map(str::to_owned) else { return };
        if !self.connected(&host) || !self.takes_uploads(&host) {
            return;
        }
        let missing = wanted.iter().filter(|a| a.path_on(&host).is_none());
        let to_start = missing.filter(|a| self.uploads.get(&a.id).is_none_or(|u| u.host != host));
        let to_start: Vec<_> = to_start.filter_map(|a| Some((a.id, a.name(), a.source()?))).collect();
        for (id, name, source) in to_start {
            let Some(mut progress) = self.net.upload(&host, name.clone(), source) else { return };
            let followed = cx.spawn(async move |this, cx| {
                while let Some(progress) = progress.recv().await {
                    this.update(cx, |this, cx| this.on_upload(id, progress, cx)).ok();
                }
            });
            self.uploads.insert(id, Upload { host: host.clone(), name, state: State::Sending(0.), _followed: followed });
        }
        self.resume_send(cx);
    }

    fn on_upload(&mut self, id: Uuid, progress: Progress, cx: &mut Context<Self>) {
        let Some(upload) = self.uploads.get_mut(&id) else { return };
        match progress {
            Progress::Sent(fraction) => upload.state = State::Sending(fraction),
            Progress::Done(Ok(path)) => {
                upload.state = State::Saved(Saved { host: upload.host.clone(), path });
                if self.take_saved() {
                    self.save_draft(cx);
                    self.resume_send(cx);
                }
            }
            Progress::Done(Err(e)) => {
                upload.state = State::Failed;
                let name = upload.name.clone();
                let in_composer = self.attachments.iter().any(|a| a.id == id);
                self.held_send.take_if(|_| in_composer);
                self.toast(format!("Couldn't upload {name}: {e:#}"), cx);
            }
        }
        self.redraw(Part::Pane, cx);
    }

    pub fn host_takes_uploads(&mut self, host: &str, takes: bool, cx: &mut Context<Self>) {
        if let Some(h) = self.host_mut(host) {
            h.uploads = takes;
        }
        self.sync_uploads(cx);
    }

    pub fn host_removed(&mut self, host: &str) {
        self.uploads.retain(|_, u| u.host != host);
    }

    pub fn upload_shown(&self, a: &Attachment) -> Shown {
        let Some(host) = self.composer_host().filter(|host| a.path_on(host).is_none()) else { return Shown::Uploaded };
        match self.uploads.get(&a.id).filter(|u| u.host == host).map(|u| &u.state) {
            Some(State::Sending(fraction)) => Shown::Uploading(*fraction),
            Some(State::Saved(_)) => Shown::Uploaded,
            Some(State::Failed) => Shown::Failed,
            None if !self.connected(host) || self.takes_uploads(host) => Shown::Uploading(0.),
            None if a.is_file() => Shown::Failed,
            None => Shown::Uploaded,
        }
    }

    pub fn tell_if_files_are_refused(&mut self, cx: &mut Context<Self>) {
        let refuses = |host: &&str| self.connected(host) && !self.takes_uploads(host);
        if let Some(host) = self.composer_host().filter(refuses).map(str::to_owned) {
            self.toast(format!("{} runs an older Dirigent, which takes no files: update it", self.host_name(&host)), cx);
        }
    }

    pub fn uploaded_or_held(&mut self, host: &str, attachments: &[Attachment], queued: bool, cx: &mut Context<Self>) -> bool {
        self.held_send = None;
        let missing: Vec<_> = attachments.iter().filter(|a| a.path_on(host).is_none()).collect();
        if !self.takes_uploads(host) {
            let any_file = missing.iter().any(|a| a.is_file());
            if any_file {
                self.tell_if_files_are_refused(cx);
            }
            return !any_file;
        }
        let Some(first) = missing.first() else { return true };
        self.toast(format!("Sends once {} is uploaded", first.name()), cx);
        for a in &missing {
            if self.uploads.get(&a.id).is_some_and(|u| matches!(u.state, State::Failed)) {
                self.uploads.remove(&a.id);
            }
        }
        self.held_send = Some(HeldSend { text: self.composer.read(cx).text().to_owned(), queued });
        self.sync_uploads(cx);
        false
    }

    pub fn hold_changed_text(&mut self, before: &str, cx: &Context<Self>) {
        if let Some(held) = self.held_send.as_mut().filter(|held| held.text == before) {
            held.text = self.composer.read(cx).text().to_owned();
        }
    }

    fn resume_send(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.composer_host().filter(|host| self.connected(host)) else { return };
        if self.attachments(cx).iter().any(|a| a.path_on(host).is_none()) {
            return;
        }
        let text = self.composer.read(cx).text();
        let Some(HeldSend { queued, .. }) = self.held_send.take().filter(|held| held.text == text) else { return };
        let (window, this) = (self.window, cx.entity());
        cx.defer(move |cx| {
            window.update(cx, |_, window, cx| this.update(cx, |this, cx| this.send(queued, window, cx))).ok();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::WebSocketStream;

    type Served = WebSocketStream<TcpStream>;

    async fn listen() -> (TcpListener, Host) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = Host::new(format!("ws://{}/ws", listener.local_addr().unwrap()));
        (listener, host)
    }

    async fn served(listener: &TcpListener) -> Served {
        tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap()
    }

    fn json(reply: &Reply) -> Message {
        Message::Text(serde_json::to_string(reply).unwrap().into())
    }

    async fn receive(mut ws: Served) -> (String, Vec<u8>, Served) {
        let (mut name, mut got) = (String::new(), vec![]);
        loop {
            match ws.next().await.unwrap().unwrap() {
                Message::Text(text) => match serde_json::from_str(&text).unwrap() {
                    Request::Start { name: started } => name = started,
                    Request::End => return (name, got, ws),
                },
                Message::Binary(chunk) => {
                    got.extend_from_slice(&chunk);
                    ws.send(json(&Reply::Received(got.len() as u64))).await.unwrap();
                }
                _ => {}
            }
        }
    }

    fn picked(bytes: &[u8]) -> (PathBuf, Source) {
        let path = std::env::temp_dir().join(format!("dirigent-upload-{}", Uuid::new_v4()));
        std::fs::write(&path, bytes).unwrap();
        (path.clone(), Source::File(path))
    }

    async fn upload(to: Host, source: Source) -> (tokio::task::JoinHandle<()>, tokio::sync::mpsc::UnboundedReceiver<Progress>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (tokio::spawn(run(to, "a.bin".into(), source, Arc::new(Semaphore::new(1)), tx)), rx)
    }

    async fn done(mut progress: tokio::sync::mpsc::UnboundedReceiver<Progress>) -> Result<String> {
        loop {
            if let Progress::Done(done) = progress.recv().await.expect("the upload just ended") {
                return done;
            }
        }
    }

    #[tokio::test]
    async fn a_file_goes_up_in_pieces_again_if_the_connection_is_lost_or_stalls() {
        let bytes: Vec<u8> = (0..CHUNK * 9 + 9).map(|i| i as u8).collect();
        let (path, source) = picked(&bytes);
        let (listener, host) = listen().await;
        let (_running, progress) = upload(host, source).await;
        drop(listener.accept().await.unwrap());
        drop(served(&listener).await);
        let _stalled = served(&listener).await;
        let (name, got, mut ws) = receive(served(&listener).await).await;
        assert!(name == "a.bin" && got == bytes);
        ws.send(json(&Reply::Saved("/d/a.bin".into()))).await.unwrap();
        assert_eq!(done(progress).await.unwrap(), "/d/a.bin");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn an_upload_that_can_not_work_says_why() {
        let (path, source) = picked(&[0; CHUNK * 100]);
        let (listener, host) = listen().await;
        let (_running, progress) = upload(host.clone(), source).await;
        let mut ws = served(&listener).await;
        ws.send(json(&Reply::Failed("the disk is full".into()))).await.unwrap();
        assert_eq!(done(progress).await.unwrap_err().to_string(), "the disk is full");
        std::fs::remove_file(&path).unwrap();
        let (_running, progress) = upload(host, Source::File(path)).await;
        assert!(done(progress).await.is_err());
    }

    #[tokio::test]
    async fn a_removed_file_stops_uploading() {
        let (path, source) = picked(&[0; CHUNK]);
        let (listener, host) = listen().await;
        let (running, progress) = upload(host, source).await;
        let mut ws = served(&listener).await;
        assert!(matches!(ws.next().await, Some(Ok(Message::Text(_)))));
        drop(progress);
        running.await.unwrap();
        while let Some(Ok(_)) = ws.next().await {}
        std::fs::remove_file(path).unwrap();
    }

    fn over_a_link(bytes_per_s: f64, round_trip: Duration, bytes: u64) -> (Duration, Duration) {
        let start = Instant::now();
        let (mut now, mut link_is_free) = (start, start);
        let (mut pace, mut replies, mut longest_queue) = (Pace::new(), VecDeque::new(), Duration::ZERO);
        while pace.received < bytes {
            if pace.has_room() && pace.sent < bytes {
                pace.sent(CHUNK, now);
                longest_queue = longest_queue.max(link_is_free.saturating_duration_since(now));
                link_is_free = link_is_free.max(now) + Duration::from_secs_f64(CHUNK as f64 / bytes_per_s);
                replies.push_back((link_is_free + round_trip, pace.sent));
                continue;
            }
            let (at, up_to) = replies.pop_front().unwrap();
            now = at;
            pace.received(up_to, now);
        }
        (now - start, longest_queue)
    }

    #[test]
    fn an_upload_fills_the_link_and_queues_little_on_it() {
        for (bytes_per_s, round_trip_ms) in [(125e3, 20), (1.25e6, 20), (1.25e6, 200), (12.5e6, 50), (125e6, 1)] {
            let bytes = (bytes_per_s * 20.) as u64;
            let (took, longest_queue) = over_a_link(bytes_per_s, Duration::from_millis(round_trip_ms), bytes);
            let link = format!("{bytes_per_s} B/s, {round_trip_ms} ms: took {took:?}, queued {longest_queue:?}");
            assert!(took < Duration::from_secs(23), "{link}");
            assert!(longest_queue < Duration::from_millis(300), "{link}");
        }
    }
}
