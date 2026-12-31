use crate::add_project;
use crate::ambient::{self, Pattern, Reach};
use crate::attachments::{Attachment, Content};
use crate::cache::Cache;
use crate::drafts::{self, DraftThread, Options};
use crate::hosts_tab;
use crate::input::{self, Arrow, ImagePasted, Submitted, TextInput};
use crate::island::{Islands, Part};
use crate::mcp;
pub use crate::net::HostStatus;
use crate::net::{CONNECT_LIST_ID, Incoming, Net, Started};
use crate::orchestra::{self, LineageNode};
use crate::outbox::{Change, Outbox};
use crate::pictures::Blobs;
use crate::projects::{self, HostState, Links, Threads};
use crate::proxy;
use crate::select::{Doc, OpenAppLink, Selection};
use crate::theme::{self, Status, text, u};
use crate::transcripts::{self, ENTRIES_AT_ONCE, Transcript, known_already, timeline_of};
use crate::uploads::{HeldSend, Upload};
use crate::view::{self, Echo, Item, Streaming, Timeline};
use crate::viewer::Viewer;
use crate::{account, leaderboard, lists, menu, onboarding, ruler, sidebar, snooze, thread, titlebar, usage};
use crate::{changelog, config, hosts, instance, link_menu, notifications, perf, settings, toasts, update, visual};
use dirigent_protocol::transcript::{Block, Body, Entry, Event};
use dirigent_protocol::{
    Ask, ClientMessage, EntryRef, FirstPrompt, ForkedFrom, ModelInfo, PromptMode, ServerMessage, Setup, ThreadSummary, TitleGen, Vcs,
    prompt_title,
};
use futures::StreamExt;
use futures::channel::oneshot;
use gpui::EntityInputHandler;
use gpui::{
    AnyElement, AnyView, AnyWindowHandle, App, ClipboardItem, Context, ElementId, Entity, FocusHandle, Focusable, FollowMode,
    FontFeatureTag, FontFeatures, ListAlignment, ListOffset, ListState, MouseButton, MouseMoveEvent, MouseUpEvent, PathPromptOptions,
    Pixels, Point, ScrollHandle, StyleRefinement, TouchPhase, Window, actions, div, prelude::*, px, rgba,
};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

actions!(
    dirigent,
    [NewThread, Dismiss, Back, FocusComposer, ToggleSidebar, ToggleLog, Quit, TextBigger, TextSmaller, TextReset, TogglePerformance]
);

pub const KEY_CONTEXT: &str = "Dirigent";
const VCS_REFRESH_SECS: u64 = 2;
const VCS_AT_REST_REFRESH_SECS: u64 = 15;
const SUSPENDED_MS: i64 = 5000;
const PRESETS_KEY: &str = "presets";
const SIDEBAR_WIDTH_KEY: &str = "sidebar_width";
const COLLAPSED_KEY: &str = "collapsed";
const PINNED_PROJECTS_KEY: &str = "pinned_projects";
const GROUP_ORDER_KEY: &str = "group_order";
const PANE_KEY: &str = "pane";
const PICKING_IN_DRAFT_KEY: &str = "picking_in_draft";
const SIDEBAR_MIN: f32 = 180.;
pub const PANE_MIN: f32 = 32.;
const LOG_WIDTH_KEY: &str = "log_width";
const PANEL_HIDDEN_KEY: &str = "panel_hidden";
const LOG_MIN: f32 = 280.;
const COPIED_TTL: Duration = Duration::from_millis(1200);
const USAGE_REFRESH_SECS: u64 = 30;
const PROXY_UPDATE_CHECK_SECS: u64 = 60 * 60;
const TITLING_TTL: Duration = Duration::from_secs(60);
const AT_REST_AFTER_INPUT: Duration = Duration::from_secs(3);
const STAYS_PREPARED: Duration = Duration::from_secs(5 * 60);
const VISUAL_WAIT: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, PartialEq)]
pub enum Resize {
    Sidebar,
    Log,
}

#[derive(Clone, Copy, PartialEq)]
pub enum PanelPart {
    Lineage,
    Log,
}

pub enum Panel {
    Auto,
    Open,
    Closed,
}

pub struct Fetch {
    request: u64,
    last_held: Option<u64>,
}

pub struct OpenThread {
    pub host: String,
    pub id: String,
    pub entries: Vec<Entry>,
    pub timeline: Timeline,
    pub streaming: Streaming,
    pub list: ListState,
    pub expanded: HashSet<(usize, usize)>,
    pub log: Option<usize>,
    pub log_list: ListState,
    pub copied: Option<ElementId>,
    pub pins: HashSet<String>,
    pub ruler: ruler::State,
    pub stats_hover: bool,
    center_on: Option<(usize, u8)>,
    pub new_output: bool,
    pub asks: Vec<AskForm>,
    pub ask_h: Pixels,
    pub panel: Panel,
    pub loading: Option<transcripts::Loading>,
    pub fetching: Option<Fetch>,
    pub editing: Option<Editing>,
    pub rewound: Option<Rewound>,
    jump_entry: Option<String>,
    pub screen: Option<crate::screen::Screen>,
    pub visuals: visual::Visuals,
}

pub struct Editing {
    pub entry_id: String,
    stash: input::Content,
    images: Vec<Attachment>,
}

pub struct Rewound {
    request: u64,
    entry_id: String,
    text: String,
    images: Vec<Attachment>,
}

#[derive(Default)]
struct LogMemory {
    tops: HashMap<usize, ListOffset>,
    expanded: HashSet<(usize, usize)>,
    new_output: bool,
}

fn transcript_list() -> ListState {
    let list = ListState::new(0, ListAlignment::Top, px(300.));
    list.set_follow_mode(FollowMode::Tail);
    list
}

impl OpenThread {
    pub fn original_of(&self, blob: &str) -> Option<String> {
        let shown = self.entries.iter().filter_map(|e| if let Body::ToolResult(r) = &e.body { Some(&r.content) } else { None });
        shown.flatten().find_map(|b| match b {
            Block::Image { blob: id, original, .. } if id == blob => original.clone(),
            _ => None,
        })
    }

    fn new(host: &str, id: &str, Transcript { entries, timeline }: Transcript, list: ListState) -> Self {
        let mut t = Self {
            host: host.to_owned(),
            id: id.to_owned(),
            entries,
            timeline,
            streaming: Streaming::default(),
            list: transcript_list(),
            expanded: HashSet::new(),
            log: None,
            log_list: ListState::new(0, ListAlignment::Top, px(300.)),
            copied: None,
            pins: HashSet::new(),
            ruler: Default::default(),
            stats_hover: false,
            center_on: None,
            new_output: false,
            asks: vec![],
            ask_h: px(0.),
            panel: Panel::Auto,
            loading: None,
            fetching: None,
            editing: None,
            rewound: None,
            jump_entry: None,
            screen: None,
            visuals: Default::default(),
        };
        t.scroll_as(list);
        t
    }

    fn scroll_as(&mut self, list: ListState) {
        let grew_while_scrolled_up = !list.is_following_tail() && list.item_count() < self.timeline.items.len() + 1;
        self.new_output |= grew_while_scrolled_up;
        self.list = list;
        self.reset_keeping_scroll();
    }

    fn show_nothing_until_whole(&mut self) {
        self.list.reset(0);
    }

    fn reset_keeping_scroll(&mut self) {
        let top = (!self.list.is_following_tail()).then(|| self.list.logical_scroll_top());
        self.list.reset(self.timeline.items.len() + 1);
        if let Some(top) = top {
            self.list.scroll_to(top);
        }
    }

    pub fn is_pinned(&self, ix: usize) -> bool {
        self.timeline.entry_id(ix).is_some_and(|id| self.pins.contains(id))
    }

    pub fn shows_whole_thread(&self) -> bool {
        self.loading.is_none() && self.rewound.is_none()
    }

    pub fn take_transcript(&mut self) -> Transcript {
        Transcript { entries: std::mem::take(&mut self.entries), timeline: std::mem::take(&mut self.timeline) }
    }

    fn show_whole(&mut self, whole: Transcript) -> Transcript {
        let held = self.entries.last().map(|e| e.seq);
        let loaded = whole.entries.last().map(|e| e.seq);
        let came_since = self.entries.split_off(self.entries.partition_point(|e| Some(e.seq) <= loaded));
        let top = (!self.list.is_following_tail()).then(|| self.list.logical_scroll_top());
        let before = self.take_transcript();
        (self.entries, self.timeline) = (whole.entries, whole.timeline);
        for entry in &self.entries[self.entries.partition_point(|e| Some(e.seq) <= held)..] {
            self.streaming.confirm(entry, || self.timeline.has_item_of(&entry.id));
        }
        for entry in came_since {
            self.push(entry);
        }
        self.list.reset(self.timeline.items.len() + 1);
        if let Some(top) = top {
            let item_ix = self.item_of(&before.timeline, top.item_ix).unwrap_or(self.timeline.items.len());
            self.list.scroll_to(ListOffset { item_ix, ..top });
        }
        before
    }

    fn item_of(&self, shown_before: &Timeline, ix: usize) -> Option<usize> {
        let id = shown_before.entry_id(ix)?;
        let later_of_its_entry = (ix + 1..shown_before.items.len()).take_while(|&i| shown_before.entry_id(i) == Some(id)).count();
        Some(self.item_at(id)?.saturating_sub(later_of_its_entry))
    }

    fn show_what_is_held(&mut self) {
        if self.list.item_count() == 0 && self.loading.is_none() {
            self.reset_keeping_scroll();
        }
    }

    fn fold(&mut self, entry: Entry) -> Option<usize> {
        if matches!(entry.body, Body::Assistant(_)) {
            self.streaming.steps.clear();
        }
        self.streaming.confirm(&entry, || self.timeline.open_work().is_none());
        self.push(entry)
    }

    fn push(&mut self, entry: Entry) -> Option<usize> {
        let branched = self.entries.last().is_some_and(|last| entry.parent_id.as_deref() != Some(last.id.as_str()));
        self.entries.push(entry);
        if branched {
            self.rewound = None;
            self.timeline = timeline_of(&self.entries);
            return Some(0);
        }
        if self.rewound.is_some() {
            return None;
        }
        self.timeline.push(&self.entries[self.entries.len() - 1])
    }

    fn take(&mut self, entry: Entry) -> (Option<usize>, Option<usize>) {
        let latest_before = self.timeline.latest_work();
        let changed = self.fold(entry);
        let latest = self.timeline.latest_work();
        if latest == latest_before {
            return (changed, None);
        }
        if self.log == Some(thread::TAIL) {
            self.log = latest;
        }
        let log_moves_to = latest.filter(|_| self.log.is_some() && self.log == latest_before);
        (changed, log_moves_to)
    }

    pub fn typed_message(&self, ix: usize) -> Option<&Entry> {
        if !matches!(self.timeline.items.get(ix), Some(Item::User { .. })) {
            return None;
        }
        let id = self.timeline.entry_id(ix)?;
        self.entries.iter().rev().find(|e| e.id == id).filter(|e| matches!(e.body, Body::User { .. }))
    }

    fn item_at(&self, id: &str) -> Option<usize> {
        let branch: HashSet<&str> = dirigent_protocol::transcript::branch(&self.entries, id).into_iter().map(|e| e.id.as_str()).collect();
        (0..self.timeline.items.len()).rev().find(|&ix| self.timeline.entry_id(ix).is_some_and(|e| branch.contains(e)))
    }
}

pub struct AskForm {
    pub ask: Ask,
    pub picked: Vec<HashSet<usize>>,
    pub custom: Vec<Option<Entity<TextInput>>>,
    pub current: usize,
    pub sent: bool,
}

impl AskForm {
    fn typed(&self, i: usize, cx: &App) -> Option<String> {
        self.custom[i].as_ref().map(|input| input.read(cx).text().trim().to_owned()).filter(|t| !t.is_empty())
    }

    pub fn answered(&self, i: usize, cx: &App) -> bool {
        !self.picked[i].is_empty() || self.typed(i, cx).is_some()
    }

    pub fn complete(&self, cx: &App) -> bool {
        (0..self.ask.questions.len()).all(|i| self.answered(i, cx))
    }

    pub fn next_unanswered(&self, cx: &App) -> Option<usize> {
        let n = self.ask.questions.len();
        (1..n).map(|k| (self.current + k) % n).find(|&i| !self.answered(i, cx))
    }

    pub fn answers(&self, cx: &App) -> Vec<Vec<String>> {
        self.ask
            .questions
            .iter()
            .enumerate()
            .map(|(i, q)| {
                let mut a: Vec<String> =
                    q.options.iter().enumerate().filter(|(j, _)| self.picked[i].contains(j)).map(|(_, o)| o.clone()).collect();
                a.extend(self.typed(i, cx));
                a
            })
            .collect()
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VcsInfo {
    pub vcs: Option<Vcs>,
    pub dirty: bool,
    pub branch: Option<String>,
    pub refs: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Target {
    pub host: String,
    pub project_id: String,
}

impl From<&projects::Member> for Target {
    fn from(m: &projects::Member) -> Self {
        Target { host: m.host.clone(), project_id: m.project.id.clone() }
    }
}

pub enum Pane {
    Inbox,
    Workpool,
    Project { group_key: String },
    Projects,
    Draft { id: String, target: Option<Target> },
    Thread(Box<OpenThread>),
}

type Draft = (String, Vec<Attachment>);

type ComposerAt = Option<(String, String)>;

pub const IMAGE_NOT_LOADED: &str = "The image hasn't loaded yet";

struct PendingDraft {
    id: u64,
    target: Target,
    options: Options,
    text: String,
    images: Vec<Attachment>,
    typed_since: Draft,
    thread: ThreadSummary,
}

#[derive(Clone, Copy)]
pub enum QueuedAction {
    Edit,
    Steer,
    Remove,
}

struct SentPrompt {
    host: String,
    thread_id: String,
    text: String,
    images: Vec<Attachment>,
    mode: PromptMode,
}

struct OpenFolder {
    path: String,
    request: Option<u64>,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Preset {
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Inbox,
    Workpool,
}

impl Modal {
    pub fn label(self) -> &'static str {
        match self {
            Modal::Settings => "Settings",
            Modal::Usage => "Usage",
            Modal::Changelog => "What's new",
        }
    }
}

impl Section {
    const ALL: [Section; 2] = [Section::Inbox, Section::Workpool];

    fn key(self) -> &'static str {
        match self {
            Section::Inbox => "inbox",
            Section::Workpool => "workpool",
        }
    }

    fn parse_folded(saved: Option<&str>) -> HashSet<Section> {
        match saved {
            Some(s) => Self::ALL.into_iter().filter(|x| s.split_whitespace().any(|w| w == x.key())).collect(),
            None => HashSet::from([Section::Workpool]),
        }
    }
}

#[derive(Clone, PartialEq)]
pub enum Menu {
    Model,
    AllModels,
    Effort,
    Send,
    Target,
    TargetHost,
    Project { group_key: String },
    Link { group_key: String },
    NewProjectHost,
    ConfirmDelete,
    ConfirmArchive { host: String, id: String, at: ThreadAt },
    Snooze { host: String, id: String, at: ThreadAt, pointer: Option<Point<Pixels>> },
    Workspace,
    Base,
    UsageGroup,
    UsageMetric,
    Theme,
    Background,
    TitleModel,
    TitleEffort,
    SettingsHost,
    AddHost,
    HostAuth,
    McpExposure,
    Update,
    Toasts,
    ThreadActions { host: String, id: String, at: ThreadAt, pointer: Point<Pixels> },
    LinkActions { target: link_menu::Target, at: Point<Pixels>, line: Option<ElementId> },
    DraftActions { id: String, pointer: Point<Pixels> },
}

#[derive(Clone)]
pub struct DragProject {
    pub key: String,
    pub sidebar: bool,
}

#[derive(Clone, PartialEq)]
pub enum Renaming {
    Project(String),
    Thread { host: String, id: String, at: ThreadAt },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Modal {
    Settings,
    Usage,
    Changelog,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadAt {
    Header,
    Sidebar,
    List,
    Tree,
}

pub struct Dirigent {
    pub hosts: Vec<HostState>,
    pub links: Links,
    pub names: projects::Names,
    pub renaming: Option<Renaming>,
    pub rename_input: Entity<TextInput>,
    pub pinned_projects: Vec<String>,
    pub group_order: Vec<String>,
    pub expanded_projects: HashSet<String>,
    pub new_project_host: Option<String>,
    pub add_project: Option<add_project::State>,
    dir_requests: HashSet<u64>,
    pub dragging: Option<DragProject>,
    pub hovered_card: Option<(String, String)>,
    pub unfolded: HashSet<String>,
    pub pane: Pane,
    pub modal: Option<Modal>,
    pub onboarding: Option<onboarding::State>,
    pub menu: Option<Menu>,
    pub(crate) menu_dismissed: bool,
    pub caption_press: bool,
    window_width: f32,
    pub at_sidebar: bool,
    pub sidebar_width: f32,
    pub sidebar_hidden: bool,
    pub sidebar_peek: bool,
    pub collapsed: HashSet<Section>,
    pub inbox_scroll: ScrollHandle,
    pub workpool_scroll: ScrollHandle,
    pub lineage_scroll: ScrollHandle,
    pub log_width: f32,
    pub log_on: bool,
    pub panel_hidden: Option<PanelPart>,
    logs: HashMap<String, LogMemory>,
    last_queue: HashMap<(String, String), Event>,
    scrolls: HashMap<String, ListState>,
    pub transcripts: transcripts::State,
    resizing: Option<Resize>,
    pub composer: Entity<TextInput>,
    pub path_input: Entity<TextInput>,
    pub hosts_tab: hosts_tab::State,
    pub model_search: Entity<TextInput>,
    pub base_search: Entity<TextInput>,
    pub target_search: Entity<TextInput>,
    pub link_search: Entity<TextInput>,
    pub snooze_input: Entity<TextInput>,
    pub usage: usage::State,
    pub usage_from: Entity<TextInput>,
    pub usage_to: Entity<TextInput>,
    pub leaderboard: leaderboard::State,
    pub forge: account::State,
    ticks: u64,
    pub clock: i64,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub presets: Vec<Preset>,
    pub toasts: toasts::Toasts,
    pub notified: HashSet<gpui::SharedString>,
    pub copied: Option<ElementId>,
    pub config: config::Config,
    pub fonts: theme::Fonts,
    pub field: ambient::Field,
    last_input: Rc<Cell<Instant>>,
    thread_to_come: Option<(Target, String)>,
    prepared: Option<(String, Instant)>,
    pub perf: perf::State,
    pub performance_overlay: bool,
    islands: Islands,
    watch: config::Watch,
    config_edit: u64,
    pub settings: settings::State,
    pub shown_host: crate::login::HostTabs,
    pub proxy: proxy::State,
    pub mcp: mcp::State,
    titling: HashMap<(String, String), Instant>,
    retitles: HashMap<u64, (String, String)>,
    pub(crate) attachments: Vec<Attachment>,
    pub(crate) uploads: HashMap<uuid::Uuid, Upload>,
    pub(crate) held_send: Option<HeldSend>,
    attaching: Vec<ComposerAt>,
    room: Pixels,
    pub viewer: Option<Entity<Viewer>>,
    pub screen_preview: bool,
    pub selection: Selection,
    pub blobs: Blobs,
    pub drafts: Vec<DraftThread>,
    pending: Vec<PendingDraft>,
    prompts: HashMap<u64, SentPrompt>,
    forks: HashMap<u64, (String, Option<Draft>)>,
    pub isolate: bool,
    pub base: Option<String>,
    pub vcs: HashMap<(String, String), VcsInfo>,
    vcs_asked: HashSet<(String, String)>,
    pub updater: update::State,
    open_folder: Option<OpenFolder>,
    pub(crate) net: Net,
    pub(crate) cache: Arc<Mutex<Cache>>,
    next_id: u64,
    focus_handle: FocusHandle,
    pub(crate) window: AnyWindowHandle,
}

impl Dirigent {
    pub fn new(shared: Arc<Mutex<Cache>>, started: Started, config: config::Config, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let Started { net, mut incoming, hosts, hosts_error } = started;
        let cache = shared.lock().unwrap();
        let updated = changelog::after_update(&cache);
        let onboard = onboarding::needed(&cache);
        let host_states = hosts.iter().map(|(name, host)| host_state(&cache, name, host)).collect();
        let links = cache.links().unwrap_or_default().into_iter().map(|(h, p, g)| ((h, p), g)).collect();
        let names = cache.project_names().unwrap_or_default().into_iter().collect();
        let pinned_projects: Vec<String> = cache.get(PINNED_PROJECTS_KEY).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let group_order: Vec<String> = match cache.get(GROUP_ORDER_KEY).and_then(|s| serde_json::from_str(&s).ok()) {
            Some(order) => order,
            None => {
                let _ = cache.set(GROUP_ORDER_KEY, &serde_json::to_string(&pinned_projects).unwrap_or_default());
                pinned_projects.clone()
            }
        };
        let Options { model, effort, isolate, .. } = Options::last_used(&cache);
        let drafts = drafts::load(&cache);
        let presets: Vec<Preset> = cache.get(PRESETS_KEY).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let sidebar_width = cache.get(SIDEBAR_WIDTH_KEY).and_then(|w| w.parse().ok()).unwrap_or(sidebar::DEFAULT_WIDTH);
        let log_width = cache.get(LOG_WIDTH_KEY).and_then(|w| w.parse().ok()).unwrap_or(thread::LOG_WIDTH);
        let collapsed = Section::parse_folded(cache.get(COLLAPSED_KEY).as_deref());
        let panel_hidden = match cache.get(PANEL_HIDDEN_KEY).as_deref() {
            Some("lineage") => Some(PanelPart::Lineage),
            Some("log") => Some(PanelPart::Log),
            _ => None,
        };
        let forge = account::State::new();
        let leaderboard = leaderboard::State::new(&cache);
        let transcripts = transcripts::State::new(&cache).expect("open the cache to read");
        drop(cache);

        cx.spawn(async move |this, cx| {
            while let Some(msg) = incoming.next().await {
                if this.update(cx, |this, cx| this.on_incoming(msg, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.observe_window_activation(window, |this, window, _| {
            if window.is_window_active() {
                this.net.wake();
                this.refresh_vcs();
            }
        })
        .detach();
        cx.observe_keystrokes(|this, _, _, _| this.last_input.set(Instant::now())).detach();
        // A focused input the frame no longer draws (an edited message scrolled out of the list) takes keys out of
        // every context; the root takes the focus back.
        cx.on_focus_lost(window, |this, _, cx| {
            this.finish_rename(false, cx);
            this.focus_root(cx)
        })
        .detach();

        let composer = cx.new(|cx| TextInput::new(cx, "IMANU x Flux Pavilion - Kintsugi (feat. Tasha Baxter)", false).taking_files());
        let path_input = cx.new(|cx| TextInput::new(cx, "~/path/to/project", true));
        cx.subscribe_in(&composer, window, |this, _, s: &Submitted, window, cx| this.send(*s == Submitted::ShiftEnter, window, cx))
            .detach();
        cx.subscribe(&composer, |this, _, p: &ImagePasted, cx| this.attach(p.0.clone(), cx)).detach();
        cx.subscribe(&composer, |this, _, _: &input::PickFiles, cx| this.pick_files(cx)).detach();
        cx.subscribe(&composer, |this, _, _: &input::UserEdited, cx| {
            this.held_send = None;
            this.save_draft(cx);
            this.sync_uploads(cx);
            this.prepare_thread(cx);
        })
        .detach();
        cx.subscribe(&path_input, |this, _, s: &Submitted, cx| match s {
            Submitted::CtrlEnter => this.confirm_add_project(cx),
            Submitted::Enter | Submitted::ShiftEnter => this.enter_dir(cx),
        })
        .detach();
        cx.subscribe(&path_input, |this, _, _: &input::UserEdited, cx| this.project_path_changed(cx)).detach();
        cx.subscribe(&path_input, |this, _, a: &Arrow, cx| this.move_dir_selection(a.0, cx)).detach();
        let rename_input = cx.new(|cx| TextInput::new(cx, "name", true));
        cx.subscribe(&rename_input, |this, _, _: &Submitted, cx| this.finish_rename(true, cx)).detach();
        let hosts_tab = hosts_tab::State::new(cx);
        let model_search = cx.new(|cx| TextInput::new(cx, "Search models", true));
        let base_search = cx.new(|cx| TextInput::new(cx, "Branch, commit or revset", true));
        let target_search = cx.new(|cx| TextInput::new(cx, "Search projects", true));
        let link_search = cx.new(|cx| TextInput::new(cx, "Search projects", true));
        let snooze_input = cx.new(|cx| TextInput::new(cx, snooze::EXAMPLES, true));
        for input in [&model_search, &base_search, &target_search, &link_search, &snooze_input] {
            cx.subscribe(input, |_, _, _: &input::UserEdited, cx| menu::Nav::restart(cx)).detach();
        }
        let usage_from = cx.new(|cx| TextInput::new(cx, "2026-01-01", true));
        let usage_to = cx.new(|cx| TextInput::new(cx, "2026-01-31", true));
        for input in [&usage_from, &usage_to] {
            cx.subscribe(input, |this, _, _: &Submitted, cx| this.apply_custom_usage(cx)).detach();
        }
        let mut settings = settings::State::new(cx);
        for input in [&settings.font_ui, &settings.font_prose, &settings.font_code, &settings.prompt] {
            cx.subscribe(input, |this, _, _: &input::UserEdited, cx| this.schedule_apply(cx)).detach();
        }
        cx.subscribe(&settings.sample, |this, _, _: &Submitted, cx| this.run_title_test(cx)).detach();
        cx.subscribe(&settings.snooze_timer, |this, _, _: &Submitted, cx| this.add_snooze_timer(cx)).detach();
        let shown_host = crate::login::HostTabs::new(cx);
        let proxy = proxy::State::new(cx);
        let mcp = mcp::State::new(cx);
        let (fonts, missing) = config.fonts.resolve(cx);
        settings.missing_fonts = missing.clone();
        theme::set_text_size(config.fonts.size());

        let mut this = Self {
            hosts: host_states,
            links,
            names,
            renaming: None,
            rename_input,
            pinned_projects,
            group_order,
            expanded_projects: HashSet::new(),
            new_project_host: None,
            add_project: None,
            dir_requests: HashSet::new(),
            dragging: None,
            hovered_card: None,
            unfolded: HashSet::new(),
            pane: Pane::Inbox,
            modal: None,
            onboarding: None,
            menu: None,
            menu_dismissed: false,
            caption_press: false,
            window_width: 0.,
            at_sidebar: true,
            sidebar_width,
            sidebar_hidden: false,
            sidebar_peek: false,
            collapsed,
            inbox_scroll: ScrollHandle::new(),
            workpool_scroll: ScrollHandle::new(),
            lineage_scroll: ScrollHandle::new(),
            log_width,
            log_on: false,
            panel_hidden,
            logs: HashMap::new(),
            last_queue: HashMap::new(),
            scrolls: HashMap::new(),
            transcripts,
            resizing: None,
            composer,
            path_input,
            hosts_tab,
            model_search,
            base_search,
            target_search,
            link_search,
            snooze_input,
            usage: usage::State::new(),
            usage_from,
            usage_to,
            leaderboard,
            forge,
            ticks: 0,
            clock: this_second_ms(),
            model,
            effort,
            presets,
            toasts: toasts::Toasts::default(),
            notified: HashSet::new(),
            copied: None,
            config,
            fonts,
            field: ambient::Field::default(),
            last_input: Rc::new(Cell::new(Instant::now())),
            perf: perf::State::default(),
            performance_overlay: false,
            islands: Islands::new(cx),
            watch: config::Watch::new(),
            config_edit: 0,
            settings,
            shown_host,
            proxy,
            mcp,
            titling: HashMap::new(),
            retitles: HashMap::new(),
            attachments: vec![],
            uploads: HashMap::new(),
            held_send: None,
            attaching: vec![],
            room: px(0.),
            thread_to_come: None,
            prepared: None,
            viewer: None,
            screen_preview: false,
            selection: Selection::default(),
            blobs: Blobs::default(),
            drafts,
            pending: vec![],
            prompts: HashMap::new(),
            forks: HashMap::new(),
            isolate,
            base: None,
            vcs: HashMap::new(),
            vcs_asked: HashSet::new(),
            updater: update::State::default(),
            open_folder: None,
            net,
            cache: shared,
            next_id: 1,
            focus_handle: cx.focus_handle(),
            window: window.window_handle(),
        };
        match theme::load(&this.config.theme) {
            Ok(t) => theme::set(t),
            Err(e) => this.toast(format!("{e:#}"), cx),
        }
        this.restore_pane(cx);
        #[cfg(target_os = "android")]
        this.resume_pick(cx);
        if onboard {
            this.open_onboarding(cx);
        } else if updated {
            this.open_changelog(cx);
        }
        this.tick(cx);
        if this.perf.benching() {
            drive_bench(cx.weak_entity(), window);
        }
        update::start(cx);
        notifications::listen(window, cx);
        if let Some(e) = hosts_error {
            this.toast(e, cx);
        }
        for font in missing {
            this.toast(format!("font `{font}` is not installed"), cx);
        }
        this
    }

    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn request(&mut self, host: &str, make: impl FnOnce(u64) -> ClientMessage) -> u64 {
        let id = self.next_id();
        self.net.send(host, make(id));
        id
    }

    fn change(&mut self, host: &str, change: Change) {
        let Some(h) = self.host_mut(host) else { return };
        change.apply(&mut h.projects, &mut h.threads);
        h.outbox.push(change);
        self.save_outbox(host);
        self.send_changes(host);
        if !self.connected(host) {
            self.net.wake();
        }
    }

    fn save_outbox(&self, host: &str) {
        let Some(h) = self.host(host) else { return };
        if let Err(e) = self.cache.lock().unwrap().set_outbox(host, h.outbox.unanswered()) {
            tracing::warn!(%host, "outbox: {e:#}");
        }
    }

    fn send_changes(&mut self, host: &str) {
        let id = self.next_id();
        if let Some(request) = self.host_mut(host).and_then(|h| h.outbox.next_request(id)) {
            self.net.send(host, request);
        }
    }

    fn change_answered(&mut self, host: &str, request: u64) -> bool {
        if !self.host_mut(host).is_some_and(|h| h.outbox.answered(request)) {
            return false;
        }
        self.save_outbox(host);
        self.send_changes(host);
        true
    }

    pub fn set_input(&self, input: &Entity<TextInput>, text: &str, cx: &mut Context<Self>) {
        let (window, input, text) = (self.window, input.clone(), text.to_owned());
        cx.defer(move |cx| {
            window.update(cx, |_, window, cx| input.update(cx, |i, cx| i.set_text(&text, window, cx))).ok();
        });
    }

    pub(crate) fn host_mut(&mut self, name: &str) -> Option<&mut HostState> {
        self.hosts.iter_mut().find(|h| h.name == name)
    }

    pub fn host(&self, name: &str) -> Option<&HostState> {
        self.hosts.iter().find(|h| h.name == name)
    }

    pub fn default_host(&self) -> Option<&HostState> {
        let up = |h: &&HostState| h.status == HostStatus::Connected;
        self.host(hosts::LOCAL).or_else(|| self.hosts.iter().find(up)).or(self.hosts.first())
    }

    pub fn connected(&self, host: &str) -> bool {
        self.host(host).is_some_and(|h| h.status == HostStatus::Connected)
    }

    pub fn toast_offline_and_reconnect(&mut self, host: &str, cx: &mut Context<Self>) {
        self.net.wake();
        self.toast(format!("{} is offline", self.host_name(host)), cx);
    }

    pub fn composer_offline(&self) -> bool {
        self.composer_host().is_some_and(|h| !self.connected(h))
    }

    pub fn host_name(&self, host: &str) -> String {
        self.host(host).map_or(host, |h| h.shown_name()).to_owned()
    }

    pub fn host_label(&self, host: &str) -> String {
        let name = self.host_name(host);
        if self.connected(host) { name } else { format!("{name} (offline)") }
    }

    pub fn open(&self) -> Option<&OpenThread> {
        match &self.pane {
            Pane::Thread(t) => Some(t),
            _ => None,
        }
    }

    pub fn is_open(&self, host: &str, id: &str) -> bool {
        self.open().is_some_and(|t| t.host == host && t.id == id)
    }

    pub fn summary(&self, host: &str, id: &str) -> Option<&ThreadSummary> {
        self.host(host)?.threads.by_id(id)
    }

    pub fn find_thread(&self, id: &str, prefer: &str) -> Option<(&str, &ThreadSummary)> {
        projects::find(&self.hosts, id, prefer)
    }

    fn is_pending(&self, host: &str, id: &str) -> bool {
        self.pending.iter().any(|p| p.target.host == host && p.thread.id == id)
    }

    fn take_pending(&mut self, host: &str, request: u64) -> Option<PendingDraft> {
        let i = self.pending.iter().position(|p| p.id == request && p.target.host == host)?;
        Some(self.pending.remove(i))
    }

    pub fn not_ready(&self, host: &str, id: &str) -> Option<&'static str> {
        if self.summary(host, id).is_some_and(|s| s.locked) {
            return Some("This thread could not be converted from pi whole: fork it from an earlier message to go on");
        }
        match self.summary(host, id).and_then(|s| s.setup) {
            Some(Setup::Workspace) => Some("Still creating the thread's workspace"),
            _ if self.is_pending(host, id) => Some("The thread is still starting"),
            _ => None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.open().and_then(|t| self.summary(&t.host, &t.id)).is_some_and(|t| t.running())
    }

    pub fn unread(&self, host: &str, t: &ThreadSummary) -> bool {
        self.snoozable(host, t) && t.seen_at.is_none_or(|s| t.updated_at > s)
    }

    pub fn snoozable(&self, host: &str, t: &ThreadSummary) -> bool {
        self.status(host, t).finished() && !t.running()
    }

    pub fn at_rest(&self, host: &str, t: &ThreadSummary) -> bool {
        !t.running() && t.jobs == 0 && !self.has_busy_children(host, &t.id)
    }

    pub fn title_color(&self, host: &str, t: &ThreadSummary) -> u32 {
        if t.asking() {
            theme::t().warn
        } else if self.unread(host, t) {
            theme::t().accent_ink
        } else {
            theme::t().fg
        }
    }

    pub fn status(&self, host: &str, t: &ThreadSummary) -> Status {
        if t.asking() && !t.archived {
            Status::Asking
        } else if t.running() {
            Status::Working
        } else if t.archived {
            Status::Archived
        } else if t.snoozed {
            Status::Snoozed
        } else if t.jobs > 0 || self.has_busy_children(host, &t.id) {
            Status::Waiting
        } else {
            Status::Done
        }
    }

    fn has_busy_children(&self, host: &str, id: &str) -> bool {
        self.host(host).is_some_and(|h| h.threads.busy_below(id))
    }

    pub fn pinned(&self, host: &str, thread_id: &str) -> bool {
        self.summary(host, thread_id).is_some_and(|t| t.pinned)
    }

    pub fn set_pinned(&mut self, host: &str, thread_id: &str, pinned: bool, cx: &mut Context<Self>) {
        self.change(host, Change::Pin { thread_id: thread_id.to_owned(), pinned });
        cx.notify();
    }

    fn sort_by_status(&self, rows: &mut [(&str, &ThreadSummary)]) {
        rows.sort_by_key(|(h, t)| (self.status(h, t), !t.pinned));
    }

    pub fn sort_as_queue(&self, rows: &mut [(&str, &ThreadSummary)]) {
        rows.sort_by_key(|(_, t)| std::cmp::Reverse(t.running_since));
        self.sort_by_status(rows);
    }

    pub fn snooze(&mut self, host: &str, thread_id: &str, until: Option<i64>, cx: &mut Context<Self>) {
        let Some(updated_at) = self.summary(host, thread_id).map(|t| t.updated_at) else { return };
        self.change(host, Change::Snooze { thread_id: thread_id.to_owned(), snoozed: true, until, updated_at });
        cx.notify();
    }

    pub fn wake(&mut self, host: &str, thread_id: &str, cx: &mut Context<Self>) {
        let Some(updated_at) = self.summary(host, thread_id).map(|t| t.updated_at) else { return };
        self.change(host, Change::Snooze { thread_id: thread_id.to_owned(), snoozed: false, until: None, updated_at });
        cx.notify();
    }

    pub fn wake_or_pick_snooze(&mut self, host: &str, thread_id: &str, at: ThreadAt, cx: &mut Context<Self>) {
        match self.summary(host, thread_id) {
            Some(t) if t.snoozed => self.wake(host, thread_id, cx),
            _ => self.pick_snooze(host, thread_id, at, None, cx),
        }
    }

    pub fn pick_snooze(&mut self, host: &str, thread_id: &str, at: ThreadAt, pointer: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        if self.open_menu(Menu::Snooze { host: host.to_owned(), id: thread_id.to_owned(), at, pointer }, cx) {
            self.set_input(&self.snooze_input, "", cx);
            self.focus_search(&self.snooze_input, cx);
        }
    }

    pub fn add_snooze_timer(&mut self, cx: &mut Context<Self>) {
        let timer = self.settings.snooze_timer.read(cx).text().trim().to_owned();
        if snooze::until(&timer, self.clock).is_none() {
            return self.toast(format!("Timers look like {}", snooze::EXAMPLES), cx);
        }
        self.set_input(&self.settings.snooze_timer, "", cx);
        if !self.config.snooze.timers.contains(&timer) {
            self.edit_config(|c| c.snooze.timers.push(timer), cx);
        }
    }

    pub fn remove_snooze_timer(&mut self, timer: &str, cx: &mut Context<Self>) {
        self.edit_config(|c| c.snooze.timers.retain(|t| t != timer), cx);
    }

    pub fn pinned_threads(&self) -> Vec<(&str, &ThreadSummary)> {
        let mut rows: Vec<_> = self
            .hosts
            .iter()
            .flat_map(|h| h.threads.iter().filter(|t| t.pinned && !t.archived).map(move |t| (h.name.as_str(), t)))
            .collect();
        rows.sort_by_key(|(_, t)| t.created_at);
        rows
    }

    pub fn inbox_cards(&self) -> Vec<(&str, &ThreadSummary)> {
        let mut rows = self.inbox_all();
        rows.retain(|(_, t)| !t.snoozed && !t.pinned);
        rows
    }

    pub fn workpool_cards(&self) -> Vec<(&str, &ThreadSummary)> {
        let mut rows = self.busy_threads();
        rows.retain(|(_, t)| !t.pinned);
        rows
    }

    pub fn inbox_all(&self) -> Vec<(&str, &ThreadSummary)> {
        self.threads_where(|s| s.finished())
    }

    pub fn busy_threads(&self) -> Vec<(&str, &ThreadSummary)> {
        self.threads_where(|s| s.busy())
    }

    fn shows_thread(&self, at: ThreadAt, host: &str, id: &str) -> bool {
        let listed = |rows: Vec<(&str, &ThreadSummary)>| rows.iter().any(|(h, t)| *h == host && t.id == id);
        let unfolded = |section: Section, rows| !self.collapsed.contains(&section) && listed(rows);
        match (at, &self.pane) {
            (ThreadAt::Sidebar, _) => {
                listed(self.pinned_threads())
                    || unfolded(Section::Inbox, self.inbox_cards())
                    || unfolded(Section::Workpool, self.workpool_cards())
            }
            (ThreadAt::List, Pane::Inbox) => listed(self.inbox_all()),
            (ThreadAt::List, Pane::Workpool) => listed(self.busy_threads()),
            _ => self.summary(host, id).is_some(),
        }
    }

    fn drop_gone_thread(&mut self, cx: &mut Context<Self>) {
        let menu_still_shows = match &self.menu {
            Some(Menu::ThreadActions { host, id, at, .. } | Menu::ConfirmArchive { host, id, at }) => self.shows_thread(*at, host, id),
            Some(Menu::Snooze { host, id, at, .. }) => {
                self.shows_thread(*at, host, id) && self.summary(host, id).is_some_and(|t| self.snoozable(host, t))
            }
            _ => true,
        };
        if !menu_still_shows {
            self.close_menu(cx);
        }
        if let Some(Renaming::Thread { host, id, at }) = &self.renaming
            && !self.shows_thread(*at, host, id)
        {
            self.finish_rename(true, cx);
        }
    }

    fn mark_seen(&mut self, host: &str, id: &str) {
        let Some(updated_at) = self.summary(host, id).filter(|t| self.unread(host, t)).map(|t| t.updated_at) else {
            return;
        };
        self.change(host, Change::Seen { thread_id: id.to_owned(), updated_at });
    }

    pub fn all_threads(&self) -> Vec<(&str, &ThreadSummary)> {
        let hosts = &self.hosts;
        let mut all: Vec<_> =
            hosts.iter().flat_map(|h| h.threads.iter().filter(|t| projects::listed(hosts, t)).map(move |t| (h.name.as_str(), t))).collect();
        all.sort_by_key(|(_, t)| std::cmp::Reverse(t.updated_at));
        all
    }

    fn threads_where(&self, keep: impl Fn(Status) -> bool) -> Vec<(&str, &ThreadSummary)> {
        let mut rows = self.all_threads();
        rows.retain(|(h, t)| keep(self.status(h, t)));
        self.sort_as_queue(&mut rows);
        rows
    }

    pub fn lineage(&self, host: &str, id: &str) -> Option<Vec<LineageNode<'_>>> {
        orchestra::lineage(&self.thread_lists(), host, id, &self.unfolded)
    }

    pub fn thread_lists(&self) -> Vec<(&str, &Threads)> {
        self.hosts.iter().map(|h| (h.name.as_str(), &h.threads)).collect()
    }

    pub fn toggle_unfolded(&mut self, parent: &str, cx: &mut Context<Self>) {
        if !self.unfolded.remove(parent) {
            self.unfolded.insert(parent.to_owned());
        }
        cx.notify();
    }

    pub fn group_key_of(&self, host: &str, project_id: &str) -> Option<String> {
        let project = self.host(host)?.projects.iter().find(|p| p.id == project_id)?;
        Some(projects::group_key(host, project, &self.links))
    }

    pub fn project_path(&self, host: &str, t: &ThreadSummary) -> Option<String> {
        let pid = t.project_id.as_deref()?;
        self.host(host)?.projects.iter().find(|p| p.id == pid).map(|p| p.path.clone())
    }

    pub fn project_name(&self, host: &str, t: &ThreadSummary) -> String {
        t.project_id.as_deref().map(|id| self.name_of_project(host, id)).unwrap_or_default()
    }

    pub fn name_of_project(&self, host: &str, id: &str) -> String {
        self.host(host)
            .and_then(|h| h.projects.iter().find(|p| p.id == id))
            .map(|p| {
                let key = projects::group_key(host, p, &self.links);
                self.names.get(&key).cloned().unwrap_or_else(|| projects::basename(&p.path).to_owned())
            })
            .unwrap_or_default()
    }

    pub fn composer_host(&self) -> Option<&str> {
        match &self.pane {
            Pane::Draft { target: Some(t), .. } => Some(&t.host),
            Pane::Thread(t) => Some(&t.host),
            _ => None,
        }
    }

    pub fn models(&self) -> &[ModelInfo] {
        self.composer_host().and_then(|h| self.host(h)).map(|h| h.models.as_slice()).unwrap_or(&[])
    }

    pub fn current_model(&self) -> Option<&ModelInfo> {
        let key = self.model.as_deref()?;
        self.models().iter().find(|m| m.id == key)
    }

    fn on_incoming(&mut self, msg: Incoming, cx: &mut Context<Self>) {
        let _span = perf::span("host message");
        match msg {
            Incoming::IsLocal { host, config } => {
                if self.host(&host).is_some_and(|h| h.config == config) {
                    self.drop_host(&host, cx);
                    let _ = self.cache.lock().unwrap().forget_lists(&host);
                    if let Some(local) = self.host_mut(hosts::LOCAL) {
                        local.listed_as.insert(host, config);
                    }
                    cx.notify();
                }
            }
            Incoming::Status { host, status, error } => {
                if let Some(h) = self.host_mut(&host) {
                    h.status = status;
                    if status != HostStatus::Connecting {
                        h.error = error;
                    }
                }
                if status == HostStatus::Disconnected {
                    self.blobs.disconnected(&host);
                    self.vcs_asked.retain(|(h, _)| *h != host);
                    self.last_queue.retain(|(h, _), _| *h != host);
                    self.forks.retain(|_, (h, _)| *h != host);
                    self.leaderboard.drop_uploads(&host);
                    if let Some(h) = self.host_mut(&host) {
                        h.outbox.disconnected();
                        h.proxy_update = None;
                        h.update.disconnected();
                        for t in h.threads.iter_mut() {
                            t.running_since = None;
                        }
                    }
                    self.close_spent_update_menu();
                    if self.open().is_some_and(|t| t.host == host) {
                        self.settle_open();
                        self.unrewind(cx);
                        self.drop_screen(cx);
                        if let Pane::Thread(t) = &mut self.pane {
                            t.asks.iter_mut().for_each(|f| f.sent = false);
                            t.show_what_is_held();
                        }
                    }
                }
                if status == HostStatus::Connected && self.open().is_some_and(|t| t.host == host) {
                    self.fetch_open();
                }
                if let Some(s) = self.add_project.as_mut().filter(|_| self.new_project_host.as_deref() == Some(&host)) {
                    if status == HostStatus::Disconnected {
                        s.add_request = None;
                    }
                    if status == HostStatus::Connected {
                        self.request_dirs(true, cx);
                    }
                }
                if status == HostStatus::Connected && self.modal == Some(Modal::Usage) {
                    self.request_usage(cx);
                }
                self.shown_host_status(&host, status, cx);
                if status == HostStatus::Disconnected {
                    let lost: Vec<_> = self.pending.extract_if(.., |p| p.target.host == host).collect();
                    if !lost.is_empty() {
                        self.toast(format!("{}: connection lost, the new thread is a draft again", self.host_name(&host)), cx);
                    }
                    for p in lost {
                        self.unsend_draft(p, cx);
                    }
                    let mut lost: Vec<_> = self.prompts.extract_if(|_, p| p.host == host).collect();
                    if !lost.is_empty() {
                        self.toast(format!("{}: connection lost, the message is back in the draft", self.host_name(&host)), cx);
                    }
                    lost.sort_by_key(|(sent, _)| std::cmp::Reverse(*sent));
                    for (_, p) in lost {
                        self.unsend_prompt(p, cx);
                    }
                }
                if status == HostStatus::Connected && matches!(self.pane, Pane::Draft { .. }) {
                    self.refresh_draft_vcs();
                }
                if status == HostStatus::Connected {
                    self.request(&host, proxy::list_without_samples);
                    self.check_host_update(&host);
                    let (snoozes, pins, seen) = {
                        let cache = self.cache.lock().unwrap();
                        (
                            cache.take_legacy_snoozes(&host).unwrap_or_default(),
                            cache.take_legacy_pins(&host).unwrap_or_default(),
                            cache.take_legacy_seen(&host).unwrap_or_default(),
                        )
                    };
                    for thread_id in snoozes {
                        let id = self.next_id();
                        self.net.send(&host, ClientMessage::SnoozeThread { id, thread_id, snoozed: true, until: None });
                    }
                    for thread_id in pins {
                        let id = self.next_id();
                        self.net.send(&host, ClientMessage::PinThread { id, thread_id, pinned: true });
                    }
                    for (thread_id, updated_at) in seen {
                        let id = self.next_id();
                        self.net.send(&host, ClientMessage::MarkSeen { id, thread_id, updated_at });
                    }
                }
                cx.notify();
            }
            Incoming::Message { host, msg } => self.on_server_message(host, *msg, cx),
        }
        if self.menu == Some(Menu::Send) && !self.is_running() {
            self.close_menu(cx);
        }
        self.resume_open_folder(cx);
    }

    fn on_server_message(&mut self, host: String, msg: ServerMessage, cx: &mut Context<Self>) {
        let redraws_itself = matches!(
            msg,
            ServerMessage::Entry { .. } | ServerMessage::Event { .. } | ServerMessage::Thread { .. } | ServerMessage::VcsStatus { .. }
        );
        if !redraws_itself {
            cx.notify();
        }
        match msg {
            ServerMessage::Hello { service_id, wire, .. } => {
                if let Some(h) = self.host_mut(&host) {
                    h.service_id = Some(service_id).filter(|id| !id.is_empty());
                }
                self.upload_usage(&host);
                self.host_takes_uploads(&host, wire.is_some_and(|wire| wire.uploads), cx);
            }
            ServerMessage::Ok { reply_to } => {
                self.prompts.remove(&reply_to);
                let _ = self.change_answered(&host, reply_to)
                    || self.take_login_reply(&host, reply_to, Ok(()), cx)
                    || self.take_mcp_reply(&host, reply_to, Ok(()), cx)
                    || self.on_host_update_reply(&host, reply_to, Ok(()), cx);
            }
            ServerMessage::Unqueued { thread_id, text, images, .. } => {
                let images = images.into_iter().enumerate().filter_map(|(i, sent)| Attachment::from_wire(sent, i, &host));
                self.give_back((&host, &thread_id), (text, images.collect()), cx);
                if composer_key(&self.pane) == Some((&host, &thread_id)) {
                    self.focus_composer(cx);
                }
            }
            ServerMessage::McpServers { reply_to, servers, path, declared } => {
                self.on_mcp_servers(&host, reply_to, servers, path, declared, cx)
            }
            ServerMessage::McpStatus { reply_to, status } => self.on_mcp_status(&host, reply_to, status),
            ServerMessage::LoginStep { login, step } => self.on_login_step(&host, login, step, cx),
            ServerMessage::Projects { projects, .. } => {
                if let Some(h) = self.host_mut(&host) {
                    h.projects = projects;
                    h.outbox.apply(&mut h.projects, &mut h.threads);
                }
            }
            ServerMessage::ProjectAdded { reply_to, project } => {
                if let Some(h) = self.host_mut(&host)
                    && !h.projects.iter().any(|p| p.id == project.id)
                {
                    h.projects.push(project.clone());
                }
                if let Some(f) = self.open_folder.as_mut().filter(|f| host == hosts::LOCAL && f.request == Some(reply_to)) {
                    f.path = project.path.clone();
                }
                let ours = self.add_project.as_ref().is_some_and(|s| s.add_request == Some(reply_to));
                if ours {
                    match add_project::offer(&self.groups().0, &host, &project.id) {
                        Some(offer) => {
                            if let Some(s) = &mut self.add_project {
                                s.link = Some(offer);
                            }
                        }
                        None => self.add_project = None,
                    }
                    self.focus(self.focus_handle.clone(), cx);
                }
            }
            ServerMessage::Dirs { reply_to, dirs } => {
                self.dir_requests.remove(&reply_to);
                if let Some(s) = self.add_project.as_mut().filter(|s| s.listing.request == Some(reply_to)) {
                    s.listing.dirs = Some(Ok(dirs));
                    s.selected = 0;
                }
            }
            ServerMessage::Models { models, .. } => {
                if let Some(h) = self.host_mut(&host) {
                    h.models = models;
                }
                self.hold_effort();
            }
            ServerMessage::Threads { reply_to, threads, .. } => {
                let was_running = self.is_running();
                let ran: HashSet<String> =
                    self.host(&host).map(|h| h.threads.iter().filter(|t| t.running()).map(|t| t.id.clone()).collect()).unwrap_or_default();
                let ours: Vec<_> = self.pending.iter().filter(|p| p.target.host == host).map(|p| p.thread.clone()).collect();
                let listed_on_connect = reply_to == Some(CONNECT_LIST_ID);
                if let Some(h) = self.host_mut(&host) {
                    if listed_on_connect {
                        h.outbox.host_listed_its_threads(&threads);
                    }
                    h.threads = threads.into();
                    h.outbox.apply(&mut h.projects, &mut h.threads);
                    for t in ours {
                        if !h.threads.iter().any(|x| x.id == t.id) {
                            h.threads.insert(0, t);
                        }
                    }
                }
                if listed_on_connect {
                    self.save_outbox(&host);
                    self.send_changes(&host);
                }
                self.announce_listing(&host, cx);
                self.request_sidebar_vcs(&host, &ran);
                if !was_running && self.is_running() && self.menu == Some(Menu::Base) {
                    self.close_menu(cx);
                }
                if let Pane::Thread(t) = &self.pane
                    && t.host == host
                {
                    let id = t.id.clone();
                    if let Some(pins) = self.summary(&host, &id).map(|s| s.pinned_entries.iter().cloned().collect()) {
                        // MUST KILL: rearchitect: have the host send RunEnd for refused runs so the idle listing needn't end them here
                        let over = was_running && !self.is_running();
                        if let Pane::Thread(t) = &mut self.pane {
                            t.pins = pins;
                        }
                        if over {
                            self.settle_open();
                            self.unrewind(cx);
                        }
                        self.mark_seen(&host, &id);
                        self.sync_asks(cx);
                        for dir in self.thread_dirs(&host, &id) {
                            if over || self.vcs_unknown(&host, &dir) {
                                self.request_vcs(&host, &dir);
                            }
                        }
                    } else {
                        self.leave_pane(cx);
                    }
                }
                self.drop_gone_thread(cx);
            }
            ServerMessage::Thread { reply_to, thread_id, entries, after, sizes } => {
                self.blobs.learn_sizes(sizes);
                match self.is_open(&host, &thread_id) {
                    true => {
                        self.take_history(reply_to, after, entries, cx);
                        cx.notify();
                    }
                    false => self.keep_up(&host, &thread_id, after, entries, cx),
                }
            }
            ServerMessage::Usage { reply_to, buckets } => {
                if self.usage.request == Some(reply_to) {
                    self.usage.buckets.insert(host, buckets);
                } else {
                    self.on_upload_usage(reply_to, &buckets, cx);
                }
            }
            ServerMessage::Proxy { reply_to, proxy } => {
                if let Some(h) = self.host_mut(&host) {
                    h.proxy_update = proxy.update.clone();
                }
                if self.usage.proxy_request == Some(reply_to) {
                    self.usage.proxies.insert(host, proxy);
                } else {
                    self.take_proxy_reply(reply_to, Ok(proxy), cx);
                }
            }
            ServerMessage::Title { reply_to, title, model, input, output, cost, duration_ms } => {
                if self.settings.test_request.take_if(|(id, _)| *id == reply_to).is_some() {
                    self.settings.test_result = Some(Ok(settings::TitleResult { title, model, input, output, cost, duration_ms }));
                }
                if let Some(thread) = self.retitles.remove(&reply_to) {
                    self.titling.remove(&thread);
                }
            }
            ServerMessage::Blob { reply_to, blob_id, mime_type, data } => {
                self.blobs.arrived(&host, reply_to, blob_id, &mime_type, &data);
            }
            ServerMessage::Screen { reply_to, frame, total, offset, data, .. } => {
                let piece = crate::screen::Piece { frame, total: total as usize, offset: offset as usize, data: &data };
                self.on_screen(&host, reply_to, &piece, cx)
            }
            ServerMessage::VcsStatus { path, vcs, dirty, branch, refs, .. } => {
                let at = (host, path);
                self.vcs_asked.remove(&at);
                let info = VcsInfo { vcs, dirty, branch, refs };
                if self.vcs.get(&at) != Some(&info) {
                    self.vcs.insert(at, info);
                    cx.notify();
                }
            }
            ServerMessage::Focus { thread_id } => self.show_thread(&host, &thread_id, cx),
            ServerMessage::Update { version, .. } => self.on_host_update(&host, version),
            ServerMessage::Search { .. }
            | ServerMessage::Hosts { .. }
            | ServerMessage::ThreadSettled { .. }
            | ServerMessage::StoredThread { .. }
            | ServerMessage::ThreadsChanged { .. } => {}
            ServerMessage::ThreadCreated { reply_to, thread } => {
                let pending = self.take_pending(&host, reply_to);
                if let Some(h) = self.host_mut(&host)
                    && !h.threads.iter().any(|t| t.id == thread.id)
                {
                    h.threads.insert(0, (*thread).clone());
                }
                if let Some((_, draft)) = self.forks.remove(&reply_to).filter(|(h, _)| *h == host) {
                    if let Some((text, images)) = draft {
                        let content = input::Content { selection: text.len()..text.len(), text, reversed: false };
                        let _ = self.cache.lock().unwrap().set_draft(&host, &thread.id, &content, &images, None);
                    }
                    self.select_thread(&host, &thread.id, cx);
                }
                if let Some(p) = pending {
                    let open = self.open().is_some_and(|t| t.host == host && t.id == p.thread.id);
                    if thread.id != p.thread.id {
                        if let Some(h) = self.host_mut(&host) {
                            h.threads.retain(|t| t.id != p.thread.id);
                        }
                        self.titling.remove(&(host.clone(), p.thread.id.clone()));
                        self.titling.insert((host.clone(), thread.id.clone()), Instant::now());
                    }
                    if open && thread.id == p.thread.id {
                        self.fetch_open();
                    } else if open {
                        self.select_thread(&host, &thread.id, cx);
                    }
                }
            }
            ServerMessage::Error { reply_to, message } => {
                if reply_to.is_some_and(|id| self.change_answered(&host, id)) {
                    self.request(&host, |id| ClientMessage::ListProjects { id });
                    self.request(&host, |id| ClientMessage::ListThreads { id, since: None, only: None });
                }
                if let Pane::Thread(t) = &mut self.pane
                    && t.fetching.take_if(|f| Some(f.request) == reply_to).is_some()
                {
                    t.show_what_is_held();
                }
                if let Some(blob) = reply_to.and_then(|id| self.blobs.refused(&host, id)) {
                    tracing::info!(%host, %blob, "blob fetch failed: {message}");
                    return;
                }
                if self.settings.test_request.take_if(|(id, _)| Some(*id) == reply_to).is_some() {
                    self.settings.test_result = Some(Err(message));
                    return;
                }
                if let Some(id) = reply_to
                    && (self.take_login_reply(&host, id, Err(message.clone()), cx)
                        || self.take_proxy_reply(id, Err(message.clone()), cx)
                        || self.take_mcp_reply(&host, id, Err(message.clone()), cx)
                        || self.on_host_update_reply(&host, id, Err(message.clone()), cx))
                {
                    return;
                }
                // A host that can't say what its proxy is (a service from before `ListProxy`)
                // has none, as far as the Usage modal goes.
                if reply_to.is_some() && reply_to == self.usage.proxy_request {
                    tracing::info!(%host, "no proxy: {message}");
                    self.usage.proxies.insert(host, dirigent_protocol::Proxy::default());
                    return;
                }
                if let Some(thread) = reply_to.and_then(|id| self.retitles.remove(&id)) {
                    self.titling.remove(&thread);
                }
                if let Some(id) = reply_to.filter(|id| self.dir_requests.remove(id)) {
                    if let Some(s) = self.add_project.as_mut().filter(|s| s.listing.request == Some(id)) {
                        // An older service doesn't know `ListDirs`.
                        let message = if message.starts_with("bad request") {
                            "This host's service can't list directories (too old). Type a full path.".to_owned()
                        } else {
                            message
                        };
                        s.listing.dirs = Some(Err(message));
                    }
                    return;
                }
                if let Some(f) = self.open_folder.take_if(|f| host == hosts::LOCAL && reply_to.is_some() && f.request == reply_to) {
                    self.toast(format!("Can't open {}: {message}", f.path), cx);
                    return;
                }
                if let Some(s) = self.add_project.as_mut().filter(|s| reply_to.is_some() && s.add_request == reply_to) {
                    s.add_request = None;
                    s.error = Some(message);
                    return;
                }
                if let Some(p) = reply_to.and_then(|id| self.take_pending(&host, id)) {
                    self.unsend_draft(p, cx);
                }
                if let Some(p) = reply_to.and_then(|id| self.prompts.remove(&id)) {
                    self.unsend_prompt(p, cx);
                }
                if self.open().and_then(|t| t.rewound.as_ref()).is_some_and(|r| Some(r.request) == reply_to) {
                    self.unrewind(cx);
                }
                if let Some(id) = reply_to {
                    self.forks.remove(&id);
                }
                // A request newer than the host's service (rename, retitle, ...): serde's
                // list of every variant it does know says little.
                let message = if message.starts_with("bad request: unknown variant") {
                    "its service is too old for that; update it".to_owned()
                } else {
                    message
                };
                self.toast(format!("{}: {message}", self.host_name(&host)), cx)
            }
            ServerMessage::Entry { thread_id, entry, sizes } => {
                if self.is_open(&host, &thread_id) {
                    self.blobs.learn_sizes(sizes);
                    self.take_entry(entry, cx);
                    self.redraw_thread(cx);
                } else {
                    self.keep_up(&host, &thread_id, entry.seq.checked_sub(1), vec![entry], cx);
                }
            }
            ServerMessage::Event { thread_id, event } => {
                match &event {
                    Event::Warning { message } => {
                        self.titling.remove(&(host.clone(), thread_id.clone()));
                        self.thread_toast(&host, &thread_id, message, cx);
                    }
                    Event::Titled if !self.retitling(&host, &thread_id) => {
                        self.titling.remove(&(host.clone(), thread_id.clone()));
                        cx.notify();
                    }
                    Event::Screen { .. } => return self.on_screen_event(&host, &thread_id, &event, cx),
                    Event::Queue { .. } => {
                        self.last_queue.insert((host.clone(), thread_id.clone()), event.clone());
                    }
                    Event::RunStart | Event::RunEnd => {
                        self.last_queue.remove(&(host.clone(), thread_id.clone()));
                    }
                    _ => {}
                }
                if let Pane::Thread(t) = &mut self.pane
                    && t.host == host
                    && t.id == thread_id
                    && t.streaming.apply(&event)
                {
                    t.new_output |= !t.list.is_following_tail();
                    let tail = t.timeline.items.len();
                    t.list.remeasure_items(tail..tail + 1);
                    if t.log.is_some() {
                        t.log_list.remeasure();
                        if t.timeline.begins_work(&event) {
                            self.show_latest_log();
                        }
                    }
                    self.redraw_thread(cx);
                }
            }
        }
    }

    fn take_history(&mut self, reply_to: u64, after: Option<u64>, mut entries: Vec<Entry>, cx: &mut Context<Self>) {
        let Pane::Thread(t) = &mut self.pane else { return };
        let (host, id) = (t.host.clone(), t.id.clone());
        let held = t.fetching.take_if(|f| f.request == reply_to).and_then(|f| f.last_held);
        let end = entries.last().map(|e| e.seq).or(after);
        let stale = held.filter(|held| end.is_none_or(|end| *held > end));
        if let Some(to) = stale
            && let Err(e) = self.cache.lock().unwrap().remove_entries(&host, &id, end, to)
        {
            tracing::error!("cache: {e:#}");
        }
        let known = known_already(&t.entries, after, &entries).filter(|_| stale.is_none());
        let takes_long = entries.len() - known.unwrap_or(0) > ENTRIES_AT_ONCE;
        match known {
            Some(known) if known == entries.len() => {}
            Some(known) if !takes_long => {
                for e in entries.split_off(known) {
                    t.fold(e);
                }
                t.reset_keeping_scroll();
            }
            _ if takes_long || t.loading.is_some() => {
                t.streaming.steps.clear();
                if let Some(to) = stale {
                    t.entries.retain(|e| Some(e.seq) <= end || e.seq > to);
                }
                self.stash_log();
                let whole = after.is_none() && takes_long;
                let mut loading = if whole { self.load_history(&host, &id, entries, cx) } else { self.reload(&host, &id, cx) };
                if let Pane::Thread(t) = &mut self.pane {
                    loading.then_fetch = t.loading.take().is_some_and(|l| l.then_fetch);
                    t.loading = Some(loading);
                }
                return;
            }
            _ => {
                let (kept, fresh) = merge_reply(after, entries, std::mem::take(&mut t.entries), stale);
                t.timeline = timeline_of(&kept);
                t.entries = kept;
                for e in fresh {
                    t.fold(e);
                }
                t.reset_keeping_scroll();
            }
        }
        self.settle_history(cx);
        self.load_unsized_images();
    }

    pub fn show_whole(&mut self, whole: Transcript, cx: &mut Context<Self>) {
        let _span = perf::span("rest of thread");
        let Pane::Thread(t) = &mut self.pane else { return };
        let then_fetch = t.loading.take().is_some_and(|l| l.then_fetch);
        let before = t.show_whole(whole);
        match self.scrolls.get(&t.id).filter(|left| !left.is_following_tail()) {
            Some(left) => t.scroll_as(left.clone()),
            None => drop(self.scrolls.insert(t.id.clone(), t.list.clone())),
        }
        let log = self.logs.get(&t.id);
        t.expanded = log.map(|m| m.expanded.clone()).unwrap_or_default();
        t.new_output |= log.is_some_and(|m| m.new_output);
        t.log = t.log.map(|_| thread::TAIL);
        transcripts::drop_in_background(vec![before], cx);
        self.selection.clear();
        self.settle_history(cx);
        match then_fetch {
            true => self.fetch_open(),
            false => self.load_unsized_images(),
        }
        self.redraw_thread(cx);
    }

    fn settle_history(&mut self, cx: &mut Context<Self>) {
        self.end_stale_edit(cx);
        let Pane::Thread(t) = &mut self.pane else { return };
        t.show_what_is_held();
        if let Some(ix) = t.jump_entry.as_deref().and_then(|e| t.item_at(e)) {
            t.jump_entry = None;
            self.jump_to(ix, cx);
        }
        if self.open().is_some_and(|t| t.log.is_some()) {
            self.show_latest_log();
        }
    }

    fn take_entry(&mut self, entry: Entry, cx: &mut Context<Self>) {
        let Pane::Thread(t) = &mut self.pane else { return };
        let folded_by_snapshot = t.entries.last().is_some_and(|e| entry.seq <= e.seq);
        if folded_by_snapshot {
            if matches!(entry.body, Body::Assistant(_)) && !t.streaming.steps.is_empty() {
                t.streaming.steps.clear();
                let tail = t.timeline.items.len();
                t.list.remeasure_items(tail..tail + 1);
                if t.log.is_some() {
                    t.log_list.remeasure();
                }
            }
            return;
        }
        let n = t.timeline.items.len();
        let (changed, log_moves_to) = t.take(entry);
        let m = t.timeline.items.len();
        if m > n {
            t.list.splice(n..n, m - n);
        } else if m < n {
            t.list.splice(m..n, 0);
        }
        if let Some(c) = changed {
            t.list.remeasure_items(c..n.min(m));
        }
        t.new_output |= (m != n || changed.is_some()) && !t.list.is_following_tail();
        t.list.remeasure_items(m..m + 1);
        if t.log.is_some() {
            t.log_list.remeasure();
        }
        if let Some(key) = log_moves_to {
            self.show_log(key);
        }
        self.end_stale_edit(cx);
        self.load_unsized_images();
    }

    pub fn show(&mut self, pane: Pane, cx: &mut Context<Self>) {
        self.set_pane(pane, cx);
        self.menu = None;
        self.selection.clear();
        self.remember_pane();
        self.focus(self.focus_handle.clone(), cx);
        cx.notify();
    }

    fn set_pane(&mut self, pane: Pane, cx: &mut Context<Self>) {
        self.renaming.take_if(|r| matches!(r, Renaming::Project(_) | Renaming::Thread { at: ThreadAt::List, .. }));
        self.add_project = None;
        self.at_sidebar = false;
        let (from, to) = (composer_key(&self.pane), composer_key(&pane));
        let (leaving, entering) = (from != to && from.is_some(), from != to && to.is_some());
        if leaving {
            if self.open().is_some_and(|t| t.editing.is_some()) {
                self.drop_attachments();
            }
            if self.held_send.take().is_some() {
                self.toast("Not sent yet: its files are still uploading", cx);
            }
            self.save_draft(cx);
            self.list_drafts();
        } else {
            self.end_edit(cx);
        }
        self.stash_log();
        self.drop_screen(cx);
        if let Pane::Thread(t) = &mut self.pane {
            let stale = t.visuals.clear();
            self.drop_images(stale, cx);
        }
        if let Pane::Thread(mut left) = std::mem::replace(&mut self.pane, pane) {
            if self.open().is_none_or(|t| t.host != left.host) {
                self.request(&left.host, |id| ClientMessage::LeaveThread { id });
            }
            let (transcript, whole) = (left.take_transcript(), left.shows_whole_thread());
            if whole && !self.is_open(&left.host, &left.id) && self.summary(&left.host, &left.id).is_some() {
                self.keep_transcript(&left.host, &left.id, transcript, cx);
            } else {
                transcripts::drop_in_background(vec![transcript], cx);
            }
        }
        if entering {
            self.load_composer(cx);
        }
    }

    fn remember_pane(&self) {
        let value = match &self.pane {
            Pane::Inbox => "inbox".to_owned(),
            Pane::Workpool => "workpool".to_owned(),
            Pane::Project { group_key } => format!("project\n{group_key}"),
            Pane::Thread(t) => format!("thread\n{}\n{}", t.host, t.id),
            Pane::Projects | Pane::Draft { .. } => return,
        };
        let _ = self.cache.lock().unwrap().set(PANE_KEY, &value);
    }

    fn restore_pane(&mut self, cx: &mut Context<Self>) {
        let Some(value) = self.cache.lock().unwrap().get(PANE_KEY) else { return };
        self.open_pane(&value, cx);
    }

    fn leave_pane(&mut self, cx: &mut Context<Self>) {
        self.show(Pane::Inbox, cx);
        self.at_sidebar = true;
    }

    pub fn leave_shown(&mut self, cx: &mut Context<Self>) {
        if self.add_project.is_some() {
            self.close_add_project(cx);
        } else if self.modal.is_some() {
            self.close_modal(cx);
        } else if self.panel_open() {
            self.toggle_panel(cx);
        } else {
            self.leave_pane(cx);
        }
    }

    pub fn menu_width(&self, width: f32) -> f32 {
        width.min(self.window_width - menu::FRAME_W)
    }

    fn compact_part(&self) -> Part {
        match () {
            _ if self.at_sidebar => Part::Sidebar,
            _ if self.panel_open() => Part::Panel,
            _ => Part::Pane,
        }
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        let back = self.cache.lock().unwrap().get(PANE_KEY);
        self.leave_pane(cx);
        if let Some(value) = back {
            self.open_pane(&value, cx);
            self.remember_pane();
        }
    }

    fn open_pane(&mut self, value: &str, cx: &mut Context<Self>) {
        let parts: Vec<&str> = value.split('\n').collect();
        match parts.as_slice() {
            ["workpool"] => self.set_pane(Pane::Workpool, cx),
            ["project", key] => self.set_pane(Pane::Project { group_key: (*key).to_owned() }, cx),
            ["thread", host, id] if self.summary(host, id).is_some() => {
                let (host, id) = ((*host).to_owned(), (*id).to_owned());
                self.select_thread(&host, &id, cx);
            }
            _ => {}
        }
    }

    fn open_app_link(&mut self, link: &OpenAppLink, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = link.url.strip_prefix("dirigent://image/") {
            return self.view_blob(id, cx);
        }
        let Some(id) = link.url.strip_prefix("dirigent://thread/") else {
            return self.toast(format!("Can't open {}", link.url), cx);
        };
        let prefer = self.open().map(|t| t.host.clone()).unwrap_or_default();
        self.open_by_id(id, &prefer, cx);
    }

    pub fn open_by_id(&mut self, id: &str, prefer: &str, cx: &mut Context<Self>) {
        match self.find_thread(id, prefer).map(|(h, _)| h.to_owned()) {
            Some(host) => self.select_thread(&host, id, cx),
            None => self.toast("Thread not found: it was deleted, or lives on a host this desktop doesn't connect to", cx),
        }
    }

    pub fn show_thread(&mut self, host: &str, id: &str, cx: &mut Context<Self>) {
        if self.summary(host, id).is_some() {
            self.modal = None;
            self.select_thread(host, id, cx);
        }
    }

    pub fn select_thread(&mut self, host: &str, id: &str, cx: &mut Context<Self>) {
        let _span = perf::span("open thread");
        self.stash_log();
        let (transcript, loading) = self.open_transcript(host, id, cx);
        let left_at_its_end = self.scrolls.get(id).is_none_or(ListState::is_following_tail);
        let list = match &loading {
            None => self.scrolls.entry(id.to_owned()).or_insert_with(transcript_list).clone(),
            Some(_) => transcript_list(),
        };
        let mut thread = OpenThread::new(host, id, transcript, list);
        let held = thread.entries.last().map_or(0, |e| e.seq + 1);
        let entries = self.summary(host, id).map_or(0, |s| s.entry_count);
        let holds_no_recent_end = self.connected(host) && entries > held + ENTRIES_AT_ONCE as u64;
        let nothing_worth_showing = if left_at_its_end { holds_no_recent_end } else { loading.is_some() };
        if nothing_worth_showing {
            thread.show_nothing_until_whole();
        }
        thread.loading = loading;
        if let Some(queue) =
            self.last_queue.get(&(host.to_owned(), id.to_owned())).filter(|_| self.summary(host, id).is_some_and(|s| s.running()))
        {
            thread.streaming.apply(queue);
        }
        if let Some(m) = self.logs.get(id).filter(|_| thread.loading.is_none()) {
            thread.expanded = m.expanded.clone();
            thread.new_output |= m.new_output;
        }
        thread.pins = self.summary(host, id).map(|s| s.pinned_entries.iter().cloned().collect()).unwrap_or_default();
        self.set_pane(Pane::Thread(Box::new(thread)), cx);
        if let Some((m, e)) = self.summary(host, id).filter(|s| s.model.is_some()).map(|s| (s.model.clone(), s.effort.clone())) {
            self.model = m;
            self.effort = e;
        }
        self.hold_effort();
        if self.log_on {
            self.show_latest_log();
        }
        self.menu = None;
        self.selection.clear();
        self.remember_pane();
        self.mark_seen(host, id);
        self.sync_asks(cx);
        if !self.is_pending(host, id) {
            self.fetch_open();
        }
        self.request_thread_vcs(host, id);
        self.focus_composer(cx);
        cx.notify();
    }

    fn fetch_open(&mut self) {
        let Pane::Thread(t) = &mut self.pane else { return };
        if let Some(loading) = &mut t.loading {
            loading.then_fetch = true;
            return;
        }
        let host = t.host.clone();
        if !self.connected(&host) {
            return self.net.wake();
        }
        let (rid, sizes_of) = (self.next_id(), self.unsized_images());
        let Pane::Thread(t) = &mut self.pane else { return };
        t.fetching = Some(Fetch { request: rid, last_held: t.entries.last().map(|e| e.seq) });
        self.net.send(
            &host,
            ClientMessage::GetThread {
                id: rid,
                thread_id: t.id.clone(),
                after: end_of_readable_run(&t.entries),
                turns: false,
                sizes_of,
                piece: false,
            },
        );
    }

    pub fn request_vcs(&mut self, host: &str, path: &str) {
        if self.host(host).is_none_or(|h| h.status != HostStatus::Connected) {
            return;
        }
        let id = self.next_id();
        self.vcs_asked.insert((host.to_owned(), path.to_owned()));
        self.net.send(host, ClientMessage::VcsStatus { id, path: path.to_owned() });
    }

    fn vcs_unknown(&self, host: &str, path: &str) -> bool {
        let at = (host.to_owned(), path.to_owned());
        !self.vcs.contains_key(&at) && !self.vcs_asked.contains(&at)
    }

    fn thread_dirs(&self, host: &str, id: &str) -> Vec<String> {
        let Some(s) = self.summary(host, id) else { return vec![] };
        let workspace = s.workspace.clone().filter(|_| !s.workspace_missing);
        self.project_path(host, s).into_iter().chain(workspace).collect()
    }

    fn request_thread_vcs(&mut self, host: &str, id: &str) {
        for dir in self.thread_dirs(host, id) {
            self.request_vcs(host, &dir);
        }
    }

    fn refresh_vcs(&mut self) {
        match &self.pane {
            Pane::Draft { .. } => self.refresh_draft_vcs(),
            Pane::Thread(t) => {
                let (host, id) = (t.host.clone(), t.id.clone());
                self.request_thread_vcs(&host, &id);
            }
            _ => {}
        }
    }

    fn vcs_in_sight(&self) -> bool {
        match &self.pane {
            Pane::Draft { .. } => true,
            Pane::Thread(t) => match self.summary(&t.host, &t.id) {
                Some(s) if s.workspace.is_none() => !s.running(),
                _ => matches!(self.menu, Some(Menu::Workspace | Menu::ConfirmArchive { .. })),
            },
            _ => false,
        }
    }

    fn request_sidebar_vcs(&mut self, host: &str, ran: &HashSet<String>) {
        let mut paths: Vec<String> = vec![];
        for (h, t) in self.inbox_cards().into_iter().chain(self.workpool_cards()) {
            if h != host || t.workspace.is_some() {
                continue;
            }
            let ended = ran.contains(&t.id) && !t.running();
            if (ended || self.vcs_unknown(host, &t.cwd)) && !paths.contains(&t.cwd) {
                paths.push(t.cwd.clone());
            }
        }
        for t in self.drafts.iter().filter_map(|d| d.options.target.as_ref()).filter(|t| t.host == host) {
            if let Some((path, None)) = self.target_vcs(t).filter(|(path, _)| self.vcs_unknown(host, path)) {
                paths.push(path.to_owned());
            }
        }
        for p in paths {
            self.request_vcs(host, &p);
        }
    }

    pub fn vcs_of(&self, host: &str, path: &str) -> Option<&VcsInfo> {
        self.vcs.get(&(host.to_owned(), path.to_owned()))
    }

    pub fn draft_vcs(&self) -> Option<(&Target, &str, Option<&VcsInfo>)> {
        let Pane::Draft { target: Some(t), .. } = &self.pane else { return None };
        self.target_vcs(t).map(|(path, info)| (t, path, info))
    }

    pub fn target_vcs(&self, t: &Target) -> Option<(&str, Option<&VcsInfo>)> {
        let path = self.host(&t.host)?.projects.iter().find(|p| p.id == t.project_id)?.path.as_str();
        Some((path, self.vcs_of(&t.host, path)))
    }

    pub fn working_in(&self, host: &str, path: &str) -> Vec<&ThreadSummary> {
        self.host(host)
            .map(|h| h.threads.iter().filter(|t| t.running() && t.workspace.is_none() && t.cwd == path).collect())
            .unwrap_or_default()
    }

    pub fn set_isolate(&mut self, isolate: bool, cx: &mut Context<Self>) {
        self.isolate = isolate;
        let _ = self.cache.lock().unwrap().set(drafts::LAST_ISOLATE_KEY, if isolate { "1" } else { "0" });
        self.save_draft(cx);
        self.focus_composer(cx);
        cx.notify();
    }

    pub fn toggle_base_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu == Some(Menu::Base) {
            self.close_menu(cx);
        } else if self.open_menu(Menu::Base, cx) {
            self.base_search.update(cx, |input, cx| input.set_text("", window, cx));
            self.focus_search(&self.base_search, cx);
        }
    }

    pub fn base_refs(&self) -> Vec<String> {
        let info = match &self.pane {
            Pane::Draft { .. } => self.draft_vcs().and_then(|(_, _, v)| v),
            Pane::Thread(t) => {
                let s = self.summary(&t.host, &t.id);
                s.and_then(|s| self.project_path(&t.host, s)).and_then(|p| self.vcs_of(&t.host, &p))
            }
            _ => None,
        };
        info.map(|v| v.refs.clone()).unwrap_or_default()
    }

    pub fn filtered_refs(&self, cx: &App) -> Vec<String> {
        let query = self.base_search.read(cx).text().to_lowercase();
        self.base_refs().into_iter().filter(|r| r.to_lowercase().contains(&query)).collect()
    }

    pub fn pick_base(&mut self, base: Option<String>, cx: &mut Context<Self>) {
        match &self.pane {
            Pane::Thread(t) => {
                let (host, id) = (t.host.clone(), t.id.clone());
                self.move_to_workspace(&host, &id, base, cx);
            }
            _ => {
                self.base = base;
                self.set_isolate(true, cx);
            }
        }
        self.menu = None;
        self.focus_composer(cx);
        cx.notify();
    }

    pub fn move_to_workspace(&mut self, host: &str, thread_id: &str, base: Option<String>, cx: &mut Context<Self>) {
        let id = self.next_id();
        self.net.send(host, ClientMessage::MoveToWorkspace { id, thread_id: thread_id.to_owned(), base });
        self.menu = None;
        cx.notify();
    }

    pub fn remove_workspace(&mut self, host: &str, thread_id: &str, detach: bool, cx: &mut Context<Self>) {
        let id = self.next_id();
        self.net.send(host, ClientMessage::RemoveWorkspace { id, thread_id: thread_id.to_owned(), detach });
        self.menu = None;
        cx.notify();
    }

    pub fn archive_with_workspace(&mut self, host: &str, thread_id: &str, detach: bool, at: ThreadAt, cx: &mut Context<Self>) {
        if !self.connected(host) {
            return self.toast_offline_and_reconnect(host, cx);
        }
        self.remove_workspace(host, thread_id, detach, cx);
        if let Some(t) = self.host_mut(host).and_then(|h| h.threads.iter_mut().find(|t| t.id == thread_id)) {
            t.workspace = None;
        }
        self.set_archived(host, thread_id, true, at, cx);
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(until_next_second()).await;
                let alive = this.update(cx, |this, cx| {
                    let second = this_second_ms();
                    let woke_early = second == this.clock;
                    if woke_early {
                        return;
                    }
                    let was_suspended = second - this.clock > SUSPENDED_MS;
                    if was_suspended {
                        this.net.wake();
                    }
                    this.clock = second;
                    this.ticks += 1;
                    if this.ticks % USAGE_REFRESH_SECS == 0 && this.modal == Some(Modal::Usage) {
                        this.usage.catch_up();
                        match this.usage.tab {
                            usage::Tab::Mine if this.usage.at_now() => this.request_usage(cx),
                            usage::Tab::Board => this.fetch_board(cx),
                            usage::Tab::Proxy => this.request_proxy(cx),
                            _ => {}
                        }
                    }
                    if this.ticks % account::CHECK_SECS == 0 {
                        this.sync_forge(cx);
                    }
                    if this.ticks % leaderboard::UPLOAD_EVERY_SECS == 0 {
                        this.upload_all();
                    }
                    if this.ticks % PROXY_UPDATE_CHECK_SECS == 0 {
                        this.check_proxy_updates();
                    }
                    if this.ticks % update::HOST_CHECK_SECS == 0 {
                        this.check_host_updates();
                    }
                    if this.watch.changed() {
                        this.reload_config(cx);
                    }
                    this.titling.retain(|_, since| since.elapsed() < TITLING_TTL);
                    let titling = &this.titling;
                    this.retitles.retain(|_, thread| titling.contains_key(thread));
                    this.tick_update(cx);
                    let rested = this.rested();
                    this.redraw_field(rested && this.ticks.is_multiple_of(ambient::CLOCK_SECS), cx);
                    let vcs_every = if !rested && this.vcs_in_sight() { VCS_REFRESH_SECS } else { VCS_AT_REST_REFRESH_SECS };
                    if this.ticks.is_multiple_of(vcs_every) {
                        this.refresh_vcs();
                    }
                    if rested {
                        cx.notify();
                    } else {
                        this.redraw_parts_that_count_a_running_thread(cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// On Android a focused input opens the on-screen keyboard, over the thread.
    pub fn focus_composer(&self, cx: &mut Context<Self>) {
        if theme::TOUCH { self.focus_root(cx) } else { self.type_message(cx) }
    }

    fn focus_composer_if_shown(&self, cx: &mut Context<Self>) {
        if composer_key(&self.pane).is_some() { self.focus_composer(cx) } else { self.focus_root(cx) }
    }

    pub fn type_message(&self, cx: &mut Context<Self>) {
        let (window, composer) = (self.window, self.composer.focus_handle(cx));
        cx.defer(move |cx| {
            let type_there = |_, window: &mut Window, cx: &mut App| {
                window.focus(&composer, cx);
                window.request_virtual_keyboard();
            };
            window.update(cx, type_there).ok();
        });
    }

    fn focus_search(&self, input: &Entity<TextInput>, cx: &mut Context<Self>) {
        if !theme::TOUCH {
            self.focus(input.focus_handle(cx), cx);
        }
    }

    pub fn focus_root(&self, cx: &mut Context<Self>) {
        self.focus(self.focus_handle.clone(), cx);
    }

    pub fn focus(&self, handle: FocusHandle, cx: &mut Context<Self>) {
        let window = self.window;
        cx.defer(move |cx| {
            window.update(cx, |_, window, cx| window.focus(&handle, cx)).ok();
        });
    }

    pub fn new_draft(&mut self, target: Option<Target>, cx: &mut Context<Self>) {
        if let Some(t) = target.filter(|t| self.target_valid(t)) {
            self.remember_target(&t);
        }
        let options = Options::last_used(&self.cache.lock().unwrap());
        self.show_draft(drafts::new_id(), options, cx);
        self.type_message(cx);
    }

    pub fn open_draft(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(draft) = self.drafts.iter().find(|d| d.id == id).cloned() {
            self.show_draft(draft.id, draft.options, cx);
            self.focus_composer(cx);
        }
    }

    fn show_draft(&mut self, id: String, options: Options, cx: &mut Context<Self>) {
        let target = options.target.filter(|t| self.target_valid(t));
        self.set_pane(Pane::Draft { id, target }, cx);
        (self.model, self.effort) = (options.model, options.effort);
        (self.isolate, self.base) = (options.isolate, options.base);
        self.hold_effort();
        self.menu = None;
        self.selection.clear();
        self.refresh_draft_vcs();
        cx.notify();
    }

    pub fn delete_draft(&mut self, id: &str, cx: &mut Context<Self>) {
        let leaving_saves_it = self.drafting(id);
        if leaving_saves_it {
            self.leave_pane(cx);
        }
        let gone = self.cache.lock().unwrap().draft(drafts::NO_HOST, id);
        for a in gone.into_iter().flat_map(|(_, attachments)| attachments) {
            self.uploads.remove(&a.id);
        }
        let _ = self.cache.lock().unwrap().remove_draft(drafts::NO_HOST, id);
        self.drafts.retain(|d| d.id != id);
        self.menu = None;
        cx.notify();
    }

    pub fn show_draft_menu(&mut self, id: &str, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        self.finish_rename(false, cx);
        self.menu = Some(Menu::DraftActions { id: id.to_owned(), pointer });
        cx.notify();
    }

    pub fn drafting(&self, id: &str) -> bool {
        matches!(&self.pane, Pane::Draft { id: open, .. } if open == id)
    }

    fn list_drafts(&mut self) {
        self.drafts = drafts::load(&self.cache.lock().unwrap());
    }

    fn draft_options(&self) -> Option<Options> {
        let Pane::Draft { target, .. } = &self.pane else { return None };
        Some(Options {
            target: target.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            isolate: self.isolate,
            base: self.base.clone(),
        })
    }

    pub fn new_thread(&mut self, _: &NewThread, _: &mut Window, cx: &mut Context<Self>) {
        if self.add_project.is_some() || self.modal.is_some() || self.onboarding_taking_input() {
            return;
        }
        self.new_draft(None, cx);
    }

    fn remember_target(&self, target: &Target) {
        let _ = self.cache.lock().unwrap().set(drafts::LAST_TARGET_KEY, &format!("{}\n{}", target.host, target.project_id));
    }

    pub(crate) fn last_target(&self) -> Option<Target> {
        Options::last_used(&self.cache.lock().unwrap()).target
    }

    pub(crate) fn target_valid(&self, t: &Target) -> bool {
        self.host(&t.host).is_some_and(|h| h.projects.iter().any(|p| p.id == t.project_id))
    }

    pub fn toggle_target_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu == Some(Menu::Target) {
            self.close_menu(cx);
        } else if self.open_menu(Menu::Target, cx) {
            self.clear_target_search(window, cx);
        }
    }

    fn clear_target_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.groups().0.is_empty() {
            return;
        }
        self.target_search.update(cx, |input, cx| input.set_text("", window, cx));
        self.focus_search(&self.target_search, cx);
    }

    pub fn filtered_targets(&self, cx: &App) -> Vec<projects::Group> {
        projects::search(self.groups().0, self.target_search.read(cx).text())
    }

    pub fn set_target(&mut self, target: Target, cx: &mut Context<Self>) {
        self.remember_target(&target);
        if let Pane::Draft { target: t, .. } = &mut self.pane
            && t.as_ref() != Some(&target)
        {
            *t = Some(target);
            self.base = None;
        }
        self.hold_effort();
        self.save_draft(cx);
        self.sync_uploads(cx);
        self.menu = None;
        self.refresh_draft_vcs();
        self.focus_composer(cx);
        cx.notify();
    }

    fn refresh_draft_vcs(&mut self) {
        if let Some((t, path, _)) = self.draft_vcs() {
            let (host, path) = (t.host.clone(), path.to_owned());
            self.request_vcs(&host, &path);
        }
    }

    pub fn set_archived(&mut self, host: &str, thread_id: &str, archived: bool, at: ThreadAt, cx: &mut Context<Self>) {
        if archived && !self.summary(host, thread_id).is_some_and(|t| self.at_rest(host, t)) {
            return;
        }
        let asking = matches!(&self.menu, Some(Menu::ConfirmArchive { host: h, id, .. }) if h == host && id == thread_id);
        if archived && !asking && self.connected(host) && self.summary(host, thread_id).is_some_and(|t| t.workspace.is_some()) {
            if self.open_menu(Menu::ConfirmArchive { host: host.to_owned(), id: thread_id.to_owned(), at }, cx) {
                self.request_thread_vcs(host, thread_id);
            }
            return;
        }
        let Some(updated_at) = self.summary(host, thread_id).map(|t| t.updated_at) else { return };
        let place = self.inbox_cards().iter().position(|(h, t)| *h == host && t.id == thread_id);
        self.change(host, Change::Archive { thread_id: thread_id.to_owned(), archived, updated_at });
        self.menu = None;
        if archived && at == ThreadAt::Sidebar && self.is_open(host, thread_id) {
            self.open_from_inbox(place.unwrap_or(0), cx);
        }
        cx.notify();
    }

    fn open_from_inbox(&mut self, place: usize, cx: &mut Context<Self>) {
        let cards = self.inbox_cards();
        match cards.get(place).or(cards.last()).map(|(h, t)| ((*h).to_owned(), t.id.clone())) {
            Some((host, id)) => self.select_thread(&host, &id, cx),
            None => {
                // A draft isn't remembered as the last pane: without this, the next launch opens the archived thread.
                self.show(Pane::Inbox, cx);
                self.new_draft(None, cx);
            }
        }
    }

    pub fn delete_thread(&mut self, host: &str, thread_id: &str, cx: &mut Context<Self>) {
        self.change(host, Change::Delete { thread_id: thread_id.to_owned() });
        if self.open().is_some_and(|t| t.host == host && t.id == thread_id) {
            self.leave_pane(cx);
        }
        let _ = self.cache.lock().unwrap().remove_draft(host, thread_id);
        self.menu = None;
        cx.notify();
    }

    pub fn serve_launches(
        &mut self,
        open: Option<String>,
        launches: Option<futures::channel::mpsc::UnboundedReceiver<instance::Launch>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = open {
            self.open_folder = Some(OpenFolder { path, request: None });
            self.resume_open_folder(cx);
        }
        let Some(mut launches) = launches else { return };
        cx.spawn(async move |this, cx| {
            while let Some(launch) = launches.next().await {
                if this.update(cx, |this, cx| this.on_launch(launch, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_launch(&mut self, launch: instance::Launch, cx: &mut Context<Self>) {
        self.bring_forward(cx);
        if let Some(path) = launch.open {
            self.open_folder = Some(OpenFolder { path, request: None });
            self.resume_open_folder(cx);
        }
        cx.notify();
    }

    fn resume_open_folder(&mut self, cx: &mut Context<Self>) {
        let Some(f) = &self.open_folder else { return };
        let Some(local) = self.host(hosts::LOCAL) else { return };
        if let Some(project) = local.projects.iter().find(|p| projects::same_local_path(&p.path, &f.path)) {
            let target = Target { host: hosts::LOCAL.to_owned(), project_id: project.id.clone() };
            self.open_folder = None;
            self.modal = None;
            self.add_project = None;
            self.new_draft(Some(target), cx);
        } else if f.request.is_none() && local.status == HostStatus::Connected {
            let path = f.path.clone();
            let id = self.next_id();
            self.net.send(hosts::LOCAL, ClientMessage::AddProject { id, path });
            if let Some(f) = &mut self.open_folder {
                f.request = Some(id);
            }
        }
    }

    pub fn show_projects(&mut self, cx: &mut Context<Self>) {
        self.show(Pane::Projects, cx);
        if self.groups().0.is_empty() {
            self.open_add_project(cx);
        }
    }

    pub fn new_project_host(&self) -> Option<String> {
        let picked = self.new_project_host.as_ref().filter(|h| self.hosts.iter().any(|s| s.name == **h));
        picked
            .cloned()
            .or_else(|| self.hosts.iter().find(|h| h.status == HostStatus::Connected).or(self.hosts.first()).map(|h| h.name.clone()))
    }

    pub fn pick_new_project_host(&mut self, host: String, cx: &mut Context<Self>) {
        self.new_project_host = Some(host);
        self.menu = None;
        self.set_project_path("~/".to_owned(), cx);
        self.focus(self.path_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub fn open_add_project(&mut self, cx: &mut Context<Self>) {
        self.renaming = None;
        self.add_project = Some(add_project::State::default());
        self.new_project_host = self.new_project_host();
        self.menu = None;
        self.set_project_path("~/".to_owned(), cx);
        self.focus(self.path_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub fn set_project_path(&mut self, text: String, cx: &mut Context<Self>) {
        let (window, input, this) = (self.window, self.path_input.clone(), cx.entity().downgrade());
        cx.defer(move |cx| {
            window.update(cx, |_, window, cx| input.update(cx, |i, cx| i.set_text(&text, window, cx))).ok();
            this.update(cx, |this, cx| this.project_path_changed(cx)).ok();
        });
    }

    fn project_path_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = &mut self.add_project {
            s.selected = 0;
            s.error = None;
            add_project::reveal(s);
        }
        self.request_dirs(false, cx);
        cx.notify();
    }

    fn request_dirs(&mut self, force: bool, cx: &mut Context<Self>) {
        let text = self.path_input.read(cx).text().to_owned();
        let (dir, _) = add_project::split(&text);
        let host = self.new_project_host().unwrap_or_default();
        let id = self.next_id();
        let Some(s) = &mut self.add_project else { return };
        if !force && s.listing.host == host && s.listing.dir == dir && s.listing.request.is_some() {
            return;
        }
        s.listing = add_project::Listing { host: host.clone(), dir: dir.to_owned(), dirs: None, request: (!dir.is_empty()).then_some(id) };
        if !dir.is_empty() {
            self.dir_requests.insert(id);
            self.net.send(&host, ClientMessage::ListDirs { id, path: dir.to_owned() });
        }
    }

    fn move_dir_selection(&mut self, by: i32, cx: &mut Context<Self>) {
        let text = self.path_input.read(cx).text().to_owned();
        let Some(s) = &mut self.add_project else { return };
        let n = s.visible(&text).len();
        if n > 0 {
            s.selected = (s.selected as i32 + by).rem_euclid(n as i32) as usize;
            add_project::reveal(s);
            cx.notify();
        }
    }

    fn enter_dir(&mut self, cx: &mut Context<Self>) {
        let text = self.path_input.read(cx).text().to_owned();
        let Some(s) = &self.add_project else { return };
        if let Some(d) = s.visible(&text).get(s.selected) {
            let path = format!("{}{}/", add_project::split(&text).0, d.name);
            self.set_project_path(path, cx);
        }
    }

    pub fn confirm_add_project(&mut self, cx: &mut Context<Self>) {
        let path = self.path_input.read(cx).text().trim().to_owned();
        let Some(host) = self.new_project_host().filter(|_| !path.is_empty()) else { return };
        let connected = self.host(&host).is_some_and(|h| h.status == HostStatus::Connected);
        let (id, name) = (self.next_id(), self.host_name(&host));
        let Some(s) = self.add_project.as_mut().filter(|s| s.link.is_none() && s.add_request.is_none()) else { return };
        if !connected {
            s.error = Some(format!("{name} is not connected"));
            return cx.notify();
        }
        s.add_request = Some(id);
        s.error = None;
        self.net.send(&host, ClientMessage::AddProject { id, path });
        cx.notify();
    }

    pub fn finish_add_project(&mut self, target: Option<String>, cx: &mut Context<Self>) {
        if self.add_project.as_ref().is_none_or(|s| s.link.is_none()) {
            return;
        }
        let Some(offer) = self.add_project.take().and_then(|s| s.link) else { return };
        if let Some(target) = target {
            self.link_group(&offer.key, Some(&target), cx);
        }
        self.focus(self.focus_handle.clone(), cx);
        cx.notify();
    }

    pub(crate) fn close_add_project(&mut self, cx: &mut Context<Self>) {
        if self.add_project.as_ref().is_some_and(|s| s.link.is_some()) {
            return self.finish_add_project(None, cx);
        }
        self.add_project = None;
        self.focus(self.focus_handle.clone(), cx);
        cx.notify();
    }

    pub fn dim_pressed(&mut self, cx: &mut Context<Self>) {
        if self.menu_dismissed {
            return;
        }
        if self.add_project.is_some() {
            self.close_add_project(cx);
        } else {
            self.close_modal(cx);
        }
    }

    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.modal = Some(Modal::Settings);
        self.menu = None;
        self.fill_settings(cx);
        self.set_settings_tab(self.settings.tab, cx);
    }

    pub fn set_settings_tab(&mut self, tab: settings::Tab, cx: &mut Context<Self>) {
        self.settings.tab = tab;
        if tab == settings::Tab::Hosts {
            self.sync_hosts(cx);
            match self.hosts_tab.form {
                Some(_) => self.focus(self.hosts_tab.name.focus_handle(cx), cx),
                None => self.focus_root(cx),
            }
        } else if tab == settings::Tab::Proxy {
            self.enter_proxy_settings(cx);
        } else if tab == settings::Tab::Mcp {
            self.enter_mcp(cx);
        } else {
            if tab == settings::Tab::Forge {
                self.fetch_forge_picture(cx);
            }
            self.focus(self.focus_handle.clone(), cx);
        }
        cx.notify();
    }

    pub fn open_usage(&mut self, cx: &mut Context<Self>) {
        self.modal = Some(Modal::Usage);
        self.menu = None;
        self.focus(self.focus_handle.clone(), cx);
        self.usage.catch_up();
        self.request_usage(cx);
        if self.usage.tab == usage::Tab::Board {
            self.fetch_board(cx);
        }
    }

    pub fn open_changelog(&mut self, cx: &mut Context<Self>) {
        self.modal = Some(Modal::Changelog);
        self.menu = None;
        self.focus(self.focus_handle.clone(), cx);
        cx.notify();
    }

    fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.modal = None;
        self.menu = None;
        self.cancel_login(cx);
        if self.onboarding.is_none() {
            self.hosts_tab.form = None;
        }
        self.drop_mcp_form();
        self.usage.hover = None;
        self.selection.clear();
        if composer_key(&self.pane).is_some() {
            self.focus_composer(cx);
        } else {
            self.focus(self.focus_handle.clone(), cx);
        }
        cx.notify();
    }

    fn fill_settings(&self, cx: &mut Context<Self>) {
        let (window, settings, config) = (self.window, self.settings.clone(), self.config.clone());
        cx.defer(move |cx| {
            window.update(cx, |_, window, cx| settings.fill(&config, window, cx)).ok();
        });
    }

    fn apply_config(&mut self, config: config::Config, cx: &mut Context<Self>) -> Vec<String> {
        let families_changed = config.fonts.families() != self.config.fonts.families();
        self.config = config;
        match theme::load(&self.config.theme) {
            Ok(t) => self.set_theme_now(t, cx),
            Err(e) => self.toast(format!("{e:#}"), cx),
        }
        let mut missing = vec![];
        if families_changed {
            (self.fonts, missing) = self.config.fonts.resolve(cx);
            self.settings.missing_fonts = missing.clone();
        }
        if theme::set_text_size(self.config.fonts.size())
            && let Pane::Thread(t) = &self.pane
        {
            t.list.remeasure();
            t.log_list.remeasure();
        }
        // The theme and the zoom are statics. gpui keeps a view's frame while nothing it read
        // through an entity changed, and a text input is a view of its own that reads nothing
        // of this one: no view keeps its frame.
        cx.refresh_windows();
        cx.notify();
        missing
    }

    fn reload_config(&mut self, cx: &mut Context<Self>) {
        match config::load_or_write() {
            Ok(c) => {
                for font in self.apply_config(c, cx) {
                    self.toast(format!("font `{font}` is not installed"), cx);
                }
                if self.modal == Some(Modal::Settings) {
                    self.fill_settings(cx);
                }
            }
            Err(e) => self.toast(format!("{e:#}"), cx),
        }
    }

    pub(crate) fn edit_config(&mut self, f: impl FnOnce(&mut config::Config), cx: &mut Context<Self>) {
        let mut c = self.config.clone();
        f(&mut c);
        self.menu = None;
        if let Err(e) = config::save(&c) {
            return self.toast(format!("{e:#}"), cx);
        }
        self.watch.changed();
        self.apply_config(c, cx);
    }

    fn set_theme_now(&self, t: theme::Theme, cx: &mut Context<Self>) {
        theme::set(t);
        let (window, background) = (self.window, theme::background(&t));
        cx.defer(move |cx| {
            window.update(cx, |_, window, _| window.set_background_appearance(background)).ok();
        });
    }

    pub fn set_theme(&mut self, name: String, cx: &mut Context<Self>) {
        self.edit_config(|c| c.theme = name, cx);
    }

    pub fn set_title_model(&mut self, key: String, cx: &mut Context<Self>) {
        self.edit_config(|c| c.title.model = key, cx);
    }

    pub fn set_title_reasoning(&mut self, level: String, cx: &mut Context<Self>) {
        self.edit_config(|c| c.title.reasoning = level, cx);
    }

    pub fn step_text_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let size = self.config.fonts.size();
        let next = if delta > 0. { size.floor() + 1. } else { size.ceil() - 1. };
        self.set_text_size(next.clamp(config::MIN_SIZE, config::MAX_SIZE), cx);
    }

    fn set_text_size(&mut self, size: f32, cx: &mut Context<Self>) {
        if size != self.config.fonts.size() {
            self.edit_config(|c| c.fonts.set_size(size), cx);
        }
    }

    fn text_bigger(&mut self, _: &TextBigger, _: &mut Window, cx: &mut Context<Self>) {
        self.step_text_size(1., cx);
    }

    fn text_smaller(&mut self, _: &TextSmaller, _: &mut Window, cx: &mut Context<Self>) {
        self.step_text_size(-1., cx);
    }

    fn text_reset(&mut self, _: &TextReset, _: &mut Window, cx: &mut Context<Self>) {
        self.set_text_size(theme::DESIGN_SIZE, cx);
    }

    pub fn toggle_server_compaction(&mut self, cx: &mut Context<Self>) {
        self.edit_config(|c| c.compaction.server = !c.compaction.server, cx);
    }

    pub fn toggle_message_threads(&mut self, cx: &mut Context<Self>) {
        self.edit_config(|c| c.claude.message_threads = !c.claude.message_threads, cx);
    }

    fn toggle_performance(&mut self, _: &TogglePerformance, _: &mut Window, cx: &mut Context<Self>) {
        self.performance_overlay = !self.performance_overlay;
        cx.notify();
    }

    pub fn set_background(&mut self, pattern: Pattern, cx: &mut Context<Self>) {
        self.edit_config(|c| c.background.pattern = pattern, cx);
    }

    pub fn toggle_background_reach(&mut self, cx: &mut Context<Self>) {
        let reach = if self.config.background.reach == Reach::Full { Reach::Edge } else { Reach::Full };
        self.edit_config(|c| c.background.reach = reach, cx);
    }

    fn field_spec(&self, window: &Window) -> Option<ambient::Spec> {
        let bg = self.config.background;
        if bg.pattern == Pattern::Off {
            return None;
        }
        let view = window.viewport_size();
        let width = if self.onboarding.is_some() || bg.reach == Reach::Full || theme::compact() {
            view.width
        } else {
            u(self.sidebar_width + 2. * theme::GUTTER).min(view.width)
        };
        Some(ambient::Spec::rounded(bg.pattern, f32::from(width), f32::from(view.height), window.scale_factor(), theme::t().pattern))
    }

    fn redraw_field(&mut self, tick: bool, cx: &mut Context<Self>) {
        let Some(spec) = self.field.due(tick) else { return };
        let now = std::time::UNIX_EPOCH.elapsed().map(|d| d.as_secs_f64() * 1000.).unwrap_or(0.);
        let image = cx.background_spawn(async move { ambient::draw(spec, now) });
        cx.spawn(async move |this, cx| {
            let image = image.await;
            this.update(cx, |this, cx| {
                if let Some(old) = this.field.show(spec, image) {
                    cx.drop_image(old, None);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn island(&self, part: Part) -> AnyElement {
        self.islands.element(part)
    }

    fn take_drawn_frames(&self, cx: &mut Context<Self>) {
        if self.perf.take_drawn_frames(self.performance_overlay, cx) == perf::Overlay::Stale {
            // After this frame: it is being drawn, and takes no notification.
            let perf = self.islands.id(Part::Perf);
            cx.defer(move |cx| cx.notify(perf));
        }
    }

    pub fn redraw(&self, part: Part, cx: &mut Context<Self>) {
        self.islands.redraw(part, cx);
    }

    fn redraw_thread(&mut self, cx: &mut Context<Self>) {
        self.settle_panel();
        self.redraw(Part::Pane, cx);
        self.redraw(Part::Panel, cx);
    }

    fn rested(&self) -> bool {
        self.last_input.get().elapsed() >= AT_REST_AFTER_INPUT
    }

    fn redraw_parts_that_count_a_running_thread(&mut self, cx: &mut Context<Self>) {
        if self.hosts.iter().any(|h| h.threads.iter().any(|t| t.running())) {
            self.redraw(Part::Sidebar, cx);
        }
        let family_runs = match self.open() {
            Some(open) => match self.lineage(&open.host, &open.id) {
                Some(family) => family.iter().any(|n| matches!(n.line, orchestra::Line::Thread(_, t) if t.running())),
                None => self.is_running(),
            },
            None => true,
        };
        if family_runs {
            self.redraw_thread(cx);
        }
    }

    pub fn render_part(&mut self, part: Part, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.take_drawn_frames(cx);
        menu::Nav::begin(menu::Renderer::Part(part), self.menu.as_ref(), cx);
        let shown = match part {
            Part::Sidebar => sidebar::content(self, window, cx).into_any_element(),
            Part::Pane => {
                let _span = perf::span("pane");
                self.selection.forget_laid(Doc::Thread);
                self.settle_jump(window);
                self.keep_edit_in_view(window);
                if let Pane::Thread(t) = &mut self.pane {
                    t.visuals.spec = Some(visual::Spec::new(window.scale_factor(), &self.fonts));
                }
                match &self.pane {
                    Pane::Thread(_) | Pane::Draft { .. } => thread::render(self, window, cx),
                    _ => lists::render(self, window, cx),
                }
                .into_any_element()
            }
            Part::Panel => {
                self.selection.forget_laid(Doc::Log);
                thread::side_panel(self, cx).into_any_element()
            }
            Part::Perf => perf::overlay(self),
        };
        let doc = match part {
            Part::Pane if theme::TOUCH => Doc::Thread,
            Part::Panel if theme::TOUCH => Doc::Log,
            _ => return shown,
        };
        div().size_full().child(shown).child(self.selection.touch_controls(doc)).into_any()
    }

    pub fn render_with_visuals(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let _span = perf::span("thread item");
        self.load_images_near(ix);
        let rendered = thread::render_item(self, ix, cx);
        let Pane::Thread(t) = &mut self.pane else { return rendered };
        let draw = |(html, spec): (gpui::SharedString, visual::Spec)| {
            let drawing = cx.background_spawn({
                let (html, spec) = (html.clone(), spec.clone());
                async move { visual::draw(&html, &spec) }
            });
            (html, spec, drawing)
        };
        let drawings: Vec<_> = t.visuals.due().into_iter().map(draw).collect();
        let deadline = Instant::now() + VISUAL_WAIT;
        let mut drawn_in_time = false;
        for (html, spec, drawing) in drawings {
            let left = deadline.saturating_duration_since(Instant::now());
            match cx.foreground_executor().block_with_timeout(left, drawing) {
                Ok(picture) => {
                    drawn_in_time |= picture.is_some();
                    self.show_visual(html, &spec, picture, cx);
                }
                Err(drawing) => cx
                    .spawn(async move |this, cx| {
                        let picture = drawing.await;
                        this.update(cx, |this, cx| {
                            this.show_visual(html, &spec, picture, cx);
                            cx.notify();
                        })
                        .ok();
                    })
                    .detach(),
            }
        }
        if drawn_in_time { thread::render_item(self, ix, cx) } else { rendered }
    }

    fn show_visual(&mut self, html: gpui::SharedString, spec: &visual::Spec, picture: Option<visual::Picture>, cx: &mut Context<Self>) {
        let Pane::Thread(t) = &mut self.pane else { return };
        let stale = t.visuals.show(html, spec, picture);
        self.drop_images(stale.into_iter().collect(), cx);
    }

    /// Takes `images` out of gpui's atlas as the next frame starts: until then the frame on
    /// screen may show them.
    fn drop_images(&self, images: Vec<visual::StaleImage>, cx: &mut Context<Self>) {
        if images.is_empty() {
            return;
        }
        let handle = self.window;
        cx.defer(move |cx| {
            let drop = |window: &mut Window, cx: &mut App| images.into_iter().for_each(|image| cx.drop_image(image.0, Some(&mut *window)));
            handle.update(cx, |_, window, _| window.on_next_frame(drop)).ok();
        });
    }

    pub fn toggle_tool(&mut self, name: &str, cx: &mut Context<Self>) {
        self.edit_config(
            |c| match name {
                "async_bash" => c.tools.async_bash = !c.tools.async_bash,
                "bash_background" => c.tools.bash_background = !c.tools.bash_background,
                "ask_user" => c.tools.ask_user = !c.tools.ask_user,
                "dirigent" => c.tools.dirigent = !c.tools.dirigent,
                "computer" => c.tools.computer = !c.tools.computer,
                "codemode" => c.tools.codemode = !c.tools.codemode,
                _ => {}
            },
            cx,
        );
    }

    pub fn panel_open(&self) -> bool {
        let Some(t) = self.open() else { return false };
        match t.panel {
            Panel::Open => true,
            Panel::Closed => false,
            Panel::Auto if theme::compact() => false,
            Panel::Auto => {
                t.screen.is_some() || t.log.is_some() || (self.panel_shows(PanelPart::Lineage) && self.lineage(&t.host, &t.id).is_some())
            }
        }
    }

    pub fn panel_shows(&self, part: PanelPart) -> bool {
        self.panel_hidden != Some(part)
    }

    pub fn toggle_panel_part(&mut self, part: PanelPart, cx: &mut Context<Self>) {
        let hidden = match self.panel_hidden {
            Some(p) if p == part => None,
            Some(_) => return,
            None => Some(part),
        };
        if let Pane::Thread(t) = &mut self.pane {
            t.panel = Panel::Open;
        }
        self.set_panel_hidden(hidden);
        self.focus_composer(cx);
        cx.notify();
    }

    fn set_panel_hidden(&mut self, hidden: Option<PanelPart>) {
        self.panel_hidden = hidden;
        let key = match hidden {
            Some(PanelPart::Lineage) => "lineage",
            Some(PanelPart::Log) => "log",
            None => "",
        };
        let _ = self.cache.lock().unwrap().set(PANEL_HIDDEN_KEY, key);
        if hidden == Some(PanelPart::Log) {
            self.stash_log();
            if let Pane::Thread(t) = &mut self.pane {
                t.log = None;
            }
        }
    }

    pub fn toggle_panel(&mut self, cx: &mut Context<Self>) {
        if self.panel_open() {
            self.close_panel();
        } else if let Pane::Thread(t) = &mut self.pane {
            t.panel = Panel::Open;
            self.log_on = true;
            self.show_latest_log();
        }
        cx.notify();
    }

    fn close_panel(&mut self) {
        self.stash_log();
        if let Pane::Thread(t) = &mut self.pane {
            t.panel = Panel::Closed;
            t.log = None;
            self.log_on = false;
        }
    }

    fn settle_panel(&mut self) {
        if self.panel_open() && self.open().is_some_and(|t| t.log.is_none()) {
            self.show_latest_log();
        }
    }

    fn latest_work(&self) -> Option<usize> {
        let t = self.open()?;
        match t.timeline.open_work() {
            Some(i) => Some(i),
            None if self.is_running() => Some(thread::TAIL),
            None => t.timeline.latest_work(),
        }
    }

    fn show_latest_log(&mut self) {
        if !self.panel_shows(PanelPart::Log) {
            return;
        }
        if let Some(key) = self.latest_work() {
            self.show_log(key);
        }
    }

    fn sync_asks(&mut self, cx: &mut Context<Self>) {
        let Pane::Thread(t) = &self.pane else { return };
        let asks = self.summary(&t.host, &t.id).map(|s| s.asks.clone()).unwrap_or_default();
        let mut forms = vec![];
        let Pane::Thread(t) = &mut self.pane else { return };
        for ask in asks {
            if let Some(i) = t.asks.iter().position(|f| f.ask.id == ask.id) {
                forms.push(t.asks.remove(i));
                continue;
            }
            let custom = ask
                .questions
                .iter()
                .enumerate()
                .map(|(qi, q)| {
                    (q.allow_custom || q.options.is_empty()).then(|| {
                        let input =
                            cx.new(|cx| TextInput::new(cx, if q.options.is_empty() { "Your answer" } else { "Something else" }, true));
                        let (ask_id, qi) = (ask.id.clone(), qi);
                        cx.subscribe(&input, {
                            let ask_id = ask_id.clone();
                            move |this, _, _: &Submitted, cx| this.next_ask_tab(&ask_id, cx)
                        })
                        .detach();
                        if !q.multi {
                            cx.subscribe(&input, move |this, input, _: &input::UserEdited, cx| {
                                if !input.read(cx).text().trim().is_empty() {
                                    this.with_ask(&ask_id, cx, |f| f.picked[qi].clear());
                                }
                            })
                            .detach();
                        }
                        input
                    })
                })
                .collect();
            forms.push(AskForm { picked: vec![HashSet::new(); ask.questions.len()], custom, ask, current: 0, sent: false });
        }
        t.asks = forms;
        cx.notify();
    }

    fn with_ask(&mut self, ask_id: &str, cx: &mut Context<Self>, f: impl FnOnce(&mut AskForm)) {
        if let Pane::Thread(t) = &mut self.pane
            && let Some(form) = t.asks.iter_mut().find(|f| f.ask.id == ask_id && !f.sent)
        {
            f(form);
            cx.notify();
        }
    }

    pub fn pick_option(&mut self, ask_id: &str, question: usize, option: usize, cx: &mut Context<Self>) {
        let mut clear = None;
        self.with_ask(ask_id, cx, |form| {
            let multi = form.ask.questions[question].multi;
            let picked = &mut form.picked[question];
            if !picked.remove(&option) {
                if !multi {
                    picked.clear();
                    clear = form.custom[question].clone();
                }
                picked.insert(option);
            }
        });
        if let Some(input) = clear {
            let window = self.window;
            cx.defer(move |cx| {
                window.update(cx, |_, window, cx| input.update(cx, |i, cx| i.set_text("", window, cx))).ok();
            });
        }
        self.focus_composer(cx);
        cx.notify();
    }

    pub fn show_ask_tab(&mut self, ask_id: &str, question: usize, cx: &mut Context<Self>) {
        let mut input = None;
        self.with_ask(ask_id, cx, |form| {
            form.current = question.min(form.ask.questions.len() - 1);
            input = form.custom[form.current].clone();
        });
        match input {
            Some(input) => self.focus(input.focus_handle(cx), cx),
            None => self.focus_composer(cx),
        }
    }

    pub fn next_ask_tab(&mut self, ask_id: &str, cx: &mut Context<Self>) {
        let Pane::Thread(t) = &self.pane else { return };
        let Some(form) = t.asks.iter().find(|f| f.ask.id == ask_id && !f.sent) else { return };
        let (next, complete) = (form.next_unanswered(cx), form.complete(cx));
        if let Some(i) = next {
            self.show_ask_tab(ask_id, i, cx);
            if theme::TOUCH {
                self.focus_root(cx);
            }
        } else if complete {
            self.answer_ask(ask_id, cx);
        }
    }

    pub fn answer_ask(&mut self, ask_id: &str, cx: &mut Context<Self>) {
        self.send_ask(ask_id, true, cx);
    }

    pub fn dismiss_ask(&mut self, ask_id: &str, cx: &mut Context<Self>) {
        self.send_ask(ask_id, false, cx);
    }

    pub fn insert_ask(&mut self, ask_id: &str, window: &Window, cx: &mut Context<Self>) {
        let id = self.next_id();
        let Pane::Thread(t) = &mut self.pane else { return };
        let Some(form) = t.asks.iter_mut().find(|f| f.ask.id == ask_id && !f.sent) else { return };
        form.sent = true;
        let (draft, cursor) = view::draft_reply(&form.ask.questions, &form.answers(cx));
        let (host, thread_id) = (t.host.clone(), t.id.clone());
        self.net.send(&host, ClientMessage::Answer { id, thread_id, ask_id: ask_id.to_owned(), answers: None, silent: true });
        self.composer.update(cx, |input, cx| {
            let before = input.text().trim_end();
            let before = if before.is_empty() { String::new() } else { format!("{before}\n\n") };
            input.set_text(&format!("{before}{draft}"), window, cx);
            input.move_to(before.len() + cursor, window, cx);
        });
        self.save_draft(cx);
        self.type_message(cx);
        cx.notify();
    }

    pub fn set_ask_height(&mut self, h: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let Pane::Thread(t) = &mut self.pane else { return };
        if (t.ask_h - h).abs() < px(0.5) {
            return;
        }
        t.ask_h = h;
        let tail = t.timeline.items.len();
        t.list.remeasure_items(tail..tail + 1);
        cx.defer_in(window, |_, _, cx| cx.notify());
    }

    fn send_ask(&mut self, ask_id: &str, answer: bool, cx: &mut Context<Self>) {
        let id = self.next_id();
        let Pane::Thread(t) = &mut self.pane else { return };
        let Some(form) = t.asks.iter_mut().find(|f| f.ask.id == ask_id && !f.sent) else { return };
        form.sent = true;
        let answers = answer.then(|| form.answers(cx));
        t.streaming.echo_answer(ask_id, &form.ask.questions, answers.as_deref());
        let tail = t.timeline.items.len();
        t.list.remeasure_items(tail..tail + 1);
        let (host, thread_id) = (t.host.clone(), t.id.clone());
        self.net.send(&host, ClientMessage::Answer { id, thread_id, ask_id: ask_id.to_owned(), answers, silent: false });
        self.focus_composer(cx);
        cx.notify();
    }

    fn schedule_apply(&mut self, cx: &mut Context<Self>) {
        self.config_edit += 1;
        let edit = self.config_edit;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            this.update(cx, |this, cx| {
                if this.config_edit == edit {
                    this.apply_config_fields(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn apply_config_fields(&mut self, cx: &mut Context<Self>) {
        let read = |i: &Entity<TextInput>| i.read(cx).text().trim().to_owned();
        let s = &self.settings;
        let (ui, prose, code, prompt) = (read(&s.font_ui), read(&s.font_prose), read(&s.font_code), read(&s.prompt));
        self.edit_config(
            |c| {
                for (slot, value) in
                    [(&mut c.fonts.ui, ui), (&mut c.fonts.prose, prose), (&mut c.fonts.code, code), (&mut c.title.prompt, prompt)]
                {
                    if !value.is_empty() {
                        *slot = value;
                    }
                }
            },
            cx,
        );
    }

    pub fn toggle_title_test(&mut self, cx: &mut Context<Self>) {
        self.settings.testing = !self.settings.testing;
        if self.settings.testing {
            self.focus(self.settings.sample.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub fn run_title_test(&mut self, cx: &mut Context<Self>) {
        if self.settings.test_request.is_some() {
            return;
        }
        let text = self.settings.sample.read(cx).text().trim().to_owned();
        if text.is_empty() {
            return;
        }
        let Some(host) = self.default_host().map(|h| h.name.clone()) else { return };
        let id = self.next_id();
        self.settings.test_request = Some((id, Instant::now()));
        self.settings.test_result = None;
        self.net.send(&host, ClientMessage::GenerateTitle { id, title: self.config.title.clone(), text });
        cx.notify();
    }

    pub fn titling(&self, host: &str, id: &str) -> bool {
        self.titling.contains_key(&(host.to_owned(), id.to_owned()))
    }

    pub(crate) fn sync_hosts(&mut self, cx: &mut Context<Self>) {
        let wanted = match hosts::load() {
            Ok(h) => h,
            Err(e) => return self.toast(format!("{e:#}"), cx),
        };
        dirigent_service::tunnel::retain(wanted.values().map(|h| h.url.as_str()));
        let stale: Vec<String> = self
            .hosts
            .iter()
            .filter(|h| h.name != hosts::LOCAL && wanted.get(&h.name) != Some(&h.config))
            .map(|h| h.name.clone())
            .collect();
        for name in stale {
            self.drop_host(&name, cx);
            if !wanted.contains_key(&name) {
                self.links.retain(|(h, _), _| *h != name);
                let _ = self.cache.lock().unwrap().remove_host(&name);
                self.transcripts.forget(&name);
            }
        }
        for h in &mut self.hosts {
            h.listed_as.retain(|name, config| wanted.get(name) == Some(config));
        }
        for (name, host) in wanted {
            if !self.hosts.iter().any(|h| h.name == name || h.listed_as.contains_key(&name)) {
                self.hosts.push(host_state(&self.cache.lock().unwrap(), &name, &host));
                self.net.add(name, host);
            }
        }
        cx.notify();
    }

    fn drop_host(&mut self, name: &str, cx: &mut Context<Self>) {
        self.net.remove(name);
        self.hosts.retain(|h| h.name != name);
        self.blobs.disconnected(name);
        self.host_removed(name);
        self.vcs_asked.retain(|(h, _)| h != name);
        if self.open().is_some_and(|t| t.host == name) {
            self.set_pane(Pane::Inbox, cx);
            self.at_sidebar = true;
        }
        self.close_spent_update_menu();
    }

    pub(crate) fn rename_host(&mut self, old: &str, new: &str, cx: &mut Context<Self>) {
        let open = self.open().filter(|t| t.host == old).map(|t| t.id.clone());
        if open.is_some() {
            self.set_pane(Pane::Inbox, cx);
        }
        let moved = self.cache.lock().unwrap().rename_host(old, new);
        [old, new].into_iter().for_each(|host| self.transcripts.forget(host));
        if let Err(e) = moved {
            self.toast(format!("{e:#}"), cx);
        }
        self.links = std::mem::take(&mut self.links)
            .into_iter()
            .map(|((host, project), group)| ((if host == old { new.to_owned() } else { host }, project), group))
            .collect();
        if let Some(t) = self.last_target().filter(|t| t.host == old) {
            self.remember_target(&Target { host: new.to_owned(), ..t });
        }
        if let Pane::Draft { target: Some(t), .. } = &mut self.pane
            && t.host == old
        {
            t.host = new.to_owned();
        }
        self.list_drafts();
        self.sync_hosts(cx);
        if let Some(id) = open {
            self.select_thread(new, &id, cx);
        }
    }

    pub fn remove_project(&mut self, host: &str, project_id: &str, cx: &mut Context<Self>) {
        self.change(host, Change::RemoveProject { project_id: project_id.to_owned() });
        let _ = self.cache.lock().unwrap().set_link(host, project_id, None);
        self.links.remove(&(host.to_owned(), project_id.to_owned()));
        self.menu = None;
        cx.notify();
    }

    pub fn link_group(&mut self, group_key: &str, target_key: Option<&str>, cx: &mut Context<Self>) {
        self.relink(group_key, None, target_key);
        if let Some(t) = target_key
            && let Some(name) = self.names.get(group_key).cloned()
        {
            self.set_name(group_key, None);
            if !self.names.contains_key(t) {
                self.set_name(t, Some(name));
            }
        }
        self.menu = None;
        cx.notify();
    }

    pub fn link_into(&mut self, group_key: &str, other_key: &str, cx: &mut Context<Self>) {
        self.relink(other_key, None, Some(group_key));
        self.expanded_projects.remove(other_key);
        self.expanded_projects.insert(group_key.to_owned());
        self.menu = None;
        self.focus_root(cx);
        cx.notify();
    }

    pub fn unlink_member(&mut self, host: &str, project_id: &str, cx: &mut Context<Self>) {
        let Some(key) = self.groups().0.into_iter().find(|g| g.has(host, project_id)).map(|g| g.key) else { return };
        self.relink(&key, Some((host, project_id)), None);
        cx.notify();
    }

    fn relink(&mut self, group_key: &str, only: Option<(&str, &str)>, target_key: Option<&str>) {
        let (groups, _) = self.groups();
        let Some(group) = groups.iter().find(|g| g.key == group_key) else {
            return;
        };
        for m in group.members.iter().filter(|m| only.is_none_or(|(h, id)| m.host == h && m.project.id == id)) {
            let _ = self.cache.lock().unwrap().set_link(&m.host, &m.project.id, target_key);
            let k = (m.host.clone(), m.project.id.clone());
            match target_key {
                Some(t) => {
                    self.links.insert(k, t.to_owned());
                }
                None => {
                    self.links.remove(&k);
                }
            }
        }
        let mut new: Vec<String> = group.members.iter().map(|m| projects::group_key(&m.host, &m.project, &self.links)).collect();
        new.sort_by_key(|k| k != group_key);
        self.pinned_projects = projects::rekey(&self.pinned_projects, group_key, &new);
        self.group_order = projects::rekey(&self.group_order, group_key, &new);
        self.save_pins();
        self.save_order();
    }

    pub fn toggle_project_expanded(&mut self, group_key: &str, cx: &mut Context<Self>) {
        if !self.expanded_projects.remove(group_key) {
            self.expanded_projects.insert(group_key.to_owned());
        }
        cx.notify();
    }

    pub fn open_link_picker(&mut self, group_key: &str, cx: &mut Context<Self>) {
        self.menu = Some(Menu::Link { group_key: group_key.to_owned() });
        let (window, input) = (self.window, self.link_search.clone());
        cx.defer(move |cx| {
            window.update(cx, |_, window, cx| input.update(cx, |i, cx| i.set_text("", window, cx))).ok();
        });
        self.focus_search(&self.link_search, cx);
        cx.notify();
    }

    pub fn link_candidates(&self, group_key: &str, cx: &App) -> Vec<projects::Group> {
        let others = self.groups().0.into_iter().filter(|g| g.key != group_key).collect();
        projects::search(others, self.link_search.read(cx).text())
    }

    pub fn groups(&self) -> (Vec<projects::Group>, Vec<(String, ThreadSummary)>) {
        projects::groups(&self.hosts, &self.links, &self.names, &self.group_order)
    }

    pub fn start_rename(&mut self, group_key: &str, cx: &mut Context<Self>) {
        let name = self.groups().0.into_iter().find(|g| g.key == group_key).map(|g| g.name).unwrap_or_default();
        self.begin_rename(Renaming::Project(group_key.to_owned()), name, cx);
    }

    pub fn start_thread_rename(&mut self, host: &str, id: &str, at: ThreadAt, cx: &mut Context<Self>) {
        let name = self.summary(host, id).and_then(|t| t.name.clone()).unwrap_or_default();
        self.begin_rename(Renaming::Thread { host: host.to_owned(), id: id.to_owned(), at }, name, cx);
    }

    fn begin_rename(&mut self, target: Renaming, name: String, cx: &mut Context<Self>) {
        self.renaming = Some(target);
        self.menu = None;
        let (window, input) = (self.window, self.rename_input.clone());
        cx.defer(move |cx| {
            window.update(cx, |_, window, cx| input.update(cx, |i, cx| i.set_text(&name, window, cx))).ok();
        });
        self.focus(self.rename_input.focus_handle(cx), cx);
        cx.notify();
    }

    pub fn finish_rename(&mut self, refocus: bool, cx: &mut Context<Self>) {
        let Some(target) = self.renaming.take() else { return };
        let name = self.rename_input.read(cx).text().trim().to_owned();
        match target {
            Renaming::Project(key) => {
                let dir_name = self.groups().0.into_iter().find(|g| g.key == key).map(|g| g.dir_name);
                let name = Some(name).filter(|n| !n.is_empty() && Some(n) != dir_name.as_ref());
                self.set_name(&key, name);
            }
            Renaming::Thread { host, id, .. } => self.rename_thread(&host, &id, name),
        }
        if refocus {
            self.focus(self.focus_handle.clone(), cx);
        }
        cx.notify();
    }

    fn rename_thread(&mut self, host: &str, thread_id: &str, name: String) {
        if name.is_empty() || self.summary(host, thread_id).is_none_or(|t| t.name.as_ref() == Some(&name)) {
            return;
        }
        self.titling.remove(&(host.to_owned(), thread_id.to_owned()));
        self.change(host, Change::Rename { thread_id: thread_id.to_owned(), name });
    }

    pub fn show_thread_menu(&mut self, host: &str, id: &str, at: ThreadAt, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        self.finish_rename(false, cx);
        if thread::menu_has_actions(at) {
            self.request_thread_vcs(host, id);
        }
        self.menu = Some(Menu::ThreadActions { host: host.to_owned(), id: id.to_owned(), at, pointer });
        cx.notify();
    }

    pub fn thread_menu_open(&self, host: &str, id: &str, at: ThreadAt) -> bool {
        match &self.menu {
            Some(
                Menu::ThreadActions { host: h, id: i, at: a, .. }
                | Menu::ConfirmArchive { host: h, id: i, at: a }
                | Menu::Snooze { host: h, id: i, at: a, .. },
            ) => h == host && i == id && *a == at,
            _ => false,
        }
    }

    pub fn retitling(&self, host: &str, thread_id: &str) -> bool {
        self.retitles.values().any(|(h, t)| h == host && t == thread_id)
    }

    pub fn retitle(&mut self, host: &str, thread_id: &str, cx: &mut Context<Self>) {
        self.menu = None;
        if self.retitling(host, thread_id) {
            return cx.notify();
        }
        let id = self.next_id();
        let TitleGen { model, reasoning, .. } = self.config.title.clone();
        self.net.send(host, ClientMessage::RetitleThread { id, thread_id: thread_id.to_owned(), model, reasoning });
        let thread = (host.to_owned(), thread_id.to_owned());
        self.titling.insert(thread.clone(), Instant::now());
        self.retitles.insert(id, thread);
        cx.notify();
    }

    fn set_name(&mut self, key: &str, name: Option<String>) {
        let _ = self.cache.lock().unwrap().set_project_name(key, name.as_deref());
        match name {
            Some(n) => self.names.insert(key.to_owned(), n),
            None => self.names.remove(key),
        };
    }

    pub fn pinned_keys(&self) -> Vec<String> {
        let (groups, _) = self.groups();
        projects::pinned(&groups, &self.pinned_projects).into_iter().map(|g| g.key.clone()).collect()
    }

    pub fn is_pinned_project(&self, group_key: &str) -> bool {
        self.pinned_projects.iter().any(|k| k == group_key)
    }

    pub fn set_project_pinned(&mut self, group_key: &str, pinned: bool, cx: &mut Context<Self>) {
        self.pinned_projects.retain(|k| k != group_key);
        if pinned {
            self.pinned_projects.push(group_key.to_owned());
        }
        self.save_pins();
        cx.notify();
    }

    fn save_pins(&self) {
        if let Ok(json) = serde_json::to_string(&self.pinned_projects) {
            let _ = self.cache.lock().unwrap().set(PINNED_PROJECTS_KEY, &json);
        }
    }

    fn save_order(&self) {
        if let Ok(json) = serde_json::to_string(&self.group_order) {
            let _ = self.cache.lock().unwrap().set(GROUP_ORDER_KEY, &json);
        }
    }

    pub fn move_project(&mut self, group_key: &str, onto: &str, cx: &mut Context<Self>) {
        if group_key == onto {
            return;
        }
        let (groups, _) = self.groups();
        self.group_order = projects::moved(&self.group_order, &groups, group_key, onto);
        self.save_order();
        cx.notify();
    }

    fn request_usage(&mut self, cx: &mut Context<Self>) {
        let id = self.next_id();
        self.usage.request = Some(id);
        let (since, until, bucket_ms) = (self.usage.since, self.usage.until, self.usage.bucket());
        for h in &self.hosts {
            self.net.send(&h.name, ClientMessage::ListUsage { id, since, until, bucket_ms });
        }
        if self.usage.tab == usage::Tab::Proxy {
            self.request_proxy(cx);
        }
        cx.notify();
    }

    fn request_proxy(&mut self, cx: &mut Context<Self>) {
        let id = self.next_id();
        self.usage.proxy_request = Some(id);
        let hosts = &self.hosts;
        self.usage.proxies.retain(|name, _| hosts.iter().any(|h| h.name == *name && h.status == HostStatus::Connected));
        let (since, until, bucket_ms) = (self.usage.since, self.usage.until, self.usage.bucket());
        for h in &self.hosts {
            self.net.send(&h.name, ClientMessage::ListProxy { id, since, until, bucket_ms });
        }
        cx.notify();
    }

    fn check_proxy_updates(&mut self) {
        let id = self.next_id();
        for h in &self.hosts {
            self.net.send(&h.name, proxy::list_without_samples(id));
        }
    }

    pub fn set_usage_limit(&mut self, limit: String, cx: &mut Context<Self>) {
        self.usage.limit = limit;
        self.usage.hover = None;
        cx.notify();
    }

    pub fn set_usage_range(&mut self, range: usage::Range, cx: &mut Context<Self>) {
        if range == usage::Range::Custom {
            let (from, to) = (usage::day_of(self.usage.since), usage::day_of(self.usage.until - 1));
            let (window, from_input, to_input) = (self.window, self.usage_from.clone(), self.usage_to.clone());
            cx.defer(move |cx| {
                window
                    .update(cx, |_, window, cx| {
                        from_input.update(cx, |i, cx| i.set_text(&from, window, cx));
                        to_input.update(cx, |i, cx| i.set_text(&to, window, cx));
                    })
                    .ok();
            });
            self.usage.range = range;
            self.focus(self.usage_from.focus_handle(cx), cx);
            cx.notify();
            return;
        }
        self.usage.set_range(range);
        self.request_usage(cx);
    }

    fn apply_custom_usage(&mut self, cx: &mut Context<Self>) {
        let parse = |input: &Entity<TextInput>, cx: &App| usage::parse_day(input.read(cx).text());
        match (parse(&self.usage_from, cx), parse(&self.usage_to, cx)) {
            (Some(from), Some(to)) => {
                self.usage.set_custom(from, to);
                self.request_usage(cx);
            }
            _ => self.toast("Dates as YYYY-MM-DD", cx),
        }
    }

    pub fn page_usage(&mut self, dir: i64, cx: &mut Context<Self>) {
        self.usage.page(dir);
        self.request_usage(cx);
    }

    pub fn set_usage_group(&mut self, group: usage::Group, cx: &mut Context<Self>) {
        self.usage.group = group;
        self.menu = None;
        cx.notify();
    }

    pub fn set_usage_tab(&mut self, tab: usage::Tab, cx: &mut Context<Self>) {
        self.usage.tab = tab;
        self.usage.hover = None;
        self.menu = None;
        match tab {
            usage::Tab::Board => self.fetch_board(cx),
            usage::Tab::Proxy => self.request_proxy(cx),
            usage::Tab::Mine => {}
        }
        cx.notify();
    }

    pub fn set_usage_metric(&mut self, metric: usage::Metric, cx: &mut Context<Self>) {
        self.usage.view_mut().metric = metric;
        self.menu = None;
        cx.notify();
    }

    pub fn set_usage_running(&mut self, running: bool, cx: &mut Context<Self>) {
        self.usage.view_mut().running = running;
        cx.notify();
    }

    pub fn toggle_usage_series(&mut self, key: &str, cx: &mut Context<Self>) {
        let hidden = &mut self.usage.view_mut().hidden;
        if !hidden.remove(key) {
            hidden.insert(key.to_owned());
        }
        cx.notify();
    }

    pub fn set_model(&mut self, key: String, cx: &mut Context<Self>) {
        let levels = self.models().iter().find(|m| m.id == key).map(|m| m.efforts.clone()).unwrap_or_default();
        self.effort = held_effort(self.effort.as_deref().unwrap_or("high"), &levels);
        self.model = Some(key);
        self.remember_draft_model(cx);
        self.menu = None;
        self.focus_composer(cx);
        cx.notify();
    }

    pub fn set_effort(&mut self, level: String, cx: &mut Context<Self>) {
        self.effort = Some(level);
        self.remember_draft_model(cx);
        self.menu = None;
        self.focus_composer(cx);
        cx.notify();
    }

    fn hold_effort(&mut self) {
        if let Some(model) = self.current_model()
            && let Some(effort) = &self.effort
        {
            self.effort = held_effort(effort, &model.efforts);
        }
    }

    fn remember_draft_model(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.pane, Pane::Draft { .. }) {
            return;
        }
        self.save_draft(cx);
        let cache = self.cache.lock().unwrap();
        if let Some(m) = &self.model {
            let _ = cache.set(drafts::LAST_MODEL_KEY, m);
        }
        let _ = match &self.effort {
            Some(e) => cache.set(drafts::LAST_EFFORT_KEY, e),
            None => cache.remove(drafts::LAST_EFFORT_KEY),
        };
    }

    pub fn current_preset(&self) -> Option<Preset> {
        self.model.clone().map(|model| Preset { model, effort: self.effort.clone() })
    }

    pub fn use_preset(&mut self, p: &Preset, cx: &mut Context<Self>) {
        self.model = Some(p.model.clone());
        self.effort = p.effort.clone();
        self.hold_effort();
        self.remember_draft_model(cx);
        self.menu = None;
        self.focus_composer(cx);
        cx.notify();
    }

    pub fn save_preset(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.current_preset()
            && !self.presets.contains(&p)
        {
            self.presets.push(p);
            self.store_presets();
            cx.notify();
        }
    }

    pub fn remove_preset(&mut self, i: usize, cx: &mut Context<Self>) {
        if i < self.presets.len() {
            self.presets.remove(i);
            self.store_presets();
            cx.notify();
        }
    }

    fn store_presets(&self) {
        if let Ok(json) = serde_json::to_string(&self.presets) {
            let _ = self.cache.lock().unwrap().set(PRESETS_KEY, &json);
        }
    }

    pub fn open_all_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model_search.update(cx, |input, cx| input.set_text("", window, cx));
        self.menu = Some(Menu::AllModels);
        self.focus_search(&self.model_search, cx);
        cx.notify();
    }

    pub fn filtered_models(&self, cx: &App) -> Vec<&ModelInfo> {
        let query = self.model_search.read(cx).text().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        self.models()
            .iter()
            .filter(|m| {
                let hay = format!("{} {}", m.name, m.id).to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .collect()
    }

    fn attach(&mut self, image: gpui::Image, cx: &mut Context<Self>) {
        self.attach_each(vec![image], |image| Ok(Content::image(image)), self.composer_at(), cx);
    }

    fn attach_each<T: Send + 'static>(
        &mut self,
        sources: Vec<T>,
        read: fn(T) -> anyhow::Result<Content>,
        at: ComposerAt,
        cx: &mut Context<Self>,
    ) {
        self.attaching.push(at.clone());
        cx.spawn(async move |this, cx| {
            for source in sources {
                let content = cx.background_spawn(async move { read(source) }).await;
                this.update(cx, |this, cx| match content {
                    Ok(content) => this.insert_attachment(content, &at, cx),
                    Err(e) => this.toast(format!("{e:#}"), cx),
                })
                .ok();
            }
            this.update(cx, |this, _| this.done_attaching(&at)).ok();
        })
        .detach();
    }

    fn done_attaching(&mut self, at: &ComposerAt) {
        if let Some(i) = self.attaching.iter().position(|a| a == at) {
            self.attaching.swap_remove(i);
        }
    }

    fn insert_attachment(&mut self, content: Content, at: &ComposerAt, cx: &mut Context<Self>) {
        let n = self.attachments.iter().map(|a| a.n).max().unwrap_or(0) + 1;
        let attachment = Attachment::new(n, content, None);
        if self.composer_at() != *at {
            return self.toast(format!("{} is not attached: you left its message before it was ready", attachment.name()), cx);
        }
        let token = attachment.token();
        if attachment.is_file() {
            self.tell_if_files_are_refused(cx);
        }
        self.attachments.push(attachment);
        self.update_composer(cx, |input, window, cx| input.insert(&format!("{token} "), window, cx));
        cx.notify();
    }

    fn update_composer(&self, cx: &mut Context<Self>, update: impl FnOnce(&mut TextInput, &mut Window, &mut Context<TextInput>)) {
        let composer = self.composer.clone();
        self.window.update(cx, |_, window, cx| composer.update(cx, |input, cx| update(input, window, cx))).ok();
    }

    pub fn pick_files(&mut self, cx: &mut Context<Self>) {
        let files = PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Attach".into()) };
        let picked = cx.prompt_for_paths(files);
        if let Pane::Draft { id, .. } = &self.pane {
            let _ = self.cache.lock().unwrap().set(PICKING_IN_DRAFT_KEY, id);
        }
        // Android copies the files after its picker has closed: a message sent then would go without them.
        self.attach_picked(picked, theme::TOUCH, cx);
    }

    fn attach_picked(&mut self, picked: oneshot::Receiver<anyhow::Result<Option<Vec<PathBuf>>>>, holds_send: bool, cx: &mut Context<Self>) {
        let at = self.composer_at();
        if holds_send {
            self.attaching.push(at.clone());
        }
        cx.spawn(async move |this, cx| {
            let picked = picked.await;
            this.update(cx, |this, cx| {
                if holds_send {
                    this.done_attaching(&at);
                }
                let Ok(picked) = picked else { return };
                let _ = this.cache.lock().unwrap().remove(PICKING_IN_DRAFT_KEY);
                match picked {
                    Ok(Some(paths)) => {
                        if this.composer_at() == at {
                            this.update_composer(cx, |input, window, cx| input.move_to(input.content().selection.end, window, cx));
                        }
                        this.attach_each(paths, Content::read, at, cx);
                    }
                    Ok(None) => {}
                    Err(e) => this.toast(format!("{e}"), cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Android may end the app while the file picker is in front of it, and starts it again
    /// for what the user picked.
    #[cfg(target_os = "android")]
    fn resume_pick(&mut self, cx: &mut Context<Self>) {
        let picking_in = self.cache.lock().unwrap().get(PICKING_IN_DRAFT_KEY);
        if let Some(draft) = picking_in {
            let _ = self.cache.lock().unwrap().remove(PICKING_IN_DRAFT_KEY);
            // `restore_pane` never opens a draft.
            let had_text = self.drafts.iter().any(|d| d.id == draft);
            if had_text { self.open_draft(&draft, cx) } else { self.new_draft(None, cx) }
        }
        self.attach_picked(gpui_platform_android::resumed_prompt(), false, cx);
    }

    pub fn attachments(&self, cx: &App) -> Vec<Attachment> {
        let text = self.composer.read(cx).text();
        self.attachments.iter().filter(|a| text.contains(&a.token())).cloned().collect()
    }

    pub fn remove_attachment(&mut self, n: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.attachments.iter().position(|a| a.n == n) else { return };
        let removed = self.attachments.remove(i);
        self.uploads.remove(&removed.id);
        let token = removed.token();
        let before = self.composer.read(cx).text().to_owned();
        self.composer.update(cx, |input, cx| {
            input.remove_all(&format!("{token} "), window, cx);
            input.remove_all(&token, window, cx);
        });
        self.hold_changed_text(&before, cx);
        self.sync_uploads(cx);
        self.save_draft(cx);
        self.focus_composer(cx);
        cx.notify();
    }

    fn composer_at(&self) -> ComposerAt {
        composer_key(&self.pane).map(|(host, id)| (host.to_owned(), id.to_owned()))
    }

    pub(crate) fn save_draft(&mut self, cx: &mut Context<Self>) {
        let Some((host, id)) = composer_key(&self.pane) else { return };
        let (content, images) = match self.open().and_then(|t| t.editing.as_ref()) {
            Some(e) => (e.stash.clone(), &e.images),
            None => (self.composer.read(cx).content(), &self.attachments),
        };
        let gone = self.open().is_some() && self.summary(host, id).is_none();
        let options = self.draft_options();
        {
            let mut cache = self.cache.lock().unwrap();
            if gone || content.text.trim().is_empty() {
                let _ = cache.remove_draft(host, id);
            } else {
                let _ = cache.set_draft(host, id, &content, images, options.as_ref());
            }
        }
        if let Some(p) = self.pending.iter_mut().find(|p| p.target.host == host && p.thread.id == id) {
            p.typed_since = (content.text.clone(), self.attachments.clone());
        }
        let Some(options) = options else { return };
        let now = DraftThread { id: id.to_owned(), title: prompt_title(&content.text), options };
        if let Some(listed) = self.drafts.iter_mut().find(|d| d.id == now.id && **d != now) {
            *listed = now;
            self.redraw(Part::Sidebar, cx);
        }
    }

    fn draft_gets_workspace(&self) -> bool {
        self.isolate && self.draft_vcs().is_some_and(|(_, _, v)| v.is_some_and(|v| v.vcs.is_some()))
    }

    fn thread_to_come(&mut self, target: &Target) -> String {
        let kept = self.thread_to_come.take().filter(|(of, _)| of == target);
        let (_, id) = self.thread_to_come.insert(kept.unwrap_or_else(|| (target.clone(), uuid::Uuid::now_v7().to_string())));
        id.clone()
    }

    fn prepare_thread(&mut self, cx: &App) {
        if self.composer.read(cx).text().trim().is_empty() {
            return;
        }
        let (host, thread_id, project_id) = match &self.pane {
            Pane::Thread(t) => (t.host.clone(), t.id.clone(), None),
            Pane::Draft { target: Some(target), .. } if !self.draft_gets_workspace() => {
                let target = target.clone();
                (target.host.clone(), self.thread_to_come(&target), Some(target.project_id))
            }
            _ => return,
        };
        let is_ready = self.prepared.as_ref().is_some_and(|(id, at)| *id == thread_id && at.elapsed() < STAYS_PREPARED);
        if is_ready || !self.connected(&host) {
            return;
        }
        self.prepared = Some((thread_id.clone(), Instant::now()));
        let tools = self.config.switches();
        self.request(&host, |id| ClientMessage::PrepareThread { id, thread_id, project_id, tools });
    }

    fn unsend_draft(&mut self, p: PendingDraft, cx: &mut Context<Self>) {
        let (host, id) = (p.target.host.clone(), p.thread.id);
        if let Some(h) = self.host_mut(&host) {
            h.threads.retain(|t| t.id != id);
        }
        self.titling.remove(&(host.clone(), id.clone()));
        let open = self.open().is_some_and(|t| t.host == host && t.id == id);
        let (text, images) = rejoin((p.text, p.images), p.typed_since);
        let content = input::Content { selection: text.len()..text.len(), text, reversed: false };
        let draft = drafts::new_id();
        let _ = self.cache.lock().unwrap().set_draft(drafts::NO_HOST, &draft, &content, &images, Some(&p.options));
        self.list_drafts();
        if open {
            self.open_draft(&draft, cx);
        }
    }

    fn unsend_prompt(&mut self, p: SentPrompt, cx: &mut Context<Self>) {
        if self.summary(&p.host, &p.thread_id).is_none() {
            return;
        }
        if !self.retitling(&p.host, &p.thread_id) {
            self.titling.remove(&(p.host.clone(), p.thread_id.clone()));
        }
        if let Pane::Thread(t) = &mut self.pane
            && t.host == p.host
            && t.id == p.thread_id
        {
            if let Some(i) = t.streaming.echo.iter().position(|e| e.text == p.text && e.mode == p.mode) {
                t.streaming.echo.remove(i);
            }
            let tail = t.timeline.items.len();
            t.list.remeasure_items(tail..tail + 1);
        }
        self.give_back((&p.host, &p.thread_id), (p.text, p.images), cx);
    }

    fn give_back(&mut self, key: (&str, &str), message: Draft, cx: &mut Context<Self>) {
        let (host, id) = key;
        if message.0.trim().is_empty() {
            return;
        }
        let typed = self.cache.lock().unwrap().draft(host, id).map(|(c, images)| (c.text, images)).unwrap_or_default();
        let (text, images) = rejoin(message, typed);
        let content = input::Content { selection: text.len()..text.len(), text, reversed: false };
        let _ = self.cache.lock().unwrap().set_draft(host, id, &content, &images, None);
        if composer_key(&self.pane) != Some(key) {
            return;
        }
        match &mut self.pane {
            Pane::Thread(t) if t.editing.is_some() => {
                let e = t.editing.as_mut().unwrap();
                (e.stash, e.images) = (content, images);
            }
            _ => self.load_composer(cx),
        }
    }

    fn load_composer(&mut self, cx: &mut Context<Self>) {
        let Some((host, id)) = composer_key(&self.pane) else { return };
        let (content, images) = self.cache.lock().unwrap().draft(host, id).unwrap_or_default();
        self.set_attachments(images);
        self.set_composer(content, cx);
    }

    fn set_composer(&self, content: input::Content, cx: &mut Context<Self>) {
        let (window, composer, this) = (self.window, self.composer.clone(), cx.entity());
        cx.defer(move |cx| {
            window.update(cx, |_, window, cx| composer.update(cx, |input, cx| input.set_content(content, window, cx))).ok();
            this.update(cx, |this, cx| this.sync_uploads(cx));
        });
    }

    pub(crate) fn send(&mut self, queued: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu == Some(Menu::Send) {
            self.close_menu(cx);
        }
        let text = self.composer.read(cx).text().trim().to_owned();
        if self.attaching.contains(&self.composer_at()) {
            self.toast("Still attaching a file", cx);
            return;
        }
        if text.is_empty() {
            return;
        }
        let images = self.attachments(cx);
        if self.open().is_some_and(|t| t.editing.is_some()) {
            return self.send_edit(text, images, window, cx);
        }
        if let Pane::Draft { target, .. } = &self.pane {
            let Some(target) = target.clone() else {
                self.toast("Pick a project first", cx);
                self.menu = Some(Menu::Target);
                self.clear_target_search(window, cx);
                return;
            };
            if self.model.is_none() {
                self.toast("Pick a model first", cx);
                self.menu = Some(Menu::Model);
                return;
            }
            if !self.connected(&target.host) {
                return self.toast_offline_and_reconnect(&target.host, cx);
            }
            if !self.uploaded_or_held(&target.host, &images, queued, cx) {
                return;
            }
            let workspace = self.draft_gets_workspace();
            let base = self.base.clone().filter(|_| workspace);
            let cwd = self.draft_vcs().map(|(_, path, _)| path.to_owned()).unwrap_or_default();
            let prompt = FirstPrompt {
                text: text.clone(),
                model: self.model.clone(),
                effort: self.effort.clone(),
                images: images.iter().map(|a| a.to_wire(&target.host)).collect(),
                title: Some(self.config.title.clone()),
                tools: Some(self.config.switches()),
            };
            let id = self.next_id();
            let now = now_ms();
            let thread = ThreadSummary {
                id: self.thread_to_come(&target),
                project_id: Some(target.project_id.clone()),
                cwd,
                name: prompt_title(&text),
                model: self.model.clone(),
                effort: self.effort.clone(),
                created_at: now,
                updated_at: now,
                running_since: Some(now),
                prompted_at: Some(now),
                setup: workspace.then_some(Setup::Workspace),
                ..Default::default()
            };
            let thread_id = thread.id.clone();
            let options = self.draft_options().unwrap_or_default();
            self.thread_to_come = None;
            self.clear_composer(window, cx);
            self.net.send(
                &target.host,
                ClientMessage::CreateThread {
                    id,
                    thread_id: Some(thread_id.clone()),
                    project_id: target.project_id.clone(),
                    workspace,
                    base,
                    parent: None,
                    parent_service: None,
                    name: None,
                    report: Default::default(),
                    notify: Default::default(),
                    prompt: Some(prompt),
                },
            );
            if let Some(h) = self.host_mut(&target.host) {
                h.threads.insert(0, thread.clone());
            }
            let host = target.host.clone();
            self.pending.push(PendingDraft { id, target, options, text: text.clone(), images, typed_since: Default::default(), thread });
            self.titling.insert((host.clone(), thread_id.clone()), Instant::now());
            self.select_thread(&host, &thread_id, cx);
            self.echo(&host, &thread_id, text, PromptMode::Prompt);
            return;
        }
        if let Pane::Thread(t) = &self.pane {
            if self.model.is_none() {
                self.toast("Pick a model first", cx);
                self.menu = Some(Menu::Model);
                return;
            }
            if self.summary(&t.host, &t.id).is_some_and(|s| s.workspace_missing) {
                self.toast("The thread's workspace is gone; recreate it or move the thread back first", cx);
                return;
            }
            if let Some(why) = self.not_ready(&t.host, &t.id) {
                self.toast(why, cx);
                return;
            }
            if !self.connected(&t.host) {
                return self.toast_offline_and_reconnect(&t.host.clone(), cx);
            }
            let (host, thread_id) = (t.host.clone(), t.id.clone());
            if !self.uploaded_or_held(&host, &images, queued, cx) {
                return;
            }
            let mode = match (self.is_running(), queued) {
                (false, _) => PromptMode::Prompt,
                (true, false) => PromptMode::Steer,
                (true, true) => PromptMode::FollowUp,
            };
            self.clear_composer(window, cx);
            self.prompt(&host, &thread_id, text, &images, mode, cx);
        }
    }

    fn settle_open(&mut self) {
        let Pane::Thread(t) = &mut self.pane else { return };
        t.streaming.settle();
        let tail = t.timeline.items.len();
        t.list.remeasure_items(tail..tail + 1);
        if t.log.is_some() {
            t.log_list.remeasure();
        }
        if t.log == Some(thread::TAIL) {
            self.show_latest_log();
        }
    }

    fn clear_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_attachments();
        self.composer.update(cx, |input, cx| {
            input.take(window, cx);
        });
        if let Some((host, id)) = composer_key(&self.pane) {
            let _ = self.cache.lock().unwrap().remove_draft(host, id);
        }
    }

    fn prompt(&mut self, host: &str, thread_id: &str, text: String, images: &[Attachment], mode: PromptMode, cx: &mut Context<Self>) {
        let id = self.next_id();
        let first = mode == PromptMode::Prompt && self.summary(host, thread_id).is_some_and(|s| s.entry_count == 0);
        let title: Option<TitleGen> = first.then(|| self.config.title.clone());
        if first {
            self.titling.insert((host.to_owned(), thread_id.to_owned()), Instant::now());
        }
        self.net.send(
            host,
            ClientMessage::Prompt {
                id,
                thread_id: thread_id.to_owned(),
                text: text.clone(),
                mode,
                model: self.model.clone(),
                effort: self.effort.clone(),
                images: images.iter().map(|a| a.to_wire(host)).collect(),
                title,
                tools: Some(self.config.switches()),
            },
        );
        let sent = SentPrompt { host: host.to_owned(), thread_id: thread_id.to_owned(), text: text.clone(), images: images.to_vec(), mode };
        self.prompts.insert(id, sent);
        self.echo(host, thread_id, text, mode);
        cx.notify();
    }

    fn echo(&mut self, host: &str, thread_id: &str, text: String, mode: PromptMode) {
        let Pane::Thread(t) = &mut self.pane else { return };
        if t.host != host || t.id != thread_id {
            return;
        }
        t.streaming.echo.push(Echo::sent(text, mode));
        let tail = t.timeline.items.len();
        t.list.remeasure_items(tail..tail + 1);
        if t.log.is_some() {
            self.stash_log();
            let Pane::Thread(t) = &mut self.pane else { return };
            t.log = Some(t.timeline.open_work().unwrap_or(thread::TAIL));
            t.log_list.set_follow_mode(FollowMode::Tail);
        }
    }

    fn close_topmost(&mut self, cx: &mut Context<Self>) -> bool {
        if self.viewer.is_some() {
            self.close_viewer(cx);
        } else if self.screen_preview {
            self.set_screen_preview(false, cx);
        } else if self.menu.is_some() {
            self.close_menu(cx);
        } else if self.add_project.is_some() {
            self.close_add_project(cx);
        } else if self.onboarding_taking_input() && self.modal.is_none() {
            return false;
        } else if self.close_host_form_on_escape(cx) || self.close_mcp_form_on_escape(cx) {
        } else if self.modal.is_some() {
            self.close_modal(cx);
        } else if self.renaming.take().is_some() {
            self.focus(self.focus_handle.clone(), cx);
        } else if !self.end_edit(cx) && !self.selection.clear() {
            return false;
        }
        cx.notify();
        true
    }

    pub fn back(&mut self, _: &Back, _: &mut Window, cx: &mut Context<Self>) {
        if self.close_topmost(cx) || self.onboarding_back(cx) {
            return;
        }
        if theme::compact() && !self.at_sidebar && !self.onboarding_taking_input() {
            self.leave_shown(cx);
        } else {
            // Android handles a back key (or gesture) that the app lets through: it leaves the app.
            cx.propagate();
        }
    }

    pub fn dismiss(&mut self, _: &Dismiss, _: &mut Window, cx: &mut Context<Self>) {
        if self.close_topmost(cx) || self.onboarding_taking_input() {
            return;
        }
        if matches!(self.pane, Pane::Projects) {
            self.go_back(cx);
        } else {
            self.focus_root(cx);
        }
    }

    fn overlay_open(&self) -> bool {
        self.viewer.is_some()
            || self.screen_preview
            || self.menu.is_some()
            || self.add_project.is_some()
            || self.onboarding_taking_input()
            || self.modal.is_some()
            || self.renaming.is_some()
    }

    pub fn focus_composer_key(&mut self, _: &FocusComposer, _: &mut Window, cx: &mut Context<Self>) {
        if composer_key(&self.pane).is_some() && !self.overlay_open() {
            self.focus_composer(cx);
        }
    }

    pub fn toggle_sidebar(&mut self, _: &ToggleSidebar, window: &mut Window, cx: &mut Context<Self>) {
        if self.typed_bracket("[", window, cx) || self.onboarding_taking_input() {
            return;
        }
        if theme::compact() {
            if !self.at_sidebar {
                self.leave_pane(cx);
            }
            return;
        }
        self.set_sidebar_hidden(!self.sidebar_hidden, cx);
    }

    pub fn set_sidebar_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        self.sidebar_hidden = hidden;
        self.sidebar_peek = false;
        cx.notify();
    }

    pub fn toggle_log_key(&mut self, _: &ToggleLog, window: &mut Window, cx: &mut Context<Self>) {
        if self.typed_bracket("]", window, cx) || self.onboarding_taking_input() {
            return;
        }
        self.toggle_panel(cx);
    }

    fn typed_bracket(&mut self, bracket: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mut inputs = vec![
            self.composer.clone(),
            self.path_input.clone(),
            self.rename_input.clone(),
            self.model_search.clone(),
            self.base_search.clone(),
            self.target_search.clone(),
            self.link_search.clone(),
            self.snooze_input.clone(),
            self.usage_from.clone(),
            self.usage_to.clone(),
            self.settings.font_ui.clone(),
            self.settings.font_prose.clone(),
            self.settings.font_code.clone(),
            self.settings.prompt.clone(),
            self.settings.sample.clone(),
            self.settings.snooze_timer.clone(),
        ];
        inputs.extend(self.hosts_tab.inputs());
        inputs.extend(self.mcp.inputs());
        if let Pane::Thread(t) = &self.pane {
            inputs.extend(t.asks.iter().flat_map(|f| f.custom.iter().flatten().cloned()));
        }
        for input in inputs {
            let typing = input != self.composer || !input.read(cx).text().is_empty();
            if input.focus_handle(cx).is_focused(window) && typing {
                input.update(cx, |i, cx| i.replace_text_in_range(None, bracket, window, cx));
                return true;
            }
        }
        false
    }

    pub fn toggle_section(&mut self, section: Section, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&section) {
            self.collapsed.insert(section);
        }
        let saved: Vec<_> = Section::ALL.into_iter().filter(|s| self.collapsed.contains(s)).map(Section::key).collect();
        let _ = self.cache.lock().unwrap().set(COLLAPSED_KEY, &saved.join(" "));
        cx.notify();
    }

    pub fn set_peek(&mut self, peek: bool, cx: &mut Context<Self>) {
        if self.sidebar_peek != peek {
            self.sidebar_peek = peek;
            cx.notify();
        }
    }

    pub fn start_resize(&mut self, what: Resize, cx: &mut Context<Self>) {
        self.resizing = Some(what);
        cx.notify();
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection.is_dragging() {
            self.drag_selection(ev.position, cx);
            return;
        }
        match self.resizing {
            Some(Resize::Sidebar) => self.sidebar_width = (f32::from(ev.position.x) / theme::zoom()).max(SIDEBAR_MIN),
            Some(Resize::Log) => {
                let width = window.viewport_size().width - ev.position.x;
                self.log_width = (f32::from(width) / theme::zoom()).max(LOG_MIN);
            }
            None => return,
        }
        cx.notify();
    }

    fn on_mouse_down(&mut self, _: &gpui::MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.caption_press) {
            return;
        }
        if self.renaming.is_some() {
            self.finish_rename(false, cx);
        }
        self.pressed_elsewhere(cx);
    }

    fn pressed_elsewhere(&mut self, cx: &mut Context<Self>) {
        if !self.selection.is_dragging() && self.selection.clear() {
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.dragging.take().is_some() {
            cx.notify();
        }
        if self.selection.is_dragging() {
            self.selection.end_drag();
            // Primary selection (middle click), as any text widget on Linux.
            if let Some(text) = self.selected_text(cx) {
                input::write_to_primary(text, cx);
            }
            return;
        }
        let (key, width) = match self.resizing.take() {
            Some(Resize::Sidebar) => (SIDEBAR_WIDTH_KEY, self.sidebar_width),
            Some(Resize::Log) => (LOG_WIDTH_KEY, self.log_width),
            None => return,
        };
        let _ = self.cache.lock().unwrap().set(key, &width.round().to_string());
        cx.notify();
    }

    fn on_touch(&mut self, phase: TouchPhase, finger: Point<Pixels>, cx: &mut Context<Self>) {
        if !self.selection.is_dragging() {
            return;
        }
        match phase {
            TouchPhase::Started => {}
            TouchPhase::Moved => self.drag_selection(finger, cx),
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.selection.end_drag();
                self.redraw_selection(cx);
            }
        }
    }

    fn drag_selection(&mut self, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        let p = pointer - self.selection.grip();
        let list = match (self.selection.doc(), &self.pane) {
            (Some(Doc::Thread), Pane::Thread(t)) => Some(&t.list),
            (Some(Doc::Log), Pane::Thread(t)) => Some(&t.log_list),
            _ => None,
        };
        if let Some(list) = list {
            let viewport = list.viewport_bounds();
            let overshoot = if p.y < viewport.top() { p.y - viewport.top() } else { (p.y - viewport.bottom()).max(px(0.)) };
            if overshoot != px(0.) {
                list.scroll_by(overshoot * 0.3);
                self.redraw_selection(cx);
            }
        }
        if self.selection.drag_to(p) {
            self.redraw_selection(cx);
        }
    }

    fn redraw_selection(&self, cx: &mut Context<Self>) {
        match self.selection.doc() {
            Some(Doc::Thread) => self.redraw(Part::Pane, cx),
            Some(Doc::Log) => self.redraw(Part::Panel, cx),
            Some(Doc::Changelog) | None => cx.notify(),
        }
    }

    fn selected_text(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let text = self.selection.clone().text(|range| match range.start.key.doc {
            Doc::Thread => {
                for ix in range.start.key.item..=range.end.key.item {
                    thread::render_item(self, ix, cx);
                }
            }
            Doc::Log => {
                if let Some((work, live)) = thread::shown_work(self) {
                    for six in range.start.key.item..=range.end.key.item {
                        thread::render_step(self, &work, live, six, cx);
                    }
                }
            }
            Doc::Changelog => {
                if self.modal == Some(Modal::Changelog) {
                    changelog::render(self, cx);
                }
            }
        });
        Some(text).filter(|t| !t.is_empty())
    }

    fn copy_selection(&mut self, _: &input::Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text(cx) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            if theme::TOUCH {
                self.selection.clear();
                cx.notify();
            }
        }
    }

    pub fn copy_item(&mut self, id: ElementId, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        *self.copied_mut() = Some(id.clone());
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_TTL).await;
            this.update(cx, |this, cx| {
                let open = match &mut this.pane {
                    Pane::Thread(t) => Some(&mut t.copied),
                    _ => None,
                };
                for copied in std::iter::once(&mut this.copied).chain(open) {
                    if copied.as_ref() == Some(&id) {
                        *copied = None;
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn copied(&self) -> Option<&ElementId> {
        match &self.pane {
            Pane::Thread(t) => t.copied.as_ref(),
            _ => self.copied.as_ref(),
        }
    }

    fn copied_mut(&mut self) -> &mut Option<ElementId> {
        match &mut self.pane {
            Pane::Thread(t) => &mut t.copied,
            _ => &mut self.copied,
        }
    }

    pub fn jump_to(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Pane::Thread(t) = &mut self.pane else { return };
        t.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
        t.center_on = Some((ix, 10));
        cx.notify();
    }

    pub fn jump_to_end(&mut self, cx: &mut Context<Self>) {
        let Pane::Thread(t) = &mut self.pane else { return };
        t.center_on = None;
        t.list.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    /// Items above it may be unmeasured (0px to `scroll_by`) until they've been laid out, so
    /// this nudges and re-checks until it lands, a few frames at most.
    fn settle_jump(&mut self, window: &Window) {
        let Pane::Thread(t) = &mut self.pane else { return };
        let Some((ix, tries)) = t.center_on.take() else { return };
        let vp = t.list.viewport_bounds();
        if let Some(b) = t.list.bounds_for_item(ix) {
            let target = vp.top() + ((vp.size.height - b.size.height) / 2.).max(px(0.));
            let delta = b.top() - target;
            if delta.abs() < px(1.) {
                return;
            }
            t.list.scroll_by(delta);
        }
        if tries > 0 {
            t.center_on = Some((ix, tries - 1));
            window.request_animation_frame();
        }
    }

    /// Android's keyboard takes its room from the list, which follows its end. An edited message that
    /// leaves the view loses the focus, which closes the keyboard.
    fn keep_edit_in_view(&mut self, window: &Window) {
        let covered = window.insets().effective();
        let room = window.viewport_size().height - covered.top - covered.bottom;
        let shrank = room < std::mem::replace(&mut self.room, room);
        let Pane::Thread(t) = &self.pane else { return };
        if let Some(ix) = t.editing.as_ref().filter(|_| shrank).and_then(|e| t.item_at(&e.entry_id)) {
            t.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
        }
    }

    pub fn toggle_pin(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Pane::Thread(t) = &mut self.pane else { return };
        let Some(entry_id) = t.timeline.entry_id(ix).filter(|e| !e.is_empty()).map(str::to_owned) else { return };
        let pinned = !t.pins.remove(&entry_id);
        if pinned {
            t.pins.insert(entry_id.clone());
        }
        let (host, thread_id) = (t.host.clone(), t.id.clone());
        self.change(&host, Change::PinMessage { thread_id, entry_id, pinned });
        cx.notify();
    }

    fn bubble_draft(&self, text: &str, images: &[String]) -> Option<Draft> {
        let (body, refs) = view::split_refs(text);
        let ns = if refs.images.is_empty() { input::image_numbers(body) } else { refs.images };
        let host = self.open()?.host.as_str();
        let available = ns.into_iter().zip(images).filter(|(_, id)| !self.blobs.unavailable(host, id));
        let images = available.map(|(n, id)| Some(Attachment::new(n, Content::Image(self.blobs.get(id)?.clone()), None)));
        let files = refs.files.into_iter().map(|(n, path)| Attachment::saved_file(n, host, path));
        let attachments = images.chain(files.map(Some)).collect::<Option<_>>()?;
        Some((body.to_owned(), attachments))
    }

    pub fn start_edit(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.is_running() {
            return self.toast("The thread is running; stop it first", cx);
        }
        let Some(t) = self.open().filter(|t| t.rewound.is_none()) else { return };
        let Some(entry_id) = t.typed_message(ix).map(|e| e.id.clone()) else { return };
        let Some(Item::User { text, images, .. }) = t.timeline.items.get(ix) else { return };
        let Some((text, images)) = self.bubble_draft(text, images) else { return self.toast(IMAGE_NOT_LOADED, cx) };
        let (stash, stash_images) = match t.editing.as_ref() {
            Some(e) => (e.stash.clone(), e.images.clone()),
            None => (self.composer.read(cx).content(), self.attachments.clone()),
        };
        self.set_attachments(images);
        let Pane::Thread(t) = &mut self.pane else { return };
        t.editing = Some(Editing { entry_id, stash, images: stash_images });
        self.menu = None;
        self.set_composer(input::Content { selection: text.len()..text.len(), text, reversed: false }, cx);
        self.type_message(cx);
        cx.notify();
    }

    pub fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.end_edit(cx) {
            self.focus_composer(cx);
            cx.notify();
        }
    }

    fn end_edit(&mut self, cx: &mut Context<Self>) -> bool {
        let Pane::Thread(t) = &mut self.pane else { return false };
        let Some(e) = t.editing.take() else { return false };
        self.drop_attachments();
        self.set_attachments(e.images);
        self.set_composer(e.stash, cx);
        true
    }

    fn send_edit(&mut self, text: String, images: Vec<Attachment>, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.is_none() {
            self.toast("Pick a model first", cx);
            self.menu = Some(Menu::Model);
            return;
        }
        if self.is_running() {
            return self.toast("The thread is running; stop it first", cx);
        }
        let Some(t) = self.open() else { return };
        if self.summary(&t.host, &t.id).is_some_and(|s| s.workspace_missing) {
            return self.toast("The thread's workspace is gone; recreate it or move the thread back first", cx);
        }
        if let Some(why) = self.not_ready(&t.host, &t.id) {
            return self.toast(why, cx);
        }
        let host = t.host.clone();
        if !self.connected(&host) {
            return self.toast_offline_and_reconnect(&host, cx);
        }
        if !self.uploaded_or_held(&host, &images, false, cx) {
            return;
        }
        let id = self.next_id();
        let Pane::Thread(t) = &mut self.pane else { return };
        let Some(e) = t.editing.take() else { return };
        let timeline = {
            let branch = t.entries.last().map(|last| dirigent_protocol::transcript::branch(&t.entries, &last.id)).unwrap_or_default();
            Timeline::from_entries(branch.into_iter().take_while(|x| x.id != e.entry_id))
        };
        t.timeline = timeline;
        t.reset_keeping_scroll();
        t.list.set_follow_mode(FollowMode::Tail);
        t.rewound = Some(Rewound { request: id, entry_id: e.entry_id.clone(), text: text.clone(), images: images.clone() });
        let (host, thread_id) = (t.host.clone(), t.id.clone());
        self.net.send(
            &host,
            ClientMessage::EditMessage {
                id,
                thread_id: thread_id.clone(),
                entry_id: e.entry_id,
                text: text.clone(),
                model: self.model.clone(),
                effort: self.effort.clone(),
                images: images.iter().map(|a| a.to_wire(&host)).collect(),
                tools: Some(self.config.switches()),
            },
        );
        self.set_attachments(e.images);
        self.composer.update(cx, |input, cx| input.set_content(e.stash, window, cx));
        self.sync_uploads(cx);
        self.echo(&host, &thread_id, text, PromptMode::Prompt);
        cx.notify();
    }

    fn unrewind(&mut self, cx: &mut Context<Self>) {
        if self.open().is_none_or(|t| t.rewound.is_none()) {
            return;
        }
        let (stash, stash_images) = (self.composer.read(cx).content(), self.attachments.clone());
        let Pane::Thread(t) = &mut self.pane else { return };
        let Some(r) = t.rewound.take() else { return };
        t.timeline = timeline_of(&t.entries);
        t.streaming.echo.retain(|e| !(e.mode == PromptMode::Prompt && e.text == r.text));
        t.reset_keeping_scroll();
        t.editing = Some(Editing { entry_id: r.entry_id, stash, images: stash_images });
        self.set_attachments(r.images);
        self.set_composer(input::Content { selection: r.text.len()..r.text.len(), text: r.text, reversed: false }, cx);
        cx.notify();
    }

    fn end_stale_edit(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.open() else { return };
        let Some(e) = &t.editing else { return };
        if !(0..t.timeline.items.len()).any(|ix| t.timeline.entry_id(ix) == Some(e.entry_id.as_str())) {
            self.end_edit(cx);
        }
    }

    pub fn fork_at(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(t) = self.open() else { return };
        let (host, thread_id) = (t.host.clone(), t.id.clone());
        let (entry_id, draft) = match (t.typed_message(ix), t.timeline.items.get(ix)) {
            (Some(e), Some(Item::User { text, images, .. })) => {
                let Some(before) = e.parent_id.clone() else { return };
                let Some(draft) = self.bubble_draft(text, images) else { return self.toast(IMAGE_NOT_LOADED, cx) };
                (before, Some(draft))
            }
            _ => {
                let Some(entry_id) = t.timeline.entry_id(ix).filter(|e| !e.is_empty()) else { return };
                (entry_id.to_owned(), None)
            }
        };
        let id = self.next_id();
        self.forks.insert(id, (host.clone(), draft));
        self.net.send(&host, ClientMessage::ForkThread { id, thread_id, entry_id, fork_id: None });
    }

    pub fn open_fork_source(&mut self, host: &str, from: &ForkedFrom, cx: &mut Context<Self>) {
        self.select_thread(host, &from.thread_id, cx);
        let Pane::Thread(t) = &mut self.pane else { return };
        t.jump_entry = Some(from.entry_id.clone());
        match t.item_at(&from.entry_id) {
            Some(ix) => self.jump_to(ix, cx),
            None if t.loading.is_some() => t.show_nothing_until_whole(),
            None => {}
        }
    }

    pub fn act_on_queued(&mut self, echo: &Echo, action: QueuedAction, cx: &mut Context<Self>) {
        let id = self.next_id();
        let Pane::Thread(t) = &mut self.pane else { return };
        let Some(i) = t.streaming.echo.iter().position(|e| e == echo) else { return };
        let (thread_id, text, queued_id) = (t.id.clone(), echo.text.clone(), echo.queued.clone());
        let request = match (action, queued_id) {
            (QueuedAction::Remove, queued_id) => {
                t.streaming.echo.remove(i);
                ClientMessage::CancelQueued { id, thread_id, text, queued_id }
            }
            (QueuedAction::Edit, Some(queued_id)) => {
                t.streaming.echo.remove(i);
                ClientMessage::TakeQueued { id, thread_id, queued_id }
            }
            (QueuedAction::Steer, Some(queued_id)) => {
                t.streaming.echo[i].mode = PromptMode::Steer;
                ClientMessage::SteerQueued { id, thread_id, queued_id }
            }
            (QueuedAction::Edit | QueuedAction::Steer, None) => return,
        };
        let tail = t.timeline.items.len();
        t.list.remeasure_items(tail..tail + 1);
        let host = t.host.clone();
        self.net.send(&host, request);
        self.redraw_thread(cx);
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if let Pane::Thread(t) = &self.pane
            && self.is_running()
        {
            let (host, thread_id) = (t.host.clone(), t.id.clone());
            let id = self.next_id();
            self.net.send(&host, ClientMessage::Abort { id, thread_id });
            cx.notify();
        }
    }

    pub fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        if self.menu.as_ref() == Some(&menu) {
            self.close_menu(cx);
        } else {
            self.open_menu(menu, cx);
        }
    }

    pub fn open_menu(&mut self, menu: Menu, cx: &mut Context<Self>) -> bool {
        if self.menu_dismissed {
            return false;
        }
        if matches!(menu, Menu::Workspace | Menu::Base)
            && let Some((host, id)) = self.open().map(|t| (t.host.clone(), t.id.clone()))
        {
            self.request_thread_vcs(&host, &id);
        }
        match self.menu {
            Some(Menu::AllModels | Menu::Base | Menu::Target) => self.focus_composer(cx),
            Some(Menu::Link { .. }) => self.focus_root(cx),
            Some(Menu::Snooze { .. }) => self.focus_composer_if_shown(cx),
            _ => {}
        }
        self.menu = Some(menu);
        cx.notify();
        true
    }

    pub fn close_menu(&mut self, cx: &mut Context<Self>) {
        match self.menu.take() {
            Some(Menu::AllModels | Menu::Base | Menu::Target) => self.focus_composer(cx),
            Some(Menu::Link { .. }) => self.focus_root(cx),
            Some(Menu::Snooze { .. }) => self.focus_composer_if_shown(cx),
            Some(_) => {}
            None => return,
        }
        cx.notify();
    }

    pub fn dismiss_menu(&mut self, cx: &mut Context<Self>) {
        self.menu_dismissed = self.menu.is_some();
        self.close_menu(cx);
    }

    pub fn toggle_log(&mut self, key: usize, cx: &mut Context<Self>) {
        let shown = self.panel_open();
        let Pane::Thread(t) = &mut self.pane else { return };
        if shown && t.log == Some(key) {
            self.close_panel();
        } else {
            t.panel = if theme::compact() { Panel::Open } else { Panel::Auto };
            self.log_on = true;
            if !self.panel_shows(PanelPart::Log) {
                self.set_panel_hidden(None);
            }
            self.show_log(key);
        }
        self.focus_composer(cx);
        cx.notify();
    }

    fn show_log(&mut self, key: usize) {
        self.stash_log();
        let Pane::Thread(t) = &mut self.pane else { return };
        t.log = Some(key);
        let top = self.logs.get(&t.id).filter(|_| t.loading.is_none()).and_then(|m| m.tops.get(&key)).copied();
        let n = thread::shown_work(self).map_or(0, |(w, _)| w.steps.len().max(1));
        let Pane::Thread(t) = &self.pane else { return };
        t.log_list.reset(n);
        t.log_list.set_follow_mode(FollowMode::Tail);
        if let Some(top) = top {
            t.log_list.scroll_to(top);
        }
    }

    fn stash_log(&mut self) {
        let Pane::Thread(t) = &self.pane else { return };
        if t.loading.is_some() {
            return;
        }
        let m = self.logs.entry(t.id.clone()).or_default();
        m.expanded = t.expanded.iter().filter(|(ix, _)| *ix != thread::TAIL).copied().collect();
        m.new_output = t.new_output;
        match t.log.filter(|&key| key != thread::TAIL) {
            Some(key) if t.log_list.is_following_tail() => {
                m.tops.remove(&key);
            }
            Some(key) => {
                m.tops.insert(key, t.log_list.logical_scroll_top());
            }
            None => {}
        }
    }

    pub fn toggle_expanded(&mut self, key: (usize, usize), cx: &mut Context<Self>) {
        if let Pane::Thread(t) = &mut self.pane {
            if !t.expanded.remove(&key) {
                t.expanded.insert(key);
            }
            if t.log == Some(key.0) {
                t.log_list.remeasure_items(key.1..key.1 + 1);
            } else if matches!(t.timeline.items.get(key.0), Some(Item::Compaction { .. })) {
                t.list.pause_following_tail();
                t.list.remeasure_items(key.0..key.0 + 1);
            }
            self.focus_composer(cx);
            cx.notify();
        }
    }
}

impl Focusable for Dirigent {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

pub fn now_ms() -> i64 {
    std::time::UNIX_EPOCH.elapsed().map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn this_second_ms() -> i64 {
    now_ms() / 1000 * 1000
}

fn until_next_second() -> Duration {
    Duration::from_millis((1000 - now_ms() % 1000) as u64)
}

fn composer_key(pane: &Pane) -> Option<(&str, &str)> {
    match pane {
        Pane::Thread(t) => Some((&t.host, &t.id)),
        Pane::Draft { id, .. } => Some((drafts::NO_HOST, id)),
        _ => None,
    }
}

fn end_of_readable_run(entries: &[Entry]) -> Option<EntryRef> {
    let run = entries.iter().zip(0..).take_while(|(e, seq)| e.seq == *seq && e.body != Body::Unknown);
    run.last().map(|(e, _)| EntryRef { seq: e.seq, id: e.id.clone() })
}

fn merge_reply(after: Option<u64>, sent: Vec<Entry>, mut have: Vec<Entry>, stale: Option<u64>) -> (Vec<Entry>, Vec<Entry>) {
    let end = have.last().map(|e| e.seq);
    let rest = have.split_off(have.partition_point(|e| after.is_some_and(|after| e.seq <= after)));
    let mut snapshot = have;
    snapshot.extend(sent);
    let fresh = snapshot.split_off(snapshot.partition_point(|e| end.is_some_and(|end| e.seq <= end)));
    let snapshot_end = snapshot.last().map(|e| e.seq);
    let past = |e: &Entry| snapshot_end.is_none_or(|s| e.seq > s) && stale.is_none_or(|s| e.seq > s);
    snapshot.extend(rest.into_iter().filter(past));
    (snapshot, fresh)
}

fn rejoin(back: Draft, typed: Draft) -> Draft {
    let ((mut text, mut images), (typed, typed_images)) = (back, typed);
    if typed.trim().is_empty() {
        return (text, images);
    }
    let shift = typed_images.iter().map(|a| a.n).max().unwrap_or(0);
    images.sort_by_key(|a| std::cmp::Reverse(a.n));
    for a in images.iter_mut().filter(|_| shift > 0) {
        let was = a.token();
        a.n += shift;
        text = text.replace(&was, &a.token());
    }
    images.extend(typed_images);
    images.sort_by_key(|a| a.n);
    (format!("{text}\n\n{typed}"), images)
}

pub fn image_from(mime: &str, bytes: Vec<u8>) -> Option<Arc<gpui::Image>> {
    let format = gpui::ImageFormat::from_mime_type(mime)?;
    let id = gpui::hash(&bytes);
    Some(Arc::new(gpui::Image { format, bytes, id }))
}

// MUST KILL: rearchitect: migrate stored pi efforts (off, minimal) once instead of mapping them on every hold
fn held_effort(effort: &str, efforts: &[String]) -> Option<String> {
    let named = |name: &str| efforts.iter().find(|e| *e == name);
    let nearest = if matches!(effort, "off" | "minimal") { efforts.first() } else { named("high").or(efforts.last()) };
    named(effort).or(nearest).cloned()
}

fn host_state(cache: &Cache, name: &str, host: &hosts::Host) -> HostState {
    let mut state = HostState {
        name: name.to_owned(),
        config: host.clone(),
        status: HostStatus::Disconnected,
        error: None,
        projects: cache.projects(name).unwrap_or_default(),
        threads: cache.threads(name).unwrap_or_default().into(),
        models: cache.models(name),
        service_id: None,
        listed_as: Default::default(),
        uploads: false,
        outbox: Outbox::new(cache.outbox(name)),
        proxy_update: None,
        update: Default::default(),
        last_listing: None,
    };
    state.outbox.apply(&mut state.projects, &mut state.threads);
    state
}

/// The root's left presses, mouse moves and left releases (dropping the selection, saving a
/// rename; resizing, dragging a selection or a project), at window level for the reason
/// `reset_press_flags` is: a root listener only fires while the root is hovered, and an
/// occluder under the mouse (a header's actions, the open sidebar peek, an opened picture,
/// a modal's dim) would keep a press from saving a rename, or leave a drag running after
/// the release. Bubble phase, painted first, so they run last, as the root's did: after a
/// text block marks its press as a selection drag, and only if the rename field didn't stop it.
fn track_mouse(cx: &mut Context<Dirigent>) -> impl IntoElement {
    let this = cx.entity().downgrade();
    gpui::canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let pressed = this.clone();
            window.on_mouse_event(move |ev: &gpui::MouseDownEvent, phase, window, cx| {
                if phase == gpui::DispatchPhase::Bubble && ev.button == MouseButton::Left {
                    pressed.update(cx, |this, cx| this.on_mouse_down(ev, window, cx)).ok();
                }
            });
            let moved = this.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase == gpui::DispatchPhase::Bubble {
                    moved.update(cx, |this, cx| this.on_mouse_move(ev, window, cx)).ok();
                }
            });
            let held = this.clone();
            window.on_mouse_event(move |ev: &gpui::LongPressEvent, phase, window, cx| {
                if phase != gpui::DispatchPhase::Bubble {
                    return;
                }
                if ev.phase == TouchPhase::Started && !window.default_prevented() {
                    right_click(ev.start_position, window, cx);
                }
                held.update(cx, |this, cx| match ev.phase {
                    TouchPhase::Started if this.selection.is_dragging() => this.close_menu(cx),
                    TouchPhase::Started => this.pressed_elsewhere(cx),
                    phase => this.on_touch(phase, ev.position, cx),
                })
                .ok();
            });
            let dragged = this.clone();
            window.on_mouse_event(move |ev: &gpui::TouchDragEvent, phase, _, cx| {
                if phase == gpui::DispatchPhase::Bubble {
                    dragged.update(cx, |this, cx| this.on_touch(ev.phase, ev.position, cx)).ok();
                }
            });
            let released = this.clone();
            window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                if phase == gpui::DispatchPhase::Bubble && ev.button == MouseButton::Left {
                    released.update(cx, |this, cx| this.on_mouse_up(ev, window, cx)).ok();
                }
            });
        },
    )
    .absolute()
    .size_0()
}

fn right_click(at: Point<Pixels>, window: &mut Window, cx: &mut App) {
    // Claims the long press: gpui otherwise makes a tap of letting go.
    window.prevent_default();
    let press = gpui::MouseDownEvent {
        button: MouseButton::Right,
        position: at,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    };
    window.defer(cx, move |window, cx| {
        window.dispatch_event(gpui::InputEvent::to_platform_input(press), cx);
    });
}

fn drive_bench(app: gpui::WeakEntity<Dirigent>, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        let Some(this) = app.upgrade() else { return };
        let (perf, overlay, perf_part, viewport) = {
            let this = this.read(cx);
            this.last_input.set(Instant::now());
            let viewport = match &this.pane {
                Pane::Thread(t) if !t.timeline.items.is_empty() => Some(t.list.viewport_bounds()),
                _ => None,
            };
            (this.perf.clone(), this.performance_overlay, this.islands.id(Part::Perf), viewport)
        };
        if perf.take_drawn_frames(overlay, cx) == perf::Overlay::Stale {
            cx.notify(perf_part);
        }
        let Some(step) = perf.bench_step(viewport.is_some()) else { return };
        match (step, viewport) {
            (perf::Step::Scroll { by, whole_window }, Some(viewport)) => {
                if whole_window {
                    this.update(cx, |_, cx| cx.notify());
                }
                let wheel = gpui::ScrollEvent {
                    position: viewport.center(),
                    // The wheel moves the content: down, to scroll up.
                    delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), -by)),
                    modifiers: gpui::Modifiers::default(),
                    touch_phase: TouchPhase::Moved,
                    source: gpui::ScrollSource::Pointer,
                };
                window.dispatch_event(gpui::InputEvent::to_platform_input(wheel), cx);
            }
            (perf::Step::Select { viewport_fraction }, Some(viewport)) => this.update(cx, |this, cx| {
                let to = gpui::point(viewport.center().x, viewport.top() + viewport.size.height * viewport_fraction);
                if this.selection.press_first(Doc::Thread) {
                    this.drag_selection(to, cx);
                    this.selection.end_drag();
                } else {
                    cx.notify();
                }
            }),
            (perf::Step::Open { nth }, _) => this.update(cx, |this, cx| {
                let mut longest = this.all_threads();
                longest.sort_by_key(|(_, t)| std::cmp::Reverse(t.entry_count));
                let Some((host, thread)) = longest.get(nth % perf::BENCH_THREADS.min(longest.len()).max(1)) else { return };
                let (host, id, name) = (host.to_string(), thread.id.clone(), format!("{} entries", thread.entry_count));
                let start = Instant::now();
                this.select_thread(&host, &id, cx);
                perf.bench_opened(&name, start.elapsed());
            }),
            _ => this.update(cx, |_, cx| cx.notify()),
        }
        drive_bench(app, window);
    });
}

fn note_input(last: Rc<Cell<Instant>>) -> impl IntoElement {
    gpui::canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            fn note<E: gpui::MouseEvent>(window: &mut Window, last: &Rc<Cell<Instant>>) {
                let last = last.clone();
                window.on_mouse_event(move |_: &E, phase, _, _| {
                    if phase == gpui::DispatchPhase::Capture {
                        last.set(Instant::now());
                    }
                });
            }
            note::<MouseMoveEvent>(window, &last);
            note::<gpui::MouseDownEvent>(window, &last);
            note::<gpui::ScrollEvent>(window, &last);
        },
    )
    .absolute()
    .size_0()
}

/// Clears `menu_dismissed` at the start of every press, before any menu's
/// `on_mouse_down_out` (capture runs in paint order and this paints first). A window-level
/// listener rather than the root's `capture_any_mouse_down`: that one only fires while the
/// root is hovered, and an occluding overlay (the Add project modal) unhovers it, which
/// left the flag stuck and swallowed every later menu-trigger click.
fn reset_press_flags(cx: &mut Context<Dirigent>) -> impl IntoElement {
    let this = cx.entity().downgrade();
    gpui::canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let this = this.clone();
            window.on_mouse_event(move |_: &gpui::MouseDownEvent, phase, _, cx| {
                if phase == gpui::DispatchPhase::Capture {
                    this.update(cx, |this, _| {
                        this.menu_dismissed = false;
                        this.caption_press = false;
                    })
                    .ok();
                }
            });
        },
    )
    .absolute()
    .size_0()
}

impl Render for Dirigent {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // gpui's spacing (`p_2`, `gap_1`, ...) is in rems: 16px, zoomed like every `u` size.
        window.set_rem_size(u(16.));
        self.window_width = window.viewport_size().width / u(1.);
        theme::set_compact(self.window_width);
        self.take_drawn_frames(cx);
        self.selection.forget_laid(Doc::Changelog);
        if !self.panel_open() {
            self.selection.forget_laid(Doc::Log);
        }
        menu::Nav::begin(menu::Renderer::Window, self.menu.as_ref(), cx);
        self.settle_panel();
        self.sync_screen(cx);
        self.field.want = self.field_spec(window);
        self.redraw_field(false, cx);
        let docked = !self.sidebar_hidden;
        let bg = self.config.background;
        let mut fill = theme::t().panel;
        if bg.pattern != Pattern::Off && bg.reach == Reach::Full {
            fill = theme::alpha(fill, ((fill & 0xff) as f32 * ambient::PANE_FILL_ALPHA).round() as u32);
        }
        let opacity = self.app_opacity();
        if self.onboarding.as_ref().is_some_and(|s| s.leaving.is_some()) {
            window.request_animation_frame();
        }
        let covered = window.insets().effective();
        let behind_the_bars = if theme::compact() && (!self.at_sidebar || self.modal.is_some()) { fill } else { theme::t().canvas };
        let app = (!self.onboarding_taking_input()).then(|| {
            if theme::compact() {
                let part = self.compact_part();
                let at_sidebar = part == Part::Sidebar;
                return div()
                    .relative()
                    .size_full()
                    .when(opacity < 1., |d| d.opacity(opacity))
                    .when(at_sidebar && bg.reach == Reach::Edge, |d| d.children(self.field.layer(px(0.))))
                    .when(!at_sidebar, |d| d.bg(rgba(fill)))
                    .when(titlebar::CUSTOM && !at_sidebar, |d| d.child(titlebar::strip(cx)))
                    .child(self.island(part));
            }
            let side_panel = self.panel_open().then(|| div().w(u(self.log_width)).min_w_0().h_full().child(self.island(Part::Panel)));
            let main = div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .child(div().flex_1().min_w(u(PANE_MIN)).h_full().child(self.island(Part::Pane)))
                .children(side_panel);
            let panel = div()
                .relative()
                .flex_1()
                .min_w(u(PANE_MIN))
                .bg(rgba(fill))
                .overflow_hidden()
                .flex()
                .flex_col()
                .when(titlebar::CUSTOM, |d| d.child(titlebar::strip(cx)))
                .child(main);
            div()
                .relative()
                .size_full()
                .flex()
                .flex_row()
                .when(opacity < 1., |d| d.opacity(opacity))
                .when(docked, |d| d.child(sidebar::docked(self, cx)))
                .child(panel)
                .when(!docked, |d| d.child(sidebar::peek(self, cx)))
        });
        let field = self.field.layer(px(0.));
        let field = match &self.onboarding {
            Some(_) => field.map(|l| onboarding::curtain(self, l)),
            None => field.filter(|_| bg.reach == Reach::Full).map(IntoElement::into_any_element),
        };
        let key_context = match &self.menu {
            Some(_) => format!("{KEY_CONTEXT} {}", menu::KEY_CONTEXT),
            None if self.onboarding_taking_input() => format!("{KEY_CONTEXT} {}", onboarding::KEY_CONTEXT),
            None => KEY_CONTEXT.to_owned(),
        };
        let shown = div()
            .absolute()
            .top(covered.top)
            .right(covered.right)
            .bottom(covered.bottom)
            .left(covered.left)
            .flex()
            .flex_row()
            .children(field)
            .children(app)
            .children(self.onboarding.is_some().then(|| onboarding::render(self, cx)))
            .children(self.add_project.as_ref().filter(|_| self.onboarding.is_none()).map(|s| add_project::render(self, s, cx)))
            .children(self.modal.map(|m| {
                let _span = perf::span("modal");
                match m {
                    Modal::Settings => settings::render(self, cx),
                    Modal::Usage => usage::render(self, cx),
                    Modal::Changelog => changelog::render(self, cx),
                }
            }))
            .when(theme::TOUCH, |d| d.child(self.selection.touch_controls(Doc::Changelog)))
            .children(self.viewer.clone().map(|viewer| {
                let viewer = AnyView::from(viewer).cached(StyleRefinement::default().size_full());
                div().absolute().inset_0().child(viewer)
            }))
            .children(crate::screen::preview(self, window.viewport_size(), cx))
            .children(link_menu::render(self, cx))
            .children(thread::context_menu(self, cx))
            .children(drafts::context_menu(self, cx))
            .children(toasts::corner(self, cx))
            .children(self.performance_overlay.then(|| div().absolute().inset_0().child(self.island(Part::Perf))))
            .when(titlebar::CUSTOM, |d| d.child(titlebar::controls(window)));
        div()
            .key_context(key_context.as_str())
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(menu::up))
            .on_action(cx.listener(menu::down))
            .on_action(cx.listener(menu::left))
            .on_action(cx.listener(menu::right))
            .on_action(cx.listener(menu::pick))
            .on_action(cx.listener(Self::new_thread))
            .on_action(cx.listener(Self::dismiss))
            .on_action(cx.listener(Self::back))
            .on_action(cx.listener(Self::focus_composer_key))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::toggle_log_key))
            .on_action(|_: &Quit, _, cx| cx.quit())
            .on_action(cx.listener(Self::text_bigger))
            .on_action(cx.listener(Self::text_smaller))
            .on_action(cx.listener(Self::text_reset))
            .on_action(cx.listener(Self::toggle_performance))
            .on_action(cx.listener(Self::copy_selection))
            .on_action(cx.listener(Self::open_app_link))
            .on_action(cx.listener(Self::on_link_menu))
            .on_action(cx.listener(Self::onboarding_continue))
            .child(reset_press_flags(cx))
            .child(track_mouse(cx))
            .child(note_input(self.last_input.clone()))
            .relative()
            .size_full()
            .bg(rgba(behind_the_bars))
            .text_color(rgba(theme::t().fg))
            .font_family(self.fonts.ui.clone())
            // No ligatures, anywhere: `calt` is what Lilex uses for them, `liga` for good measure.
            .font_features(FontFeatures::new([(FontFeatureTag::CALT, 0), (FontFeatureTag::expect_valid(*b"liga"), 0)]))
            .text_size(text::base())
            .child(shown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pictures::Blob;
    use dirigent_protocol::transcript::{Api, Assistant, Stop};

    fn entry(seq: u64) -> Entry {
        user(seq, &format!("e{seq}"), None, "")
    }

    fn seqs(entries: &[Entry]) -> Vec<u64> {
        entries.iter().map(|e| e.seq).collect()
    }

    #[test]
    fn a_message_given_back_joins_what_was_typed_since() {
        let image = |n: u32, byte: u8| Attachment::new(n, Content::Image(Blob::from_bytes("image/png", vec![byte]).unwrap()), None);
        let images = |d: &Draft| d.1.iter().map(|a| (a.n, a.to_row().1[0])).collect::<Vec<_>>();
        let back = || ("a [image-1] b [image-3]".to_owned(), vec![image(1, 11), image(3, 13)]);
        let d = rejoin(back(), (" \n".into(), vec![]));
        assert_eq!((d.0.as_str(), images(&d)), ("a [image-1] b [image-3]", vec![(1, 11), (3, 13)]));
        let d = rejoin(back(), ("no images".into(), vec![]));
        assert_eq!((d.0.as_str(), images(&d)), ("a [image-1] b [image-3]\n\nno images", vec![(1, 11), (3, 13)]));
        let d = rejoin(back(), ("new [image-2] [image-1]".into(), vec![image(1, 1), image(2, 2)]));
        assert_eq!(d.0, "a [image-3] b [image-5]\n\nnew [image-2] [image-1]");
        assert_eq!(images(&d), [(1, 1), (2, 2), (3, 11), (5, 13)]);
        let file = Attachment::saved_file(1, "h", "/d/a.pdf");
        let d = rejoin(("read [file-1]".into(), vec![file]), ("see [image-1]".into(), vec![image(1, 1)]));
        assert_eq!((d.0.as_str(), d.1[1].token()), ("read [file-2]\n\nsee [image-1]", "[file-2]".into()));
    }

    fn at(seq: u64, id: &str, parent: Option<&str>, body: Body) -> Entry {
        Entry { seq, id: id.into(), parent_id: parent.map(str::to_owned), at: 0, body }
    }

    fn user(seq: u64, id: &str, parent: Option<&str>, text: &str) -> Entry {
        at(seq, id, parent, Body::User { content: vec![Block::text(text)] })
    }

    fn reply(seq: u64, id: &str, parent: Option<&str>, text: &str) -> Entry {
        let reply = Assistant {
            content: vec![Block::text(text)],
            model: "m".into(),
            provider: String::new(),
            api: Api::Anthropic,
            effort: None,
            usage: Default::default(),
            stop: Stop::End,
            error: None,
            duration_ms: 0,
        };
        at(seq, id, parent, Body::Assistant(reply))
    }

    #[test]
    fn a_fetch_asks_for_what_follows_the_unbroken_run_it_can_read() {
        let asks_after = |entries: &[Entry]| end_of_readable_run(entries).map(|e| (e.seq, e.id));
        let e1 = Some((1, "e1".to_owned()));
        assert_eq!(asks_after(&[]), None);
        assert_eq!(asks_after(&[entry(1)]), None, "the first is missing");
        assert_eq!(asks_after(&[entry(0), entry(1)]), e1);
        assert_eq!(asks_after(&[entry(0), entry(1), entry(3)]), e1);
        let from_newer_host = at(2, "e2", None, Body::Unknown);
        assert_eq!(asks_after(&[entry(0), entry(1), from_newer_host, entry(3)]), e1, "an updated desktop can read it");
    }

    #[test]
    fn a_reply_merges_with_pushes_either_way() {
        let range = |a: u64, b: u64| (a..b).map(entry).collect::<Vec<_>>();
        let merge_after = |after, sent, have, stale| {
            let (kept, fresh) = merge_reply(after, sent, have, stale);
            (seqs(&kept), seqs(&fresh))
        };
        let merge = |sent, have, stale| merge_after(None, sent, have, stale);
        assert_eq!(merge(range(0, 4), range(0, 2), None), (vec![0, 1], vec![2, 3]));
        assert_eq!(merge(range(0, 2), vec![], None), (vec![], vec![0, 1]));
        assert_eq!(merge(range(0, 2), range(0, 4), None), (vec![0, 1, 2, 3], vec![]));
        assert_eq!(merge(range(0, 2), range(0, 4), Some(2)), (vec![0, 1, 3], vec![]));
        assert_eq!(merge(range(0, 4), vec![entry(0), entry(3)], None), (vec![0, 1, 2, 3], vec![]));

        assert_eq!(merge_after(Some(1), range(2, 4), range(0, 2), None), (vec![0, 1], vec![2, 3]));
        let overtaken_by_a_push = vec![entry(0), entry(1), entry(4)];
        assert_eq!(merge_after(Some(1), range(2, 4), overtaken_by_a_push, None), (vec![0, 1, 2, 3, 4], vec![]));
        let with_a_gap = vec![entry(0), entry(2)];
        assert_eq!(merge_after(Some(0), range(1, 3), with_a_gap, None), (vec![0, 1, 2], vec![]));
        assert_eq!(merge_after(Some(1), vec![], range(0, 4), Some(2)), (vec![0, 1, 3], vec![]));
    }

    #[test]
    fn edits_branch_the_timeline() {
        let mut t = OpenThread::new("h", "t", Transcript::default(), transcript_list());
        let texts = |t: &OpenThread| {
            t.timeline
                .items
                .iter()
                .map(|i| match i {
                    Item::User { text, .. } | Item::Assistant(text) => text.clone(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        t.fold(user(0, "u1", None, "hi"));
        t.fold(reply(1, "r1", Some("u1"), "hello"));
        assert_eq!(texts(&t), ["hi", "hello"]);
        assert_eq!(t.typed_message(0).map(|e| e.id.as_str()), Some("u1"));
        assert!(t.typed_message(1).is_none());
        assert_eq!(t.fold(user(2, "u2", None, "hey")), Some(0));
        assert_eq!(texts(&t), ["hey"]);
        t.fold(reply(3, "r2", Some("u2"), "howdy"));
        assert_eq!(texts(&t), ["hey", "howdy"]);
        assert_eq!(t.item_at("r2"), Some(1));
        assert_eq!(t.item_at("r1"), None);
        t.timeline = Timeline::default();
        t.rewound = Some(Rewound { request: 1, entry_id: "u2".into(), text: "yo".into(), images: vec![] });
        assert_eq!(t.fold(reply(4, "r3", Some("r2"), "still here")), None);
        assert!(texts(&t).is_empty());
        t.fold(user(5, "u3", None, "yo"));
        assert!(t.rewound.is_none());
        assert_eq!(texts(&t), ["yo"]);
    }

    #[test]
    fn the_log_moves_past_a_compaction_unless_it_shows_an_older_work() {
        let calls_a_tool = |seq, id: &str, parent| {
            let mut e = reply(seq, id, parent, "");
            if let Body::Assistant(a) = &mut e.body {
                a.content = vec![Block::ToolCall { id: id.into(), name: "bash".into(), input: Default::default() }];
                a.stop = Stop::ToolUse;
            }
            e
        };
        let compaction = Body::Compaction {
            summary: "so far".into(),
            first_kept: String::new(),
            tokens_before: 0,
            model: "m".into(),
            usage: Default::default(),
        };
        let before = vec![
            user(0, "u1", None, "hi"),
            calls_a_tool(1, "r1", Some("u1")),
            reply(2, "r2", Some("r1"), "hello"),
            user(3, "u2", Some("r2"), "and?"),
            calls_a_tool(4, "r3", Some("u2")),
        ];
        let (older_work, open_work, work_after) = (1, 4, 6);
        for (shown, moves_to) in [(Some(open_work), Some(work_after)), (Some(older_work), None), (None, None)] {
            let mut t = OpenThread::new("h", "t", before.clone().into(), transcript_list());
            assert_eq!(t.timeline.open_work(), Some(open_work));
            t.log = shown;
            assert_eq!(t.take(at(5, "c1", Some("r3"), compaction.clone())).1, None, "no work to move to yet");
            assert_eq!(t.take(calls_a_tool(6, "r4", Some("c1"))).1, moves_to, "shown: {shown:?}");
            assert_eq!(t.log, shown);
        }
    }

    #[test]
    fn a_log_that_waits_for_a_reply_becomes_the_log_of_its_work() {
        let waiting = || {
            let mut t = OpenThread::new("h", "t", vec![user(0, "u1", None, "hi")].into(), transcript_list());
            t.log = Some(thread::TAIL);
            t
        };
        let mut thought_first = reply(1, "r1", Some("u1"), "hello");
        if let Body::Assistant(a) = &mut thought_first.body {
            a.content.insert(0, Block::Thinking { text: "hm".into(), signature: None, redacted: false });
        }
        let mut t = waiting();
        assert_eq!(t.take(thought_first).1, None, "the log on screen is already this one");
        assert_eq!(t.log, Some(1));

        let mut t = waiting();
        assert_eq!(t.take(reply(1, "r1", Some("u1"), "hello")).1, None);
        assert_eq!(t.log, Some(thread::TAIL), "a reply without steps has no log");
    }

    #[test]
    fn an_effort_is_held_to_what_the_model_takes() {
        let claude = ["low", "medium", "high", "xhigh", "max"].map(String::from);
        assert_eq!(held_effort("medium", &claude).as_deref(), Some("medium"));
        assert_eq!(held_effort("off", &claude).as_deref(), Some("low"));
        assert_eq!(held_effort("minimal", &claude).as_deref(), Some("low"));
        assert_eq!(held_effort("xhigh", &claude[..3]).as_deref(), Some("high"));
        assert_eq!(held_effort("high", &claude[..2]).as_deref(), Some("medium"));
        assert_eq!(held_effort("high", &[]), None);
    }

    #[test]
    fn a_reset_keeps_the_scroll_position() {
        let entries = vec![
            user(0, "u1", None, "hi"),
            reply(1, "r1", Some("u1"), "hello"),
            user(2, "u2", Some("r1"), "and?"),
            reply(3, "r2", Some("u2"), "that's all"),
        ];
        let mut t = OpenThread::new("h", "t", entries[..2].to_vec().into(), transcript_list());
        let top = |t: &OpenThread| {
            let top = t.list.logical_scroll_top();
            (top.item_ix, top.offset_in_item)
        };
        t.reset_keeping_scroll();
        assert!(t.list.is_following_tail());
        t.list.scroll_to(ListOffset { item_ix: 1, offset_in_item: px(12.) });
        t.timeline = timeline_of(&entries);
        t.reset_keeping_scroll();
        assert_eq!(t.list.item_count(), 5);
        assert!(!t.list.is_following_tail());
        assert_eq!(top(&t), (1, px(12.)));
        t.list.scroll_to(ListOffset { item_ix: 3, offset_in_item: px(12.) });
        t.timeline = timeline_of(&entries[..1]);
        t.reset_keeping_scroll();
        assert_eq!(top(&t), (2, px(0.)));
    }

    #[test]
    fn the_rest_of_a_thread_comes_in_above_its_end() {
        let turn = |n: u64| {
            let (seq, user_id, reply_id) = (2 * n, format!("u{n}"), format!("r{n}"));
            let before = n.checked_sub(1).map(|n| format!("r{n}"));
            [user(seq, &user_id, before.as_deref(), &format!("q{n}")), reply(seq + 1, &reply_id, Some(&user_id), "a")]
        };
        let entries: Vec<Entry> = (0..5).flat_map(turn).collect();
        let texts = |t: &OpenThread| {
            let items = t.timeline.items.iter();
            items.filter_map(|i| if let Item::User { text, .. } = i { Some(text.clone()) } else { None }).collect::<Vec<_>>()
        };

        let mut t = OpenThread::new("h", "t", entries[5..8].to_vec().into(), transcript_list());
        t.list.scroll_to(ListOffset { item_ix: 1, offset_in_item: px(12.) });
        entries[8..].iter().for_each(|e| assert!(t.take(e.clone()).0.is_some()));
        t.list.splice(3..3, 2);
        t.show_whole(entries[..7].to_vec().into());
        assert_eq!(texts(&t), ["q0", "q1", "q2", "q3", "q4"], "what came while it loaded is still there");
        assert_eq!(t.list.item_count(), 11);
        let top = t.list.logical_scroll_top();
        assert_eq!((t.timeline.entry_id(top.item_ix), top.offset_in_item), (Some("u3"), px(12.)));

        let left_at = t.list.clone();
        let mut t = OpenThread::new("h", "t", entries[5..8].to_vec().into(), transcript_list());
        t.list.reset(0);
        t.take(entries[8].clone());
        t.list.splice(3..3, 1);
        t.list.remeasure_items(4..5);
        t.show_whole(entries.clone().into());
        assert_eq!(t.list.item_count(), 11, "showed nothing until then");
        t.scroll_as(left_at);
        assert_eq!(t.timeline.entry_id(t.list.logical_scroll_top().item_ix), Some("u3"));

        let mut t = OpenThread::new("h", "t", entries[5..8].to_vec().into(), transcript_list());
        t.streaming.echo.push(Echo::sent("q4".into(), PromptMode::Prompt));
        t.show_whole(entries.into());
        assert!(t.streaming.echo.is_empty(), "the message itself is there");
        assert!(t.list.is_following_tail());
    }

    #[test]
    fn a_reply_that_streams_while_the_rest_loads_keeps_its_beginning() {
        let mut t = OpenThread::new("h", "t", Transcript::default(), transcript_list());
        for event in [Event::MessageStart, Event::Text { index: 0, delta: "one\n".into() }] {
            t.streaming.apply(&event);
        }
        t.show_whole(vec![user(0, "u0", None, "q"), reply(1, "r0", Some("u0"), "a"), user(2, "u1", Some("r0"), "and?")].into());
        t.streaming.apply(&Event::Text { index: 0, delta: "two\n".into() });
        assert_eq!(t.streaming.steps, [view::Step::Text("one\ntwo\n".into())]);
    }

    #[test]
    fn what_was_being_read_stays_though_the_end_began_inside_a_run() {
        let mut calls = reply(1, "r0", Some("u0"), "");
        if let Body::Assistant(a) = &mut calls.body {
            a.content = vec![Block::ToolCall { id: "c".into(), name: "bash".into(), input: Default::default() }];
            a.stop = Stop::ToolUse;
        }
        let entries = vec![
            user(0, "u0", None, "q"),
            calls,
            user(2, "steer", Some("r0"), "this way"),
            reply(3, "r1", Some("steer"), "done"),
            user(4, "u1", Some("r1"), "and?"),
            reply(5, "r2", Some("u1"), "that too"),
        ];
        let mut t = OpenThread::new("h", "t", entries[2..].to_vec().into(), transcript_list());
        let reading = (0..t.timeline.items.len()).find(|&ix| t.timeline.entry_id(ix) == Some("u1")).unwrap();
        t.list.scroll_to(ListOffset { item_ix: reading, offset_in_item: px(5.) });
        t.show_whole(entries.into());
        let top = t.list.logical_scroll_top();
        assert_eq!((t.timeline.entry_id(top.item_ix), top.offset_in_item), (Some("u1"), px(5.)));
    }

    #[test]
    fn a_thread_opens_again_where_it_was_left() {
        let entries = vec![
            user(0, "u1", None, "hi"),
            reply(1, "r1", Some("u1"), "hello"),
            user(2, "u2", Some("r1"), "and?"),
            reply(3, "r2", Some("u2"), "that's all"),
        ];
        let top = |t: &OpenThread| {
            let top = t.list.logical_scroll_top();
            (top.item_ix, top.offset_in_item)
        };

        let left = OpenThread::new("h", "t", entries[..2].to_vec().into(), transcript_list());
        left.list.scroll_to(ListOffset { item_ix: 1, offset_in_item: px(12.) });
        let t = OpenThread::new("h", "t", entries.clone().into(), left.list.clone());
        assert_eq!(t.list.item_count(), 5);
        assert!(!t.list.is_following_tail());
        assert_eq!(top(&t), (1, px(12.)));
        assert!(t.new_output);

        let left = OpenThread::new("h", "t", entries[..2].to_vec().into(), transcript_list());
        let t = OpenThread::new("h", "t", entries.into(), left.list.clone());
        assert!(t.list.is_following_tail());
        assert!(!t.new_output);
    }
}
