use crate::app::Dirigent;
use crate::icons::icon;
use anyhow::{Context as _, Result, bail};
use gpui::{
    Animation, AnimationExt, AnyElement, AnyView, App, Context, Div, ElementId, FontWeight, Hsla, Pixels, Render, Rgba, SharedString,
    Stateful, Svg, Window, WindowBackgroundAppearance, div, prelude::*, pulsating_between, px, rgba,
};
use std::path::PathBuf;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

pub const DEFAULT: &str = "vir-dark";
const DEFAULT_TOML: &str = include_str!("../assets/themes/vir-dark.toml");

pub const BUILTIN: &[(&str, &str)] = &[
    (DEFAULT, DEFAULT_TOML),
    #[cfg(target_os = "linux")]
    ("vir-dark-transparent", include_str!("../assets/themes/vir-dark-transparent.toml")),
    ("vir-soft-dark", include_str!("../assets/themes/vir-soft-dark.toml")),
    ("midnight", include_str!("../assets/themes/midnight.toml")),
    ("carbon", include_str!("../assets/themes/carbon.toml")),
    ("gruvbox-dark-hard", include_str!("../assets/themes/gruvbox-dark-hard.toml")),
    ("tokyo-night", include_str!("../assets/themes/tokyo-night.toml")),
    ("kanagawa", include_str!("../assets/themes/kanagawa.toml")),
    ("dirigent-light", include_str!("../assets/themes/dirigent-light.toml")),
    ("gruvbox-light", include_str!("../assets/themes/gruvbox-light.toml")),
    ("rose-pine-dawn", include_str!("../assets/themes/rose-pine-dawn.toml")),
];

const LINUX_ONLY: &[&str] = &["vir-dark-transparent"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Theme {
    #[serde(with = "hex")]
    pub canvas: u32,
    #[serde(with = "hex")]
    pub panel: u32,
    #[serde(with = "hex")]
    pub raised: u32,
    #[serde(with = "hex")]
    pub hover: u32,
    #[serde(with = "hex")]
    pub popup: u32,
    #[serde(with = "hex")]
    pub line: u32,
    #[serde(with = "hex")]
    pub line_soft: u32,
    #[serde(with = "hex")]
    pub pattern: u32,
    #[serde(with = "hex")]
    pub fg: u32,
    #[serde(with = "hex")]
    pub fg_1: u32,
    #[serde(with = "hex")]
    pub fg_2: u32,
    #[serde(with = "hex")]
    pub accent: u32,
    #[serde(with = "hex")]
    pub accent_active: u32,
    #[serde(with = "hex")]
    pub accent_line: u32,
    #[serde(with = "hex")]
    pub accent_ink: u32,
    #[serde(with = "hex")]
    pub selection: u32,
    #[serde(with = "hex")]
    pub bubble: u32,
    #[serde(with = "hex")]
    pub glow: u32,
    #[serde(with = "hex")]
    pub danger: u32,
    #[serde(with = "hex")]
    pub danger_active: u32,
    #[serde(with = "hex")]
    pub danger_ink: u32,
    #[serde(with = "hex")]
    pub working: u32,
    #[serde(with = "hex")]
    pub done: u32,
    #[serde(with = "hex")]
    pub error: u32,
    #[serde(with = "hex")]
    pub warn: u32,
}

mod hex {
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
        let s = String::deserialize(d)?;
        let digits = s.strip_prefix('#').unwrap_or(&s);
        let value = u32::from_str_radix(digits, 16).map_err(|_| serde::de::Error::custom(format!("`{s}`: not a hex colour")))?;
        match digits.len() {
            6 => Ok(value << 8 | 0xff),
            8 => Ok(value),
            _ => Err(serde::de::Error::custom(format!("`{s}`: expected #rrggbb or #rrggbbaa"))),
        }
    }
}

pub fn alpha(color: u32, alpha: u32) -> u32 {
    (color & !0xff) | (alpha & 0xff)
}

pub fn background(theme: &Theme) -> WindowBackgroundAppearance {
    if theme.canvas & 0xff < 0xff { WindowBackgroundAppearance::Blurred } else { WindowBackgroundAppearance::Opaque }
}

static THEME: RwLock<Option<Theme>> = RwLock::new(None);

pub fn t() -> Theme {
    match *THEME.read().unwrap() {
        Some(t) => t,
        None => parse(DEFAULT_TOML).expect("default theme parses"),
    }
}

pub fn set(theme: Theme) {
    *THEME.write().unwrap() = Some(theme);
}

pub fn parse(text: &str) -> Result<Theme> {
    Ok(toml::from_str(text)?)
}

pub fn dir() -> PathBuf {
    crate::config::dir().join("theme")
}

pub const EXAMPLE: &str = "default.example";

pub fn write_example() -> Result<()> {
    let dir = dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{EXAMPLE}.toml"));
    let text = format!("# Reference copy of the built-in default theme, rewritten on every start: edit a copy.\n{DEFAULT_TOML}");
    std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))
}

pub fn available() -> Vec<String> {
    let mut names: Vec<String> = BUILTIN.iter().map(|(n, _)| (*n).to_owned()).collect();
    if let Ok(entries) = std::fs::read_dir(dir()) {
        let mut user: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                let stem = path.file_stem()?.to_str()?.to_owned();
                (path.extension()?.to_str()? == "toml" && stem != EXAMPLE && !names.contains(&stem)).then_some(stem)
            })
            .collect();
        user.sort();
        names.extend(user);
    }
    names
}

pub fn load(name: &str) -> Result<Theme> {
    let path = dir().join(format!("{name}.toml"));
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).with_context(|| format!("theme {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match BUILTIN.iter().find(|(n, _)| *n == name) {
            Some((_, text)) => parse(text),
            None if LINUX_ONLY.contains(&name) => parse(DEFAULT_TOML),
            None => bail!("no theme named `{name}` (built-in or in {})", dir().display()),
        },
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

pub const DESIGN_SIZE: f32 = 13.;

static ZOOM: AtomicU32 = AtomicU32::new(1f32.to_bits());

pub fn set_text_size(size: f32) -> bool {
    let zoom = (size / DESIGN_SIZE).to_bits();
    ZOOM.swap(zoom, Ordering::Relaxed) != zoom
}

pub fn zoom() -> f32 {
    f32::from_bits(ZOOM.load(Ordering::Relaxed))
}

static COMPACT: AtomicBool = AtomicBool::new(false);
const COMPACT_BELOW: f32 = 620.;

/// Whether the window is too narrow for the sidebar, the pane and the side panel beside each
/// other: it shows one of them at a time.
pub fn compact() -> bool {
    COMPACT.load(Ordering::Relaxed)
}

pub fn set_compact(window_width: f32) {
    COMPACT.store(window_width < COMPACT_BELOW, Ordering::Relaxed);
}

pub fn u(n: f32) -> Pixels {
    px(n * zoom())
}

pub mod text {
    use super::{DESIGN_SIZE, u};
    use gpui::Pixels;

    pub fn xs() -> Pixels {
        u(11.)
    }

    pub fn sm() -> Pixels {
        u(12.)
    }

    pub fn base() -> Pixels {
        u(DESIGN_SIZE)
    }

    pub fn lg() -> Pixels {
        u(14.)
    }
}

pub const GUTTER: f32 = 8.;

/// A finger has no hover and no right button: what a hover reveals always shows (`revealed`) or
/// is in a long press's menu.
pub const TOUCH: bool = cfg!(target_os = "android");

pub fn revealed<E: InteractiveElement + Styled>(el: E, group: &'static str, on: bool) -> E {
    if on || TOUCH { el } else { el.opacity(0.).group_hover(group, |d| d.opacity(1.)) }
}

pub const COLUMN: f32 = 720.;

pub const COMPOSER: f32 = 760.;

#[derive(Clone)]
pub struct Fonts {
    pub ui: SharedString,
    pub prose: SharedString,
    pub mono: SharedString,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Status {
    Working,
    Waiting,
    Asking,
    Done,
    Snoozed,
    Archived,
}

impl Status {
    pub const GLYPH_W: f32 = 16.;

    pub fn finished(self) -> bool {
        matches!(self, Status::Asking | Status::Done | Status::Snoozed)
    }

    pub fn busy(self) -> bool {
        matches!(self, Status::Working | Status::Waiting)
    }

    pub fn glyph(self) -> AnyElement {
        let t = t();
        match self {
            Status::Working => div().size(u(Self::GLYPH_W)).flex().items_center().justify_center().child(dot(t.working)).into_any_element(),
            Status::Waiting => icon("hourglass", t.working).into_any_element(),
            Status::Asking => icon("circle-help", t.warn).into_any_element(),
            Status::Done => icon("circle-check", t.done).into_any_element(),
            Status::Snoozed => icon("moon", t.warn).into_any_element(),
            Status::Archived => icon("archive", t.fg_2).into_any_element(),
        }
    }
}

/// Frames a second for an animation that only says something is going on (a working line's
/// sweep, a title being written).
pub const AMBIENT_FPS: f32 = 20.;

pub fn pin_mark() -> Svg {
    icon("pin", t().warn).size(u(12.))
}

pub fn title_text(id: impl Into<ElementId>, title: impl Into<SharedString>, generating: bool) -> AnyElement {
    let text = div().min_w_0().truncate().child(title.into());
    if !generating {
        return text.into_any_element();
    }
    let pulse = Animation::new(Duration::from_millis(1600)).repeat().with_easing(pulsating_between(0.3, 1.)).with_max_fps(AMBIENT_FPS);
    text.with_animation(id, pulse, |d, v| d.opacity(v)).into_any_element()
}

pub fn mix(a: u32, b: u32, k: f32) -> Hsla {
    let (a, b) = (rgba(a), rgba(b));
    let l = |x: f32, y: f32| x + (y - x) * k;
    Rgba { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b), a: l(a.a, b.a) }.into()
}

pub fn stack() -> Div {
    div().w_full().flex().flex_col()
}

pub fn dot(color: u32) -> Div {
    div().size(u(7.)).rounded_full().bg(rgba(color)).flex_shrink_0()
}

pub fn icon_button(
    id: impl Into<ElementId>,
    name: &'static str,
    cx: &Context<Dirigent>,
    on_click: impl Fn(&mut Dirigent, &mut Context<Dirigent>) + 'static,
) -> Stateful<Div> {
    tinted_icon_button(id, name, t().fg_1, cx, on_click)
}

pub const ICON_BUTTON: f32 = 26.;

pub fn tinted_icon_button(
    id: impl Into<ElementId>,
    name: &'static str,
    color: u32,
    cx: &Context<Dirigent>,
    on_click: impl Fn(&mut Dirigent, &mut Context<Dirigent>) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .size(u(ICON_BUTTON))
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .cursor_pointer()
        .hover(|d| d.bg(rgba(t().hover)))
        .on_click(cx.listener(move |this, _, _, cx| on_click(this, cx)))
        .child(icon(name, color))
}

pub fn button(id: impl Into<SharedString>, name: &'static str, label: impl Into<SharedString>) -> Stateful<Div> {
    let t = t();
    div()
        .id(ElementId::Name(id.into()))
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .h(u(26.))
        .px_2()
        .rounded_md()
        .cursor_pointer()
        .bg(rgba(t.raised))
        .border_1()
        .border_color(rgba(t.line))
        .text_color(rgba(t.fg))
        .font_weight(FontWeight::MEDIUM)
        .hover(move |d| d.bg(rgba(t.hover)))
        .child(icon(name, t.fg_1))
        .child(label.into())
}

pub fn chip(id: impl Into<SharedString>, label: impl Into<SharedString>, dim: bool, open: bool) -> Stateful<Div> {
    let t = t();
    chip_in(id, label, if dim { t.fg_2 } else { t.fg_1 }, t.fg_2, open)
}

pub fn chip_in(id: impl Into<SharedString>, label: impl Into<SharedString>, color: u32, chevron: u32, open: bool) -> Stateful<Div> {
    let t = t();
    let hover_color = if color == t.fg_1 || color == t.fg_2 { t.fg } else { color };
    div()
        .id(ElementId::Name(id.into()))
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .min_w_0()
        .h(u(24.))
        .px_1p5()
        .rounded_md()
        .cursor_pointer()
        .text_color(rgba(color))
        .when(open, |d| d.bg(rgba(t.hover)).text_color(rgba(hover_color)))
        .hover(move |d| d.bg(rgba(t.hover)).text_color(rgba(hover_color)))
        .child(div().min_w_0().truncate().child(label.into()))
        .child(icon("chevron-down", chevron).size(u(12.)).flex_shrink_0())
}

pub fn tooltip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |_, cx| cx.new(|_| Tooltip(text.clone())).into()
}

struct Tooltip(SharedString);

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let t = t();
        div()
            .px_2()
            .py_1()
            .max_w(u(320.))
            .rounded_md()
            .bg(rgba(t.popup))
            .border_1()
            .border_color(rgba(t.line))
            .shadow_md()
            .text_size(text::sm())
            .text_color(rgba(t.fg))
            .child(self.0.clone())
    }
}

pub fn labeled_chip(
    id: impl Into<SharedString>,
    prefix: &'static str,
    value: impl Into<SharedString>,
    dim: bool,
    open: bool,
) -> Stateful<Div> {
    let t = t();
    div()
        .id(ElementId::Name(id.into()))
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .h(u(26.))
        .pl_2p5()
        .pr_2()
        .rounded_md()
        .cursor_pointer()
        .bg(rgba(t.raised))
        .border_1()
        .border_color(rgba(t.line))
        .text_size(text::sm())
        .when(open, |d| d.bg(rgba(t.hover)))
        .hover(move |d| d.bg(rgba(t.hover)))
        .child(div().text_color(rgba(t.fg_1)).child(prefix))
        .child(div().text_color(rgba(if dim { t.fg_2 } else { t.fg })).font_weight(FontWeight::MEDIUM).child(value.into()))
        .child(icon("chevron-down", t.fg_2).size(u(12.)).ml_0p5())
}

pub fn empty(title: &'static str, hint: impl Into<SharedString>) -> Div {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_1()
        .child(div().text_color(rgba(t().fg_1)).child(title))
        .child(div().text_size(text::sm()).text_color(rgba(t().fg_2)).child(hint.into()))
}

pub fn rel_time(age_ms: i64) -> String {
    let s = age_ms.max(0) / 1000;
    match s {
        0..60 => "now".into(),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

pub fn kilo(n: u64) -> String {
    let (v, suffix) = if n >= 1_000_000_000 {
        (n as f64 / 1e9, "B")
    } else if n >= 1_000_000 {
        (n as f64 / 1e6, "M")
    } else if n >= 1000 {
        (n as f64 / 1e3, "k")
    } else {
        return n.to_string();
    };
    let s = if v < 9.95 { format!("{v:.1}") } else { format!("{}", v.round()) };
    format!("{}{suffix}", s.strip_suffix(".0").unwrap_or(&s))
}

pub fn dollars(v: f64) -> String {
    if v > 0. && v < 0.01 { format!("${v:.3}") } else { format!("${v:.2}") }
}

pub fn short_model(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_themes_parse() {
        for (name, text) in BUILTIN {
            parse(text).unwrap_or_else(|e| panic!("{name}: {e:#}"));
        }
        assert_eq!(parse(DEFAULT_TOML).unwrap().canvas, 0x060709ff);
        assert_eq!(parse(DEFAULT_TOML).unwrap().pattern, 0x2c32424d);
        let transparent = parse(include_str!("../assets/themes/vir-dark-transparent.toml")).unwrap();
        assert_eq!(transparent.canvas, 0x000000f2);
        assert_eq!(background(&parse(DEFAULT_TOML).unwrap()), WindowBackgroundAppearance::Opaque);
        assert_eq!(background(&transparent), WindowBackgroundAppearance::Blurred);
        assert_eq!(alpha(0x11223344, 0x80), 0x11223380);
        assert!(parse("canvas = \"#123\"").is_err());
    }

    #[test]
    fn compact_numbers() {
        assert_eq!(kilo(812), "812");
        assert_eq!(kilo(9_540), "9.5k");
        assert_eq!(kilo(138_400), "138k");
        assert_eq!(kilo(1_000_000), "1M");
        assert_eq!(kilo(1_240_000), "1.2M");
        assert_eq!(kilo(2_140_000_000), "2.1B");
        assert_eq!(dollars(24.664), "$24.66");
        assert_eq!(dollars(0.004), "$0.004");
        assert_eq!(dollars(0.), "$0.00");
    }
}
