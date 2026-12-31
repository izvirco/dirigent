use crate::app::{Dirigent, ThreadAt};
use crate::icons::icon;
use crate::menu::Side;
use crate::projects::Threads;
use crate::theme::{self, Status, text, u};
use crate::thread::{self, duration, elapsed};
use crate::transcripts::{load_when_hovered, open_when_pressed, press_opens_nothing};
use dirigent_protocol::{Spend, ThreadSummary};
use gpui::{AnyElement, Context, Div, FontWeight, MouseButton, MouseDownEvent, SharedString, Stateful, canvas, div, prelude::*, rgba};
use std::collections::HashSet;
use std::ops::Range;

const ROW: f32 = 30.;
const FOLD_ROW: f32 = 20.;
const INDENT: f32 = 16.;
const GAP: f32 = 2.;
const PAD: f32 = 8.;

pub struct LineageNode<'a> {
    pub line: Line<'a>,
    pub depth: usize,
}

pub enum Line<'a> {
    Thread(&'a str, &'a ThreadSummary),
    Archived { parent: &'a str, count: usize, open: bool },
}

pub type Lists<'a> = [(&'a str, &'a Threads)];

pub fn lineage<'a>(lists: &Lists<'a>, host: &str, id: &str, unfolded: &HashSet<String>) -> Option<Vec<LineageNode<'a>>> {
    let mut family = Family { lists, path: HashSet::new(), unfolded };
    let (mut host, mut root) = family.find(id, host)?;
    while family.path.insert(root.id.as_str()) {
        match root.parent_id.as_deref().and_then(|p| family.find(p, host)) {
            Some(up) => (host, root) = up,
            None => break,
        }
    }
    let mut out = vec![];
    family.descend(host, root, 0, false, &mut out);
    (out.len() > 1).then_some(out)
}

struct Family<'a, 'b> {
    lists: &'b Lists<'a>,
    path: HashSet<&'a str>,
    unfolded: &'b HashSet<String>,
}

impl<'a> Family<'a, '_> {
    fn find(&self, id: &str, prefer: &str) -> Option<(&'a str, &'a ThreadSummary)> {
        let on = |&(host, threads): &(&'a str, &'a Threads)| threads.by_id(id).map(|t| (host, t));
        self.lists.iter().filter(|(h, _)| *h == prefer).find_map(on).or_else(|| self.lists.iter().find_map(on))
    }

    fn kids(&self, id: &str) -> Vec<(&'a str, &'a ThreadSummary)> {
        self.lists.iter().flat_map(|&(host, threads)| threads.kids(id).map(move |t| (host, t))).collect()
    }

    fn branch_archived(&self, t: &ThreadSummary) -> bool {
        t.archived && self.kids(&t.id).into_iter().all(|(_, k)| self.branch_archived(k))
    }

    fn descend(&self, host: &'a str, node: &'a ThreadSummary, depth: usize, in_fold: bool, out: &mut Vec<LineageNode<'a>>) {
        out.push(LineageNode { line: Line::Thread(host, node), depth });
        let mut kids = self.kids(&node.id);
        kids.sort_by_key(|(_, k)| (k.prompted_at.unwrap_or(k.created_at), k.created_at, k.id.as_str()));
        let open = self.unfolded.contains(&node.id);
        let (folded, live): (Vec<_>, Vec<_>) =
            kids.into_iter().partition(|(_, k)| !in_fold && self.branch_archived(k) && (open || !self.path.contains(k.id.as_str())));
        for (h, kid) in live {
            self.descend(h, kid, depth + 1, in_fold, out);
        }
        if !folded.is_empty() {
            out.push(LineageNode { line: Line::Archived { parent: &node.id, count: folded.len(), open }, depth: depth + 1 });
            for (h, kid) in folded.into_iter().filter(|_| open) {
                self.descend(h, kid, depth + 1, true, out);
            }
        }
    }
}

pub fn tree(this: &Dirigent, cx: &mut Context<Dirigent>) -> Option<Div> {
    let open = this.open()?;
    let (host, id) = (open.host.clone(), open.id.clone());
    let (host, id) = (host.as_str(), id.as_str());
    let nodes = this.lineage(host, id)?;
    let Line::Thread(root_host, root) = nodes[0].line else { return None };
    let total = spend(&this.thread_lists(), root);
    let heights: Vec<f32> = nodes.iter().map(|n| if matches!(n.line, Line::Thread(..)) { ROW } else { FOLD_ROW }).collect();
    let (scrolled, viewport) = (-this.lineage_scroll.offset().y, this.lineage_scroll.bounds().size.height);
    let laid_out = (viewport > gpui::px(0.)).then(|| f32::from(viewport) / theme::zoom());
    let shown = in_view(&heights, f32::from(scrolled) / theme::zoom(), laid_out);
    let rows: Vec<AnyElement> = nodes[shown.rows.clone()]
        .iter()
        .map(|n| match n.line {
            Line::Thread(host, t) => thread_row(host, t, n.depth, t.id == id, (host != root_host).then_some(host), this, cx),
            Line::Archived { parent, count, open } => fold_row(parent, count, open, n.depth, cx),
        })
        .collect();
    let space = |height: f32| div().h(u(height)).flex_shrink_0();
    let scroll = this.lineage_scroll.clone();
    let repick_if_resized = canvas(
        move |_, window, _| {
            if scroll.bounds().size.height != viewport {
                window.request_animation_frame();
            }
        },
        |_, _, _, _| {},
    );
    let column = div().relative().flex().flex_col().gap(u(GAP)).pt(u(PAD));
    Some(
        column
            .children(shown.above.map(space))
            .children(rows)
            .children(shown.below.map(space))
            .when(total != Spend::default(), |d| d.child(spend_line(total)))
            .child(repick_if_resized.absolute().size_0()),
    )
}

#[derive(Debug, PartialEq)]
struct InView {
    rows: Range<usize>,
    above: Option<f32>,
    below: Option<f32>,
}

fn in_view(heights: &[f32], scrolled: f32, viewport: Option<f32>) -> InView {
    let Some(viewport) = viewport else { return InView { rows: 0..heights.len(), above: None, below: None } };
    let mut tops = Vec::with_capacity(heights.len());
    let mut y = PAD;
    for h in heights {
        tops.push(y);
        y += h + GAP;
    }
    // An offset from before the column got shorter: gpui pulls it back as it lays this out.
    let scrolled = scrolled.clamp(0., (y - viewport).max(0.));
    let top = scrolled - 2. * ROW;
    let bottom = scrolled + viewport + 2. * ROW;
    let start = (0..heights.len()).find(|&i| tops[i] + heights[i] >= top).unwrap_or(heights.len());
    let end = (start..heights.len()).find(|&i| tops[i] > bottom).unwrap_or(heights.len());
    InView {
        above: (start > 0).then(|| tops[start] - PAD - GAP),
        below: (end < heights.len()).then(|| y - GAP - tops[end]),
        rows: start..end,
    }
}

fn thread_row(
    host: &str,
    t: &ThreadSummary,
    depth: usize,
    selected: bool,
    elsewhere: Option<&str>,
    this: &Dirigent,
    cx: &mut Context<Dirigent>,
) -> AnyElement {
    let (h, tid, archived) = (host.to_owned(), t.id.clone(), t.archived);
    let status = this.status(host, t);
    let active = status.busy() || status == Status::Asking;
    let color = if active || selected { this.title_color(host, t) } else { theme::t().fg_1 };
    let model = t.model.as_deref().map(theme::short_model).unwrap_or("").to_owned();
    let time = match (t.running_since, t.last_run_ms) {
        (Some(since), _) => elapsed(this.clock - since),
        (None, Some(ms)) => duration(ms),
        (None, None) => String::new(),
    };
    let archive_confirm = thread::archive_confirm(host, &t.id, ThreadAt::Tree, Side::BelowRight { trigger_h: 20. }, this, cx);
    let asking = archive_confirm.is_some();
    let action = (!theme::TOUCH && (archived || this.at_rest(host, t))).then(|| {
        let (h, tid) = (h.clone(), tid.clone());
        div()
            .id(SharedString::from(format!("agent-archive/{h}/{tid}")))
            .absolute()
            .top(u((ROW - 20.) / 2.))
            .right(u(-4.))
            .size(u(20.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_sm()
            .opacity(if asking { 1. } else { 0. })
            .group_hover("agent", |d| d.opacity(1.))
            .when(asking, |d| d.bg(rgba(theme::t().line)))
            .hover(|d| d.bg(rgba(theme::t().line)))
            .on_mouse_down(MouseButton::Left, press_opens_nothing)
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.set_archived(&h, &tid, !archived, ThreadAt::Tree, cx)
            }))
            .child(icon(if archived { "archive-restore" } else { "archive" }, theme::t().fg_1))
            .children(archive_confirm)
    });
    let time = div()
        .relative()
        .h_full()
        .flex_shrink_0()
        .min_w(u(48.))
        .flex()
        .items_center()
        .justify_end()
        .child(
            small(time)
                .whitespace_nowrap()
                .when(asking, |d| d.opacity(0.))
                .when(action.is_some(), |d| d.group_hover("agent", |d| d.opacity(0.))),
        )
        .children(action);
    let show_menu = cx.listener({
        let (h, tid) = (h.clone(), tid.clone());
        move |this, ev: &MouseDownEvent, _, cx| this.show_thread_menu(&h, &tid, ThreadAt::Tree, ev.position, cx)
    });
    tree_row(format!("agent/{h}/{tid}"), depth, ROW, selected || this.thread_menu_open(host, &t.id, ThreadAt::Tree))
        .on_mouse_down(MouseButton::Left, open_when_pressed(host, &t.id, cx))
        .when(theme::TOUCH, |d| d.on_mouse_down(MouseButton::Right, show_menu))
        .on_hover(load_when_hovered(host, &t.id, cx))
        .group("agent")
        .child(status.glyph())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(rgba(color))
                .when(selected, |d| d.font_weight(FontWeight::MEDIUM))
                .child(t.name.clone().unwrap_or_else(|| "Untitled".into())),
        )
        .children(elsewhere.map(|h| small(this.host_name(h)).max_w(u(96.)).truncate()))
        .child(small(model).max_w(u(120.)).truncate())
        .child(time)
        .into_any_element()
}

fn fold_row(parent: &str, count: usize, open: bool, depth: usize, cx: &mut Context<Dirigent>) -> AnyElement {
    let p = parent.to_owned();
    let chevron = icon(if open { "chevron-down" } else { "chevron-right" }, theme::t().fg_2).size(u(12.));
    tree_row(format!("archived/{parent}"), depth, FOLD_ROW, false)
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_unfolded(&p, cx)))
        .text_size(text::xs())
        .text_color(rgba(theme::t().fg_2))
        .child(div().w(u(14.)).flex_shrink_0().flex().justify_center().child(chevron))
        .child(format!("{count} archived"))
        .into_any_element()
}

fn spend(lists: &Lists, t: &ThreadSummary) -> Spend {
    let mut total = t.spend;
    for (_, threads) in lists {
        for kid in threads.kids(&t.id) {
            total += spend(lists, kid);
        }
    }
    total
}

fn spend_line(s: Spend) -> Div {
    let cached = if s.input == 0 { 0 } else { (s.cached as f64 / s.input as f64 * 100.).round() as u64 };
    let (input, output, cost) = (theme::kilo(s.input), theme::kilo(s.output), theme::dollars(s.cost));
    let text = format!("{input} in ({cached}% cached) / {output} out · {cost}");
    div().flex().justify_end().pr_2().pt_1().child(small(text))
}

fn tree_row(id: String, depth: usize, height: f32, lit: bool) -> Stateful<Div> {
    div()
        .id(SharedString::from(id))
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .h(u(height))
        .pl(u(8. + depth as f32 * INDENT))
        .pr_2()
        .rounded_md()
        .text_size(text::sm())
        .cursor_pointer()
        .when(lit, |d| d.bg(rgba(theme::t().hover)))
        .hover(|d| d.bg(rgba(theme::t().hover)))
}

fn small(text: impl Into<SharedString>) -> Div {
    div().flex_shrink_0().text_size(text::xs()).text_color(rgba(theme::t().fg_2)).child(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str, parent: Option<&str>, created_at: i64, prompted_at: i64) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            project_id: None,
            cwd: "/x".into(),
            name: None,
            model: None,
            effort: None,
            created_at,
            updated_at: created_at,
            entry_count: 0,
            running_since: None,
            last_run_ms: None,
            archived: false,
            asks: vec![],
            workspace: None,
            workspace_missing: false,
            parent_id: parent.map(str::to_owned),
            parent_service: None,
            snoozed: false,
            snoozed_until: None,
            pinned: false,
            seen_at: None,
            pinned_entries: vec![],
            prompted_at: Some(prompted_at),
            jobs: 0,
            free_jobs: 0,
            awaits_remote: false,
            spend: Default::default(),
            forked_from: None,
            setup: None,
            compacting_since: None,
            screen: false,
            locked: false,
        }
    }

    fn rows(threads: &[ThreadSummary], id: &str, unfolded: &[&str]) -> Vec<String> {
        rows_across(&[("h", threads)], "h", id, unfolded)
    }

    fn rows_across(hosts: &[(&str, &[ThreadSummary])], host: &str, id: &str, unfolded: &[&str]) -> Vec<String> {
        let unfolded = unfolded.iter().map(|s| s.to_string()).collect();
        let threads: Vec<(&str, Threads)> = hosts.iter().map(|(h, list)| (*h, list.to_vec().into())).collect();
        let lists: Vec<(&str, &Threads)> = threads.iter().map(|(h, t)| (*h, t)).collect();
        let nodes = lineage(&lists, host, id, &unfolded).unwrap_or_default();
        let root = match nodes.first().map(|n| &n.line) {
            Some(Line::Thread(host, _)) => *host,
            _ => host,
        };
        nodes
            .iter()
            .map(|n| {
                let line = match n.line {
                    Line::Thread(host, t) if host != root => format!("{}@{host}", t.id),
                    Line::Thread(_, t) => t.id.clone(),
                    Line::Archived { count, open, .. } => format!("{}{count}", if open { '-' } else { '+' }),
                };
                format!("{}{line}", " ".repeat(n.depth))
            })
            .collect()
    }

    #[test]
    fn only_the_rows_in_view_are_built() {
        let column = [vec![ROW; 20], vec![FOLD_ROW], vec![ROW; 40]].concat();
        let pitch = ROW + GAP;
        let all = InView { rows: 0..61, above: None, below: None };
        assert_eq!(in_view(&column, 0., None), all);
        assert_eq!(in_view(&column, 0., Some(5000.)), all);
        assert_eq!(in_view(&[], 40., Some(300.)), InView { rows: 0..0, above: None, below: None });

        let whole = PAD + column.iter().sum::<f32>() + GAP * 60.;
        for scrolled in [0., 10., 300., 640., 655., 1200., whole, 1e6] {
            let shown = in_view(&column, scrolled, Some(300.));
            let rows: f32 = column[shown.rows.clone()].iter().map(|h| h + GAP).sum::<f32>() - GAP;
            let spacers = shown.above.map_or(0., |h| h + GAP) + shown.below.map_or(0., |h| h + GAP);
            assert_eq!(PAD + spacers + rows, whole, "scrolled {scrolled}");
            assert!(shown.rows.len() <= 15, "scrolled {scrolled}: {:?}", shown.rows);
            let first = (scrolled.min(whole - 300.) / pitch) as usize;
            assert!(shown.rows.contains(&first) && shown.rows.contains(&(first + 9).min(60)), "scrolled {scrolled}: {:?}", shown.rows);
        }
        assert_eq!(in_view(&column, 0., Some(300.)), InView { rows: 0..12, above: None, below: Some(49. * pitch - GAP - 10.) });
        assert_eq!(in_view(&column, 10. * pitch, Some(300.)).above, Some(7. * pitch - GAP));
    }

    #[test]
    fn lineage_follows_the_last_task() {
        let threads = [
            thread("p", None, 0, 0),
            thread("c1", Some("p"), 1, 7),
            thread("c2", Some("p"), 2, 2),
            thread("g1", Some("c2"), 4, 8),
            thread("g2", Some("c2"), 5, 5),
            thread("c3", Some("p"), 6, 6),
        ];
        let tree = ["p", " c2", "  g2", "  g1", " c3", " c1"];
        assert_eq!(rows(&threads, "p", &[]), tree);
        assert_eq!(rows(&threads, "g2", &[]), tree);
    }

    #[test]
    fn the_tree_crosses_hosts() {
        let remote = |t: ThreadSummary| ThreadSummary { parent_service: Some("a-service".into()), ..t };
        let spent = |t: ThreadSummary, cost: f64| ThreadSummary { spend: Spend { cost, ..Spend::default() }, ..t };
        let a = [spent(thread("p", None, 0, 0), 1.), thread("c1", Some("p"), 1, 3), thread("alone", None, 0, 0)];
        let b = [
            spent(remote(thread("r", Some("p"), 2, 2)), 2.),
            spent(thread("rk", Some("r"), 3, 3), 4.),
            remote(ThreadSummary { archived: true, ..thread("done", Some("c1"), 4, 4) }),
        ];
        let hosts: [(&str, &[ThreadSummary]); 2] = [("a", &a), ("b", &b)];
        let tree = ["p", " r@b", "  rk@b", " c1", "  +1"];
        assert_eq!(rows_across(&hosts, "a", "p", &[]), tree);
        assert_eq!(rows_across(&hosts, "b", "rk", &[]), tree);
        assert_eq!(rows_across(&hosts, "a", "p", &["c1"])[4..], ["  -1", "  done@b"]);
        assert!(rows_across(&hosts, "a", "alone", &[]).is_empty());
        let (a, b): (Threads, Threads) = (a.to_vec().into(), b.to_vec().into());
        assert_eq!(spend(&[("a", &a), ("b", &b)], &a[0]).cost, 7.);
    }

    #[test]
    fn archived_sub_agents_fold() {
        let archived = |t: ThreadSummary| ThreadSummary { archived: true, ..t };
        let threads = [
            thread("p", None, 0, 0),
            archived(thread("a1", Some("p"), 1, 1)),
            thread("c1", Some("p"), 2, 2),
            archived(thread("a2", Some("p"), 3, 3)),
            archived(thread("g1", Some("a2"), 4, 4)),
            archived(thread("a3", Some("p"), 5, 5)),
            thread("g2", Some("a3"), 6, 6),
        ];
        assert_eq!(rows(&threads, "p", &[]), ["p", " c1", " a3", "  g2", " +2"]);
        assert_eq!(rows(&threads, "p", &["p"]), ["p", " c1", " a3", "  g2", " -2", " a1", " a2", "  g1"]);
        assert_eq!(rows(&threads, "g1", &[]), ["p", " c1", " a2", "  g1", " a3", "  g2", " +1"]);
        assert_eq!(rows(&threads, "g1", &["p"]), ["p", " c1", " a3", "  g2", " -2", " a1", " a2", "  g1"]);
    }
}
