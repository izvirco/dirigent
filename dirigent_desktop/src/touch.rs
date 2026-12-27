use crate::select::Row;
use crate::theme::{self, text, u};
use gpui::{
    Action, AnyElement, App, AvailableSpace, Bounds, Corners, Hitbox, HitboxBehavior, Pixels, Point, TouchDragEvent, TouchPhase, Window,
    canvas, div, fill, point, prelude::*, px, rgba, size,
};

#[derive(Clone, Copy)]
pub enum Edge {
    Start,
    End,
}

#[derive(Clone, Copy)]
pub struct Shown {
    pub bounds: Bounds<Pixels>,
    pub start: Option<Bounds<Pixels>>,
    pub end: Option<Bounds<Pixels>>,
}

pub type Items = Vec<(&'static str, Box<dyn Action>)>;

const KNOB: f32 = 20.;
const REACH: f32 = 16.;
const ITEM_H: f32 = 44.;
const GAP: f32 = 8.;
// Android's gesture navigation takes a swipe in from this strip at a side of the screen as Back.
// Its default width: the user can change it, and gpui doesn't report it.
const BACK_SWIPE: Pixels = px(30.);

pub fn caret(top: Point<Pixels>, line_height: Pixels, view: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    let caret = Bounds::new(top, size(px(0.), line_height));
    view.dilate(px(1.)).contains(&caret.center()).then_some(caret)
}

pub fn bounds(rows: &[Row], line_height: Pixels, view: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    let row = |r: &Row| Bounds::new(point(r.x0, r.y), size(r.x1 - r.x0, line_height)).intersect(&view);
    rows.iter().map(row).filter(|b| !b.is_empty()).reduce(|a, b| a.union(&b))
}

pub fn handles(
    shown: Shown,
    grab: impl Fn(Edge, Point<Pixels>, &mut Window, &mut App) + Clone + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let covered = window.insets().effective();
    let (min_x, max_x) = (covered.left + BACK_SWIPE, window.viewport_size().width - covered.right - BACK_SWIPE);
    let (knob, zone) = (u(KNOB), u(KNOB + REACH));
    for (edge, caret) in [(Edge::Start, shown.start), (Edge::End, shown.end)] {
        let Some(caret) = caret else { continue };
        let tip = caret.bottom_left();
        let hangs_left = match edge {
            Edge::Start => tip.x - knob >= min_x,
            Edge::End => tip.x + knob > max_x,
        };
        let grab = grab.clone();
        let handle = canvas(
            |zone, window, _| window.insert_hitbox(zone, HitboxBehavior::Normal),
            move |_, zone, window, _| {
                let round = Corners::all(knob / 2.);
                let (left, corners) = match hangs_left {
                    true => (tip.x - knob, Corners { top_right: px(0.), ..round }),
                    false => (tip.x, Corners { top_left: px(0.), ..round }),
                };
                let knob = Bounds::new(point(left, tip.y), size(knob, knob));
                window.paint_quad(fill(knob, rgba(theme::alpha(theme::t().selection, 0xff))).corner_radii(corners));
                window.on_mouse_event(move |ev: &TouchDragEvent, phase, window, cx| {
                    if phase.bubble() && ev.phase == TouchPhase::Started && zone.is_hovered(window) && !window.default_prevented() {
                        window.prevent_default();
                        grab(edge, ev.position - caret.center(), window, cx);
                    }
                });
            },
        );
        let mut handle = handle.size(zone).into_any();
        handle.layout_as_root(size(AvailableSpace::MaxContent, AvailableSpace::MaxContent), window, cx);
        window.defer_draw(handle, point(if hangs_left { tip.x - zone } else { tip.x }, tip.y), 1, None);
    }
}

pub fn menu(Shown { bounds, end, .. }: Shown, items: Items, window: &mut Window, cx: &mut App) {
    let covered = window.insets().effective().map(|edge| *edge + u(GAP));
    let mut bar = div()
        .occlude()
        .flex()
        .flex_wrap()
        .max_w(window.viewport_size().width - covered.left - covered.right)
        .rounded_lg()
        .bg(rgba(theme::t().popup))
        .border_1()
        .border_color(rgba(theme::t().line))
        .shadow_lg()
        .text_size(text::base())
        .text_color(rgba(theme::t().fg))
        .children(items.into_iter().map(|(label, action)| item(label, action)))
        .into_any();
    let bar_size = bar.layout_as_root(size(AvailableSpace::MaxContent, AvailableSpace::MaxContent), window, cx);
    let room = window.viewport_size() - bar_size;
    let (max_x, max_y) = (room.width - covered.right, room.height - covered.bottom);
    let above = bounds.top() - u(GAP) - bar_size.height;
    let below = end.map(|end| end.bottom() + u(KNOB + GAP));
    let y = [Some(above), below].into_iter().flatten().find(|y| (covered.top..=max_y).contains(y));
    let y = y.unwrap_or(bounds.center().y - bar_size.height / 2.);
    let x = (bounds.center().x - bar_size.width / 2.).min(max_x).max(covered.left);
    window.defer_draw(bar, point(x, y), 2, None);
}

fn item(label: &'static str, action: Box<dyn Action>) -> AnyElement {
    let press = canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox: Hitbox, window, _| {
            // gpui makes a mouse press of a tap, and a popup's `on_mouse_down_out` gets that in the
            // capture phase, before the menu could stop it. A claimed touch drag is never a tap.
            window.on_mouse_event(move |ev: &TouchDragEvent, phase, window, cx| match ev.phase {
                _ if !phase.bubble() || !hitbox.is_hovered(window) => {}
                TouchPhase::Started => window.prevent_default(),
                TouchPhase::Ended if hitbox.contains(&ev.position) => window.dispatch_action(action.boxed_clone(), cx),
                _ => {}
            });
        },
    );
    div().relative().h(u(ITEM_H)).px_3().flex().items_center().whitespace_nowrap().child(label).child(press.absolute().inset_0()).into_any()
}
