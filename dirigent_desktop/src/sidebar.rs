use crate::ambient::Reach;
use crate::app::{Dirigent, DragProject, Menu, PANE_MIN, Pane, Renaming, Resize, Section, Target, ThreadAt};
use crate::drafts::{self, DraftThread};
use crate::hosts;
use crate::icons::icon;
use crate::island::Part;
use crate::menu::{self, Side};
use crate::projects::{self, Group, HostState};
use crate::proxy;
use crate::ruler;
use crate::snooze;
use crate::theme::{self, Status, text, u};
use crate::thread::{self, duration, elapsed};
use crate::titlebar;
use crate::toasts;
use crate::transcripts::{load_when_hovered, open_when_pressed, press_opens_nothing, when_pressed};
use crate::update::{Offer, Stage};
use dirigent_protocol::{ThreadSummary, release};
use gpui::{
    AnyElement, ClickEvent, Context, Div, DragMoveEvent, FontWeight, MouseButton, MouseDownEvent, Render, ScrollHandle, SharedString,
    Stateful, Window, div, prelude::*, px, rgba,
};
use std::ops::Range;

pub const DEFAULT_WIDTH: f32 = 240.;
pub const HANDLE_OVERLAP: f32 = 3.;
const PEEK_ZONE: f32 = ruler::INSET - 2.;
const BORDER: f32 = 1.;
const LIST_PAD: f32 = 8.;
const ROW: f32 = 28.;
const GAP: f32 = 4.;
const CARD_PAD_Y: f32 = 6.;
const CARD_LINE_GAP: f32 = 2.;
const SMALL_LINE: f32 = 18.;
const TITLE_LINE: f32 = 21.;
const PINNED_PAD_B: f32 = 8.;

fn card_height(vcs: &str) -> f32 {
    let two_lines = SMALL_LINE + CARD_LINE_GAP + TITLE_LINE + 2. * CARD_PAD_Y;
    if vcs.is_empty() { two_lines } else { two_lines + CARD_LINE_GAP + SMALL_LINE }
}

#[derive(Clone)]
pub struct Ghost {
    pub name: String,
    pub width: f32,
    pub height: f32,
    pub indent: f32,
    pub weight: FontWeight,
    pub font: SharedString,
}

impl Render for Ghost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(u(self.width))
            .h(u(self.height))
            .pl(u(self.indent))
            .flex()
            .items_center()
            .rounded_md()
            .bg(rgba(theme::t().popup))
            .border_1()
            .border_color(rgba(theme::t().line))
            .shadow_md()
            .font_family(self.font.clone())
            .text_size(text::base())
            .text_color(rgba(theme::t().fg))
            .font_weight(self.weight)
            .child(div().min_w_0().truncate().child(self.name.clone()))
    }
}

pub fn docked(this: &Dirigent, cx: &mut Context<Dirigent>) -> Div {
    let handle = div()
        .id("sidebar-resize")
        .absolute()
        .top_0()
        .right(u(-HANDLE_OVERLAP))
        .w(u(6.))
        .h_full()
        .cursor_col_resize()
        .hover(|d| d.bg(rgba(theme::t().line)))
        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.start_resize(Resize::Sidebar, cx)));
    div()
        .relative()
        .w(u(this.sidebar_width))
        .min_w_0()
        .h_full()
        .border_r(px(BORDER))
        .border_color(rgba(theme::t().line_soft))
        .when(this.config.background.reach == Reach::Edge, |d| d.children(this.field.layer(px(0.))))
        .child(this.island(Part::Sidebar))
        .child(handle)
}

pub fn peek(this: &Dirigent, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let sidebar_menu = matches!(
        this.menu,
        Some(
            Menu::Toasts
                | Menu::Update
                | Menu::DraftActions { .. }
                | Menu::ThreadActions { at: ThreadAt::Sidebar, .. }
                | Menu::ConfirmArchive { at: ThreadAt::Sidebar, .. }
                | Menu::Snooze { at: ThreadAt::Sidebar, .. }
        )
    );
    let renaming = matches!(this.renaming, Some(Renaming::Thread { at: ThreadAt::Sidebar, .. }));
    let open = this.sidebar_peek || sidebar_menu || renaming;
    div()
        .id("sidebar-peek")
        .absolute()
        .left_0()
        .top_0()
        .h_full()
        .map(|d| if open { d.right(u(PANE_MIN)).max_w(u(this.sidebar_width + 2. * theme::GUTTER)) } else { d.w(u(PEEK_ZONE)) })
        .on_hover(cx.listener(|this, hovered, _, cx| this.set_peek(*hovered, cx)))
        // Only the whole copy can occlude: an occluding child would unhover it, and it would close.
        .when(open, |d| d.occlude())
        .when(open, |d| {
            let radius = u(8.) - px(1.);
            d.p(u(theme::GUTTER)).child(
                div()
                    .relative()
                    .size_full()
                    .rounded_lg()
                    .bg(rgba(theme::alpha(theme::t().canvas, 0xff)))
                    .border_1()
                    .border_color(rgba(theme::t().line))
                    .shadow_lg()
                    .overflow_hidden()
                    .children(this.field.layer(radius))
                    .child(this.island(Part::Sidebar)),
            )
        })
}

pub fn content(this: &Dirigent, window: &Window, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let _span = crate::perf::span("sidebar");
    let (groups, _) = this.groups();
    let inbox = this.inbox_cards();
    let working = this.workpool_cards();

    let version = release::VERSION;
    let short = if release::nightly() { "nightly" } else { version };
    let title_row = div()
        .flex()
        .flex_row()
        .items_center()
        .h(u(titlebar::HEIGHT))
        .pl_4()
        .pr_2()
        .when(titlebar::CUSTOM && theme::compact(), |d| d.pr(u(titlebar::CONTROLS_WIDTH)))
        .child(
            div()
                .h_full()
                .flex()
                .items_center()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgba(theme::t().fg))
                .child("Dirigent")
                .when(titlebar::CUSTOM, |d| titlebar::grab(d, cx)),
        )
        .child(
            div()
                .id("version")
                .h_full()
                .flex()
                .items_center()
                .ml_1p5()
                .cursor_pointer()
                .text_color(rgba(theme::t().fg_2))
                .hover(|d| d.text_color(rgba(theme::t().fg)))
                .on_click(cx.listener(|this, _, _, cx| this.open_changelog(cx)))
                .when(release::nightly(), |d| d.tooltip(theme::tooltip(version)))
                .child(short),
        )
        .child(div().flex_1().h_full().when(titlebar::CUSTOM, |d| titlebar::grab(d, cx)))
        .child(
            theme::icon_button("projects", "folder", cx, |this, cx| this.show_projects(cx))
                .when(matches!(this.pane, Pane::Projects), |d| d.bg(rgba(theme::t().hover))),
        )
        .child(theme::icon_button("new-thread", "plus", cx, |this, cx| this.new_draft(None, cx)));

    let dragging = this.dragging.clone().filter(|d| d.sidebar && cx.has_active_drag()).map(|d| d.key);
    let pinned: Vec<AnyElement> = projects::pinned(&groups, &this.pinned_projects)
        .into_iter()
        .map(|g| project_row(g, dragging.as_deref() == Some(&g.key), this, cx))
        .collect();
    let pinned = (!pinned.is_empty()).then(|| {
        div().flex_shrink_0().flex().flex_col().gap(u(GAP)).pb_2().children(pinned).on_drag_move(cx.listener(
            |this, ev: &DragMoveEvent<DragProject>, _, cx| {
                let drag = ev.drag(cx);
                if !drag.sidebar {
                    return;
                }
                let keys = this.pinned_keys();
                let slot = ((ev.event.position.y - ev.bounds.top()) / u(ROW + GAP)).floor().max(0.) as usize;
                if let Some(onto) = keys.get(slot.min(keys.len().saturating_sub(1))) {
                    let key = drag.key.clone();
                    this.move_project(&key, onto, cx);
                }
            },
        ))
    });

    let pinned_threads = this.pinned_threads();
    let pinned_threads = (!pinned_threads.is_empty()).then(|| {
        let natural = pinned_threads.len() as f32 * (ROW + GAP) - GAP + PINNED_PAD_B;
        let rows = pinned_threads.into_iter().map(|(host, t)| pinned_thread_row(host, t, this, cx));
        share("pinned-threads", natural).flex().flex_col().gap(u(GAP)).pb(u(PINNED_PAD_B)).children(rows)
    });

    let drafts = (!this.drafts.is_empty()).then(|| {
        let vcs: Vec<String> = this.drafts.iter().map(|d| draft_vcs_label(d, this)).collect();
        let natural = vcs.iter().map(|vcs| card_height(vcs) + GAP).sum::<f32>() - GAP + PINNED_PAD_B;
        let cards = this.drafts.iter().zip(vcs).map(|(d, vcs)| draft_card(d, vcs, this, cx));
        share("drafts", natural).flex().flex_col().gap(u(GAP)).px_2().pb(u(PINNED_PAD_B)).children(cards)
    });

    let (n_inbox, n_working) = (inbox.len(), working.len());
    let show_inbox = !this.inbox_all().is_empty();
    let show_workpool = !this.busy_threads().is_empty();
    let n_snoozed = this.inbox_all().iter().filter(|(_, t)| t.snoozed && !t.pinned).count();
    let inbox_header = header("inbox", Section::Inbox, "chevron-down", n_inbox, n_snoozed, this, cx);
    let workpool_open = !this.collapsed.contains(&Section::Workpool) && n_working > 0;
    let workpool_top = workpool_open.then(|| header("workpool-top", Section::Workpool, "chevron-down", n_working, 0, this, cx));
    let workpool_header = header("workpool", Section::Workpool, "chevron-up", n_working, 0, this, cx);
    let inbox_cards = cards("inbox-cards", Section::Inbox, inbox, &this.inbox_scroll, this, window, cx).mb_auto();
    let working_cards = cards("workpool-cards", Section::Workpool, working, &this.workpool_scroll, this, window, cx);

    let hidden = this.sidebar_hidden;
    let panel_icon = if hidden { "panel-left-open" } else { "panel-left-close" };
    let toggle = theme::icon_button("sidebar-toggle", panel_icon, cx, move |this, cx| this.set_sidebar_hidden(!hidden, cx));
    let bottom = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(u(40.))
        .pl(u(10.))
        .pr_2()
        .child(div().when(!theme::compact() && !theme::TOUCH, |d| d.child(toggle)))
        .child(
            div()
                .flex()
                .flex_row()
                .children(proxy_update_button(this, cx))
                .children(update_button(this, cx))
                .children(toasts::button(this, cx))
                .child(theme::icon_button("usage", "chart-no-axes-combined", cx, |this, cx| this.open_usage(cx)))
                .child(theme::icon_button("settings", "settings", cx, |this, cx| this.open_settings(cx))),
        );

    div()
        .id("sidebar")
        .size_full()
        .flex()
        .flex_col()
        .child(title_row.flex_shrink_0())
        .children(pinned)
        .children(pinned_threads)
        .children(drafts)
        .when(show_inbox, |d| d.child(inbox_header))
        .child(inbox_cards)
        .children(workpool_top)
        .child(working_cards)
        .when(show_workpool, |d| d.child(workpool_header))
        .child(bottom.flex_shrink_0())
}

fn update_button(this: &Dirigent, cx: &mut Context<Dirigent>) -> Option<AnyElement> {
    if !this.has_updates() {
        return None;
    }
    let offers = || this.hosts.iter().filter_map(|h| Some((h, h.update.offer.as_ref()?)));
    let armed = this.updater.when_idle || offers().any(|(_, offer)| matches!(offer.stage, Stage::WhenIdle { .. }));
    let menu = (this.menu == Some(Menu::Update)).then(|| {
        let mut items = vec![];
        if let Some(ready) = &this.updater.ready {
            let busy = this.local_busy();
            let action = if this.updater.when_idle {
                menu::item("update-cancel", "Cancel restart", "waiting for agents", false, |this, cx| this.cancel_restart(cx), cx)
            } else if busy > 0 {
                menu::item("update-idle", "Restart when idle", working(busy), false, |this, cx| this.restart_to_update(cx), cx)
            } else {
                menu::item("update-now", "Restart to update", "", false, |this, cx| this.restart_to_update(cx), cx)
            };
            items.extend([menu::header(format!("Dirigent {} is ready", ready.version)), action]);
        } else if let Some(download) = &this.updater.downloading {
            items.push(menu::header(format!("Downloading Dirigent {}", download.version)));
            if let Some(t) = &download.transfer {
                let total = t.total.map(|total| format!("/{}", total >> 20)).unwrap_or_default();
                items.push(menu::header(format!("{}{total} MiB, {:.1} MiB/s", t.received >> 20, t.per_second / f64::from(1 << 20))));
            }
        }
        let hosts: Vec<AnyElement> =
            offers().map(|(host, offer)| host_update(host, offer, host.threads_a_restart_would_cut_off(), cx)).collect();
        if !items.is_empty() && !hosts.is_empty() {
            items.push(menu::separator());
        }
        items.extend(hosts);
        menu::popup(Side::Above, items, cx)
    });
    let icon = if armed { "hourglass" } else { "circle-arrow-down" };
    let button = theme::tinted_icon_button("update", icon, theme::t().accent_ink, cx, |this, cx| this.toggle_menu(Menu::Update, cx))
        .when(menu.is_some(), |d| d.bg(rgba(theme::t().hover)));
    Some(button.children(menu).into_any_element())
}

fn working(busy: usize) -> String {
    if busy == 1 { "1 agent working".to_owned() } else { format!("{busy} agents working") }
}

fn host_update(h: &HostState, offer: &Offer, busy: usize, cx: &mut Context<Dirigent>) -> AnyElement {
    let id = format!("update-host-{}", h.name);
    let (name, host) = (h.name.clone(), h.shown_name());
    match offer.stage {
        Stage::Installing { .. } => menu::disabled(id, format!("Updating {host} to {}…", offer.version)),
        Stage::WhenIdle { .. } => {
            let cancel = move |this: &mut Dirigent, cx: &mut Context<Dirigent>| this.cancel_host_update(&name, cx);
            menu::item(id, format!("Cancel updating {host}"), "waiting for agents", false, cancel, cx)
        }
        Stage::Offered => {
            let (label, detail) = match busy {
                0 => (format!("Update {host}"), format!("to {}", offer.version)),
                _ => (format!("Update {host} when idle"), working(busy)),
            };
            menu::item(id, label, detail, false, move |this, cx| this.update_host(&name, cx), cx)
        }
    }
}

fn proxy_update_button(this: &Dirigent, cx: &mut Context<Dirigent>) -> Option<AnyElement> {
    let (h, update) = this.hosts.iter().find_map(|h| Some((h, h.proxy_update.as_ref()?)))?;
    let (host, tip) = (h.name.clone(), proxy::outdated(update, (this.hosts.len() > 1).then_some(h.shown_name())));
    let button = theme::tinted_icon_button("proxy-update", "triangle-alert", theme::t().warn, cx, move |this, cx| {
        this.open_proxy_settings(Some(host.clone()), cx)
    });
    Some(button.tooltip(theme::tooltip(tip)).into_any_element())
}

fn row(id: impl Into<SharedString>, lit: bool) -> Stateful<Div> {
    div()
        .id(gpui::ElementId::Name(id.into()))
        .group("row")
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .h(u(ROW))
        .pl_2()
        .rounded_md()
        .cursor_pointer()
        .when(lit, |d| d.bg(rgba(theme::t().hover)))
        .hover(|d| d.bg(rgba(theme::t().hover)))
}

fn header(
    id: &'static str,
    section: Section,
    open_chevron: &'static str,
    n_cards: usize,
    n_snoozed: usize,
    this: &Dirigent,
    cx: &mut Context<Dirigent>,
) -> Div {
    let (label, color) = match section {
        Section::Inbox => ("Inbox", theme::t().warn),
        Section::Workpool => ("Workpool", theme::t().working),
    };
    let pane = move || match section {
        Section::Inbox => Pane::Inbox,
        Section::Workpool => Pane::Workpool,
    };
    let open = !this.collapsed.contains(&section);
    let selected = !theme::compact() && std::mem::discriminant(&this.pane) == std::mem::discriminant(&pane());
    let small = |color: u32| div().flex().flex_row().items_center().gap_0p5().text_size(text::xs()).text_color(rgba(color));
    let numbers = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .when(n_cards > 0, |d| d.child(small(color).child(n_cards.to_string())))
        .when(n_snoozed > 0, |d| {
            d.child(small(theme::t().fg_2).child(icon("moon", theme::t().fg_2).size(u(11.))).child(n_snoozed.to_string()))
        });
    let fold = trailing(SharedString::from(format!("fold/{id}")))
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.toggle_section(section, cx)
        }))
        .child(icon(if open { open_chevron } else { "chevron-right" }, theme::t().fg_2).size(u(14.)));
    div().flex_shrink_0().px_2().child(
        row(id, selected)
            .on_click(cx.listener(move |this, _, _, cx| this.show(pane(), cx)))
            .child(div().flex_1().text_color(rgba(color)).when(selected, |d| d.font_weight(FontWeight::MEDIUM)).child(label))
            .child(numbers)
            .child(fold),
    )
}

fn share(id: &'static str, natural: f32) -> Stateful<Div> {
    div().id(id).flex_1().min_h_0().max_h(u(natural)).overflow_y_scroll()
}

fn cards(
    id: &'static str,
    section: Section,
    rows: Vec<(&str, &ThreadSummary)>,
    scroll: &ScrollHandle,
    this: &Dirigent,
    window: &Window,
    cx: &mut Context<Dirigent>,
) -> Stateful<Div> {
    let rows = if this.collapsed.contains(&section) { vec![] } else { rows };
    let vcs: Vec<String> = rows.iter().map(|(host, t)| vcs_label(host, t, this)).collect();
    let heights: Vec<f32> = vcs.iter().map(|vcs| card_height(vcs) + GAP).collect();
    let around = if rows.is_empty() { 0. } else { GAP };
    let in_sight = in_sight(&heights, -scroll.offset().y / u(1.), window.viewport_size().height / u(1.));
    let instead = |heights: &[f32]| (!heights.is_empty()).then(|| div().flex_shrink_0().h(u(heights.iter().sum::<f32>() - GAP)));
    let (above, under) = (instead(&heights[..in_sight.start]), instead(&heights[in_sight.end..]));
    let cards: Vec<_> = rows[in_sight.clone()]
        .iter()
        .zip(vcs.into_iter().skip(in_sight.start))
        .map(|((host, t), vcs)| {
            let elapsed = match (t.running_since, t.last_run_ms) {
                (Some(since), _) => elapsed(this.clock - since),
                (None, Some(ms)) => duration(ms),
                (None, None) => String::new(),
            };
            thread_card(host, t, vcs, elapsed, this, cx)
        })
        .collect();
    share(id, around + heights.iter().sum::<f32>())
        .track_scroll(scroll)
        .flex()
        .flex_col()
        .gap(u(GAP))
        .px_2()
        .when(!heights.is_empty(), |d| d.py(u(GAP)))
        .children(above)
        .children(cards)
        .children(under)
}

/// The cards that may show in a list scrolled down by `scrolled`, which is no taller than the
/// window. A list that lost cards may still be scrolled past its end: it shows its last ones.
fn in_sight(heights: &[f32], scrolled: f32, window_height: f32) -> Range<usize> {
    let end_of_list = heights.iter().sum::<f32>();
    let (from, to) = (scrolled.min(end_of_list - window_height), scrolled + window_height);
    let add_up = |bottom: &mut f32, height: &f32| {
        *bottom += height;
        Some(*bottom)
    };
    let bottoms: Vec<f32> = heights.iter().scan(0., add_up).collect();
    let first = bottoms.partition_point(|bottom| *bottom <= from);
    let last = bottoms.partition_point(|bottom| *bottom < to);
    first..(last + 1).min(heights.len())
}

struct Card<'a> {
    id: String,
    lit: bool,
    host: &'a str,
    place: String,
    corner: Div,
    actions: Option<Div>,
    title: Div,
    vcs: String,
    model: Option<&'a str>,
}

fn small(text: impl Into<SharedString>, color: u32) -> Div {
    div().min_w_0().truncate().text_size(text::xs()).text_color(rgba(color)).child(text.into())
}

fn card(c: Card) -> Stateful<Div> {
    let server = (c.host != hosts::LOCAL).then(|| icon("server", theme::t().fg_2).size(u(12.)));
    let marks = server.into_iter().chain(c.model.map(|m| icon(lab_logo(m), theme::t().fg_2).size(u(12.))));
    let (beside_title, beside_vcs): (Vec<_>, Vec<_>) = if c.vcs.is_empty() { (marks.collect(), vec![]) } else { (vec![], marks.collect()) };
    div()
        .id(SharedString::from(c.id))
        .group("card")
        .relative()
        .h(u(card_height(&c.vcs)))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(u(CARD_LINE_GAP))
        .px_2()
        .py(u(CARD_PAD_Y))
        .rounded_md()
        .cursor_pointer()
        .when(c.lit, |d| d.bg(rgba(theme::t().hover)))
        .hover(|d| d.bg(rgba(theme::t().hover)))
        .child(
            div().flex().flex_row().items_center().gap_2().child(small(c.place, theme::t().fg_2).flex_1()).child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .child(c.corner.when(c.actions.is_some(), |d| d.group_hover("card", |d| d.opacity(0.))))
                    .children(c.actions),
            ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .min_w_0()
                .child(c.title.flex_1().min_w_0())
                .children(beside_title.into_iter().map(|m| m.ml_0p5())),
        )
        .when(!c.vcs.is_empty(), |d| {
            d.child(div().flex().flex_row().items_center().gap_1p5().child(small(c.vcs, theme::t().fg_2).flex_1()).children(beside_vcs))
        })
}

fn card_actions(shown: bool) -> Div {
    div()
        .absolute()
        .top(u(-4.))
        .right(u(-4.))
        .flex()
        .flex_row()
        .gap_0p5()
        .opacity(if shown { 1. } else { 0. })
        .group_hover("card", |d| d.opacity(1.))
}

fn card_button(
    id: String,
    name: &'static str,
    on_click: impl Fn(&mut Dirigent, &ClickEvent, &mut Context<Dirigent>) + 'static,
    cx: &mut Context<Dirigent>,
) -> Stateful<Div> {
    div()
        .id(SharedString::from(id))
        .size(u(20.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .hover(|d| d.bg(rgba(theme::t().line)))
        .on_mouse_down(MouseButton::Left, press_opens_nothing)
        .on_click(cx.listener(move |this, ev, _, cx| {
            cx.stop_propagation();
            on_click(this, ev, cx)
        }))
        .child(icon(name, theme::t().fg_1))
}

fn shows_specs(host: &str, id: &str, this: &Dirigent) -> bool {
    let hovered = this.hovered_card.as_ref().is_some_and(|(h, i)| h == host && i == id);
    hovered && !theme::compact() && !theme::TOUCH && this.menu.is_none()
}

fn hover_card(this: &mut Dirigent, host: &str, id: &str, over: bool, cx: &mut Context<Dirigent>) {
    let card = (host.to_owned(), id.to_owned());
    if over {
        this.hovered_card = Some(card);
    } else if this.hovered_card == Some(card) {
        this.hovered_card = None;
    }
    this.redraw(Part::Sidebar, cx);
}

fn thread_card(host: &str, t: &ThreadSummary, vcs: String, elapsed: String, this: &Dirigent, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let (h, id) = (host.to_owned(), t.id.clone());
    let renaming = this.renaming == Some(Renaming::Thread { host: h.clone(), id: id.clone(), at: ThreadAt::Sidebar });
    let unread = this.unread(host, t);
    let waiting = this.status(host, t) == Status::Waiting;
    let archive_confirm = thread::archive_confirm(host, &t.id, ThreadAt::Sidebar, Side::Below { trigger_h: 20. }, this, cx);
    let snooze_popup = snooze::popup(host, &t.id, ThreadAt::Sidebar, Side::Below { trigger_h: 20. }, this, cx);
    let (asking, snoozing) = (archive_confirm.is_some(), snooze_popup.is_some());
    let menu_open = asking || snoozing;
    let actions = (!theme::TOUCH && this.snoozable(host, t)).then(|| {
        let (h1, id1, h2, id2) = (h.clone(), id.clone(), h.clone(), id.clone());
        let pick_snooze = move |this: &mut Dirigent, _: &ClickEvent, cx: &mut Context<Dirigent>| {
            this.wake_or_pick_snooze(&h1, &id1, ThreadAt::Sidebar, cx)
        };
        let snooze = card_button(format!("snooze/{h}/{id}"), "moon", pick_snooze, cx)
            .relative()
            .when(snoozing, |d| d.bg(rgba(theme::t().line)))
            .children(snooze_popup);
        let archive = this.at_rest(host, t).then(|| {
            let archive = move |this: &mut Dirigent, _: &ClickEvent, cx: &mut Context<Dirigent>| {
                this.set_archived(&h2, &id2, true, ThreadAt::Sidebar, cx)
            };
            card_button(format!("archive/{h}/{id}"), "archive", archive, cx)
                .relative()
                .when(asking, |d| d.bg(rgba(theme::t().line)))
                .children(archive_confirm)
        });
        card_actions(menu_open).child(snooze).children(archive)
    });
    let corner = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .children(waiting.then(|| icon("hourglass", theme::t().working).size(u(8.))))
        .child(small(elapsed.clone(), theme::t().fg_2))
        .when(menu_open, |d| d.opacity(0.));
    let title = title_line(host, t, ThreadAt::Sidebar, this)
        .text_color(rgba(this.title_color(host, t)))
        .when(unread || t.asking(), |d| d.font_weight(FontWeight::MEDIUM));
    let specs = (!renaming && shows_specs(host, &t.id, this))
        .then(|| menu::popup(Side::Right, thread_specs(host, t, vcs.clone(), elapsed, this), cx));
    let (h1, id1, h2, id2) = (h.clone(), id.clone(), h.clone(), id.clone());
    card(Card {
        id: format!("card/{h}/{id}"),
        lit: this.is_open(host, &t.id) || this.thread_menu_open(host, &t.id, ThreadAt::Sidebar),
        host,
        place: this.project_name(host, t),
        corner,
        actions,
        title,
        vcs,
        model: t.model.as_deref(),
    })
    .on_mouse_down(MouseButton::Left, open_when_pressed(host, &t.id, cx))
    .on_mouse_down(
        MouseButton::Right,
        cx.listener(move |this, ev: &MouseDownEvent, _, cx| this.show_thread_menu(&h2, &id2, ThreadAt::Sidebar, ev.position, cx)),
    )
    .on_hover(cx.listener(move |this, over, _, cx| {
        this.pointer_on_thread(&h1, &id1, *over, cx);
        hover_card(this, &h1, &id1, *over, cx);
    }))
    .children(specs)
}

fn draft_card(d: &DraftThread, vcs: String, this: &Dirigent, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let menu_open = matches!(&this.menu, Some(Menu::DraftActions { id, .. }) if *id == d.id);
    let (id, id1, id2, id3) = (d.id.clone(), d.id.clone(), d.id.clone(), d.id.clone());
    let actions = (!theme::TOUCH).then(|| {
        let ask = move |this: &mut Dirigent, ev: &ClickEvent, cx: &mut Context<Dirigent>| {
            this.open_menu(Menu::DraftActions { id: id.clone(), pointer: ev.position() }, cx);
        };
        let delete = card_button(format!("delete-draft/{}", d.id), "trash-2", ask, cx);
        card_actions(menu_open).child(delete.when(menu_open, |d| d.bg(rgba(theme::t().line))))
    });
    let target = d.options.target.as_ref().filter(|t| this.target_valid(t));
    let (host, place, whole_place) = match target {
        Some(t) => {
            let project = this.name_of_project(&t.host, &t.project_id);
            (t.host.as_str(), project.clone(), format!("{project}, {}", this.host_name(&t.host)))
        }
        None => (hosts::LOCAL, "No project".to_owned(), "No project".to_owned()),
    };
    let title = d.title.clone().unwrap_or_else(|| "New thread".into());
    let specs = shows_specs(drafts::NO_HOST, &d.id, this).then(|| {
        let lines = [whole_place, model_label(d.options.model.as_deref(), d.options.effort.as_deref()), vcs.clone()];
        menu::popup(Side::Right, specs(title.clone(), lines), cx)
    });
    card(Card {
        id: format!("draft/{}", d.id),
        lit: this.drafting(&d.id) || menu_open,
        host,
        place,
        corner: small("Draft", theme::t().fg_1).when(menu_open, |d| d.opacity(0.)),
        actions,
        title: div().truncate().child(title),
        vcs,
        model: d.options.model.as_deref(),
    })
    .on_mouse_down(MouseButton::Left, when_pressed(move |this, cx| this.open_draft(&id1, cx), cx))
    .on_mouse_down(MouseButton::Right, cx.listener(move |this, ev: &MouseDownEvent, _, cx| this.show_draft_menu(&id2, ev.position, cx)))
    .on_hover(cx.listener(move |this, over, _, cx| hover_card(this, drafts::NO_HOST, &id3, *over, cx)))
    .children(specs)
}

fn draft_vcs_label(d: &DraftThread, this: &Dirigent) -> String {
    let info = d.options.target.as_ref().and_then(|t| this.target_vcs(t)?.1);
    match info.and_then(|v| v.vcs) {
        Some(vcs) if d.options.isolate => thread::workspace_to_come(d.options.base.as_deref(), vcs),
        _ => info.and_then(|v| v.branch.clone()).unwrap_or_default(),
    }
}

pub fn title_line(host: &str, t: &ThreadSummary, at: ThreadAt, this: &Dirigent) -> Div {
    if this.renaming == Some(Renaming::Thread { host: host.to_owned(), id: t.id.clone(), at }) {
        return div()
            .mx(u(-4.) - px(1.))
            .my(px(-1.))
            .px(u(4.))
            .rounded_sm()
            .border_1()
            .border_color(rgba(theme::t().accent_line))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(this.rename_input.clone());
    }
    let title = t.name.clone().unwrap_or_else(|| "Untitled".into());
    div().child(theme::title_text(SharedString::from(format!("title/{host}/{}", t.id)), title, this.titling(host, &t.id)))
}

fn vcs_label(host: &str, t: &ThreadSummary, this: &Dirigent) -> String {
    match &t.workspace {
        Some(w) => projects::basename(w).to_owned(),
        None => this.vcs_of(host, &t.cwd).and_then(|v| v.branch.clone()).unwrap_or_default(),
    }
}

fn lab_logo(model: &str) -> &'static str {
    let (vendor, name) = model.split_once('/').unwrap_or(("", model));
    if vendor == "anthropic" || name.contains("claude") {
        "claude"
    } else if vendor == "openai" || name.starts_with("gpt") || name.starts_with("o1") || name.starts_with("o3") || name.starts_with("o4") {
        "openai"
    } else {
        "sparkles"
    }
}

fn model_label(model: Option<&str>, effort: Option<&str>) -> String {
    match (model, effort) {
        (Some(m), Some(e)) => format!("{m} ({e})"),
        (Some(m), None) => m.to_owned(),
        (None, _) => String::new(),
    }
}

fn thread_specs(host: &str, t: &ThreadSummary, vcs: String, elapsed: String, this: &Dirigent) -> Vec<AnyElement> {
    let run = match (elapsed.is_empty(), t.running()) {
        (true, _) => String::new(),
        (false, true) => format!("running for {elapsed}"),
        (false, false) => format!("last run {elapsed}"),
    };
    let free = match t.free_jobs {
        0 => String::new(),
        1 => "1 job left running".into(),
        n => format!("{n} jobs left running"),
    };
    let place = format!("{}, {}", this.project_name(host, t), this.host_name(host));
    let title = t.name.clone().unwrap_or_else(|| "Untitled".into());
    specs(title, [place, model_label(t.model.as_deref(), t.effort.as_deref()), vcs, run, free])
}

fn specs(title: String, lines: impl IntoIterator<Item = String>) -> Vec<AnyElement> {
    let row = |value: String| div().px_2().py_0p5().max_w(u(360.)).child(value);
    let title = row(title).font_weight(FontWeight::MEDIUM).into_any();
    let lines = lines.into_iter().filter(|line| !line.is_empty()).map(|line| row(line).text_size(text::sm()).into_any());
    std::iter::once(title).chain(lines).collect()
}

fn trailing(id: SharedString) -> Stateful<Div> {
    let size = 20.;
    div()
        .id(id)
        .relative()
        .size(u(size))
        .mr(u((theme::ICON_BUTTON - size) / 2.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .cursor_pointer()
        .hover(|d| d.bg(rgba(theme::t().line)))
}

fn pinned_thread_row(host: &str, t: &ThreadSummary, this: &Dirigent, cx: &mut Context<Dirigent>) -> AnyElement {
    let (h, id, h2, id2) = (host.to_owned(), t.id.clone(), host.to_owned(), t.id.clone());
    let selected = this.open().is_some_and(|o| o.host == host && o.id == t.id);
    let unread = this.unread(host, t);
    let color = if selected || unread || t.asking() { this.title_color(host, t) } else { theme::t().fg_1 };
    div()
        .px(u(LIST_PAD))
        .child(
            row(SharedString::from(format!("pt/{h}/{id}")), selected || this.thread_menu_open(host, &t.id, ThreadAt::Sidebar))
                .on_mouse_down(MouseButton::Left, open_when_pressed(host, &t.id, cx))
                .pr_2()
                .on_hover(load_when_hovered(host, &t.id, cx))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        this.show_thread_menu(&h2, &id2, ThreadAt::Sidebar, ev.position, cx)
                    }),
                )
                .child(div().flex_shrink_0().w(u(Status::GLYPH_W)).flex().justify_center().child(this.status(host, t).glyph()))
                .child(
                    title_line(host, t, ThreadAt::Sidebar, this)
                        .flex_1()
                        .min_w_0()
                        .text_color(rgba(color))
                        .when(unread || t.asking(), |d| d.font_weight(FontWeight::MEDIUM)),
                ),
        )
        .into_any()
}

fn project_row(g: &Group, dragged: bool, this: &Dirigent, cx: &mut Context<Dirigent>) -> AnyElement {
    let key = g.key.clone();
    let selected = matches!(&this.pane, Pane::Project { group_key } if *group_key == key);
    let fg = if selected { theme::t().fg } else { theme::t().fg_1 };
    let k = key.clone();
    let target: Target = g.member_for(None).into();
    let new_thread = theme::revealed(trailing(SharedString::from(format!("gp/{key}"))), "row", false)
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.new_draft(Some(target.clone()), cx)
        }))
        .child(icon("plus", theme::t().fg_1));
    let ghost = Ghost {
        name: g.name.clone(),
        width: this.sidebar_width - BORDER - 2. * LIST_PAD,
        height: ROW,
        indent: 8.,
        weight: FontWeight::NORMAL,
        font: this.fonts.ui.clone(),
    };
    let entity = cx.weak_entity();
    div()
        .px(u(LIST_PAD))
        .when(dragged, |d| d.opacity(0.))
        .child(
            row(SharedString::from(format!("p/{key}")), selected)
                .on_click(cx.listener(move |this, _, _, cx| this.show(Pane::Project { group_key: k.clone() }, cx)))
                .on_drag(DragProject { key: key.clone(), sidebar: true }, move |drag, _, _, cx| {
                    let drag = drag.clone();
                    let _ = entity.update(cx, |this, cx| {
                        this.dragging = Some(drag);
                        cx.notify();
                    });
                    cx.new(|_| ghost.clone())
                })
                .child(div().flex_1().min_w_0().truncate().text_color(rgba(fg)).child(g.name.clone()))
                .child(new_thread),
        )
        .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cards_in_sight_are_drawn_wherever_the_list_is_scrolled() {
        let heights = [70., 50., 70., 70., 50., 70., 70., 70., 50., 70.];
        let end: f32 = heights.iter().sum();
        let window = 200.;
        for list in [120., window] {
            let mut scrolled = 0.;
            while scrolled <= end - list {
                let drawn = in_sight(&heights, scrolled, window);
                let mut top = 0.;
                for (i, height) in heights.iter().enumerate() {
                    let shows = top < scrolled + list && top + height > scrolled;
                    assert!(!shows || drawn.contains(&i), "card {i} at {scrolled} of {drawn:?}");
                    top += height;
                }
                assert!(drawn.len() <= 6, "{drawn:?}");
                scrolled += 5.;
            }
        }
        assert_eq!(in_sight(&heights, 5000., window), 6..10, "scrolled past the end of a list that got shorter");
        assert_eq!(in_sight(&heights[..2], 0., window), 0..2);
        assert_eq!(in_sight(&[], 0., window), 0..0);
    }
}
