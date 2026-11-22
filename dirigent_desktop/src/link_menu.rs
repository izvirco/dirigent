use crate::app::{Dirigent, Menu};
use crate::menu::{self, Side};
use crate::select::LinkMenu;
use crate::theme::{self, text, u};
use gpui::{AnyElement, ClipboardItem, Context, Pixels, Point, Window, div, prelude::*, rgba};

/// What a link points to, in the form the clipboard gets.
#[derive(Clone, PartialEq, Debug)]
pub enum Target {
    Url(String),
    Thread(String),
    Path(String),
}

impl Target {
    /// `None` for an image attached to a message: its link names a blob of the app's.
    pub fn of(url: &str, cwd: Option<&str>) -> Option<Self> {
        if url.starts_with("dirigent://image/") {
            return None;
        }
        if let Some(id) = url.strip_prefix("dirigent://thread/") {
            return Some(Self::Thread(id.to_owned()));
        }
        if has_scheme(url) {
            return Some(Self::Url(url.to_owned()));
        }
        let mut path = url.split_once('#').map_or(url, |(path, _)| path);
        while let Some((file, _)) = path.rsplit_once(':').filter(|(_, n)| is_line(n)) {
            path = file;
        }
        let absolute = path.starts_with(['/', '\\', '~']) || path.get(1..2) == Some(":");
        Some(Self::Path(match cwd {
            Some(cwd) if !absolute => format!("{}/{}", cwd.trim_end_matches(['/', '\\']), path.trim_start_matches("./")),
            _ => path.to_owned(),
        }))
    }

    fn shown(&self) -> String {
        match self {
            Self::Url(url) => url.clone(),
            Self::Thread(id) => thread_link(id),
            Self::Path(path) => path.clone(),
        }
    }
}

/// A link without a scheme is a path. A one-letter scheme is a Windows drive (`C:/x`), and
/// `main.rs:42` a file and a line.
pub fn has_scheme(url: &str) -> bool {
    url.split_once(':').is_some_and(|(s, rest)| {
        s.len() > 1
            && s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
            && !rest.split(':').all(is_line)
    })
}

fn is_line(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn thread_link(id: &str) -> String {
    format!("dirigent://thread/{id}")
}

pub fn items(target: &Target, cx: &mut Context<Dirigent>) -> Vec<AnyElement> {
    match target {
        Target::Url(url) => vec![copy("copy-link", "Copy link", url.clone(), "Link copied", cx)],
        Target::Thread(id) => vec![
            copy("copy-thread-link", "Copy thread link", thread_link(id), "Link copied", cx),
            copy("copy-thread-id", "Copy thread ID", id.clone(), "Thread ID copied", cx),
        ],
        Target::Path(path) => vec![copy("copy-path", "Copy path", path.clone(), "Path copied", cx)],
    }
}

fn copy(id: &'static str, label: &'static str, text: String, done: &'static str, cx: &mut Context<Dirigent>) -> AnyElement {
    let action = move |this: &mut Dirigent, cx: &mut Context<Dirigent>| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        this.menu = None;
        this.toast(done, cx);
    };
    menu::item(id, label, "", false, action, cx)
}

pub fn render(this: &Dirigent, cx: &mut Context<Dirigent>) -> Option<AnyElement> {
    let Some(Menu::LinkActions { target, at }) = &this.menu else { return None };
    let shown = div()
        .px_2()
        .h(u(menu::ROW_H))
        .flex_shrink_0()
        .flex()
        .items_center()
        .text_size(text::xs())
        .text_color(rgba(theme::t().fg_2))
        .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis_middle().child(target.shown()));
    let items = std::iter::once(shown.into_any_element()).chain(items(target, cx)).collect();
    Some(menu::popup(Side::At(*at), items, cx))
}

impl Dirigent {
    pub fn show_link_menu(&mut self, target: Target, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = Some(Menu::LinkActions { target, at });
        cx.notify();
    }

    pub fn on_link_menu(&mut self, link: &LinkMenu, _: &mut Window, cx: &mut Context<Self>) {
        let cwd = self.open().and_then(|t| self.summary(&t.host, &t.id)).map(|s| s.cwd.as_str());
        if let Some(target) = Target::of(&link.url, cwd) {
            self.show_link_menu(target, link.at, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_copy_what_they_point_to() {
        let of = |url: &str| Target::of(url, Some("/home/seb/dirigent/"));
        let path = |p: &str| Some(Target::Path(p.to_owned()));
        assert_eq!(of("https://x.dev/a?b#c"), Some(Target::Url("https://x.dev/a?b#c".into())));
        assert_eq!(of("dirigent://thread/01a1-f6"), Some(Target::Thread("01a1-f6".into())));
        assert_eq!(of("dirigent://image/ab12"), None);
        assert_eq!(of("src/main.rs"), path("/home/seb/dirigent/src/main.rs"));
        assert_eq!(of("./src/main.rs#L10-L20"), path("/home/seb/dirigent/src/main.rs"));
        assert_eq!(of("Cargo.toml:12"), path("/home/seb/dirigent/Cargo.toml"));
        assert_eq!(of("src/main.rs:42:7"), path("/home/seb/dirigent/src/main.rs"));
        assert_eq!(of("mailto:seb@sebba.dev"), Some(Target::Url("mailto:seb@sebba.dev".into())));
        assert_eq!(of("/etc/hosts"), path("/etc/hosts"));
        assert_eq!(of("~/notes.md"), path("~/notes.md"));
        assert_eq!(of("C:/Users/seb/a.rs:3"), path("C:/Users/seb/a.rs"));
        assert_eq!(Target::of("src/main.rs", None), path("src/main.rs"));
    }
}
