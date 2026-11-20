use crate::app::Dirigent;
use crate::theme::{self, text, u};
use crate::{titlebar, usage};
use gpui::profiler::journal::{ForegroundEvent, ForegroundJournalCollector, FrameSnapshot, IntervalBoundary, IntervalSealer};
use gpui::{AnyElement, App, Bounds, Div, Empty, FontWeight, Pixels, SharedString, canvas, div, fill, point, prelude::*, px, rgba, size};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const FRAMES: usize = 120;
const BAR: f32 = 2.;
const GRAPH_H: f32 = 56.;
const GUTTER: f32 = 30.;
const ROW_H: f32 = 17.;
const NUMBER_W: f32 = 48.;
const TABLE_EVERY: Duration = Duration::from_millis(500);

const BENCH_SETTLE: Duration = Duration::from_secs(4);
const BENCH_LEG: usize = 150;
const BENCH_LEGS: usize = 4;
const BENCH_STEP: f32 = 60.;

const PARTS: [&str; 6] = ["input", "tasks", "render", "layout", "paint", "present"];
const INPUT: usize = 0;
const TASKS: usize = 1;
const RENDER: usize = 2;
const LAYOUT: usize = 3;
const PAINT: usize = 4;
const PRESENT: usize = 5;

static ON: AtomicBool = AtomicBool::new(false);

thread_local! {
    static SPANS: RefCell<Spans> = RefCell::default();
}

#[derive(Default)]
struct Spans {
    names: Vec<Named>,
    open: Vec<usize>,
    spent: Vec<Spent>,
}

struct Named {
    name: &'static str,
    parent: Option<usize>,
}

#[derive(Clone, Copy, Default)]
struct Spent {
    time: Duration,
    calls: u32,
}

/// Times the code until it drops, under `name` in the overlay's table: a span opened inside
/// another is listed under it. Costs one atomic load while the overlay is off.
pub fn span(name: &'static str) -> Span {
    if !ON.load(Ordering::Relaxed) {
        return Span(None);
    }
    SPANS.with_borrow_mut(|s| {
        let parent = s.open.last().copied();
        let ix = s.names.iter().position(|n| n.name == name && n.parent == parent).unwrap_or_else(|| {
            s.names.push(Named { name, parent });
            s.spent.push(Spent::default());
            s.names.len() - 1
        });
        s.open.push(ix);
        Span(Some((ix, Instant::now())))
    })
}

pub struct Span(Option<(usize, Instant)>);

impl Drop for Span {
    fn drop(&mut self) {
        let Some((ix, start)) = self.0 else { return };
        SPANS.with_borrow_mut(|s| {
            s.open.pop();
            s.spent[ix].time += start.elapsed();
            s.spent[ix].calls += 1;
        });
    }
}

struct Frame {
    shown_at: Instant,
    parts: [Duration; PARTS.len()],
    latency: Option<Duration>,
    budget: Duration,
    spans: Vec<Spent>,
}

impl Frame {
    fn of(snapshot: &FrameSnapshot) -> Option<Self> {
        let IntervalBoundary::Presented(presented) = snapshot.boundary else { return None };
        let (draw, present) = (presented.frame, presented.presentation);
        let mut parts = [Duration::ZERO; PARTS.len()];
        for event in &snapshot.events {
            match event {
                ForegroundEvent::Input(input) => parts[INPUT] += input.end.duration_since(input.start),
                ForegroundEvent::TaskPoll(poll) => parts[TASKS] += poll.poll_duration(),
                _ => {}
            }
        }
        parts[TASKS] += snapshot.small_poll_summary().total;
        parts[RENDER] = draw.phases.request_layout;
        // gpui builds a `list`'s items in prepaint, so their time counts as layout.
        parts[LAYOUT] = draw.phases.prepaint;
        parts[PAINT] = draw.draw_duration().saturating_sub(parts[RENDER] + parts[LAYOUT]);
        parts[PRESENT] = present.present_duration();
        Some(Self {
            shown_at: present.present_end,
            parts,
            latency: presented.dirty_to_present_duration(),
            budget: draw.budget(),
            spans: vec![],
        })
    }

    fn work(&self) -> Duration {
        self.parts.iter().sum()
    }
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Stat {
    avg: Duration,
    worst: Duration,
}

impl Stat {
    fn of(values: impl Iterator<Item = Duration>) -> Self {
        let (mut n, mut sum, mut worst) = (0, Duration::ZERO, Duration::ZERO);
        for v in values {
            n += 1;
            sum += v;
            worst = worst.max(v);
        }
        Self { avg: sum.checked_div(n).unwrap_or_default(), worst }
    }
}

struct SpanRow {
    name: &'static str,
    depth: usize,
    calls: u32,
    stat: Stat,
}

#[derive(Default)]
struct Table {
    fps: usize,
    budget: Duration,
    work: Stat,
    latency: Stat,
    parts: [Stat; PARTS.len()],
    spans: Vec<SpanRow>,
}

impl Table {
    fn of(frames: &VecDeque<Frame>, names: &[Named], now: Instant) -> Self {
        let span = |ix: usize| frames.iter().map(move |f| f.spans.get(ix).copied().unwrap_or_default());
        let mut spans = vec![];
        let mut next = (0..names.len()).rev().filter(|&ix| names[ix].parent.is_none()).map(|ix| (ix, 0)).collect::<Vec<_>>();
        while let Some((ix, depth)) = next.pop() {
            next.extend((0..names.len()).rev().filter(|&kid| names[kid].parent == Some(ix)).map(|kid| (kid, depth + 1)));
            let calls: u32 = span(ix).map(|s| s.calls).sum();
            if calls > 0 {
                let per_frame = (calls as f32 / frames.len() as f32).round() as u32;
                spans.push(SpanRow { name: names[ix].name, depth, calls: per_frame, stat: Stat::of(span(ix).map(|s| s.time)) });
            }
        }
        Self {
            fps: frames.iter().filter(|f| now.saturating_duration_since(f.shown_at) < Duration::from_secs(1)).count(),
            budget: frames.back().map(|f| f.budget).unwrap_or_default(),
            work: Stat::of(frames.iter().map(Frame::work)),
            latency: Stat::of(frames.iter().filter_map(|f| f.latency)),
            parts: std::array::from_fn(|part| Stat::of(frames.iter().map(|f| f.parts[part]))),
            spans,
        }
    }

    fn log_line(&self, drawn: u64) -> String {
        let pair = |s: Stat| format!("{}/{}", ms(s.avg), ms(s.worst));
        let mut line = format!("drawn={drawn} fps={} frame={} latency={}", self.fps, pair(self.work), pair(self.latency));
        for (name, stat) in PARTS.iter().zip(self.parts) {
            line.push_str(&format!(" {name}={}", pair(stat)));
        }
        line.push_str(" |");
        for row in &self.spans {
            let name = format!("{}{}", ">".repeat(row.depth), row.name.replace(' ', "_"));
            let calls = if row.calls > 1 { format!("x{}", row.calls) } else { String::new() };
            line.push_str(&format!(" {name}{calls}={}", pair(row.stat)));
        }
        line
    }
}

struct Recording {
    collector: ForegroundJournalCollector,
    sealer: IntervalSealer,
    frames: VecDeque<Frame>,
    drawn: u64,
    table: Table,
    table_at: Instant,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// The thread scrolls, as under the wheel.
    Scroll,
    /// The same scroll, with every part of the window drawn again every frame: what a frame
    /// costs that a host's message lands in.
    Redraw,
    /// A selection is dragged from the top of the thread's viewport to its bottom and back.
    Select,
}

/// What a bench has the open thread do before its next frame.
pub enum Step {
    /// Nothing yet: the thread has no entries, or what its host sends on opening is not in.
    Wait,
    Scroll {
        by: Pixels,
        whole_window: bool,
    },
    /// Drag the selection to this far down the thread's viewport, from 0 to 1.
    Select {
        down: f32,
    },
}

/// A run `DIRIGENT_BENCH` asks for: the open thread doing the same thing every frame, and one
/// log line with how long those frames took. For comparing two builds on the same thread
/// (testing.md).
struct Bench {
    kind: Kind,
    scrolls_from: Option<Instant>,
    steps: usize,
    frames: Vec<[Duration; PARTS.len()]>,
    over_budget: usize,
    spans: Vec<Spent>,
}

impl Bench {
    fn asked() -> Option<Self> {
        let kind = match std::env::var("DIRIGENT_BENCH").ok()?.as_str() {
            "scroll" => Kind::Scroll,
            "redraw" => Kind::Redraw,
            "select" => Kind::Select,
            other => {
                tracing::warn!("DIRIGENT_BENCH={other}: the benches are `scroll`, `redraw` and `select`");
                return None;
            }
        };
        Some(Self { kind, scrolls_from: None, steps: 0, frames: vec![], over_budget: 0, spans: vec![] })
    }

    fn name(&self) -> &'static str {
        match self.kind {
            Kind::Scroll => "scroll",
            Kind::Redraw => "redraw",
            Kind::Select => "select",
        }
    }

    fn line(&self, names: &[Named]) -> String {
        let n = self.frames.len().max(1) as u32;
        let mut work: Vec<Duration> = self.frames.iter().map(|parts| parts.iter().sum()).collect();
        work.sort();
        let at = |q: f64| ms(work.get(((work.len().max(1) - 1) as f64 * q) as usize).copied().unwrap_or_default());
        let avg = ms(work.iter().sum::<Duration>() / n);
        let mut line = format!(
            "bench {}: {} frames, {} over budget. frame {avg} avg, {} p50, {} p95, {} p99, {} max. avg:",
            self.name(),
            self.frames.len(),
            self.over_budget,
            at(0.5),
            at(0.95),
            at(0.99),
            at(1.)
        );
        for (part, name) in PARTS.iter().enumerate() {
            line.push_str(&format!(" {name} {}", ms(self.frames.iter().map(|parts| parts[part]).sum::<Duration>() / n)));
        }
        line.push_str(" |");
        for (named, spent) in names.iter().zip(&self.spans).filter(|(_, spent)| spent.calls > 0) {
            let nested = if named.parent.is_some() { ">" } else { "" };
            line.push_str(&format!(" {nested}{} x{:.1} {}", named.name, spent.calls as f32 / n as f32, ms(spent.time / n)));
        }
        line
    }
}

/// The overlay's recording and the bench that runs, if any. A handle: a bench steps it from
/// outside the views, without touching the app's state, as no scroll of the user's does.
#[derive(Clone)]
pub struct State(Rc<RefCell<Inner>>);

struct Inner {
    recording: Option<Recording>,
    bench: Option<Bench>,
}

impl Default for State {
    fn default() -> Self {
        Self(Rc::new(RefCell::new(Inner { recording: None, bench: Bench::asked() })))
    }
}

impl State {
    /// Call as a frame starts to render: takes in the frames shown since the last call. `on`
    /// is whether the overlay shows; nothing is recorded while neither it nor a bench does.
    /// True when the overlay's table has new numbers.
    pub fn begin_frame(&self, on: bool, cx: &App) -> bool {
        let this = &mut *self.0.borrow_mut();
        let on = on || this.bench.is_some();
        if on != this.recording.is_some() {
            ON.store(on, Ordering::Relaxed);
            let now = Instant::now();
            this.recording = on.then(|| Recording {
                collector: cx.foreground_journal().collector(),
                sealer: IntervalSealer::new(now),
                frames: VecDeque::new(),
                drawn: 0,
                table: Table::default(),
                table_at: now.checked_sub(TABLE_EVERY).unwrap_or(now),
            });
        }
        let Some(r) = &mut this.recording else { return false };
        let had = r.frames.len();
        r.frames.extend(r.sealer.push_entries(r.collector.collect_unseen().entries).iter().filter_map(Frame::of));
        let shown = r.frames.len() - had;
        r.drawn += shown as u64;
        let mut bench = this.bench.as_mut().filter(|b| b.steps > 0);
        if let Some(bench) = &mut bench {
            let scrolled = r.frames.iter().skip(had);
            bench.over_budget += scrolled.clone().filter(|f| f.work() > f.budget).count();
            bench.frames.extend(scrolled.map(|f| f.parts));
        }
        r.frames.drain(..r.frames.len().saturating_sub(FRAMES));
        SPANS.with_borrow_mut(|s| {
            let n = s.names.len();
            let spent = std::mem::replace(&mut s.spent, vec![Spent::default(); n]);
            if let Some(bench) = bench {
                bench.spans.resize(n, Spent::default());
                for (sum, spent) in bench.spans.iter_mut().zip(&spent) {
                    sum.time += spent.time;
                    sum.calls += spent.calls;
                }
            }
            let Some(frame) = r.frames.back_mut() else { return false };
            frame.spans.resize(n, Spent::default());
            for (sum, spent) in frame.spans.iter_mut().zip(spent) {
                sum.time += spent.time;
                sum.calls += spent.calls;
            }
            let now = Instant::now();
            let due = shown > 0 && now.duration_since(r.table_at) >= TABLE_EVERY;
            if due {
                r.table = Table::of(&r.frames, &s.names, now);
                r.table_at = now;
                tracing::debug!("{}", r.table.log_line(r.drawn));
            }
            due
        })
    }
}

impl State {
    pub fn benching(&self) -> bool {
        self.0.borrow().bench.is_some()
    }

    /// While a bench runs: what the open thread is to do before this frame. Nothing until
    /// `loaded` (it has its entries) has held for a moment. The caller asks for the next
    /// frame. Logs the run when it ends.
    pub fn bench_step(&self, loaded: bool) -> Option<Step> {
        let this = &mut *self.0.borrow_mut();
        let bench = this.bench.as_mut()?;
        let now = Instant::now();
        if !loaded || now < *bench.scrolls_from.get_or_insert(now + BENCH_SETTLE) {
            return Some(Step::Wait);
        }
        if bench.steps == BENCH_LEG * BENCH_LEGS {
            SPANS.with_borrow(|s| tracing::info!("{}", bench.line(&s.names)));
            this.bench = None;
            return None;
        }
        let forth = (bench.steps / BENCH_LEG).is_multiple_of(2);
        let along = (bench.steps % BENCH_LEG + 1) as f32 / BENCH_LEG as f32;
        bench.steps += 1;
        Some(match bench.kind {
            Kind::Select => Step::Select { down: if forth { along } else { 1. - along } },
            kind => Step::Scroll { by: u(if forth { -BENCH_STEP } else { BENCH_STEP }), whole_window: kind == Kind::Redraw },
        })
    }
}

fn ms(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1000.;
    if ms >= 99.95 { format!("{ms:.0}") } else { format!("{ms:.1}") }
}

fn graph_top(worst: Duration) -> Duration {
    let ms = (worst.as_secs_f64() * 1000.).max(1.);
    let magnitude = 10f64.powf(ms.log10().floor());
    let step = [1., 2., 5., 10.].into_iter().find(|step| step * magnitude >= ms).unwrap_or(10.);
    Duration::from_secs_f64(step * magnitude / 1000.)
}

/// The overlay, in the window's top right corner. It shows the frames up to the last time
/// the table was worked out, twice a second: drawn every frame, its 120 bars and 20 rows
/// took a good part of the frame it measures.
pub fn overlay(this: &Dirigent) -> AnyElement {
    let perf = this.perf.0.borrow();
    let Some(r) = perf.recording.as_ref().filter(|_| this.config.performance_overlay) else { return Empty.into_any_element() };
    let t = theme::t();
    let mut colors = usage::palette();
    colors[PRESENT] = t.fg_2;
    let table = &r.table;
    let top = graph_top(r.frames.iter().map(Frame::work).max().unwrap_or_default().max(table.budget * 2));
    let budget = table.budget.div_duration_f32(top);

    let bars: Vec<[f32; PARTS.len()]> = r.frames.iter().map(|f| f.parts.map(|part| part.div_duration_f32(top))).collect();
    let graph = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let (w, h) = (bounds.size.width / FRAMES as f32, bounds.size.height);
            let mut x = bounds.right() - w * bars.len() as f32;
            // One layer: gpui then finds one place in the frame's order for the 720 quads,
            // not one for each.
            window.paint_layer(bounds, |window| {
                for parts in &bars {
                    let mut y = bounds.bottom();
                    for (part, color) in parts.iter().zip(colors) {
                        let part = (h * *part).min(y - bounds.top());
                        y -= part;
                        window.paint_quad(fill(Bounds::new(point(x, y), size(w, part)), rgba(color)));
                    }
                    x += w;
                }
            });
            let line = Bounds::new(point(bounds.left(), bounds.bottom() - h * budget), size(bounds.size.width, px(1.)));
            window.paint_quad(fill(line, rgba(theme::alpha(t.fg, 0x70))));
        },
    )
    .w(u(BAR * FRAMES as f32))
    .h(u(GRAPH_H));
    let mark = |at: f32, label: String| div().absolute().right_0().top(u(GRAPH_H * (1. - at) - 7.)).child(label);
    let marks = div()
        .relative()
        .w(u(GUTTER))
        .h(u(GRAPH_H))
        .text_size(text::xs())
        .line_height(u(14.))
        .text_color(rgba(t.fg_2))
        .child(mark(1., top.as_millis().to_string()).top_0())
        .child(mark(budget, ms(table.budget)));

    let mono = this.fonts.mono.clone();
    let number = move |d: Duration, color: u32| {
        div().w(u(NUMBER_W)).flex_shrink_0().text_right().font_family(mono.clone()).text_color(rgba(color)).child(ms(d))
    };
    let row = |name: Div, stat: Stat, color: u32| {
        div()
            .h(u(ROW_H))
            .flex()
            .flex_row()
            .items_center()
            .child(name.flex_1().min_w_0())
            .child(number(stat.avg, color))
            .child(number(stat.worst, if color == t.fg { t.fg_1 } else { color }))
    };
    let over = |d: Duration| {
        if d > table.budget * 2 {
            t.error
        } else if d > table.budget {
            t.warn
        } else {
            t.fg
        }
    };
    let label = |text: &'static str| div().w(u(NUMBER_W)).flex_shrink_0().text_right().child(text);
    let head = div()
        .h(u(ROW_H))
        .flex()
        .flex_row()
        .items_center()
        .text_size(text::xs())
        .text_color(rgba(t.fg_2))
        .child(div().flex_1().child(format!("{} fps", table.fps)))
        .child(label("avg ms"))
        .child(label("worst"));
    let frame = div()
        .h(u(ROW_H))
        .flex()
        .flex_row()
        .items_center()
        .font_weight(FontWeight::MEDIUM)
        .child(div().flex_1().child("frame"))
        .child(number(table.work.avg, over(table.work.avg)))
        .child(number(table.work.worst, over(table.work.worst)));
    let parts = PARTS.iter().zip(table.parts).zip(colors).map(|((name, stat), color)| {
        let swatch = div().size(u(7.)).rounded(u(2.)).bg(rgba(color));
        row(div().flex().flex_row().items_center().gap_1p5().text_color(rgba(t.fg_1)).child(swatch).child(*name), stat, t.fg)
    });
    let spans = table.spans.iter().map(|span| {
        let calls = (span.calls > 1).then(|| div().text_color(rgba(t.fg_2)).child(SharedString::from(format!("×{}", span.calls))));
        let name = div().flex().flex_row().gap_1p5().pl(u(10. * span.depth as f32)).text_color(rgba(t.fg_1));
        row(name.child(div().truncate().child(span.name)).children(calls), span.stat, t.fg)
    });
    let rule = || div().h(px(1.)).my_1().bg(rgba(t.line));
    let card = div()
        .flex()
        .flex_col()
        .px_3()
        .pt_3()
        .pb_2()
        .rounded_md()
        .bg(rgba(theme::alpha(t.popup, 0xff)))
        .border_1()
        .border_color(rgba(t.line))
        .shadow_md()
        .text_size(text::sm())
        .text_color(rgba(t.fg))
        .child(div().flex().flex_row().child(graph).child(marks))
        .child(head.mt_1())
        .child(frame)
        .child(row(div().child("latency"), table.latency, t.fg))
        .child(rule())
        .children(parts)
        .when(!table.spans.is_empty(), |d| d.child(rule()).children(spans));
    div().size_full().child(div().absolute().top(u(titlebar::HEIGHT + 4.)).right(u(12.)).child(card)).into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn graph_top_holds_the_worst_frame() {
        assert_eq!(graph_top(Duration::ZERO), MS);
        assert_eq!(graph_top(MS * 16), MS * 20);
        assert_eq!(graph_top(MS * 20), MS * 20);
        assert_eq!(graph_top(Duration::from_micros(33_334)), MS * 50);
        assert_eq!(graph_top(MS * 70), MS * 100);
        assert_eq!(graph_top(MS * 480), MS * 500);
        assert_eq!(graph_top(MS * 2600), MS * 5000);
    }

    #[test]
    fn milliseconds() {
        assert_eq!(ms(Duration::from_micros(40)), "0.0");
        assert_eq!(ms(Duration::from_micros(12_449)), "12.4");
        assert_eq!(ms(Duration::from_micros(99_960)), "100");
        assert_eq!(ms(Duration::from_micros(1_234_600)), "1235");
    }

    fn frame(work_ms: u64, spans: &[(u64, u32)]) -> Frame {
        let mut parts = [Duration::ZERO; PARTS.len()];
        parts[LAYOUT] = MS * work_ms as u32;
        Frame {
            shown_at: Instant::now(),
            parts,
            latency: None,
            budget: MS * 16,
            spans: spans.iter().map(|&(ms, calls)| Spent { time: MS * ms as u32, calls }).collect(),
        }
    }

    #[test]
    fn spans_are_listed_under_the_span_they_ran_in() {
        let named = |name, parent| Named { name, parent };
        let names = [named("item", None), named("sidebar", None), named("markdown", Some(0)), named("unused", None)];
        let frames = VecDeque::from([frame(10, &[(4, 2), (1, 1)]), frame(30, &[(8, 4), (1, 1), (6, 12)])]);
        let table = Table::of(&frames, &names, Instant::now());
        assert_eq!(table.work, Stat { avg: MS * 20, worst: MS * 30 });
        assert_eq!(table.parts[LAYOUT], table.work);
        assert_eq!(table.fps, 2);
        let rows: Vec<_> = table.spans.iter().map(|r| (r.name, r.depth, r.calls, r.stat.avg, r.stat.worst)).collect();
        assert_eq!(rows, [("item", 0, 3, MS * 6, MS * 8), ("markdown", 1, 6, MS * 3, MS * 6), ("sidebar", 0, 1, MS, MS)]);
    }
}
