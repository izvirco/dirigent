use crate::app::{Dirigent, Pane};
use crate::cache::{Cache, History, Reader};
use crate::view::Timeline;
use dirigent_protocol::ImageSizes;
use dirigent_protocol::transcript::{self, Entry};
use gpui::{App, AppContext, Context, MouseDownEvent, Task, Window};
use std::path::PathBuf;
use std::time::Duration;

pub const ENTRIES_AT_ONCE: usize = 300;

const MOST_ENTRIES_KEPT: usize = 20_000;

const REST: Duration = Duration::from_millis(40);

#[derive(Default)]
pub struct Transcript {
    pub entries: Vec<Entry>,
    pub timeline: Timeline,
}

impl From<Vec<Entry>> for Transcript {
    fn from(entries: Vec<Entry>) -> Self {
        let timeline = timeline_of(&entries);
        Self { entries, timeline }
    }
}

impl Transcript {
    fn extend(&mut self, after: Option<u64>, mut sent: Vec<Entry>) -> bool {
        let Some(known) = known_already(&self.entries, after, &sent).filter(|known| sent.len() - known <= ENTRIES_AT_ONCE) else {
            return false;
        };
        let new = sent.split_off(known);
        let mut last = self.entries.last().map(|e| &e.id);
        for entry in &new {
            if entry.parent_id.as_ref() != last {
                return false;
            }
            last = Some(&entry.id);
        }
        for entry in &new {
            self.timeline.push(entry);
        }
        self.entries.extend(new);
        true
    }
}

pub fn timeline_of(entries: &[Entry]) -> Timeline {
    let branch = entries.last().map(|last| transcript::branch(entries, &last.id)).unwrap_or_default();
    Timeline::from_entries(branch)
}

pub fn known_already(held: &[Entry], after: Option<u64>, sent: &[Entry]) -> Option<usize> {
    let last = held.last().map(|e| e.seq);
    if after > last {
        return None;
    }
    let held = &held[held.partition_point(|e| Some(e.seq) <= after)..];
    let known = sent.partition_point(|e| Some(e.seq) <= last);
    held.starts_with(&sent[..known]).then_some(known)
}

#[derive(Default)]
struct Shelf(Vec<Shelved>);

struct Shelved {
    host: String,
    id: String,
    transcript: Transcript,
}

impl Shelf {
    fn position(&self, host: &str, id: &str) -> Option<usize> {
        self.0.iter().position(|s| s.host == host && s.id == id)
    }

    fn take(&mut self, host: &str, id: &str) -> Option<Transcript> {
        self.position(host, id).map(|i| self.0.remove(i).transcript)
    }

    fn put(&mut self, host: &str, id: &str, transcript: Transcript) -> Vec<Transcript> {
        let mut out: Vec<_> = self.take(host, id).into_iter().collect();
        self.0.push(Shelved { host: host.to_owned(), id: id.to_owned(), transcript });
        out.extend(self.make_room());
        out
    }

    fn make_room(&mut self) -> Vec<Transcript> {
        let mut out = vec![];
        let mut entries: usize = self.0.iter().map(|s| s.transcript.entries.len()).sum();
        while entries > MOST_ENTRIES_KEPT && self.0.len() > 1 {
            let oldest = self.0.remove(0).transcript;
            entries -= oldest.entries.len();
            out.push(oldest);
        }
        out
    }
}

pub struct State {
    reader: Reader,
    path: PathBuf,
    shelf: Shelf,
    ahead: Option<Ahead>,
    pointed_at: Option<Pending>,
}

struct Pending {
    host: String,
    id: String,
    task: Task<()>,
}

struct Ahead {
    load: Pending,
    outdated: bool,
}

impl Pending {
    fn is_for(&self, host: &str, id: &str) -> bool {
        self.host == host && self.id == id
    }
}

pub struct Loading {
    _load: Task<()>,
    pub then_fetch: bool,
}

impl From<Task<()>> for Loading {
    fn from(load: Task<()>) -> Self {
        Self { _load: load, then_fetch: false }
    }
}

#[derive(Default)]
struct Loaded {
    transcript: Transcript,
    sizes: ImageSizes,
}

impl State {
    pub fn new(cache: &Cache) -> anyhow::Result<Self> {
        let path = cache.path();
        Ok(Self { reader: Reader::open(&path)?, path, shelf: Shelf::default(), ahead: None, pointed_at: None })
    }

    pub fn image_size(&self, id: &str) -> Option<[u32; 2]> {
        self.reader.image_size(id)
    }

    pub fn forget(&mut self, host: &str) {
        self.ahead.take_if(|a| a.load.host == host);
        self.shelf.0.retain(|s| s.host != host);
    }

    fn take_ahead(&mut self, host: &str, id: &str) -> Option<Ahead> {
        self.ahead.take_if(|a| a.load.is_for(host, id))
    }
}

fn read(reader: &Reader, host: &str, id: &str, last: Option<usize>) -> (Loaded, bool) {
    let History { entries, whole } = reader.history(host, id, last).unwrap_or_else(|e| {
        tracing::error!(%host, "cache: {e:#}");
        History { entries: vec![], whole: true }
    });
    let transcript = Transcript::from(entries);
    let sizes = transcript.timeline.images.iter().filter_map(|id| Some((id.clone(), reader.image_size(id)?))).collect();
    (Loaded { transcript, sizes }, whole)
}

pub fn drop_in_background(gone: Vec<Transcript>, cx: &App) {
    if !gone.is_empty() {
        cx.background_spawn(async move { drop(gone) }).detach();
    }
}

pub fn load_when_hovered(host: &str, id: &str, cx: &Context<Dirigent>) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
    let (host, id) = (host.to_owned(), id.to_owned());
    cx.listener(move |this, over, _, cx| this.pointer_on_thread(&host, &id, *over, cx))
}

pub fn open_when_pressed(host: &str, id: &str, cx: &Context<Dirigent>) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
    let (host, id) = (host.to_owned(), id.to_owned());
    when_pressed(move |this, cx| this.open_by_id(&id, &host, cx), cx)
}

pub fn when_pressed(
    open: impl Fn(&mut Dirigent, &mut Context<Dirigent>) + 'static,
    cx: &Context<Dirigent>,
) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
    cx.listener(move |this, _, window, cx| {
        let pressed_a_button_on_it = window.default_prevented();
        if !pressed_a_button_on_it {
            window.prevent_default();
            this.finish_rename(false, cx);
            open(this, cx);
        }
    })
}

pub fn press_opens_nothing(_: &MouseDownEvent, window: &mut Window, _: &mut App) {
    window.prevent_default();
}

impl Dirigent {
    pub fn pointer_on_thread(&mut self, host: &str, id: &str, over: bool, cx: &mut Context<Self>) {
        let pointed_at = &mut self.transcripts.pointed_at;
        if !over {
            pointed_at.take_if(|p| p.is_for(host, id));
            return;
        }
        let (host, id) = (host.to_owned(), id.to_owned());
        let task = cx.spawn({
            let (host, id) = (host.clone(), id.clone());
            async move |this, cx| {
                cx.background_executor().timer(REST).await;
                this.update(cx, |this, cx| this.may_open_next(&host, &id, cx)).ok();
            }
        });
        *pointed_at = Some(Pending { host, id, task });
    }

    pub fn may_open_next(&mut self, host: &str, id: &str, cx: &mut Context<Self>) {
        self.net.fetch_ahead(host, id);
        let State { shelf, ahead, .. } = &self.transcripts;
        let on_its_way = ahead.as_ref().is_some_and(|a| a.load.is_for(host, id));
        if !on_its_way && !self.is_open(host, id) && shelf.position(host, id).is_none() {
            self.load_ahead(host, id, cx);
        }
    }

    fn load_ahead(&mut self, host: &str, id: &str, cx: &mut Context<Self>) {
        let task = self.load_from_cache(host, id, cx);
        let load = Pending { host: host.to_owned(), id: id.to_owned(), task };
        self.transcripts.ahead = Some(Ahead { load, outdated: false });
    }

    fn load_from_cache(&self, host: &str, id: &str, cx: &mut Context<Self>) -> Task<()> {
        let (path, h, i) = (self.transcripts.path.clone(), host.to_owned(), id.to_owned());
        let read = move || match Reader::open(&path) {
            Ok(reader) => read(&reader, &h, &i, None).0,
            Err(e) => {
                tracing::error!(host = %h, "cache: {e:#}");
                Loaded::default()
            }
        };
        self.load(host, id, read, cx)
    }

    fn load(&self, host: &str, id: &str, make: impl FnOnce() -> Loaded + Send + 'static, cx: &mut Context<Self>) -> Task<()> {
        let (host, id) = (host.to_owned(), id.to_owned());
        let made = cx.background_spawn(async move { make() });
        cx.spawn(async move |this, cx| {
            let loaded = made.await;
            this.update(cx, |this, cx| this.loaded(&host, &id, loaded, cx)).ok();
        })
    }

    fn loaded(&mut self, host: &str, id: &str, loaded: Loaded, cx: &mut Context<Self>) {
        self.blobs.learn_sizes(loaded.sizes);
        if self.is_open(host, id) {
            return self.show_whole(loaded.transcript, cx);
        }
        if self.transcripts.take_ahead(host, id).is_some_and(|a| a.outdated) {
            drop_in_background(vec![loaded.transcript], cx);
            return self.load_ahead(host, id, cx);
        }
        self.keep_transcript(host, id, loaded.transcript, cx);
    }

    pub fn load_history(&mut self, host: &str, id: &str, entries: Vec<Entry>, cx: &mut Context<Self>) -> Loading {
        let build = move || Loaded { transcript: entries.into(), sizes: ImageSizes::default() };
        self.load(host, id, build, cx).into()
    }

    pub fn reload(&mut self, host: &str, id: &str, cx: &mut Context<Self>) -> Loading {
        self.load_from_cache(host, id, cx).into()
    }

    pub fn keep_transcript(&mut self, host: &str, id: &str, transcript: Transcript, cx: &App) {
        drop_in_background(self.transcripts.shelf.put(host, id, transcript), cx);
    }

    pub fn open_transcript(&mut self, host: &str, id: &str, cx: &mut Context<Self>) -> (Transcript, Option<Loading>) {
        let ahead = self.transcripts.take_ahead(host, id).filter(|a| !a.outdated);
        let at_hand = match &mut self.pane {
            Pane::Thread(t) if t.host == host && t.id == id => t.shows_whole_thread().then(|| t.take_transcript()),
            _ => self.transcripts.shelf.take(host, id),
        };
        if let Some(transcript) = at_hand {
            return (transcript, None);
        }
        let (end, whole) = read(&self.transcripts.reader, host, id, Some(ENTRIES_AT_ONCE));
        self.blobs.learn_sizes(end.sizes);
        let loading = (!whole).then(|| ahead.map_or_else(|| self.load_from_cache(host, id, cx), |ahead| ahead.load.task).into());
        (end.transcript, loading)
    }

    pub fn keep_up(&mut self, host: &str, id: &str, after: Option<u64>, sent: Vec<Entry>, cx: &mut Context<Self>) {
        if let Some(ahead) = self.transcripts.ahead.as_mut().filter(|a| a.load.is_for(host, id)) {
            ahead.outdated = true;
            return;
        }
        let shelf = &mut self.transcripts.shelf;
        let Some(i) = shelf.position(host, id) else { return };
        let dropped = match shelf.0[i].transcript.extend(after, sent) {
            true => shelf.make_room(),
            false => vec![shelf.0.remove(i).transcript],
        };
        drop_in_background(dropped, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirigent_protocol::transcript::{Block, Body};

    fn entry(seq: u64) -> Entry {
        let id = |seq: u64| format!("e{seq}");
        Entry {
            seq,
            id: id(seq),
            parent_id: seq.checked_sub(1).map(id),
            at: 0,
            body: Body::User { content: vec![Block::text(format!("m{seq}"))] },
        }
    }

    fn range(seqs: std::ops::Range<u64>) -> Vec<Entry> {
        seqs.map(entry).collect()
    }

    #[test]
    fn a_reply_goes_on_where_the_held_entries_end_or_does_not() {
        assert_eq!(known_already(&[], None, &range(0..2)), Some(0));
        assert_eq!(known_already(&range(0..3), Some(2), &range(3..5)), Some(0));
        assert_eq!(known_already(&range(0..3), Some(2), &[]), Some(0));
        assert_eq!(known_already(&range(0..5), Some(2), &range(3..6)), Some(2), "pushes came before the reply");
        assert_eq!(known_already(&range(0..5), Some(2), &range(3..4)), Some(1), "and are ahead of it");
        assert_eq!(known_already(&range(0..3), None, &range(0..4)), Some(3), "a host that sends all of it again");
        assert_eq!(known_already(&range(4..6), Some(5), &range(6..7)), Some(0), "only the end is held");

        assert_eq!(known_already(&range(0..3), Some(4), &range(5..6)), None, "entries between them are missing");
        assert_eq!(known_already(&range(4..6), Some(2), &range(3..7)), None);
        let another = Entry { id: "x".into(), ..entry(1) };
        assert_eq!(known_already(&[entry(0), another], None, &range(0..3)), None);
    }

    #[test]
    fn a_kept_thread_goes_on_or_is_dropped() {
        let texts = |t: &Transcript| {
            let items = t.timeline.items.iter();
            items.map(|i| if let crate::view::Item::User { text, .. } = i { text.clone() } else { format!("{i:?}") }).collect::<Vec<_>>()
        };
        let mut kept = Transcript::from(range(0..2));
        assert!(kept.extend(Some(1), range(2..3)));
        assert!(kept.extend(Some(1), range(2..4)));
        assert!(kept.extend(Some(1), range(2..3)));
        assert_eq!(kept.entries, range(0..4));
        assert_eq!(texts(&kept), ["m0", "m1", "m2", "m3"]);

        assert!(!kept.extend(Some(6), range(7..8)), "entries are missing");
        let edited = Entry { parent_id: Some("e1".into()), ..entry(4) };
        assert!(!kept.extend(Some(3), vec![edited]), "another branch");
    }

    #[test]
    fn the_shelf_holds_the_last_threads_that_fit() {
        let long = || Transcript { entries: range(0..MOST_ENTRIES_KEPT as u64 / 2), ..Default::default() };
        let mut shelf = Shelf::default();
        for id in ["a", "b"] {
            assert!(shelf.put("h", id, long()).is_empty());
        }
        let a = shelf.take("h", "a").unwrap();
        assert!(shelf.take("h", "a").is_none());
        assert!(shelf.put("h", "a", a).is_empty());
        assert_eq!(shelf.put("other", "a", Transcript::from(range(0..1))).len(), 1, "b was open the longest ago");
        assert!(shelf.take("h", "b").is_none());
        assert_eq!(shelf.take("other", "a").unwrap().entries.len(), 1);
        assert!(shelf.take("h", "a").is_some());

        let half = MOST_ENTRIES_KEPT as u64 / 2;
        shelf.put("h", "old", long());
        shelf.put("h", "growing", long());
        assert!(shelf.make_room().is_empty());
        shelf.0.last_mut().unwrap().transcript.entries.push(entry(half));
        assert_eq!(shelf.make_room().len(), 1, "one that grows makes the oldest go too");
        assert!(shelf.take("h", "growing").is_some());

        let giant = Transcript { entries: range(0..MOST_ENTRIES_KEPT as u64 + 1), ..Default::default() };
        shelf.put("h", "a", Transcript::default());
        assert_eq!(shelf.put("h", "giant", giant).len(), 1);
        assert!(shelf.take("h", "giant").is_some(), "the last one stays at any size");
    }
}
