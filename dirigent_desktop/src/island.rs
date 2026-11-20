use crate::app::Dirigent;
use gpui::{AnyElement, AppContext, Context, Empty, Entity, IntoElement, Render, StyleRefinement, Styled, WeakEntity, Window};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Sidebar,
    Pane,
    Panel,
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

    pub fn element(&self, part: Part, reuse_frame: bool) -> AnyElement {
        let view = self.of(part).clone();
        if reuse_frame { view.cached(StyleRefinement::default().size_full()).into_any_element() } else { view.into_any_element() }
    }

    pub fn id(&self, part: Part) -> gpui::EntityId {
        self.of(part).entity_id()
    }

    pub fn redraw(&self, part: Part, cx: &mut Context<Dirigent>) {
        self.of(part).update(cx, |_, cx| cx.notify());
    }
}
