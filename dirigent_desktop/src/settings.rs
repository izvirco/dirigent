use crate::ambient::{Pattern, Reach};
use crate::app::{Dirigent, Menu};
use crate::hosts_tab;
use crate::icons::icon;
use crate::input::{self, TextInput};
use crate::lists::scroll;
use crate::menu::{self, Side};
use crate::modal;
use crate::theme::{self, dollars, kilo, text, u};
use crate::thread::duration;
use crate::{config, hosts};
use gpui::{AnyElement, Context, Div, Entity, FontWeight, SharedString, Stateful, div, prelude::*, rgba};
use std::path::Path;
use std::time::Instant;

const NAV_W: f32 = 180.;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    General,
    Notifications,
    Proxy,
    Titles,
    Agent,
    Mcp,
    Hosts,
    Forge,
}

impl Tab {
    const ALL: [Tab; 8] = [Tab::General, Tab::Notifications, Tab::Proxy, Tab::Titles, Tab::Agent, Tab::Mcp, Tab::Hosts, Tab::Forge];

    fn label(self) -> &'static str {
        match self {
            Tab::General => "General",
            Tab::Notifications => "Notifications",
            Tab::Proxy => "Proxy",
            Tab::Titles => "Thread titles",
            Tab::Agent => "Agent",
            Tab::Mcp => "MCP servers",
            Tab::Hosts => "Hosts",
            Tab::Forge => "Forge providers",
        }
    }
}

const COMMON_EFFORTS: [&str; 3] = ["low", "medium", "high"];

const SAMPLE: &str = "The websocket client in net.rs reconnects with a fixed 1s delay, which hammers the service when a host is \
down for a while. Switch it to exponential backoff starting at 1s and capped at 30s, reset the delay once a connection \
succeeds, and make sure the status shown in the sidebar still flips to connecting on every attempt. Add a unit test for \
the backoff schedule.";

#[derive(Clone)]
pub struct TitleResult {
    pub title: String,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cost: f64,
    pub duration_ms: i64,
}

#[derive(Clone)]
pub struct State {
    pub tab: Tab,
    pub font_ui: Entity<TextInput>,
    pub font_prose: Entity<TextInput>,
    pub font_code: Entity<TextInput>,
    pub prompt: Entity<TextInput>,
    pub sample: Entity<TextInput>,
    pub snooze_timer: Entity<TextInput>,
    pub testing: bool,
    pub test_request: Option<(u64, Instant)>,
    pub test_result: Option<Result<TitleResult, String>>,
    pub missing_fonts: Vec<String>,
}

impl State {
    pub fn new(cx: &mut Context<Dirigent>) -> Self {
        let field = |cx: &mut Context<Dirigent>, placeholder: &str, single: bool| cx.new(|cx| TextInput::new(cx, placeholder, single));
        Self {
            tab: Tab::default(),
            font_ui: field(cx, "Font family", true),
            font_prose: field(cx, "Font family", true),
            font_code: field(cx, "Font family", true),
            prompt: field(cx, "System prompt for the title model", false),
            sample: field(cx, "A first message to name", false),
            snooze_timer: field(cx, crate::snooze::EXAMPLES, true),
            testing: false,
            test_request: None,
            test_result: None,
            missing_fonts: vec![],
        }
    }

    pub fn fill(&self, config: &config::Config, window: &gpui::Window, cx: &mut gpui::App) {
        for (input, text) in [
            (&self.font_ui, &config.fonts.ui),
            (&self.font_prose, &config.fonts.prose),
            (&self.font_code, &config.fonts.code),
            (&self.prompt, &config.title.prompt),
        ] {
            input.update(cx, |input, cx| {
                if input.text() != text {
                    input.set_text(text, window, cx);
                }
            });
        }
        self.sample.update(cx, |input, cx| {
            if input.text().is_empty() {
                input.set_text(SAMPLE, window, cx);
            }
        });
    }
}

pub fn render(this: &Dirigent, cx: &mut Context<Dirigent>) -> AnyElement {
    let t = theme::t();
    let open = this.settings.tab;
    let tabs = Tab::ALL.into_iter().filter(|tab| *tab != Tab::Notifications || crate::notifications::SUPPORTED);
    let tabs: Vec<_> = tabs.map(|tab| nav_item(tab, tab == open, cx).flex_shrink_0()).collect();
    let nav = div().id("settings-nav").flex_shrink_0().flex().gap_0p5().p_2().border_color(rgba(t.line_soft));
    let nav = if theme::compact() {
        nav.flex_row().overflow_x_scroll().border_b_1().children(tabs)
    } else {
        nav.w(u(NAV_W))
            .flex_col()
            .rounded_l_lg()
            .bg(rgba(t.canvas))
            .border_r_1()
            .child(div().h(u(32.)).px_2().flex().items_center().font_weight(FontWeight::MEDIUM).child("Settings"))
            .children(tabs)
    };
    let declared = config::declared();
    let in_config = |sections: Vec<Div>| kept_in(&config::path(), declared, sections);
    let sections = match open {
        Tab::General => in_config([appearance(this, cx), crate::snooze::settings(this, cx)].map(|s| locked(declared, s)).into()),
        Tab::Notifications => in_config(vec![locked(declared, crate::notifications::render(this, cx))]),
        Tab::Proxy => crate::proxy::render(this, cx),
        Tab::Titles => in_config(vec![titles(this, declared, cx)]),
        Tab::Agent => in_config([tools(this, cx), compaction(this, cx), message_threads(this, cx)].map(|s| locked(declared, s)).into()),
        Tab::Mcp => crate::mcp::render(this, cx),
        Tab::Hosts => hosts_tab::render(this, cx),
        Tab::Forge => crate::account::render(this, cx),
    };
    let column = theme::stack().gap_8().px(u(if theme::compact() { 16. } else { 32. })).py_6().children(sections);
    let body = div()
        .flex()
        .map(|d| if theme::compact() { d.flex_col() } else { d.flex_row() })
        .child(nav)
        .child(div().flex_1().min_w_0().flex().flex_col().child(scroll("settings", column)));
    modal::frame(modal::large(body), this, cx)
}

fn nav_item(tab: Tab, on: bool, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let t = theme::t();
    div()
        .id(SharedString::from(format!("settings-tab/{}", tab.label())))
        .h(u(28.))
        .px_2()
        .flex()
        .items_center()
        .rounded_md()
        .cursor_pointer()
        .text_color(rgba(if on { t.fg } else { t.fg_1 }))
        .when(on, |d| d.bg(rgba(t.hover)))
        .hover(|d| d.bg(rgba(t.hover)).text_color(rgba(t.fg)))
        .on_click(cx.listener(move |this, _, _, cx| this.set_settings_tab(tab, cx)))
        .child(tab.label())
}

pub fn section(title: &'static str, body: impl IntoElement) -> Div {
    theme::stack().gap_2().child(div().font_weight(FontWeight::MEDIUM).text_color(rgba(theme::t().fg)).child(title)).child(body)
}

pub fn saved_to(path: &Path) -> Div {
    footnote(format!("Saved to {}", path.display()))
}

fn read_from(path: &Path) -> Div {
    let under_home = std::env::home_dir().and_then(|home| Some(Path::new("~").join(path.strip_prefix(home).ok()?)));
    footnote(format!("Read from {}", under_home.as_deref().unwrap_or(path).display()))
}

fn footnote(text: String) -> Div {
    div().text_size(text::sm()).text_color(rgba(theme::t().fg_2)).child(text)
}

pub fn kept_in(path: &Path, declared: bool, mut sections: Vec<Div>) -> Vec<Div> {
    if declared {
        sections.insert(0, declared_note());
        sections.push(read_from(path));
    } else {
        sections.push(saved_to(path));
    }
    sections
}

pub fn declared_note() -> Div {
    let t = theme::t();
    div().flex().flex_row().items_center().gap_2().text_color(rgba(t.fg)).child(icon("lock", t.warn)).child("Set by your nix config")
}

pub fn locked(declared: bool, controls: Div) -> Div {
    controls.when(declared, |d| d.relative().opacity(0.7).child(div().absolute().inset_0().block_mouse_except_scroll()))
}

pub fn row(label: &'static str, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_3()
        .min_h(u(28.))
        .py_2()
        .child(div().min_w(u(130.)).flex_shrink_0().text_color(rgba(theme::t().fg_1)).child(label))
        .child(div().flex_1().min_w_0().flex().flex_row().items_center().justify_end().child(control))
}

fn sub_row(label: &'static str, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_3()
        .min_h(u(28.))
        .pb_2()
        .child(div().flex_1().min_w_0().text_size(text::sm()).text_color(rgba(theme::t().fg_2)).child(label))
        .child(control)
}

/// The name that starts a row, `width` wide. A compact window has no room for what is between
/// it and the row's end, so there it takes that room.
pub fn name_cell(name: String, width: f32) -> Div {
    let cell = if theme::compact() { div().flex_1().min_w_0() } else { div().w(u(width)).flex_shrink_0() };
    cell.truncate().font_weight(FontWeight::MEDIUM).child(name)
}

fn boxed(input: Entity<TextInput>) -> Div {
    let t = theme::t();
    div().w_full().px_3().rounded_md().bg(rgba(t.raised)).border_1().border_color(rgba(t.line)).text_size(text::sm()).child(input)
}

pub fn field(input: Entity<TextInput>) -> Div {
    boxed(input).h(u(26.)).flex().flex_row().items_center()
}

fn text_area(input: Entity<TextInput>) -> Div {
    boxed(input).py_1p5()
}

fn font_field(s: &State, input: &Entity<TextInput>, family: &str) -> Div {
    let missing = s.missing_fonts.iter().any(|m| m == family);
    field(input.clone()).gap_2().when(missing, |d| d.child(icon("triangle-alert", theme::t().warn)))
}

fn appearance(this: &Dirigent, cx: &mut Context<Dirigent>) -> Div {
    let theme_open = this.menu == Some(Menu::Theme);
    let theme_menu = theme_open.then(|| {
        let items = theme::available()
            .into_iter()
            .map(|name| {
                let selected = name == this.config.theme;
                let pick = name.clone();
                menu::item(format!("theme/{name}"), name, "", selected, move |this, cx| this.set_theme(pick.clone(), cx), cx)
            })
            .collect();
        menu::popup(Side::BelowRight { trigger_h: 26. }, items, cx)
    });
    let theme_chip = theme::labeled_chip("theme-chip", "Theme", this.config.theme.clone(), false, theme_open)
        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::Theme, cx)))
        .children(theme_menu);
    let s = &this.settings;
    let f = &this.config.fonts;
    let bg = this.config.background;
    section(
        "Appearance",
        theme::stack()
            .child(row("Theme", theme_chip))
            .child(row("Background", background_chip(this, cx)))
            .when(bg.pattern != Pattern::Off, |d| {
                let on = bg.reach == Reach::Full;
                d.child(row("In main pane", switch("bg-reach", on, cx, |this, cx| this.toggle_background_reach(cx))))
            })
            .child(row("Text size", text_size(f.size(), cx)))
            .child(row("UI font", font_field(s, &s.font_ui, &f.ui)))
            .child(row("Prose font", font_field(s, &s.font_prose, &f.prose)))
            .child(row("Code font", font_field(s, &s.font_code, &f.code))),
    )
}

fn background_chip(this: &Dirigent, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let open = this.menu == Some(Menu::Background);
    let current = this.config.background.pattern;
    let menu = open.then(|| {
        let items = Pattern::ALL
            .into_iter()
            .map(|p| menu::item(format!("bg/{}", p.name()), p.name(), "", p == current, move |this, cx| this.set_background(p, cx), cx))
            .collect();
        menu::popup(Side::BelowRight { trigger_h: 26. }, items, cx)
    });
    theme::labeled_chip("bg-chip", "Pattern", current.name(), current == Pattern::Off, open)
        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::Background, cx)))
        .children(menu)
}

pub fn text_size(size: f32, cx: &mut Context<Dirigent>) -> Div {
    let step = |id: &'static str, icon: &'static str, delta: f32, tip: String, cx: &mut Context<Dirigent>| {
        theme::icon_button(id, icon, cx, move |this, cx| this.step_text_size(delta, cx)).tooltip(theme::tooltip(tip))
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .child(step("text-smaller", "minus", -1., format!("Smaller ({} -)", input::MOD), cx))
        .child(div().w(u(32.)).text_center().child(format!("{size}")))
        .child(step("text-bigger", "plus", 1., format!("Bigger ({} =)", input::MOD), cx))
}

fn titles(this: &Dirigent, declared: bool, cx: &mut Context<Dirigent>) -> Div {
    let t = theme::t();
    let s = &this.settings;
    let models = this.default_host().map(|h| h.models.clone()).unwrap_or_default();

    let model_open = this.menu == Some(Menu::TitleModel);
    let model_menu = model_open.then(|| {
        let mut items: Vec<AnyElement> = models
            .iter()
            .map(|m| {
                let key = m.id.clone();
                let selected = key == this.config.title.model;
                let pick = key.clone();
                menu::item(format!("tm/{key}"), key, m.name.clone(), selected, move |this, cx| this.set_title_model(pick.clone(), cx), cx)
            })
            .collect();
        if items.is_empty() {
            let host = this.default_host().map_or(hosts::LOCAL, |h| h.name.as_str());
            let name = this.host_name(host);
            items.push(menu::header(if this.connected(host) {
                format!("No models: set up the proxy of {name} first (Proxy)")
            } else {
                format!("No models yet: {name} is still connecting")
            }));
        }
        menu::popup(Side::BelowRight { trigger_h: 26. }, items, cx)
    });
    let model_chip =
        theme::labeled_chip("title-model", "Model", theme::short_model(&this.config.title.model).to_owned(), false, model_open)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::TitleModel, cx)))
            .children(model_menu);

    let effort_open = this.menu == Some(Menu::TitleEffort);
    let effort_menu = effort_open.then(|| {
        let levels = models
            .iter()
            .find(|m| m.id == this.config.title.model)
            .map(|m| m.efforts.clone())
            .unwrap_or_else(|| COMMON_EFFORTS.map(String::from).to_vec());
        let items = levels
            .into_iter()
            .map(|l| {
                let selected = l == this.config.title.reasoning;
                let pick = l.clone();
                menu::item(format!("te/{l}"), l, "", selected, move |this, cx| this.set_title_reasoning(pick.clone(), cx), cx)
            })
            .collect();
        menu::popup(Side::BelowRight { trigger_h: 26. }, items, cx)
    });
    let effort_chip = theme::labeled_chip("title-effort", "Reasoning", this.config.title.reasoning.clone(), false, effort_open)
        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::TitleEffort, cx)))
        .children(effort_menu);

    let test_button = theme::button("title-test", "play", if s.testing { "Close test" } else { "Test" })
        .on_click(cx.listener(|this, _, _, cx| this.toggle_title_test(cx)));

    let test = s.testing.then(|| {
        let running = s.test_request.is_some();
        let run = div()
            .id("title-run")
            .h(u(26.))
            .px_3()
            .flex()
            .items_center()
            .rounded_md()
            .cursor_pointer()
            .bg(rgba(if running { t.hover } else { t.accent }))
            .text_color(rgba(t.fg))
            .font_weight(FontWeight::MEDIUM)
            .hover(move |d| d.bg(rgba(t.accent_active)))
            .on_click(cx.listener(|this, _, _, cx| this.run_title_test(cx)))
            .child(if running { "Naming…" } else { "Name it" });
        theme::stack()
            .gap_2()
            .pt_2()
            .child(text_area(s.sample.clone()))
            .child(div().flex().flex_row().items_center().gap_2().child(run).children(test_result(s)))
    });

    let fields = theme::stack()
        .child(row("Model", model_chip))
        .child(row("Reasoning", effort_chip))
        .child(theme::stack().gap_1().py_2().child(div().text_color(rgba(t.fg_1)).child("Prompt")).child(text_area(s.prompt.clone())));
    section(
        "Thread titles",
        theme::stack().child(locked(declared, fields)).child(div().flex().flex_row().pt_2().child(test_button)).children(test),
    )
}

// MUST KILL: extract: test_result's own sub-cent cost format → theme::dollars (or a precision argument to it)
fn test_result(s: &State) -> Option<Div> {
    let t = theme::t();
    let result = s.test_result.as_ref()?;
    Some(match result {
        Ok(r) => div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(div().truncate().font_weight(FontWeight::MEDIUM).child(SharedString::from(format!("“{}”", r.title))))
            .child(div().truncate().text_size(text::xs()).text_color(rgba(t.fg_2)).child(format!(
                "{} · {} in · {} out · {} · {}",
                theme::short_model(&r.model),
                kilo(r.input),
                kilo(r.output),
                if r.cost < 0.01 { format!("${:.4}", r.cost) } else { dollars(r.cost) },
                duration(r.duration_ms)
            ))),
        Err(e) => div().flex_1().min_w_0().text_size(text::sm()).text_color(rgba(t.error)).child(e.clone()),
    })
}

pub(crate) fn switch(
    id: impl Into<gpui::ElementId>,
    on: bool,
    cx: &mut Context<Dirigent>,
    toggle: impl Fn(&mut Dirigent, &mut Context<Dirigent>) + 'static,
) -> gpui::Stateful<Div> {
    let t = theme::t();
    div()
        .id(id)
        .w(u(34.))
        .h(u(18.))
        .rounded_full()
        .cursor_pointer()
        .bg(rgba(if on { t.accent_line } else { t.line }))
        .p(u(2.))
        .flex()
        .when(on, |d| d.justify_end())
        .on_click(cx.listener(move |this, _, _, cx| toggle(this, cx)))
        .child(div().size(u(14.)).rounded_full().bg(rgba(t.fg)))
}

fn tools(this: &Dirigent, cx: &mut Context<Dirigent>) -> Div {
    let c = &this.config.tools;
    let bash_background = switch("tool-bash-background", c.bash_background, cx, |this, cx| this.toggle_tool("bash_background", cx));
    section(
        "Tools",
        theme::stack()
            .child(row("async_bash", switch("tool-async-bash", c.async_bash, cx, |this, cx| this.toggle_tool("async_bash", cx))))
            .when(c.async_bash, |d| d.child(sub_row("Move a bash command still running after 10 s to the background", bash_background)))
            .child(row("ask_user", switch("tool-ask-user", c.ask_user, cx, |this, cx| this.toggle_tool("ask_user", cx))))
            .child(row("dirigent", switch("tool-dirigent", c.dirigent, cx, |this, cx| this.toggle_tool("dirigent", cx))))
            .child(row("computer", switch("tool-computer", c.computer, cx, |this, cx| this.toggle_tool("computer", cx))))
            .child(row("codemode", switch("tool-codemode", c.codemode, cx, |this, cx| this.toggle_tool("codemode", cx)))),
    )
}

fn compaction(this: &Dirigent, cx: &mut Context<Dirigent>) -> Div {
    let on = this.config.compaction.server;
    let switch = switch("server-compaction", on, cx, |this, cx| this.toggle_server_compaction(cx));
    section("Compaction", row("Anthropic server side compaction", switch))
}

fn message_threads(this: &Dirigent, cx: &mut Context<Dirigent>) -> Div {
    let on = this.config.claude.message_threads;
    let switch = switch("message-threads", on, cx, |this, cx| this.toggle_message_threads(cx));
    section("Message threads", row("Send Claude only the new messages (beta)", switch))
}

pub fn text_button(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Stateful<Div> {
    let t = theme::t();
    label_button(id, label, t.raised, t.line, t.hover)
}

pub fn primary_button(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Stateful<Div> {
    let t = theme::t();
    label_button(id, label, t.accent, t.accent, t.accent_active)
}

fn label_button(id: impl Into<SharedString>, label: impl Into<SharedString>, bg: u32, border: u32, hover: u32) -> Stateful<Div> {
    div()
        .id(id.into())
        .h(u(26.))
        .px_2p5()
        .flex()
        .items_center()
        .flex_shrink_0()
        .rounded_md()
        .cursor_pointer()
        .bg(rgba(bg))
        .border_1()
        .border_color(rgba(border))
        .text_size(text::sm())
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgba(theme::t().fg))
        .hover(move |d| d.bg(rgba(hover)))
        .child(label.into())
}
