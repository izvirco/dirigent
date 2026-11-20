use crate::app::Dirigent;
use gpui::{AnyElement, AppContext, Context, Empty, Entity, IntoElement, Render, StyleRefinement, Styled, WeakEntity, Window};

/// A part of the window that gpui draws again only when it changed. A scroll, a hover or an
/// animation changes the part it happens in, and gpui notifies that part's view alone: the
/// other parts keep the frame they have, and are neither rendered nor laid out nor painted.
///
/// Every part renders from the one `Dirigent`, which cannot tell what a change of its state
/// shows in: `cx.notify()` on it draws all parts again. The few changes that come many times
/// a second and are known to stay in one part name it instead (`Dirigent::redraw`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Sidebar,
    /// What the sidebar selects: a thread without its side panel, a draft, a list.
    Pane,
    /// The open thread's side panel.
    Panel,
    /// The performance overlay.
    Perf,
}

pub struct Island {
    app: WeakEntity<Dirigent>,
    part: Part,
}

impl Render for Island {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let part = self.part;
        self.app.update(cx, |app, cx| app.render_part(part, window, cx)).unwrap_or_else(|_| Empty.into_any_element())
    }
}

pub struct Islands {
    sidebar: Entity<Island>,
    pane: Entity<Island>,
    panel: Entity<Island>,
    perf: Entity<Island>,
}

impl Islands {
    pub fn new(cx: &mut Context<Dirigent>) -> Self {
        let app = cx.weak_entity();
        let mut island = |part| cx.new(|_| Island { app: app.clone(), part });
        let islands =
            Self { sidebar: island(Part::Sidebar), pane: island(Part::Pane), panel: island(Part::Panel), perf: island(Part::Perf) };
        cx.observe_self(|this, cx| {
            for part in [Part::Sidebar, Part::Pane, Part::Panel, Part::Perf] {
                this.redraw(part, cx);
            }
        })
        .detach();
        islands
    }

    fn of(&self, part: Part) -> &Entity<Island> {
        match part {
            Part::Sidebar => &self.sidebar,
            Part::Pane => &self.pane,
            Part::Panel => &self.panel,
            Part::Perf => &self.perf,
        }
    }

    /// The element of `part`, filling its parent. `kept` is whether gpui may show the frame
    /// it has of it.
    pub fn element(&self, part: Part, kept: bool) -> AnyElement {
        let view = self.of(part).clone();
        if kept { view.cached(StyleRefinement::default().size_full()).into_any_element() } else { view.into_any_element() }
    }

    /// The id of `part`'s view, to notify it without a `Dirigent` at hand.
    pub fn id(&self, part: Part) -> gpui::EntityId {
        self.of(part).entity_id()
    }

    pub fn redraw(&self, part: Part, cx: &mut Context<Dirigent>) {
        self.of(part).update(cx, |_, cx| cx.notify());
    }
}
