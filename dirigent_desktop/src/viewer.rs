use crate::app::Dirigent;
use crate::icons::icon;
use crate::theme::{self, u};
use crate::titlebar;
use gpui::{
    App, Bounds, ClickEvent, Context, Div, Entity, HitboxBehavior, MouseButton, MouseDownEvent, MouseMoveEvent, PinchEvent, Pixels, Point,
    Render, ScrollEvent, ScrollSource, Size, Stateful, TouchDragEvent, TouchPhase, Window, canvas, div, img, point, prelude::*, px, rgba,
    size,
};
use std::sync::Arc;

const MAX_SCALE: f32 = 8.;
const CLICK_ZOOM: f32 = 2.5;
const SCROLL_PER_E: f32 = 300.;
const WHEEL_LINE: f32 = 20.;
const CLICK_SLOP: f32 = 6.;
/// gpui draws nothing of a picture with a longer side than a texture of the GPU can have. Vulkan promises 4096.
const MAX_SIDE: f32 = if cfg!(target_os = "android") { 4096. } else { 8192. };

#[derive(Clone, Copy, Debug, PartialEq)]
struct Place {
    zoom: f32,
    pan: Point<Pixels>,
}

#[derive(Clone, Copy)]
struct Frame {
    window: Size<Pixels>,
    whole: Size<Pixels>,
    whole_scale: f32,
    sharp_zoom: f32,
}

impl Frame {
    fn new(window: Size<Pixels>, picture: Size<f32>, scale_factor: f32) -> Self {
        let share = if theme::compact() { 1. } else { 0.9 };
        let fits = |window: Pixels, picture: f32| share * f32::from(window) / picture.max(1.);
        let whole_scale = fits(window.width, picture.width).min(fits(window.height, picture.height)).min(1.);
        let whole = picture.map(|side| px(side * whole_scale));
        Self { window, whole, whole_scale, sharp_zoom: 1. / (whole_scale * scale_factor) }
    }
}

impl Place {
    const WHOLE: Self = Self { zoom: 1., pan: Point { x: px(0.), y: px(0.) } };

    fn zoomed(self, by: f32, at: Point<Pixels>, frame: &Frame) -> Self {
        let zoom = (self.zoom * by).clamp(1., MAX_SCALE / frame.whole_scale);
        Self { zoom, pan: at - (at - self.pan) * (zoom / self.zoom) }.within(frame)
    }

    fn moved(self, by: Point<Pixels>, frame: &Frame) -> Self {
        Self { pan: self.pan + by, ..self }.within(frame)
    }

    fn clicked(self, at: Point<Pixels>, frame: &Frame) -> Self {
        if self.zoom > 1. {
            return Self::WHOLE;
        }
        self.zoomed(if frame.sharp_zoom > 1.5 { frame.sharp_zoom } else { CLICK_ZOOM }, at, frame)
    }

    fn reframed(self, from: &Frame, to: &Frame) -> Self {
        let zoom = if self.zoom > 1. { (self.zoom * (from.whole.width / to.whole.width)).max(1.) } else { 1. };
        Self { zoom, ..self }.within(to)
    }

    fn within(self, frame: &Frame) -> Self {
        let clamp = |pan: Pixels, whole: Pixels, window: Pixels| {
            let hidden = ((whole * self.zoom - window) / 2.).max(px(0.));
            pan.clamp(-hidden, hidden)
        };
        let pan =
            point(clamp(self.pan.x, frame.whole.width, frame.window.width), clamp(self.pan.y, frame.whole.height, frame.window.height));
        Self { pan, ..self }
    }

    fn bounds(self, frame: &Frame) -> Bounds<Pixels> {
        let size = frame.whole.map(|side| side * self.zoom);
        Bounds::new(self.pan - point(size.width / 2., size.height / 2.), size)
    }
}

struct Drag {
    from: Point<Pixels>,
    last: Point<Pixels>,
    is_click: bool,
}

pub struct Viewer {
    app: Entity<Dirigent>,
    image: Arc<gpui::Image>,
    original_id: Option<String>,
    picture: Size<f32>,
    place: Place,
    drag: Option<Drag>,
    pinched_at: Point<Pixels>,
}

impl Viewer {
    fn new(app: Entity<Dirigent>, image: Arc<gpui::Image>, original_id: Option<String>, cx: &mut Context<Self>) -> Self {
        // gpui keeps a decoded picture until it is told to remove it, and a big one is some 100 MB.
        cx.on_release(|this, cx| {
            let thread_shows = |id| this.app.read(cx).open().is_some_and(|t| t.timeline.images.contains(id));
            if !this.original_id.as_ref().is_some_and(thread_shows)
                && let Some(original) = this.original(cx)
            {
                original.remove_asset(cx);
            }
        })
        .detach();
        Self { app, image, original_id, picture: size(1., 1.), place: Place::WHOLE, drag: None, pinched_at: Point::default() }
    }

    fn original(&self, cx: &App) -> Option<Arc<gpui::Image>> {
        let blob = self.app.read(cx).blobs.get(self.original_id.as_ref()?)?;
        blob.size.is_some_and(|(w, h)| w.max(h) <= MAX_SIDE).then(|| blob.image.clone())
    }

    fn save(&self, cx: &mut App) {
        let (image, original_id, app) = (self.image.clone(), self.original_id.clone(), self.app.downgrade());
        let answer = original_id.clone().and_then(|id| {
            self.app.update(cx, |app, _| {
                app.load_images(vec![id.clone()], usize::MAX);
                app.blobs.answer(&id)
            })
        });
        cx.spawn(async move |cx| {
            if let Some(answer) = answer {
                answer.await.ok();
            }
            let original = app.read_with(cx, |app, _| Some(app.blobs.get(original_id.as_ref()?)?.image.clone())).ok().flatten();
            let full_size = original.is_some() || original_id.is_none();
            let saved = cx.background_spawn(async move { crate::images::save(&original.unwrap_or(image)) }).await;
            app.update(cx, |app, cx| match saved {
                Ok(place) if full_size => app.toast(format!("Saved to {place}"), cx),
                Ok(place) => app.toast(format!("Saved a smaller copy to {place}: the full size didn't load"), cx),
                Err(e) => app.toast(format!("Couldn't save the picture: {e:#}"), cx),
            })
            .ok();
        })
        .detach();
    }

    fn area(window: &Window) -> Bounds<Pixels> {
        let (all, covered) = (window.viewport_size(), window.insets().effective());
        let shown = size(all.width - covered.left - covered.right, all.height - covered.top - covered.bottom);
        Bounds::new(point(covered.left, covered.top), shown)
    }

    fn frame(&self, window: &Window) -> Frame {
        Frame::new(Self::area(window).size, self.picture, window.scale_factor())
    }

    fn show(&mut self, picture: Size<f32>, window: &Window) -> Bounds<Pixels> {
        let before = self.frame(window);
        self.picture = picture;
        let frame = self.frame(window);
        self.place = self.place.reframed(&before, &frame);
        self.place.bounds(&frame)
    }

    fn place(&mut self, window: &Window, cx: &mut Context<Self>, to: impl FnOnce(Place, Point<Pixels>, &Frame) -> Place) {
        let place = to(self.place, Self::area(window).center(), &self.frame(window));
        if place != self.place {
            self.place = place;
            cx.notify();
        }
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if ev.source == ScrollSource::Pointer {
            let by = (f32::from(ev.delta.pixel_delta(px(WHEEL_LINE)).y) / SCROLL_PER_E).exp();
            self.place(window, cx, |place, middle, frame| place.zoomed(by, ev.position - middle, frame));
        }
    }

    fn on_pinch(&mut self, ev: &PinchEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if ev.phase == TouchPhase::Started {
            self.pinched_at = ev.position;
        }
        let moved = ev.position - std::mem::replace(&mut self.pinched_at, ev.position);
        self.place(window, cx, |place, middle, frame| place.moved(moved, frame).zoomed(1. + ev.delta, ev.position - middle, frame));
    }

    fn press(&mut self, at: Point<Pixels>) {
        self.drag = Some(Drag { from: at, last: at, is_click: true });
    }

    fn drag(&mut self, to: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let Some(drag) = &mut self.drag else { return };
        drag.is_click &= (to - drag.from).magnitude() < f64::from(CLICK_SLOP);
        let moved = to - std::mem::replace(&mut drag.last, to);
        self.place(window, cx, |place, _, frame| place.moved(moved, frame));
    }

    fn release(&mut self, at: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        self.drag(at, window, cx);
        if !self.drag.take().is_some_and(|drag| drag.is_click) {
            return;
        }
        let at = at - Self::area(window).center();
        if self.place.bounds(&self.frame(window)).contains(&at) {
            self.place(window, cx, |place, _, frame| place.clicked(at, frame));
        } else {
            self.app.update(cx, |app, cx| app.close_viewer(cx));
        }
    }

    fn on_touch(&mut self, ev: &TouchDragEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev.phase {
            TouchPhase::Started if self.place.zoom > 1. => {
                // Claims the touch: gpui would make a scroll of it otherwise, locked to one axis.
                window.prevent_default();
                self.press(ev.position);
            }
            TouchPhase::Started => {}
            TouchPhase::Moved => self.drag(ev.position, window, cx),
            TouchPhase::Ended => self.release(ev.position, window, cx),
            TouchPhase::Cancelled => self.drag = None,
        }
    }
}

fn button(id: &'static str, name: &'static str, tooltip: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .occlude()
        .size(u(if theme::TOUCH { 44. } else { 32. }))
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .bg(rgba(0x000000a0))
        .hover(|d| d.bg(rgba(0x404040e0)))
        .cursor_pointer()
        .child(icon(name, 0xffffffe0).size(u(18.)))
        .when(!theme::TOUCH, |d| d.tooltip(theme::tooltip(tooltip)))
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let small = self.image.clone().use_render_image(window, cx);
        let original = self.original(cx).and_then(|image| Some((image.clone(), image.use_render_image(window, cx)?)));
        let pixels = original.as_ref().map(|(_, pixels)| pixels).or(small.as_ref()).map(|pixels| pixels.size(0).map(|side| side.0 as f32));
        let area = Self::area(window);
        let picture = pixels.map(|pixels| {
            let at = self.show(pixels, window);
            // gpui skips pixels when it draws a picture much smaller, so the original would look rough here.
            let small_is_enough =
                small.is_some_and(|small| f32::from(at.size.width) * window.scale_factor() <= small.size(0).width.0 as f32);
            let image = original.filter(|_| !small_is_enough).map_or(self.image.clone(), |(image, _)| image);
            let origin = at.origin + (area.center() - area.origin);
            let picture = div().absolute().left(origin.x).top(origin.y).w(at.size.width).h(at.size.height);
            picture.child(img(image).size_full().rounded_md())
        });
        let viewer = cx.entity().downgrade();
        let touches = canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |_, hitbox, window, _| {
                window.on_mouse_event(move |ev: &TouchDragEvent, phase, window, cx| {
                    if phase.bubble() && (ev.phase != TouchPhase::Started || hitbox.is_hovered(window)) {
                        viewer.update(cx, |this, cx| this.on_touch(ev, window, cx)).ok();
                    }
                });
            },
        );
        let save = button("save-picture", "download", "Save").on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.save(cx);
        }));
        let close = button("close-picture", "x", "Close").on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.app.update(cx, |app, cx| app.close_viewer(cx));
        }));
        let top = if titlebar::CUSTOM { titlebar::HEIGHT } else { 8. };
        let buttons = div().absolute().top(u(top)).right(u(8.)).flex().flex_row().gap_2().child(save).child(close);
        div()
            .id("viewer")
            .size_full()
            .relative()
            .overflow_hidden()
            .occlude()
            .bg(rgba(0x000000d0))
            .map(|d| if self.place.zoom > 1. { d.cursor_grab() } else { d.cursor_pointer() })
            .on_scroll(cx.listener(Self::on_scroll))
            .on_pinch(cx.listener(Self::on_pinch))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, ev: &MouseDownEvent, _, _| this.press(ev.position)))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if ev.pressed_button == Some(MouseButton::Left) {
                    this.drag(ev.position, window, cx);
                }
            }))
            .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| this.release(ev.position(), window, cx)))
            .child(touches.absolute().size_full())
            .children(picture)
            .child(buttons)
    }
}

impl Dirigent {
    pub fn view_blob(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(image) = self.blobs.get(id).map(|blob| blob.image.clone()) else {
            return self.toast(crate::app::IMAGE_NOT_LOADED, cx);
        };
        let original = self.open().and_then(|t| t.original_of(id));
        self.load_images(original.iter().cloned().collect(), usize::MAX);
        self.view_picture(image, original, cx);
    }

    pub fn view_picture(&mut self, image: Arc<gpui::Image>, original: Option<String>, cx: &mut Context<Self>) {
        let app = cx.entity();
        self.viewer = Some(cx.new(|cx| Viewer::new(app, image, original, cx)));
        cx.notify();
    }

    pub fn close_viewer(&mut self, cx: &mut Context<Self>) {
        self.viewer = None;
        self.focus_composer(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32, y: f32) -> Point<Pixels> {
        point(px(x), px(y))
    }

    fn frame() -> Frame {
        let frame = Frame::new(size(px(1000.), px(800.)), size(1800., 900.), 1.);
        assert_eq!((frame.whole, frame.whole_scale), (size(px(900.), px(450.)), 0.5));
        frame
    }

    #[test]
    fn a_small_picture_shows_at_its_own_size() {
        let frame = Frame::new(size(px(1000.), px(800.)), size(100., 50.), 1.);
        assert_eq!(frame.whole, size(px(100.), px(50.)));
    }

    #[test]
    fn what_is_under_the_pointer_stays_there() {
        let frame = frame();
        let under = |place: Place, at: Point<Pixels>| (at - place.pan) / place.zoom;
        let pointer = at(200., -100.);
        let zoomed = Place::WHOLE.zoomed(4., pointer, &frame);
        assert_eq!(zoomed.zoom, 4.);
        assert_eq!(under(zoomed, pointer), under(Place::WHOLE, pointer));
        assert_eq!(zoomed.zoomed(0.001, pointer, &frame), Place::WHOLE);
        assert_eq!(zoomed.zoomed(1000., pointer, &frame).zoom, 16., "8 pixels for one of the picture's");
    }

    #[test]
    fn a_picture_leaves_no_gap_it_could_fill() {
        let frame = frame();
        assert_eq!(Place::WHOLE.moved(at(50., 50.), &frame), Place::WHOLE);
        let zoomed = Place { zoom: 1.5, ..Place::WHOLE };
        assert_eq!(zoomed.moved(at(5000., 5000.), &frame).pan, at(175., 0.), "1350 of 1000 wide, 675 of 800 high");
    }

    #[test]
    fn a_zoomed_picture_stays_where_it_is_when_its_original_comes() {
        let [small, original] = [2000., 4000.].map(|side| Frame::new(size(px(3800.), px(3800.)), size(side, side), 1.));
        let zoomed = Place { zoom: 3., pan: at(500., -200.) };
        assert_eq!(zoomed.reframed(&small, &original).bounds(&original), zoomed.bounds(&small));
        assert_eq!(Place::WHOLE.reframed(&small, &original), Place::WHOLE);
    }

    #[test]
    fn a_click_goes_between_whole_and_sharp() {
        let click = |picture: Size<f32>, scale_factor: f32| {
            let frame = Frame::new(size(px(1000.), px(800.)), picture, scale_factor);
            let close = Place::WHOLE.clicked(at(0., 0.), &frame);
            assert_eq!(close.clicked(at(10., 10.), &frame), Place::WHOLE);
            close.zoom
        };
        assert_eq!(click(size(7200., 3600.), 1.), 8.);
        assert_eq!(click(size(7200., 3600.), 2.), 4.);
        assert_eq!(click(size(100., 50.), 1.), CLICK_ZOOM, "it is sharp already");
    }
}
