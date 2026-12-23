use gpui::{App, Bounds, Pixels, Point, SharedString, TransformationMatrix, Window, point, px, size};
use ratex_font::{FontId, katex_ttf_glyph_char};
use ratex_layout::{LayoutOptions, layout, to_display_list, validate_layout};
use ratex_types::color::Color;
use ratex_types::display_item::{DisplayItem, DisplayList};
use ratex_types::math_style::MathStyle;
use ratex_types::path_command::PathCommand;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write;
use std::rc::Rc;
use ttf_parser::{Face, OutlineBuilder};

pub const SPACER_FONT: &[u8] = include_bytes!("../assets/spacer.ttf");
pub const SPACER_FAMILY: SharedString = SharedString::new_static("Dirigent Spacer");

const FIRST_SPACER: u32 = 0x10F000;
const SPACER_STEPS_PER_EM: f32 = 32.;
const SPACERS: u32 = 2048;

/// KaTeX's letters are small beside those of a font for screens.
const FORMULA_EM_PER_TEXT_EM: f32 = 1.2;

const LEAST_BASELINE_DROP_EM: f32 = 0.25;
const MOST_BASELINE_DROP_EM: f32 = 0.4;

const MAX_BORDER_EM: f64 = 0.1;

const MAX_SIDE_EM: f32 = 200.;
const SHRINK_STEPS_PER_PX: f32 = 4.;

const MAX_KEPT: usize = 1024;

type Kept = HashMap<(String, bool), Option<Rc<Formula>>>;

pub struct Formula {
    tex: String,
    display: bool,
    svg_elements: String,
    width: f32,
    height: f32,
    depth: f32,
}

pub fn formula(tex: &str, display: bool) -> Option<Rc<Formula>> {
    thread_local! {
        static KEPT: RefCell<Kept> = RefCell::default();
    }
    let key = (tex.to_owned(), display);
    if let Some(kept) = KEPT.with_borrow(|kept| kept.get(&key).cloned()) {
        return kept;
    }
    let made = std::panic::catch_unwind(|| Formula::new(tex, display)).ok().flatten().map(Rc::new);
    KEPT.with_borrow_mut(|kept| {
        if kept.len() == MAX_KEPT {
            kept.clear();
        }
        kept.insert(key, made.clone());
    });
    made
}

impl Formula {
    fn new(tex: &str, display: bool) -> Option<Self> {
        let nodes = ratex_parser::parse(tex).ok()?;
        let style = if display { MathStyle::Display } else { MathStyle::Text };
        let laid_out = layout(&nodes, &LayoutOptions { style, ..Default::default() });
        validate_layout(&laid_out).ok()?;
        let list = to_display_list(&laid_out);
        let [width, height, depth] = [list.width, list.height, list.depth].map(|em| em as f32);
        let drawable = width > 0. && [width, height + depth].iter().all(|side| *side < MAX_SIDE_EM);
        drawable.then(|| Self { tex: tex.to_owned(), display, svg_elements: svg_elements(&list), width, height, depth })
    }

    pub fn is_display(&self) -> bool {
        self.display
    }

    pub fn source(&self) -> String {
        source(&self.tex, self.display)
    }

    pub fn spacer_char(&self) -> char {
        let steps = (self.width * FORMULA_EM_PER_TEXT_EM * SPACER_STEPS_PER_EM).ceil() as u32;
        char::from_u32(FIRST_SPACER + steps.min(SPACERS - 1)).expect("a private use character")
    }

    pub fn min_line_height_em(&self) -> f32 {
        // gpui puts a line's baseline below its middle by half of what the font's ascent has over its
        // descent.
        let (up, down) = (self.height * FORMULA_EM_PER_TEXT_EM, self.depth * FORMULA_EM_PER_TEXT_EM);
        2. * (up - LEAST_BASELINE_DROP_EM).max(down + MOST_BASELINE_DROP_EM)
    }

    pub fn paint(&self, baseline_start: Point<Pixels>, max_width: Pixels, font_size: Pixels, window: &mut Window, cx: &App) {
        let scale = window.scale_factor();
        let em = f32::from(font_size) * scale * FORMULA_EM_PER_TEXT_EM;
        let em_that_fits = f32::from(max_width) * scale / self.width;
        let em = if em > em_that_fits { (em_that_fits * SHRINK_STEPS_PER_PX).floor() / SHRINK_STEPS_PER_PX } else { em };
        if em <= 0. {
            return;
        }
        // Whole device pixels around the baseline, which the text's glyphs stand on too. The one
        // more on each side is for ink outside the box, as a slanted letter's.
        let [left, right, up, down] = [0., self.width, self.height, self.depth].map(|side| (side * em).ceil() + 1.);
        let (w, h) = (left + right, up + down);
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="{} {} {} {}">{}</svg>"#,
            -left / em,
            self.height - up / em,
            w / em,
            h / em,
            self.svg_elements,
        );
        let device = |x: f32| px(x / scale);
        let [x, baseline] = [baseline_start.x, baseline_start.y].map(|at| (f32::from(at) * scale).round());
        let bounds = Bounds::new(point(device(x - left), device(baseline - up)), size(device(w), device(h)));
        let name = format!("{em} {}", self.source()).into();
        let color = window.text_style().color;
        let _ = window.paint_svg(bounds, name, Some(svg.as_bytes()), TransformationMatrix::unit(), color, cx);
    }
}

pub fn source(tex: &str, display: bool) -> String {
    let mark = if display { "$$" } else { "$" };
    format!("{mark}{tex}{mark}")
}

/// What gpui keeps of an SVG is where it has ink, not the ink's color.
fn svg_elements(list: &DisplayList) -> String {
    let mut svg = String::new();
    for item in &list.items {
        match item {
            DisplayItem::GlyphPath { x, y, scale, font, char_code, .. } => glyph(&mut svg, (*x, *y), *scale, font, *char_code),
            DisplayItem::Line { x, y, width, thickness, dashed, .. } => {
                let dashes = if *dashed { format!(r#" stroke-dasharray="{}""#, thickness * 3.) } else { String::new() };
                write!(svg, r##"<path d="M{x} {y}h{width}" stroke="#000" stroke-width="{thickness}"{dashes}/>"##)
            }
            DisplayItem::Rect { x, y, width, height, color } => {
                let is_background = *color != Color::BLACK && width.min(*height) > MAX_BORDER_EM;
                let opacity = if is_background { 0.2 } else { 1. };
                write!(svg, r#"<rect x="{x}" y="{y}" width="{width}" height="{height}" opacity="{opacity}"/>"#)
            }
            DisplayItem::Path { x, y, commands, fill, .. } => {
                let paint = if *fill { "" } else { r##" fill="none" stroke="#000" stroke-width="0.04""## };
                let d: String = commands.iter().map(path_command).collect();
                write!(svg, r#"<path transform="translate({x} {y})"{paint} d="{d}"/>"#)
            }
        }
        .expect("a String takes any text");
    }
    svg
}

fn path_command(command: &PathCommand) -> String {
    match command {
        PathCommand::MoveTo { x, y } => format!("M{x} {y}"),
        PathCommand::LineTo { x, y } => format!("L{x} {y}"),
        PathCommand::QuadTo { x1, y1, x, y } => format!("Q{x1} {y1} {x} {y}"),
        PathCommand::CubicTo { x1, y1, x2, y2, x, y } => format!("C{x1} {y1} {x2} {y2} {x} {y}"),
        PathCommand::Close => "Z".to_owned(),
    }
}

fn glyph(svg: &mut String, (x, y): (f64, f64), scale: f64, font: &str, char_code: u32) -> std::fmt::Result {
    let char = FontId::parse(font).map(|font| katex_ttf_glyph_char(font, char_code));
    let ttf = ratex_katex_fonts::ttf_bytes(&format!("KaTeX_{font}.ttf"));
    let face = ttf.as_deref().and_then(|ttf| Face::parse(ttf, 0).ok());
    let found = face.as_ref().zip(char).and_then(|(face, char)| Some((face, face.glyph_index(char)?)));
    let Some((face, glyph)) = found else {
        // KaTeX's fonts have no Chinese, for one.
        return write!(svg, r#"<text x="{x}" y="{y}" font-size="{scale}" font-family="sans-serif">&#{char_code};</text>"#);
    };
    let mut outline = Outline(String::new());
    face.outline_glyph(glyph, &mut outline);
    let unit = scale / f64::from(face.units_per_em());
    write!(svg, r#"<path transform="translate({x} {y}) scale({unit} -{unit})" d="{}"/>"#, outline.0)
}

struct Outline(String);

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        let _ = write!(self.0, "M{x} {y}");
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let _ = write!(self.0, "L{x} {y}");
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let _ = write!(self.0, "Q{x1} {y1} {x} {y}");
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let _ = write!(self.0, "C{x1} {y1} {x2} {y2} {x} {y}");
    }

    fn close(&mut self) {
        self.0.push('Z');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_is_as_wide_as_its_formula() {
        let face = Face::parse(SPACER_FONT, 0).unwrap();
        for tex in ["x", r"\tau = M(q_*)\,a_{\mathrm{cmd}}", r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}"] {
            let formula = formula(tex, true).unwrap();
            let glyph = face.glyph_index(formula.spacer_char()).unwrap();
            let blank = f32::from(face.glyph_hor_advance(glyph).unwrap()) / f32::from(face.units_per_em());
            let spare = blank - formula.width * FORMULA_EM_PER_TEXT_EM;
            assert!((0. ..=1. / SPACER_STEPS_PER_EM).contains(&spare), "{tex}: {spare}");
        }
        let widest = formula(&"x+".repeat(100), false).unwrap().spacer_char();
        assert!(face.glyph_index(widest).is_some());
    }

    #[test]
    fn what_ratex_cannot_read_is_no_formula() {
        for tex in ["", r"\nope", r"\frac{1}", "x^2^3", r"\rule{1em}{10000em}", r"\hspace{10000em}x", &"{".repeat(5000)] {
            assert!(formula(tex, false).is_none(), "{tex}");
        }
    }
}
