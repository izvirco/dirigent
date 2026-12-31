use crate::app::{Dirigent, Menu};
use crate::icons::icon;
use crate::input::TextInput;
use crate::menu::{self, Side};
use crate::modal;
use crate::theme::{self, dollars, kilo, text, u};
use chrono::{Local, NaiveDate, TimeZone};
use dirigent_protocol::leaderboard::{Board, Range as BoardRange};
use dirigent_protocol::{Proxy, ProxyAccount, ProxyLimit, UsageBucket};
use gpui::{
    Anchor, AnyElement, Bounds, Context, Corners, Div, Entity, FontWeight, Hsla, Image, MouseMoveEvent, PathBuilder, Pixels, Point,
    SharedString, Stateful, TextAlign, TextRun, Window, anchored, canvas, deferred, div, fill, img, linear_color_stop, linear_gradient,
    point, prelude::*, px, relative, rgba, size,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const BUCKETS: [i64; 11] = [15 * MINUTE, 30 * MINUTE, HOUR, 2 * HOUR, 3 * HOUR, 6 * HOUR, 12 * HOUR, DAY, 2 * DAY, 7 * DAY, 30 * DAY];
const MAX_SLOTS: i64 = 60;
const TICKS: [i64; 10] = [HOUR, 3 * HOUR, 6 * HOUR, 12 * HOUR, DAY, 2 * DAY, 7 * DAY, 14 * DAY, 30 * DAY, 90 * DAY];
const TICK_MIN_PX: f32 = 90.;
pub fn palette() -> [u32; 6] {
    let t = theme::t();
    [t.accent_ink, t.done, t.warn, 0xb48eadff, 0x6fb3c9ff, t.error]
}
const BAND: f32 = 18.;
const AXIS: f32 = 22.;
const LINE_W: f32 = 1.5;
const GRID: [f64; 4] = [0.25, 0.5, 0.75, 1.];
const LABELS_W: f32 = 116.;
const LABEL_AVATAR: f32 = 16.;
const LABEL_GAP: f32 = 18.;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Tab {
    #[default]
    Mine,
    Board,
    Proxy,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Range {
    Day,
    #[default]
    Week,
    Month,
    Custom,
}

impl Range {
    fn span(self) -> Option<i64> {
        match self {
            Range::Day => Some(DAY),
            Range::Week => Some(7 * DAY),
            Range::Month => Some(30 * DAY),
            Range::Custom => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Range::Day => "1d",
            Range::Week => "7d",
            Range::Month => "30d",
            Range::Custom => "custom",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Group {
    #[default]
    Model,
    Provider,
    All,
}

impl Group {
    pub fn label(self) -> &'static str {
        match self {
            Group::Model => "by model",
            Group::Provider => "by provider",
            Group::All => "everything",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Metric {
    #[default]
    Cost,
    Tokens,
    Output,
    Messages,
    Used,
}

impl Metric {
    const ALL: [Metric; 4] = [Metric::Cost, Metric::Tokens, Metric::Output, Metric::Messages];

    pub fn label(self) -> &'static str {
        match self {
            Metric::Cost => "cost",
            Metric::Tokens => "tokens",
            Metric::Output => "output tokens",
            Metric::Messages => "messages",
            Metric::Used => "used",
        }
    }

    fn of(self, t: &Totals) -> f64 {
        match self {
            Metric::Cost => t.cost,
            Metric::Tokens => (t.prompt + t.output) as f64,
            Metric::Output => t.output as f64,
            Metric::Messages => t.messages as f64,
            Metric::Used => t.used,
        }
    }

    fn fmt(self, v: f64) -> String {
        match self {
            Metric::Cost => dollars(v),
            Metric::Used => percent(v),
            _ => kilo(v.round() as u64),
        }
    }
}

fn percent(v: f64) -> String {
    format!("{}%", (v * 100.).round())
}

#[derive(Default)]
pub struct View {
    pub metric: Metric,
    pub running: bool,
    pub hidden: HashSet<String>,
}

#[derive(Default)]
pub struct State {
    pub tab: Tab,
    pub mine: View,
    pub board: View,
    pub proxy: View,
    pub range: Range,
    pub since: i64,
    pub until: i64,
    pub group: Group,
    pub buckets: HashMap<String, Vec<UsageBucket>>,
    pub request: Option<u64>,
    pub proxies: HashMap<String, Proxy>,
    pub proxy_request: Option<u64>,
    pub limit: String,
    pub hover: Option<Point<Pixels>>,
    plot: Rc<RefCell<Bounds<Pixels>>>,
    /// The window is a range up to now (not paged back, not custom), so it moves on with now.
    follows_now: bool,
}

impl State {
    pub fn new() -> Self {
        let mut s = Self::default();
        s.set_range(Range::Week);
        s.board.running = true;
        s.limit = "7d".into();
        s
    }

    pub fn view_mut(&mut self) -> &mut View {
        match self.tab {
            Tab::Mine => &mut self.mine,
            Tab::Board => &mut self.board,
            Tab::Proxy => &mut self.proxy,
        }
    }

    fn drop_window(&mut self) {
        self.buckets.clear();
        self.proxies.values_mut().for_each(|p| p.samples.clear());
    }

    fn limits(&self) -> Vec<&str> {
        let mut names: Vec<&str> =
            self.proxies.values().flat_map(|p| &p.accounts).flat_map(|a| &a.limits).map(|l| l.name.as_str()).collect();
        names.sort();
        names.dedup();
        names
    }

    fn limit(&self) -> &str {
        let names = self.limits();
        if names.contains(&self.limit.as_str()) { &self.limit } else { names.first().copied().unwrap_or(&self.limit) }
    }

    pub fn set_range(&mut self, range: Range) {
        let Some(span) = range.span() else {
            self.range = range;
            return;
        };
        self.range = range;
        self.until = align(now_ms(), bucket_for(span)) + bucket_for(span);
        self.since = self.until - span;
        self.follows_now = true;
        self.drop_window();
    }

    /// Moves a window that follows now on, once now has left it.
    pub fn catch_up(&mut self) {
        if self.follows_now && !self.at_now() {
            self.set_range(self.range);
        }
    }

    pub fn page(&mut self, dir: i64) {
        let span = self.until - self.since;
        let now = now_ms();
        if dir > 0 && self.until > now {
            return;
        }
        self.since += dir * span;
        self.until += dir * span;
        self.follows_now = false;
        self.drop_window();
        if self.until > now {
            self.set_range(self.range);
        }
    }

    pub fn set_custom(&mut self, from: NaiveDate, to: NaiveDate) {
        let (from, to) = if from <= to { (from, to) } else { (to, from) };
        self.range = Range::Custom;
        self.follows_now = false;
        self.since = midnight(from);
        self.until = midnight(to) + DAY;
        self.drop_window();
    }

    pub fn bucket(&self) -> i64 {
        bucket_for(self.until - self.since)
    }

    pub fn at_now(&self) -> bool {
        self.until > now_ms()
    }
}

fn bucket_for(span: i64) -> i64 {
    BUCKETS.into_iter().find(|b| span / b <= MAX_SLOTS).unwrap_or(BUCKETS[BUCKETS.len() - 1])
}

fn slot_label(ms: i64) -> String {
    match ms {
        DAY => "day".into(),
        ms if ms == 7 * DAY => "week".into(),
        ms if ms >= DAY => format!("{}d", ms / DAY),
        ms if ms >= HOUR => format!("{}h", ms / HOUR),
        ms => format!("{}m", ms / MINUTE),
    }
}

fn now_ms() -> i64 {
    std::time::UNIX_EPOCH.elapsed().map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub fn local(ms: i64) -> chrono::DateTime<Local> {
    Local.timestamp_millis_opt(ms).single().unwrap_or_else(|| Local.timestamp_millis_opt(0).unwrap())
}

fn align(t: i64, step: i64) -> i64 {
    let off = local(t).offset().local_minus_utc() as i64 * 1000;
    (t + off).div_euclid(step) * step - off
}

pub fn day_of(ms: i64) -> String {
    local(ms).format("%Y-%m-%d").to_string()
}

pub fn parse_day(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()
}

fn midnight(d: NaiveDate) -> i64 {
    let dt = d.and_hms_opt(0, 0, 0).unwrap();
    Local.from_local_datetime(&dt).earliest().map(|t| t.timestamp_millis()).unwrap_or(0)
}

#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Totals {
    pub prompt: u64,
    pub output: u64,
    pub cached: u64,
    pub cost: f64,
    pub messages: u64,
    pub used: f64,
}

impl Totals {
    fn of(input: u64, output: u64, cache_read: u64, cache_write: u64, cost: f64, messages: u64) -> Self {
        Totals { prompt: input + cache_read + cache_write, output, cached: cache_read, cost, messages, used: 0. }
    }

    fn sum(&mut self, o: &Totals) {
        let Totals { prompt, output, cached, cost, messages, used: _ } = *o;
        self.prompt += prompt;
        self.output += output;
        self.cached += cached;
        self.cost += cost;
        self.messages += messages;
    }

    fn cached_pct(&self) -> String {
        if self.prompt == 0 { "–".into() } else { format!("{}%", (self.cached as f64 / self.prompt as f64 * 100.).round()) }
    }

    fn split(&self) -> String {
        format!("{} in · {} out · {} cached", kilo(self.prompt), kilo(self.output), self.cached_pct())
    }
}

struct Series {
    key: String,
    label: String,
    detail: String,
    color: u32,
    hidden: bool,
    slots: Vec<Totals>,
    total: Totals,
    from: usize,
    avatar: Option<Arc<Image>>,
    you: bool,
    member_of: Option<String>,
    pool: Option<Pool>,
}

impl Series {
    fn new(key: String, label: String, detail: String, slots: usize) -> Self {
        Series {
            key,
            label,
            detail,
            color: 0,
            hidden: false,
            slots: vec![Totals::default(); slots],
            total: Totals::default(),
            from: 0,
            avatar: None,
            you: false,
            member_of: None,
            pool: None,
        }
    }

    fn add(&mut self, slot: usize, t: Totals) {
        self.slots[slot].sum(&t);
        self.total.sum(&t);
    }

    fn at(&self, i: usize, metric: Metric) -> f64 {
        metric.of(&self.slots[i])
    }
}

struct Model {
    since: i64,
    bucket: i64,
    slots: usize,
    metric: Metric,
    running: bool,
    series: Vec<Series>,
    total: Totals,
    label_line_ends: bool,
    end: i64,
    accounts: Vec<Series>,
}

#[derive(Debug, PartialEq)]
struct Pool {
    capacity: f64,
    now: Option<i64>,
    used_now: f64,
    resets: Vec<Reset>,
}

#[derive(Debug, PartialEq)]
struct Reset {
    at: i64,
    /// How much of the pool is still used once the account has started over.
    used_after: f64,
}

impl Model {
    fn new(since: i64, bucket: i64, slots: usize, mut series: Vec<Series>, view: &View, label_line_ends: bool) -> Self {
        let palette = palette();
        let mut total = Totals::default();
        for (i, s) in series.iter_mut().enumerate() {
            if s.color == 0 {
                s.color = palette[i % palette.len()];
            }
            s.hidden = view.hidden.contains(&s.key);
            if !s.hidden {
                total.sum(&s.total);
            }
            if view.running {
                for i in 1..s.slots.len() {
                    let before = s.slots[i - 1];
                    s.slots[i].sum(&before);
                }
            }
        }
        let end = since + slots as i64 * bucket;
        Self { since, bucket, slots, metric: view.metric, running: view.running, series, total, label_line_ends, end, accounts: vec![] }
    }

    fn visible(&self) -> impl Iterator<Item = &Series> {
        self.series.iter().filter(|s| !s.hidden)
    }

    fn moves(&self, line: &Series, i: usize) -> Vec<(&Series, f64)> {
        let mut moves: Vec<(&Series, f64)> = self
            .accounts
            .iter()
            .filter(|a| !a.hidden && a.member_of.as_ref() == Some(&line.key) && i > 0)
            .map(|s| (s, s.slots[i].used - s.slots[i - 1].used))
            .filter(|(_, d)| d.abs() >= 0.005)
            .collect();
        moves.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
        moves
    }

    fn scale(&self) -> f64 {
        if self.metric == Metric::Used {
            return self.visible().filter_map(|s| Some(s.pool.as_ref()?.capacity)).fold(1., f64::max);
        }
        let max = self.visible().flat_map(|s| (s.from..self.slots).map(|i| s.at(i, self.metric))).fold(0., f64::max);
        if max <= 0. {
            return 1.;
        }
        let mag = 10f64.powf(max.log10().floor());
        let n = max / mag;
        mag * if n <= 1. {
            1.
        } else if n <= 2. {
            2.
        } else if n <= 5. {
            5.
        } else {
            10.
        }
    }
}

fn rank(series: &mut [Series], metric: Metric) {
    series.sort_by(|a, b| metric.of(&b.total).total_cmp(&metric.of(&a.total)).then_with(|| a.key.cmp(&b.key)));
}

fn mine(s: &State) -> Model {
    let bucket = s.bucket();
    let slots = ((s.until - s.since + bucket - 1) / bucket).max(1) as usize;
    let mut by_key: HashMap<String, Series> = HashMap::new();
    for b in s.buckets.values().flatten() {
        let (key, label, detail) = match s.group {
            Group::Model => (format!("{}/{}", b.provider, b.model), b.model.clone(), b.provider.clone()),
            Group::Provider => (b.provider.clone(), b.provider.clone(), String::new()),
            Group::All => ("all".to_owned(), "everything".to_owned(), String::new()),
        };
        let i = ((b.start - s.since) / bucket).clamp(0, slots as i64 - 1) as usize;
        by_key
            .entry(key.clone())
            .or_insert_with(|| Series::new(key, label, detail, slots))
            .add(i, Totals::of(b.input, b.output, b.cache_read, b.cache_write, b.cost, b.messages));
    }
    let mut series: Vec<Series> = by_key.into_values().collect();
    rank(&mut series, s.mine.metric);
    Model::new(s.since, bucket, slots, series, &s.mine, false)
}

fn proxy(s: &State, now: i64, host_name: &dyn Fn(&str) -> String) -> Model {
    let bucket = s.bucket();
    let at_now = s.since <= now && now < s.until;
    // Up to the slot now is in: what comes after is the resets'.
    let until = if at_now { now + 1 } else { s.until };
    let slots = ((until - s.since + bucket - 1) / bucket).max(1) as usize;
    let limit = s.limit();
    let many = s.proxies.values().filter(|p| !p.accounts.is_empty()).count() > 1;
    let mut accounts = vec![];
    let mut live: HashMap<String, (f64, Option<i64>)> = HashMap::new();
    for (host, p) in &s.proxies {
        for a in &p.accounts {
            let detail = if many { format!("{} · {}", a.provider, host_name(host)) } else { a.provider.clone() };
            let mut line = Series::new(account_key(host, &a.id), a.name.clone(), detail, slots);
            let mut sampled: Vec<Option<f64>> = vec![None; slots];
            for x in p.samples.iter().filter(|x| x.account == a.id && x.limit == limit) {
                let i = ((x.start - s.since) / bucket).clamp(0, slots as i64 - 1) as usize;
                sampled[i] = Some(sampled[i].map_or(x.used, |v| v.max(x.used)));
            }
            line.from = sampled.iter().position(Option::is_some).unwrap_or(slots);
            // Before its first sample the account had that sample's use: a limit only moves when the account works or starts over.
            let mut last = sampled.get(line.from).copied().flatten().unwrap_or(0.);
            for (slot, used) in line.slots.iter_mut().zip(sampled) {
                last = used.unwrap_or(last);
                slot.used = last.min(1.);
            }
            let current = a.limits.iter().find(|l| l.name == limit);
            let pool = if many { format!("{host}/{}", a.provider) } else { a.provider.clone() };
            line.member_of = (current.is_some() || line.from < slots).then_some(pool);
            line.color = provider_color(&a.provider);
            line.hidden = s.proxy.hidden.contains(&line.key);
            let used = current.map_or(last.min(1.), |l| l.used_at(now).clamp(0., 1.));
            live.insert(line.key.clone(), (used, current.and_then(|l| l.resets_at).filter(|at| *at > now)));
            accounts.push(line);
        }
    }
    accounts.sort_by(|a, b| a.key.cmp(&b.key));
    let mut pools: Vec<&String> = accounts.iter().filter_map(|a| a.member_of.as_ref()).collect();
    pools.sort();
    pools.dedup();
    let mut lines = vec![];
    for key in pools {
        let members: Vec<&Series> = accounts.iter().filter(|a| !a.hidden && a.member_of.as_ref() == Some(key)).collect();
        let Some(first) = members.first() else { continue };
        let capacity = members.len() as f64;
        let label = if many { first.detail.clone() } else { key.clone() };
        let mut line = Series::new(key.clone(), label, String::new(), slots);
        line.color = first.color;
        line.from = members.iter().map(|m| m.from).min().unwrap_or(slots);
        for (i, slot) in line.slots.iter_mut().enumerate() {
            slot.used = members.iter().map(|m| m.slots[i].used).sum::<f64>();
        }
        let now_used: Vec<(f64, Option<i64>)> = members.iter().map(|m| live[&m.key]).collect();
        let used_now = now_used.iter().map(|m| m.0).sum::<f64>();
        let mut resets: Vec<(i64, f64)> =
            now_used.iter().filter(|m| at_now && m.0 > 0.).filter_map(|&(used, at)| Some((at?, used))).collect();
        resets.sort_by_key(|r| r.0);
        let mut used = used_now;
        let resets = resets
            .into_iter()
            .map(|(at, freed)| {
                used = (used - freed).max(0.);
                Reset { at, used_after: used }
            })
            .collect();
        line.pool = Some(Pool { capacity, now: at_now.then_some(now), used_now, resets });
        lines.push(line);
    }
    let mut model = Model::new(s.since, bucket, slots, lines, &s.proxy, false);
    model.metric = Metric::Used;
    model.end = model.end.max(s.until);
    let last = model.series.iter().filter_map(|l| l.pool.as_ref()?.resets.last()).map(|r| r.at).max();
    if let Some(last) = last {
        model.end = model.end.max(last + (last - s.since) / 25);
    }
    model.accounts = accounts;
    model
}

fn provider_color(provider: &str) -> u32 {
    match provider {
        "claude" | "anthropic" => 0xd97757ff,
        "codex" | "openai" => theme::t().fg,
        name => {
            let h = name.bytes().fold(0x811c9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x01000193));
            let c = gpui::Rgba::from(gpui::hsla((h % 360) as f32 / 360., 0.55, 0.65, 1.));
            let byte = |v: f32| (v * 255.).round() as u32;
            byte(c.r) << 24 | byte(c.g) << 16 | byte(c.b) << 8 | 0xff
        }
    }
}

fn account_key(host: &str, id: &str) -> String {
    format!("{host}/{id}")
}

fn trouble(a: &ProxyAccount) -> Option<&'static str> {
    match a {
        _ if a.disabled => Some("disabled"),
        _ if a.sign_in => Some("has to sign in again"),
        _ if a.error.is_some() => Some("failing"),
        _ => None,
    }
}

/// A limit's name as the tab says it. `7d_oi` is the part of Anthropic's weekly limit its
/// top model may use (the proxy calls it the Fable limit): a limit inside the `7d` one.
fn limit_label(name: &str) -> &str {
    match name {
        "7d_oi" => "7d Fable",
        name => name,
    }
}

fn time_left(at: i64, now: i64) -> String {
    let m = (at - now).max(0) / MINUTE;
    match m {
        0..60 => format!("{m}m"),
        60..1440 => format!("{}h {:02}m", m / 60, m % 60),
        _ => format!("{}d {}h", m / 1440, m % 1440 / 60),
    }
}

fn clock(at: i64, now: i64) -> String {
    let (t, today) = (local(at), local(now).date_naive());
    t.format(if t.date_naive() == today { "%H:%M" } else { "%a %H:%M" }).to_string()
}

fn board(board: Option<&Board>, view: &View, you: Option<&str>, avatars: &HashMap<String, Option<Arc<Image>>>) -> Model {
    let Some(b) = board else {
        return Model::new(now_ms() - DAY, HOUR, 24, vec![], view, true);
    };
    let slot = b.slot.max(1);
    let slots = ((b.until - b.since) / slot).max(1) as usize;
    let at = |t: i64| (t - b.since).div_euclid(slot).clamp(0, slots as i64 - 1) as usize;
    let mut series: Vec<Series> = b
        .players
        .iter()
        .map(|p| {
            let mut s = Series::new(p.id.clone(), p.name.clone(), String::new(), slots);
            s.from = at(p.joined_at);
            s.avatar = avatars.get(&p.picture).cloned().flatten();
            s.you = you == Some(p.id.as_str());
            for x in &p.slots {
                s.add(at(x.start), Totals::of(x.input, x.output, x.cache_read, x.cache_write, x.cost, x.messages));
            }
            s
        })
        .collect();
    rank(&mut series, view.metric);
    Model::new(b.since, slot, slots, series, view, true)
}

struct Layout {
    bounds: Bounds<Pixels>,
    plot: Bounds<Pixels>,
    since: i64,
    end: i64,
    bucket: i64,
    slots: usize,
}

impl Layout {
    fn new(bounds: Bounds<Pixels>, model: &Model) -> Self {
        let h = (bounds.size.height - u(AXIS + BAND)).max(px(0.));
        let w = (bounds.size.width - if model.label_line_ends { u(LABELS_W) } else { px(0.) }).max(px(0.));
        let plot = Bounds::new(point(bounds.left(), bounds.top() + u(BAND)), size(w, h));
        Self { bounds, plot, since: model.since, end: model.end, bucket: model.bucket, slots: model.slots }
    }

    fn at(&self, t: i64) -> Pixels {
        self.plot.left() + self.plot.size.width * ((t - self.since) as f64 / (self.end - self.since).max(1) as f64) as f32
    }

    fn x(&self, i: usize) -> Pixels {
        self.at(self.since + i as i64 * self.bucket + self.bucket / 2)
    }

    fn slot_at(&self, x: Pixels) -> Option<usize> {
        let f = f32::from(x - self.plot.left()) / f32::from(self.plot.size.width);
        let t = self.since + (f as f64 * (self.end - self.since) as f64) as i64;
        ((0. ..1.).contains(&f) && t < self.since + self.slots as i64 * self.bucket).then(|| ((t - self.since) / self.bucket) as usize)
    }
}

pub fn render(this: &Dirigent, cx: &mut Context<Dirigent>) -> AnyElement {
    let s = &this.usage;
    let lb = &this.leaderboard;
    let model = Rc::new(match s.tab {
        Tab::Mine => mine(s),
        Tab::Board => board(lb.board.as_ref(), &s.board, lb.active(&this.forge.status).map(|a| a.id.as_str()), &lb.avatars),
        Tab::Proxy => proxy(s, now_ms(), &|host| this.host_name(host)),
    });
    let hover_slot = s.hover.and_then(|p| Layout::new(*s.plot.borrow(), &model).slot_at(p.x));
    let (when, hero, list) = match s.tab {
        Tab::Mine => {
            let [metric, mode] = view_controls(this, &model, cx);
            let what = vec![metric, group_control(this, cx), mode];
            (window_controls(this, cx), Some(hero(this, &model, what)), legend(&model, cx))
        }
        Tab::Board => {
            let what = view_controls(this, &model, cx).into();
            (board_window(this, cx), Some(board_hero(this, &model, what)), ranking(&model, cx))
        }
        Tab::Proxy => (window_controls(this, cx), proxy_notice(this, cx), accounts(this, &model, cx)),
    };
    let body = div()
        .flex()
        .flex_col()
        .px(u(if theme::compact() { 16. } else { 24. }))
        .pt_4()
        .pb_4()
        .child(tabs(this, when, cx))
        .children(hero)
        .child(chart(this, model.clone(), hover_slot, cx))
        .child(list);
    modal::frame(modal::large(body), this, cx)
}

fn tabs(this: &Dirigent, when: Vec<AnyElement>, cx: &mut Context<Dirigent>) -> Div {
    let open = this.usage.tab;
    let tab = |tab: Tab, label: &'static str, cx: &mut Context<Dirigent>| {
        let on = tab == open;
        div()
            .id(SharedString::from(format!("usage-tab/{label}")))
            .h(u(28.))
            .px_2()
            .flex()
            .items_center()
            .rounded_md()
            .cursor_pointer()
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgba(if on { theme::t().fg } else { theme::t().fg_2 }))
            .when(on, |d| d.bg(rgba(theme::t().hover)))
            .hover(|d| d.text_color(rgba(theme::t().fg)))
            .on_click(cx.listener(move |this, _, _, cx| this.set_usage_tab(tab, cx)))
            .child(label)
    };
    let side = || div().flex().flex_row().items_center();
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .map(|d| if theme::compact() { d.flex_wrap().gap_y_2() } else { d.gap_4().h(u(30.)) })
        .mb_3()
        .child(side().gap_1().flex_shrink_0().ml(u(-8.)).children([
            tab(Tab::Mine, "Your usage", cx),
            tab(Tab::Board, "Leaderboard", cx),
            tab(Tab::Proxy, "Proxy", cx),
        ]))
        .child(side().gap_3().mr(u(-SEGMENT_PAD)).children(when))
}

fn join(this: &Dirigent, cx: &mut Context<Dirigent>) -> Option<AnyElement> {
    let lb = &this.leaderboard;
    if lb.active(&this.forge.status).is_some() {
        return None;
    }
    if lb.joining {
        return Some(div().text_size(text::sm()).text_color(rgba(theme::t().fg_1)).child("Joining…").into_any());
    }
    let (label, tip) = match this.forge.status.signed_in() {
        Some(_) => (
            "Join with your forge account",
            "Puts you on the public board and uploads your usage from now on (totals per hour, no prompts)",
        ),
        None => ("Sign in to join", "Opens Settings › Forge providers, where you sign in to the forge; then join here"),
    };
    Some(
        theme::button("board-join", "crown", label)
            .text_size(text::sm())
            .tooltip(theme::tooltip(tip))
            .on_click(cx.listener(|this, _, _, cx| this.join_board(cx)))
            .into_any(),
    )
}

pub fn avatar(image: Option<Arc<Image>>, name: &str, color: u32, side: f32) -> AnyElement {
    match image {
        Some(image) => img(image).size(u(side)).rounded_full().flex_shrink_0().into_any_element(),
        None => div()
            .size(u(side))
            .rounded_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(color))
            .text_size(u(side * 0.6))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgba(theme::t().panel))
            .child(name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default())
            .into_any_element(),
    }
}

fn headline(metric: Metric, v: f64) -> Div {
    let (big, small) = match metric {
        Metric::Cost => {
            let total = dollars(v);
            total.split_once('.').map(|(w, c)| (w.to_owned(), format!(".{c}"))).unwrap_or((total, String::new()))
        }
        _ => (kilo(v.round() as u64), metric.label().to_owned()),
    };
    let unit = div().text_color(rgba(theme::t().fg_1)).when(metric != Metric::Cost, |d| d.ml_2().text_size(text::lg()));
    div()
        .flex()
        .flex_row()
        .items_baseline()
        .text_size(u(34.))
        .line_height(u(40.))
        .font_weight(FontWeight::MEDIUM)
        .child(big)
        .child(unit.child(small))
}

fn hero_line(number: Div, caption: Div, what: Vec<AnyElement>) -> Div {
    let (caption_lift, what_lift) = (2., 0.);
    div()
        .flex()
        .flex_row()
        .when(theme::compact(), |d| d.flex_wrap())
        .items_end()
        .gap_3()
        .pb_2()
        .child(number.flex_shrink_0())
        .child(caption.flex_1().min_w_0().pb(u(caption_lift)).text_size(text::sm()).text_color(rgba(theme::t().fg_1)))
        .child(div().flex().flex_row().items_center().gap_3().flex_shrink_0().pb(u(what_lift)).mr(u(-SEGMENT_PAD)).children(what))
}

const SEGMENT_PAD: f32 = 6.;

fn segments(children: impl IntoIterator<Item = Stateful<Div>>) -> Div {
    div().flex().flex_row().items_center().gap_0p5().children(children)
}

fn segment(id: String, label: impl Into<SharedString>, active: bool) -> Stateful<Div> {
    let t = theme::t();
    div()
        .id(SharedString::from(id))
        .h(u(24.))
        .px(u(SEGMENT_PAD))
        .flex()
        .items_center()
        .rounded_md()
        .cursor_pointer()
        .text_size(text::sm())
        .text_color(rgba(if active { t.fg } else { t.fg_2 }))
        .when(active, |d| d.bg(rgba(t.hover)))
        .hover(move |d| d.text_color(rgba(t.fg)))
        .child(label.into())
}

fn view_controls(this: &Dirigent, model: &Model, cx: &mut Context<Dirigent>) -> [AnyElement; 2] {
    let open = this.menu == Some(Menu::UsageMetric);
    let menu = open.then(|| {
        let items = Metric::ALL
            .into_iter()
            .map(|m| {
                menu::item(format!("m/{}", m.label()), m.label(), "", model.metric == m, move |this, cx| this.set_usage_metric(m, cx), cx)
            })
            .collect();
        menu::popup(Side::Below { trigger_h: 24. }, items, cx)
    });
    let metric = theme::chip("usage-metric", model.metric.label(), false, open)
        .text_size(text::sm())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::UsageMetric, cx)))
        .children(menu);
    let per = segment("mode/per".into(), format!("per {}", slot_label(model.bucket)), !model.running)
        .on_click(cx.listener(|this, _, _, cx| this.set_usage_running(false, cx)));
    let total =
        segment("mode/total".into(), "total", model.running).on_click(cx.listener(|this, _, _, cx| this.set_usage_running(true, cx)));
    [metric.into_any_element(), segments([per, total]).into_any_element()]
}

fn group_control(this: &Dirigent, cx: &mut Context<Dirigent>) -> AnyElement {
    let s = &this.usage;
    let open = this.menu == Some(Menu::UsageGroup);
    let menu = open.then(|| {
        let items = [Group::Model, Group::Provider, Group::All]
            .into_iter()
            .map(|g| menu::item(format!("g/{}", g.label()), g.label(), "", s.group == g, move |this, cx| this.set_usage_group(g, cx), cx))
            .collect();
        menu::popup(Side::Below { trigger_h: 24. }, items, cx)
    });
    theme::chip("usage-group", s.group.label(), false, open)
        .text_size(text::sm())
        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::UsageGroup, cx)))
        .children(menu)
        .into_any_element()
}

fn window_controls(this: &Dirigent, cx: &mut Context<Dirigent>) -> Vec<AnyElement> {
    let s = &this.usage;
    let ranges = segments([Range::Day, Range::Week, Range::Month, Range::Custom].map(|r| {
        segment(format!("range/{}", r.label()), r.label(), s.range == r)
            .on_click(cx.listener(move |this, _, _, cx| this.set_usage_range(r, cx)))
    }));
    let at_now = s.at_now();
    let pager = div()
        .flex()
        .flex_row()
        .items_center()
        .child(theme::icon_button("usage-back", "chevron-left", cx, |this, cx| this.page_usage(-1, cx)))
        .child(theme::icon_button("usage-fwd", "chevron-right", cx, |this, cx| this.page_usage(1, cx)).when(at_now, |d| d.opacity(0.3)));
    let field = |input: Entity<TextInput>| {
        div()
            .w(u(100.))
            .h(u(24.))
            .px_2()
            .flex()
            .items_center()
            .rounded_md()
            .bg(rgba(theme::t().raised))
            .border_1()
            .border_color(rgba(theme::t().line))
            .text_size(text::sm())
            .child(input)
    };
    let custom = (s.range == Range::Custom).then(|| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .text_size(text::sm())
            .text_color(rgba(theme::t().fg_1))
            .child(field(this.usage_from.clone()))
            .child("to")
            .child(field(this.usage_to.clone()))
    });
    [Some(ranges), custom, Some(pager)].into_iter().flatten().map(IntoElement::into_any_element).collect()
}

fn hero(this: &Dirigent, model: &Model, what: Vec<AnyElement>) -> Div {
    let s = &this.usage;
    let messages = match model.total.messages {
        0 => "no messages".to_owned(),
        1 => "1 message".to_owned(),
        n => format!("{n} messages"),
    };
    let caption = div().truncate().child(format!("{}, {messages}", window_label(s.since, s.until, s.bucket())));
    hero_line(headline(model.metric, model.metric.of(&model.total)), caption, what)
}

fn board_window(this: &Dirigent, cx: &mut Context<Dirigent>) -> Vec<AnyElement> {
    let range = this.leaderboard.range;
    let ranges = segments(BoardRange::ALL.map(|r| {
        segment(format!("board-range/{}", r.as_str()), r.as_str(), range == r)
            .on_click(cx.listener(move |this, _, _, cx| this.set_board_range(r, cx)))
    }));
    join(this, cx).into_iter().chain([ranges.into_any_element()]).collect()
}

fn board_hero(this: &Dirigent, model: &Model, what: Vec<AnyElement>) -> Div {
    let lb = &this.leaderboard;
    let t = theme::t();
    let metric = model.metric;
    let leader = model.series.first().filter(|s| metric.of(&s.total) > 0.);
    let span = match lb.range {
        BoardRange::Day => "the last day",
        BoardRange::Week => "the last 7 days",
        BoardRange::Month => "the last 30 days",
        BoardRange::All => "all time",
    };
    let sub = div().flex().flex_row().items_center().gap_1p5();
    let said = |text: String| div().min_w_0().truncate().child(text);
    let sub = match (&lb.board, leader) {
        (None, _) if lb.error.is_some() => sub.child(said("Couldn't reach the leaderboard".into())),
        (None, _) => sub.child(said("Loading the leaderboard".into())),
        (Some(_), None) => sub.child(said(format!("Nobody has burned anything in {span} yet"))),
        (Some(_), Some(l)) => {
            let rank = model.series.iter().position(|s| s.you);
            let you = match rank {
                Some(0) => " · that's you".to_owned(),
                Some(i) => format!(" · you're #{}", i + 1),
                None => format!(" · {} players", model.series.len()),
            };
            sub.child(icon("crown", t.warn).size(u(13.))).child(said(format!("{} leads {span}{you}", l.label)))
        }
    };
    let big = match leader {
        Some(l) => headline(metric, metric.of(&l.total)),
        None => div().text_size(u(34.)).line_height(u(40.)).font_weight(FontWeight::MEDIUM).text_color(rgba(t.fg_2)).child("–"),
    };
    hero_line(big, sub, what)
}

fn proxy_notice(this: &Dirigent, cx: &mut Context<Dirigent>) -> Option<Div> {
    let s = &this.usage;
    let t = theme::t();
    let line = |color: u32| div().min_w_0().text_size(text::sm()).text_color(rgba(color));
    let mut errors: Vec<String> =
        s.proxies.iter().filter_map(|(host, p)| Some(format!("{}: {}", this.host_name(host), p.error.as_ref()?))).collect();
    errors.sort();
    if !errors.is_empty() {
        return Some(div().flex().flex_col().gap_1().pb_3().children(errors.into_iter().map(|e| line(t.error).child(e))));
    }
    let (why, host) = unlisted(&s.proxies, &|host| this.host_name(host))?;
    let setup = theme::button("proxy-setup", "settings", "Set up in Settings")
        .text_size(text::sm())
        .on_click(cx.listener(move |this, _, _, cx| this.open_proxy_settings(host.clone(), cx)));
    Some(div().flex().flex_row().items_center().gap_3().pb_3().child(line(t.fg_1).child(why)).child(setup))
}

fn unlisted(proxies: &HashMap<String, Proxy>, host_name: &dyn Fn(&str) -> String) -> Option<(String, Option<String>)> {
    if proxies.is_empty() || proxies.values().any(|p| !p.accounts.is_empty()) {
        return None;
    }
    let mut keyless: Vec<&str> =
        proxies.iter().filter(|(_, p)| !p.url.is_empty() && !p.management_key).map(|(host, _)| host.as_str()).collect();
    keyless.sort();
    match keyless.first() {
        Some(host) => {
            let names: Vec<String> = keyless.iter().map(|host| host_name(host)).collect();
            let why = format!("{}: no management key for the proxy, so its accounts can't be read", names.join(", "));
            Some((why, Some((*host).to_owned())))
        }
        None if proxies.values().all(|p| p.url.is_empty()) => Some(("No host has a CLIProxyAPI set up".into(), None)),
        None => None,
    }
}

fn window_label(since: i64, until: i64, bucket: i64) -> String {
    let (a, b) = (local(since), local(until - 1));
    if bucket >= DAY {
        if a.date_naive() == b.date_naive() {
            return a.format("%b %-d").to_string();
        }
        return format!("{} – {}", a.format("%b %-d"), b.format("%b %-d"));
    }
    let b = local(until);
    if a.date_naive() == b.date_naive() {
        format!("{} {} – {}", a.format("%b %-d"), a.format("%H:%M"), b.format("%H:%M"))
    } else {
        format!("{} – {}", a.format("%b %-d %H:%M"), b.format("%b %-d %H:%M"))
    }
}

fn empty_text(this: &Dirigent, model: &Model) -> Option<&'static str> {
    let s = &this.usage;
    let lb = &this.leaderboard;
    match s.tab {
        Tab::Mine if model.total.messages > 0 => None,
        Tab::Mine if s.request.is_some() && s.buckets.is_empty() => Some("Loading"),
        Tab::Mine => Some("Nothing spent in this window"),
        Tab::Board => match &lb.board {
            None if lb.error.is_some() => Some("Couldn't reach the leaderboard"),
            None => Some("Loading"),
            Some(b) if b.players.is_empty() => Some("Nobody has joined yet"),
            Some(_) if model.series.iter().all(|s| s.total.messages == 0) => Some("Nothing burned in this window yet"),
            Some(_) => None,
        },
        Tab::Proxy if model.accounts.is_empty() => None,
        Tab::Proxy if model.accounts.iter().all(|s| s.from + 1 >= model.slots) => Some("No history in this window yet"),
        Tab::Proxy => None,
    }
}

fn chart(this: &Dirigent, model: Rc<Model>, hover_slot: Option<usize>, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let s = &this.usage;
    let plot = s.plot.clone();
    let paint_model = model.clone();
    let strips = canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| {
            *plot.borrow_mut() = bounds;
            paint(&paint_model, &Layout::new(bounds, &paint_model), hover_slot, window, cx);
        },
    )
    .size_full();
    let empty = empty_text(this, &model).map(|text| {
        div().absolute().inset_0().flex().items_center().justify_center().pb(u(AXIS)).text_color(rgba(theme::t().fg_2)).child(text)
    });
    let card = hover_slot.zip(s.hover).map(|(i, p)| readout(&model, i, p, &Layout::new(*s.plot.borrow(), &model)));
    div()
        .id("usage-chart")
        .relative()
        .flex_1()
        .min_h(u(240.))
        .w_full()
        .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
            if this.usage.hover != Some(ev.position) {
                this.usage.hover = Some(ev.position);
                cx.notify();
            }
        }))
        .on_hover(cx.listener(|this, hovered, _, cx| {
            if !*hovered && this.usage.hover.take().is_some() {
                cx.notify();
            }
        }))
        .child(strips)
        .children(empty)
        .children(card)
}

fn paint(model: &Model, layout: &Layout, hover: Option<usize>, window: &mut Window, cx: &mut gpui::App) {
    let (n, metric) = (model.slots, model.metric);
    let line: Hsla = rgba(theme::t().line).into();
    let soft: Hsla = rgba(theme::t().line_soft).into();
    let (bounds, plot) = (layout.bounds, layout.plot);

    let span = model.end - model.since;
    let px_per_ms = f32::from(plot.size.width) / span as f32;
    let step = TICKS.into_iter().find(|t| *t as f32 * px_per_ms >= TICK_MIN_PX * theme::zoom()).unwrap_or(TICKS[TICKS.len() - 1]);
    let mut t = align(model.since, step);
    while t < model.since + span {
        if t >= model.since {
            let x = plot.left() + px((t - model.since) as f32 * px_per_ms);
            let fmt = if step < DAY { "%H:%M" } else { "%b %-d" };
            let label = local(t).format(fmt).to_string();
            let w = text_width(&label, text::xs(), window);
            if x - w / 2. >= plot.left() && x + w / 2. <= plot.right() {
                paint_text(&label, text::xs(), theme::t().fg_2, point(x - w / 2., bounds.bottom() - u(16.)), window, cx);
            }
        }
        t += step;
    }

    let max = model.scale();
    let y_of = |v: f64| plot.bottom() - plot.size.height * (v / max) as f32;
    window.paint_quad(fill(Bounds::new(point(plot.left(), plot.bottom()), size(plot.size.width, px(1.))), line));
    let grid: Vec<f64> = match metric {
        Metric::Used if (2. ..=8.).contains(&max) => (1..=max as usize).map(|k| k as f64).collect(),
        _ => GRID.map(|f| max * f).into(),
    };
    for v in grid {
        let y = y_of(v);
        window.paint_quad(fill(Bounds::new(point(plot.left(), y), size(plot.size.width, px(1.))), soft));
        let label = metric.fmt(v);
        let w = text_width(&label, text::xs(), window);
        paint_text(&label, text::xs(), theme::t().fg_2, point(plot.right() - w, y - u(16.)), window, cx);
    }

    if let Some(now) = model.visible().find_map(|s| s.pool.as_ref()?.now) {
        window.paint_quad(fill(Bounds::new(point(layout.at(now), plot.top()), size(px(1.), plot.size.height)), line));
    }

    for series in model.visible().collect::<Vec<_>>().into_iter().rev() {
        let mut pts: Vec<Point<Pixels>> =
            (series.from..n).map(|i| point(slot_x_until_now(layout, series, i), y_of(series.at(i, metric)))).collect();
        let future = series.pool.as_ref().and_then(|p| Some((p, p.now?)));
        if let Some((pool, now)) = future.filter(|_| !pts.is_empty()) {
            pts.push(point(layout.at(now), y_of(pool.used_now)));
        }
        let color: Hsla = rgba(series.color).into();
        let fade = |k: f32| linear_gradient(180., linear_color_stop(color.opacity(0.22 * k), 0.), linear_color_stop(color.opacity(0.), 1.));
        if let Some(area) = area_path(&pts, plot.bottom()) {
            window.paint_path(area, fade(1.));
        }
        if let Some(stroke) = line_path(&pts) {
            window.paint_path(stroke, color);
        }
        if let Some((pool, now)) = future {
            let steps = future_steps(pool, now, layout, &y_of);
            if let Some(area) = steps_area(&steps, plot.bottom()) {
                window.paint_path(area, fade(0.5));
            }
            if let Some(stroke) = dashed_steps(&steps) {
                window.paint_path(stroke, color.opacity(0.8));
            }
        }
    }

    if model.label_line_ends {
        paint_labels(model, layout, &y_of, window, cx);
    }

    if let Some(i) = hover {
        let x = model.visible().next().map_or(layout.x(i), |s| slot_x_until_now(layout, s, i));
        window.paint_quad(fill(Bounds::new(point(x, plot.top()), size(px(1.), plot.size.height)), rgba(theme::t().fg_2)));
        for series in model.visible().filter(|s| i >= s.from) {
            dot(point(x, y_of(series.at(i, metric))), series.color, window);
        }
    }
}

/// A pool's slot now is drawn at now, not in its middle, where its dashed line goes on.
fn slot_x_until_now(layout: &Layout, series: &Series, i: usize) -> Pixels {
    let x = layout.x(i);
    match series.pool.as_ref().and_then(|p| p.now) {
        Some(now) => x.min(layout.at(now)),
        None => x,
    }
}

fn future_steps(pool: &Pool, now: i64, layout: &Layout, y_of: &dyn Fn(f64) -> Pixels) -> Vec<Point<Pixels>> {
    let mut y = y_of(pool.used_now);
    let mut pts = vec![point(layout.at(now), y)];
    for r in &pool.resets {
        let x = layout.at(r.at);
        pts.push(point(x, y));
        y = y_of(r.used_after);
        pts.push(point(x, y));
    }
    pts.push(point(layout.plot.right(), y));
    pts
}

fn dashed_steps(pts: &[Point<Pixels>]) -> Option<gpui::Path> {
    let mut p = PathBuilder::stroke(u(LINE_W)).dash_array(&[u(4.), u(3.)]);
    p.move_to(*pts.first()?);
    for pt in &pts[1..] {
        p.line_to(*pt);
    }
    p.build().ok()
}

fn steps_area(pts: &[Point<Pixels>], base: Pixels) -> Option<gpui::Path> {
    let (first, last) = (pts.first()?, pts.last()?);
    let mut p = PathBuilder::fill();
    p.move_to(point(first.x, base));
    for pt in pts {
        p.line_to(*pt);
    }
    p.line_to(point(last.x, base));
    p.close();
    p.build().ok()
}

fn dot(c: Point<Pixels>, color: u32, window: &mut Window) {
    let r = u(3.5);
    window.paint_quad(
        fill(Bounds::new(point(c.x - r, c.y - r), size(r * 2., r * 2.)), rgba(color))
            .corner_radii(r)
            .border_widths(u(1.5))
            .border_color(rgba(theme::t().panel)),
    );
}

fn paint_labels(model: &Model, layout: &Layout, y_of: &dyn Fn(f64) -> Pixels, window: &mut Window, cx: &mut gpui::App) {
    let n = model.slots;
    let ends: Vec<(&Series, Pixels)> = model.visible().map(|s| (s, y_of(s.at(n - 1, model.metric)))).collect();
    let half = u(LABEL_AVATAR) / 2.;
    let ys: Vec<f32> = ends.iter().map(|(_, y)| f32::from(*y)).collect();
    let placed = spread(&ys, f32::from(u(LABEL_GAP)), f32::from(layout.plot.top() + half), f32::from(layout.bounds.bottom() - half));
    let size_text = text::xs();
    for ((series, y_end), y) in ends.into_iter().zip(placed) {
        let y = px(y);
        dot(point(layout.x(n - 1), y_end), series.color, window);
        let left = layout.plot.right() + u(12.);
        let ring = Bounds::new(point(left - px(1.5), y - half - px(1.5)), size(half * 2. + px(3.), half * 2. + px(3.)));
        window.paint_quad(fill(ring, rgba(series.color)).corner_radii(half + px(1.5)));
        let pic = Bounds::new(point(left, y - half), size(half * 2., half * 2.));
        match series.avatar.clone().and_then(|image| image.use_render_image(window, cx)) {
            Some(data) => {
                let _ = window.paint_image(pic, pic, Corners::all(half), data, 0, false);
            }
            None => window.paint_quad(fill(pic, rgba(theme::t().panel)).corner_radii(half)),
        }
        let room = layout.bounds.right() - (left + half * 2. + u(6.));
        let name = fit(&series.label, room, size_text, window);
        paint_text(&name, size_text, series.color, point(left + half * 2. + u(6.), y - size_text * 0.7), window, cx);
    }
}

fn spread(ys: &[f32], gap: f32, top: f32, bottom: f32) -> Vec<f32> {
    let mut order: Vec<usize> = (0..ys.len()).collect();
    order.sort_by(|a, b| ys[*a].total_cmp(&ys[*b]));
    let mut out = ys.to_vec();
    let mut prev = f32::NEG_INFINITY;
    for &i in &order {
        out[i] = out[i].max(prev + gap).max(top);
        prev = out[i];
    }
    let mut next = f32::INFINITY;
    for &i in order.iter().rev() {
        out[i] = out[i].min(next - gap).min(bottom);
        next = out[i];
    }
    out
}

fn fit(s: &str, room: Pixels, size: Pixels, window: &mut Window) -> String {
    if text_width(s, size, window) <= room {
        return s.to_owned();
    }
    let mut chars: Vec<char> = s.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let cut = format!("{}…", chars.iter().collect::<String>());
        if text_width(&cut, size, window) <= room {
            return cut;
        }
    }
    String::new()
}

fn monotone_cubic(pts: &[Point<Pixels>]) -> Vec<(Point<Pixels>, Point<Pixels>, Point<Pixels>)> {
    let n = pts.len();
    if n < 2 {
        return vec![];
    }
    let (xs, ys): (Vec<f32>, Vec<f32>) = pts.iter().map(|p| (f32::from(p.x), f32::from(p.y))).unzip();
    let d: Vec<f32> = (0..n - 1).map(|i| (ys[i + 1] - ys[i]) / (xs[i + 1] - xs[i]).max(1e-6)).collect();
    let mut m = vec![0f32; n];
    m[0] = d[0];
    m[n - 1] = d[n - 2];
    for i in 1..n - 1 {
        m[i] = if d[i - 1] * d[i] <= 0. { 0. } else { (d[i - 1] + d[i]) / 2. };
    }
    for i in 0..n - 1 {
        if d[i] == 0. {
            m[i] = 0.;
            m[i + 1] = 0.;
        } else {
            let (a, b) = (m[i] / d[i], m[i + 1] / d[i]);
            let s = a * a + b * b;
            if s > 9. {
                let t = 3. / s.sqrt();
                m[i] = t * a * d[i];
                m[i + 1] = t * b * d[i];
            }
        }
    }
    (0..n - 1)
        .map(|i| {
            let dx = (xs[i + 1] - xs[i]) / 3.;
            (pts[i + 1], point(px(xs[i] + dx), px(ys[i] + m[i] * dx)), point(px(xs[i + 1] - dx), px(ys[i + 1] - m[i + 1] * dx)))
        })
        .collect()
}

fn line_path(pts: &[Point<Pixels>]) -> Option<gpui::Path> {
    let segs = monotone_cubic(pts);
    if segs.is_empty() {
        return None;
    }
    let mut p = PathBuilder::stroke(u(LINE_W));
    p.move_to(pts[0]);
    for (to, a, b) in segs {
        p.cubic_bezier_to(to, a, b);
    }
    p.build().ok()
}

fn area_path(pts: &[Point<Pixels>], base: Pixels) -> Option<gpui::Path> {
    let segs = monotone_cubic(pts);
    if segs.is_empty() {
        return None;
    }
    let mut p = PathBuilder::fill();
    p.move_to(point(pts[0].x, base));
    p.line_to(pts[0]);
    for (to, a, b) in segs {
        p.cubic_bezier_to(to, a, b);
    }
    p.line_to(point(pts[pts.len() - 1].x, base));
    p.close();
    p.build().ok()
}

fn text_width(s: &str, size: Pixels, window: &mut Window) -> Pixels {
    shape(s, size, theme::t().fg, window).width
}

fn paint_text(s: &str, size: Pixels, color: u32, origin: Point<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let line = shape(s, size, color, window);
    let _ = line.paint(origin, size * 1.4, TextAlign::Left, None, window, cx);
}

fn shape(s: &str, size: Pixels, color: u32, window: &mut Window) -> gpui::ShapedLine {
    let run = TextRun { len: s.len(), font: window.text_style().font(), color: rgba(color).into(), ..Default::default() };
    window.text_system().shape_line(SharedString::from(s.to_owned()), size, &[run], None)
}

fn readout(model: &Model, i: usize, mouse: Point<Pixels>, layout: &Layout) -> AnyElement {
    let (start, bucket) = (model.since + i as i64 * model.bucket, model.bucket);
    let (a, b) = (local(start), local(start + bucket));
    let when = match (bucket >= DAY, model.running) {
        (true, false) => a.format("%a, %b %-d").to_string(),
        (true, true) => format!("Through {}", a.format("%a, %b %-d")),
        (false, false) => format!("{} {} – {}", a.format("%b %-d"), a.format("%H:%M"), b.format("%H:%M")),
        (false, true) => format!("Through {}", b.format("%b %-d %H:%M")),
    };
    let body = rows(model, i);
    let card = div()
        .flex()
        .flex_col()
        .gap_1()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(rgba(theme::t().popup))
        .border_1()
        .border_color(rgba(theme::t().line))
        .shadow_md()
        .text_size(text::sm())
        .line_height(u(17.))
        .child(div().text_color(rgba(theme::t().fg_2)).child(when))
        .children(body);
    let right_half = mouse.x > layout.plot.left() + layout.plot.size.width / 2.;
    let (anchor, dx) = if right_half { (Anchor::TopRight, u(-16.)) } else { (Anchor::TopLeft, u(16.)) };
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_0()
        .child(deferred(
            anchored().anchor(anchor).position(point(mouse.x + dx, mouse.y + u(16.))).snap_to_window_with_margin(u(8.)).child(card),
        ))
        .into_any()
}

fn rows(model: &Model, i: usize) -> Option<Div> {
    let t = theme::t();
    let mut lines: Vec<&Series> = model.visible().filter(|s| i >= s.from).collect();
    lines.sort_by(|x, y| y.at(i, model.metric).total_cmp(&x.at(i, model.metric)));
    let rows = div().grid().grid_cols_max_content(4).gap_x_2().gap_y_1().items_center().children(lines.iter().flat_map(|s| {
        let slot = s.slots[i];
        let split = match &s.pool {
            Some(pool) => format!("used of {}", percent(pool.capacity)),
            None => slot.split(),
        };
        let line = [
            div().size(u(7.)).rounded_full().bg(rgba(s.color)),
            div().w(u(140.)).truncate().child(s.label.clone()),
            div().min_w(u(56.)).whitespace_nowrap().text_color(rgba(t.fg)).child(model.metric.fmt(model.metric.of(&slot))),
            div().whitespace_nowrap().text_color(rgba(t.fg_1)).child(split),
        ];
        let moves = model.moves(s, i).into_iter().flat_map(|(a, d)| {
            let what = if d > 0. { format!("used {}", percent(d)) } else { format!("started over, {} back", percent(-d)) };
            [
                div(),
                div().w(u(140.)).truncate().text_color(rgba(t.fg_1)).child(a.label.clone()),
                div().col_span(2).whitespace_nowrap().text_color(rgba(t.fg_1)).child(what),
            ]
        });
        line.into_iter().chain(moves).collect::<Vec<_>>()
    }));
    (!lines.is_empty()).then_some(rows)
}

fn col(w: f32, text: impl Into<SharedString>, color: u32) -> Div {
    div().w(u(w)).flex_shrink_0().text_color(rgba(color)).child(text.into())
}

const COMPACT_TABLE_W: f32 = 600.;

fn list_row(s: &Series, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let key = s.key.clone();
    div()
        .id(SharedString::from(format!("series/{}", s.key)))
        .flex()
        .flex_row()
        .items_center()
        .gap_3()
        .h(u(30.))
        .px_1()
        .mx(u(-4.))
        .rounded_md()
        .cursor_pointer()
        .border_t_1()
        .border_color(rgba(theme::t().line_soft))
        .hover(|d| d.bg(rgba(theme::t().raised)))
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_usage_series(&key, cx)))
}

fn list(head: Div, rows: impl IntoIterator<Item = Stateful<Div>>) -> Stateful<Div> {
    let table = div()
        .flex()
        .flex_col()
        .when(theme::compact(), |d| d.w(u(COMPACT_TABLE_W)))
        .text_size(text::sm())
        .child(head.flex().flex_row().items_center().gap_3().h(u(24.)).text_size(text::xs()).text_color(rgba(theme::t().fg_2)))
        .child(div().id("usage-legend").max_h(u(6.5 * 30.)).overflow_y_scroll().flex().flex_col().children(rows));
    div().id("usage-table").flex_shrink_0().pt_3().when(theme::compact(), |d| d.overflow_x_scroll()).child(table)
}

fn legend(model: &Model, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let fg_2 = theme::t().fg_2;
    let head = div()
        .child(div().size(u(8.)))
        .child(div().flex_1())
        .child(col(80., "cost", fg_2))
        .child(col(80., "in", fg_2))
        .child(col(80., "out", fg_2))
        .child(col(80., "cached", fg_2))
        .child(col(70., "messages", fg_2));
    let rows: Vec<Stateful<Div>> = model
        .series
        .iter()
        .map(|s| {
            let fg = if s.hidden { theme::t().fg_2 } else { theme::t().fg };
            let num = if s.hidden { theme::t().fg_2 } else { theme::t().fg_1 };
            let swatch = div().size(u(8.)).rounded_full().flex_shrink_0();
            let swatch = if s.hidden { swatch.border_1().border_color(rgba(s.color)) } else { swatch.bg(rgba(s.color)) };
            let t = s.total;
            list_row(s, cx)
                .child(swatch)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_baseline()
                        .gap_2()
                        .child(div().truncate().text_color(rgba(fg)).child(s.label.clone()))
                        .when(!s.detail.is_empty(), |d| {
                            d.child(div().text_size(text::xs()).text_color(rgba(theme::t().fg_2)).child(s.detail.clone()))
                        }),
                )
                .child(col(80., dollars(t.cost), fg))
                .child(col(80., kilo(t.prompt), num))
                .child(col(80., kilo(t.output), num))
                .child(col(80., t.cached_pct(), num))
                .child(col(70., t.messages.to_string(), num))
        })
        .collect();
    list(head, rows)
}

fn accounts(this: &Dirigent, model: &Model, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let s = &this.usage;
    let t = theme::t();
    let now = now_ms();
    let limits = s.limits();
    let by_key: HashMap<String, &ProxyAccount> =
        s.proxies.iter().flat_map(|(host, p)| p.accounts.iter().map(move |a| (account_key(host, &a.id), a))).collect();
    let shown = s.limit();
    let head = div().child(div().size(u(8.))).child(div().flex_1()).children(limits.iter().map(|name| {
        let pick = (*name).to_owned();
        let title = segment(format!("limit/{name}"), limit_label(name).to_owned(), *name == shown)
            .ml(u(-SEGMENT_PAD))
            .tooltip(theme::tooltip("Draw this limit in the chart"))
            .on_click(cx.listener(move |this, _, _, cx| this.set_usage_limit(pick.clone(), cx)));
        div().w(u(LIMIT_W)).flex_shrink_0().flex().flex_row().child(title)
    }));
    let rows: Vec<Stateful<Div>> = model
        .accounts
        .iter()
        .filter_map(|series| {
            let a = by_key.get(&series.key)?;
            let fg = if series.hidden { t.fg_2 } else { t.fg };
            let swatch = div().size(u(8.)).rounded_full().flex_shrink_0();
            let swatch = if series.hidden { swatch.border_1().border_color(rgba(series.color)) } else { swatch.bg(rgba(series.color)) };
            let status = trouble(a).map(|what| {
                div()
                    .id(SharedString::from(format!("status/{}", series.key)))
                    .flex_shrink_0()
                    .text_size(text::xs())
                    .text_color(rgba(if a.disabled { t.fg_2 } else { t.error }))
                    .child(what)
                    .when_some(a.error.clone(), |d, e| d.tooltip(theme::tooltip(e)))
            });
            let name = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_baseline()
                .gap_2()
                .child(div().truncate().text_color(rgba(fg)).child(series.label.clone()))
                .child(div().flex_shrink_0().text_size(text::xs()).text_color(rgba(t.fg_2)).child(series.detail.clone()))
                .children(status);
            let cells = limits.iter().map(|name| {
                let limit = a.limits.iter().find(|l| l.name == *name);
                limit_cell(format!("limit/{}/{name}", series.key), limit, !a.limits.is_empty(), now)
            });
            Some(list_row(series, cx).child(swatch).child(name).children(cells))
        })
        .collect();
    list(head, rows)
}

const LIMIT_W: f32 = 168.;

fn limit_cell(id: String, limit: Option<&ProxyLimit>, others: bool, now: i64) -> Stateful<Div> {
    let t = theme::t();
    let cell = div().id(SharedString::from(id)).w(u(LIMIT_W)).flex_shrink_0().flex().flex_row().items_center().gap_2();
    let Some(limit) = limit else {
        if others {
            return cell;
        }
        let why = "The proxy learns an account's limits from its replies, and has had none from this one since it started";
        return cell.text_color(rgba(t.fg_2)).child("–").tooltip(theme::tooltip(why));
    };
    let used = limit.used_at(now).clamp(0., 1.);
    let color = match used {
        u if u >= 1. => t.error,
        u if u >= 0.75 => t.warn,
        _ => t.fg_1,
    };
    let bar = div()
        .w(u(56.))
        .h(u(5.))
        .flex_shrink_0()
        .rounded_full()
        .bg(rgba(t.line))
        .child(div().h_full().w(relative(used as f32)).min_w(u(if used > 0. { 2. } else { 0. })).rounded_full().bg(rgba(color)));
    let reset = limit.resets_at.filter(|at| *at > now);
    cell.child(bar)
        .child(div().w(u(36.)).flex_shrink_0().text_align(TextAlign::Right).text_color(rgba(t.fg_1)).child(percent(used)))
        .child(div().text_size(text::xs()).text_color(rgba(t.fg_2)).child(reset.map(|at| time_left(at, now)).unwrap_or_default()))
        .when_some(reset, |d, at| d.tooltip(theme::tooltip(format!("Starts over {}", clock(at, now)))))
}

fn ranking(model: &Model, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let t = theme::t();
    let head = div()
        .child(col(18., "", t.fg_2))
        .child(div().size(u(22.)))
        .child(div().flex_1())
        .child(col(80., "cost", t.fg_2))
        .child(col(80., "tokens", t.fg_2))
        .child(col(70., "output", t.fg_2))
        .child(col(64., "cached", t.fg_2))
        .child(col(70., "messages", t.fg_2));
    let rows: Vec<Stateful<Div>> = model
        .series
        .iter()
        .enumerate()
        .map(|(rank, s)| {
            let (fg, num) = if s.hidden { (t.fg_2, t.fg_2) } else { (t.fg, t.fg_1) };
            let tot = s.total;
            let picture = div()
                .size(u(22.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_2()
                .border_color(rgba(s.color))
                .when(s.hidden, |d| d.opacity(0.4))
                .child(avatar(s.avatar.clone(), &s.label, s.color, 16.));
            let name = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().truncate().text_color(rgba(fg)).child(s.label.clone()))
                .when(s.you, |d| {
                    d.child(div().px_1p5().rounded_md().bg(rgba(t.raised)).text_size(text::xs()).text_color(rgba(t.fg_1)).child("you"))
                });
            list_row(s, cx)
                .child(col(18., format!("{}", rank + 1), t.fg_2))
                .child(picture)
                .child(name)
                .child(col(80., dollars(tot.cost), fg))
                .child(col(80., kilo(tot.prompt + tot.output), num))
                .child(col(70., kilo(tot.output), num))
                .child(col(64., tot.cached_pct(), num))
                .child(col(70., tot.messages.to_string(), num))
        })
        .collect();
    list(head, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirigent_protocol::ProxySample;
    use dirigent_protocol::leaderboard::{Player, Slot};

    #[test]
    fn buckets_keep_a_line_under_sixty_points() {
        assert_eq!(bucket_for(DAY), 30 * MINUTE);
        assert_eq!(bucket_for(7 * DAY), 3 * HOUR);
        assert_eq!(bucket_for(30 * DAY), 12 * HOUR);
        assert_eq!(bucket_for(365 * DAY), 7 * DAY);
        assert_eq!([30 * MINUTE, 3 * HOUR, DAY, 2 * DAY, 7 * DAY].map(slot_label), ["30m", "3h", "day", "2d", "week"]);
    }

    #[test]
    fn mine_folds_hosts_and_ranks_by_the_metric() {
        let (from, to) = (NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(), NaiveDate::from_ymd_opt(2026, 1, 2).unwrap());
        let bucket = |start: i64, model: &str, cost: f64, messages: u64| UsageBucket {
            start,
            provider: "anthropic".into(),
            model: model.into(),
            input: 1,
            output: 2,
            cache_read: 10,
            cache_write: 3,
            cost,
            messages,
        };
        let mut s = State::default();
        s.mine.hidden.insert("anthropic/b".to_owned());
        s.set_custom(from, to);
        assert_eq!(s.until - s.since, 2 * DAY);
        assert_eq!(s.bucket(), HOUR);
        let since = s.since;
        s.buckets.insert("local".into(), vec![bucket(since, "a", 1., 1), bucket(since + HOUR, "b", 5., 1)]);
        s.buckets.insert("remote".into(), vec![bucket(since, "a", 2., 3)]);
        let m = mine(&s);
        assert_eq!(m.slots, 48);
        assert_eq!(
            m.series.iter().map(|x| (x.label.as_str(), x.total.cost, x.hidden)).collect::<Vec<_>>(),
            [("b", 5., true), ("a", 3., false)]
        );
        assert_eq!(m.series[1].slots[0], Totals { prompt: 28, output: 4, cached: 20, cost: 3., messages: 4, used: 0. });
        assert_eq!((m.total.messages, m.total.cost), (4, 3.));
        assert_eq!(m.scale(), 5.);
        s.mine.metric = Metric::Messages;
        assert_eq!(mine(&s).series[0].label, "a");
    }

    #[test]
    fn proxy_lines_run_from_the_first_sample() {
        let limit = |name: &str, used: f64, resets_at: i64| ProxyLimit { name: name.into(), used, resets_at: Some(resets_at) };
        let account = |id: &str, limits: Vec<ProxyLimit>| ProxyAccount {
            id: id.into(),
            provider: "claude".into(),
            name: id.into(),
            limits,
            ..ProxyAccount::default()
        };
        let sample =
            |start: i64, account: &str, limit: &str, used: f64| ProxySample { start, account: account.into(), limit: limit.into(), used };
        let mut s = State { limit: "7d".into(), ..State::default() };
        s.set_custom(NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(), NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        let (since, step) = (s.since, s.bucket());
        s.proxies.insert(
            "local".into(),
            Proxy {
                url: "http://p".into(),
                accounts: vec![account("b", vec![limit("7d", 0.5, 0), limit("7d_oi", 0.9, 0)]), account("a", vec![])],
                samples: vec![
                    sample(since + step, "b", "7d", 0.2),
                    sample(since + 3 * step, "b", "7d", 1.02),
                    sample(since, "b", "7d_oi", 0.9),
                ],
                ..Proxy::default()
            },
        );
        assert_eq!((s.limits(), s.limit()), (vec!["7d", "7d_oi"], "7d"));
        let m = proxy(&s, now_ms(), &str::to_owned);
        let used = |x: &Series| x.slots.iter().take(5).map(|t| t.used).collect::<Vec<_>>();
        let (a, b) = (&m.accounts[0], &m.accounts[1]);
        assert_eq!((a.label.as_str(), a.from, a.member_of.as_deref()), ("a", m.slots, None));
        assert_eq!((b.label.as_str(), b.from, used(b)), ("b", 1, vec![0.2, 0.2, 0.2, 1., 1.]));
        assert_eq!((m.series.len(), m.series[0].label.as_str(), used(&m.series[0])), (1, "claude", vec![0.2, 0.2, 0.2, 1., 1.]));
        assert_eq!((m.metric, m.scale(), m.end), (Metric::Used, 1., s.until));
        assert_eq!(m.series[0].pool, Some(Pool { capacity: 1., now: None, used_now: 0., resets: vec![] }));
        s.limit = "5h".into();
        assert_eq!(s.limit(), "7d");
        s.page(-1);
        assert_eq!((s.proxies["local"].accounts.len(), s.proxies["local"].samples.len()), (2, 0));
        let theirs = Proxy { url: "http://q".into(), accounts: vec![account("b", vec![limit("7d", 0.1, 0)])], ..Proxy::default() };
        s.proxies.insert("remote".into(), theirs);
        let m = proxy(&s, now_ms(), &str::to_owned);
        let rows = |m: &Model| m.accounts.iter().map(|x| (x.key.clone(), x.detail.clone())).collect::<Vec<_>>();
        let want = [("local/a", "claude · local"), ("local/b", "claude · local"), ("remote/b", "claude · remote")];
        assert_eq!(rows(&m), want.map(|(key, detail)| (key.to_owned(), detail.to_owned())));
        let lines = m.series.iter().map(|x| (x.key.as_str(), x.label.as_str())).collect::<Vec<_>>();
        assert_eq!(lines, [("local/claude", "claude · local"), ("remote/claude", "claude · remote")]);
        let failing = ProxyAccount { error: Some("token expired".into()), ..ProxyAccount::default() };
        assert_eq!((trouble(&ProxyAccount::default()), trouble(&failing)), (None, Some("failing")));
        assert_eq!(trouble(&ProxyAccount { disabled: true, ..failing }), Some("disabled"));
        assert_eq!([time_left(59_000, 0), time_left(125 * MINUTE, 0), time_left(100 * HOUR, 0)], ["0m", "2h 05m", "4d 4h"]);
    }

    #[test]
    fn proxy_pools_a_line_per_provider_down_to_its_last_reset() {
        let now = now_ms();
        let mut s = State { limit: "7d".into(), ..State::default() };
        s.set_range(Range::Day);
        let k = ((s.until - s.since) / s.bucket()) as usize - 3;
        let at = |slot: usize| s.since + slot as i64 * s.bucket();
        let account = |id: &str, provider: &str, limits: Vec<ProxyLimit>| ProxyAccount {
            id: id.into(),
            provider: provider.into(),
            name: id.into(),
            limits,
            ..ProxyAccount::default()
        };
        let week = |used: f64, resets_at: i64| vec![ProxyLimit { name: "7d".into(), used, resets_at: Some(resets_at) }];
        let sample =
            |slot: usize, account: &str, used: f64| ProxySample { start: at(slot), account: account.into(), limit: "7d".into(), used };
        s.proxies.insert(
            "local".into(),
            Proxy {
                accounts: vec![
                    account("x", "claude", week(0.5, now + 2 * HOUR)),
                    account("w", "claude", week(0.25, now + DAY)),
                    account("y", "codex", week(0.25, now + 3 * HOUR)),
                    account("z", "claude", vec![]),
                ],
                samples: vec![sample(k, "x", 0.25), sample(k + 1, "x", 0.5), sample(k, "w", 0.25), sample(k, "y", 0.25)],
                ..Proxy::default()
            },
        );
        let m = proxy(&s, now, &str::to_owned);
        let (claude, codex) = (&m.series[0], &m.series[1]);
        assert_eq!(
            (claude.label.as_str(), claude.color, codex.label.as_str(), codex.color),
            ("claude", 0xd97757ff, "codex", theme::t().fg)
        );
        assert_eq!((claude.slots[k].used, claude.slots[k + 1].used, codex.slots[k + 1].used), (0.5, 0.75, 0.25));
        assert_eq!(m.moves(claude, k + 1).iter().map(|(a, d)| (a.label.as_str(), *d)).collect::<Vec<_>>(), [("x", 0.25)]);
        let reset = |at: i64, used_after: f64| Reset { at, used_after };
        let want = Pool { capacity: 2., now: Some(now), used_now: 0.75, resets: vec![reset(now + 2 * HOUR, 0.25), reset(now + DAY, 0.)] };
        assert_eq!(claude.pool, Some(want));
        assert_eq!(codex.pool, Some(Pool { capacity: 1., now: Some(now), used_now: 0.25, resets: vec![reset(now + 3 * HOUR, 0.)] }));
        assert!(m.scale() == 2. && m.end > now + DAY);
        assert_eq!(m.slots as i64, (now - s.since) / s.bucket() + 1, "the slots stop at now");
        let mut later = State { limit: "7d".into(), proxies: s.proxies.clone(), ..State::default() };
        let tomorrow = local(now + DAY).date_naive();
        later.set_custom(tomorrow, tomorrow);
        assert!(
            proxy(&later, now, &str::to_owned).series.iter().all(|l| l.pool.as_ref().unwrap().now.is_none()),
            "a window after now has no now"
        );
        s.proxy.hidden.insert("local/x".into());
        let pool = proxy(&s, now, &str::to_owned).series.remove(0).pool.unwrap();
        assert_eq!((pool.capacity, pool.used_now), (1., 0.25));
        assert_eq!(provider_color("gemini"), provider_color("gemini"));
        assert_ne!(provider_color("gemini"), provider_color("claude"));
    }

    #[test]
    fn a_range_follows_now_until_paged_back() {
        let mut s = State::new();
        s.set_range(Range::Day);
        let (since, until) = (s.since, s.until);
        let stale = |s: &mut State| {
            s.since -= DAY;
            s.until -= DAY;
        };
        stale(&mut s);
        s.catch_up();
        assert_eq!((s.since, s.until), (since, until));
        s.page(-1);
        s.catch_up();
        assert_eq!(s.until, until - DAY);
        s.set_custom(local(since).date_naive(), local(since).date_naive());
        stale(&mut s);
        let custom = s.until;
        s.catch_up();
        assert_eq!(s.until, custom);
    }

    #[test]
    fn proxy_without_accounts_says_why() {
        let proxy = |url: &str, management_key: bool| Proxy { url: url.into(), key: !url.is_empty(), management_key, ..Proxy::default() };
        let why =
            |hosts: &[(&str, &Proxy)]| unlisted(&hosts.iter().map(|(host, p)| (host.to_string(), (*p).clone())).collect(), &str::to_owned);
        let (none, keyless, read) = (proxy("", false), proxy("http://p", false), proxy("http://p", true));
        assert_eq!(why(&[]), None);
        assert_eq!(why(&[("local", &none)]), Some(("No host has a CLIProxyAPI set up".into(), None)));
        let (text, host) = why(&[("local", &keyless), ("box", &none)]).unwrap();
        assert_eq!(
            (text.as_str(), host.as_deref()),
            ("local: no management key for the proxy, so its accounts can't be read", Some("local"))
        );
        assert_eq!(why(&[("local", &read)]), None);
        let listed = Proxy { accounts: vec![ProxyAccount::default()], ..read };
        assert_eq!(why(&[("local", &keyless), ("box", &listed)]), None);
    }

    #[test]
    fn board_lines_run_from_joining() {
        let slot = |start: i64, cost: f64| Slot { start, cost, messages: 1, ..Slot::default() };
        let player = |id: &str, joined_at: i64, slots: Vec<Slot>| Player {
            id: id.into(),
            name: id.into(),
            picture: String::new(),
            joined_at,
            slots,
        };
        let b = Board {
            since: 0,
            until: 4 * HOUR,
            slot: HOUR,
            players: vec![
                player("bo", -DAY, vec![slot(0, 0.5)]),
                player("ana", 2 * HOUR + 5, vec![slot(2 * HOUR, 1.), slot(3 * HOUR, 2.)]),
            ],
        };
        let view = View { running: true, ..View::default() };
        let m = board(Some(&b), &view, Some("bo"), &HashMap::new());
        let costs = |s: &Series| s.slots.iter().map(|t| t.cost).collect::<Vec<_>>();
        assert_eq!((m.series[0].label.as_str(), m.series[0].from, costs(&m.series[0])), ("ana", 2, vec![0., 0., 1., 3.]));
        assert_eq!((m.series[1].label.as_str(), m.series[1].you, costs(&m.series[1])), ("bo", true, vec![0.5; 4]));
        assert_eq!(m.scale(), 5.);
    }

    #[test]
    fn labels_spread_apart() {
        assert_eq!(spread(&[12., 10., 50.], 10., 0., 100.), [20., 10., 50.]);
        assert_eq!(spread(&[95., 96.], 10., 0., 100.), [90., 100.]);
    }

    #[test]
    fn smoothing_never_overshoots() {
        let pts: Vec<Point<Pixels>> =
            [(0., 100.), (10., 100.), (20., 0.), (30., 0.), (40., 50.)].iter().map(|&(x, y)| point(px(x), px(y))).collect();
        for (to, a, b) in monotone_cubic(&pts) {
            for p in [to, a, b] {
                assert!((0. ..=100.).contains(&f32::from(p.y)), "{p:?}");
            }
        }
    }
}
