use crate::app::{Dirigent, ThreadAt};
use crate::projects::{self, HostState};
use crate::settings::{section, switch};
use crate::theme::{self, Status, text, u};
use crate::toasts::ThreadRef;
use dirigent_protocol::release;
use dirigent_protocol::transcript::{Assistant, Stop, text_of};
use gpui::{
    App, Context, Div, SharedString, SystemNotification, SystemNotificationAction, SystemNotificationResponse, Window, div, prelude::*,
    rgba,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// gpui shows none on Android, which also stops the app in the background.
pub const SUPPORTED: bool = !cfg!(target_os = "android");

const BODY_CHARS: usize = 200;
const APP_TAG: &str = "app";
const COLUMN_W: f32 = 110.;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Question,
    Finished,
    Message,
}

impl Kind {
    const ALL: [Kind; 3] = [Kind::Question, Kind::Finished, Kind::Message];

    fn label(self) -> &'static str {
        match self {
            Kind::Question => "An agent asks you something",
            Kind::Finished => "A thread finishes",
            Kind::Message => "Errors and other messages",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Channel {
    Icon,
    System,
}

impl Channel {
    fn label(self) -> &'static str {
        match self {
            Channel::Icon if cfg!(target_os = "macos") => "Dock icon",
            Channel::Icon => "Taskbar icon",
            Channel::System => "Notification",
        }
    }

    /// Wayland has no request for attention that is sure to be only that: what comes closest,
    /// asking to be activated, takes the focus on some compositors.
    fn supported(self, cx: &App) -> bool {
        self != Channel::Icon || cx.compositor_name() != "Wayland"
    }
}

pub struct Listing {
    busy: HashMap<String, Busy>,
    ask_ids: HashSet<String>,
}

struct Busy {
    next_reply_from: i64,
    last_run_ms: Option<i64>,
}

impl Dirigent {
    fn listing(&self, h: &HostState) -> Listing {
        let busy = h.threads.iter().filter(|t| !self.at_rest(&h.name, t)).map(|t| {
            let next_reply_from = t.running_since.unwrap_or(t.updated_at + 1);
            (t.id.clone(), Busy { next_reply_from, last_run_ms: t.last_run_ms })
        });
        Listing { busy: busy.collect(), ask_ids: h.threads.iter().flat_map(|t| &t.asks).map(|a| a.id.clone()).collect() }
    }

    pub fn announce_listing(&mut self, host: &str, cx: &mut Context<Self>) {
        let Some(listing) = self.host(host).map(|h| self.listing(h)) else { return };
        let Some(before) = self.host_mut(host).and_then(|h| h.last_listing.replace(listing)) else { return };
        let Some(h) = self.host(host) else { return };
        let mut news = vec![];
        for t in h.threads.iter().filter(|t| !t.archived) {
            if let Some(ask) = t.asks.iter().rfind(|a| !before.ask_ids.contains(&a.id)) {
                let questions: Vec<&str> = ask.questions.iter().map(|q| q.text.as_str()).collect();
                news.push((t.id.clone(), Kind::Question, questions.join(" ")));
            } else if let Some(busy) = before.busy.get(&t.id)
                && self.at_rest(host, t)
                && projects::listed(&self.hosts, t)
            {
                let reply = self.cache.lock().unwrap().last_reply(host, &t.id).filter(|(at, _)| *at >= busy.next_reply_from);
                let outcome = outcome(reply.map(|(_, reply)| reply).as_ref(), t.last_run_ms != busy.last_run_ms);
                news.extend(
                    outcome.filter(|(kind, _)| *kind != Kind::Finished || !t.asking()).map(|(kind, body)| (t.id.clone(), kind, body)),
                );
            }
        }
        for (id, kind, body) in news {
            self.announce(kind, Some(ThreadRef { host: host.to_owned(), id }), &body, cx);
        }
    }

    pub fn announce(&mut self, kind: Kind, thread: Option<ThreadRef>, body: &str, cx: &mut Context<Self>) {
        let wants = |channel| self.config.notifications.has(channel, kind);
        let (icon, system) = (wants(Channel::Icon), wants(Channel::System));
        if !icon && !system {
            return;
        }
        let in_focus = self.window.update(cx, |_, window, _| {
            if icon && !window.is_window_active() {
                window.request_attention();
            }
            window.is_window_active()
        });
        // The window can't be updated while it handles the user's input: they are at it.
        if system && !in_focus.unwrap_or(true) {
            self.show_notification(kind, thread, body, cx);
        }
    }

    fn show_notification(&mut self, kind: Kind, thread: Option<ThreadRef>, body: &str, cx: &mut Context<Self>) {
        let name = thread.as_ref().map(|t| self.summary(&t.host, &t.id).and_then(|s| s.name.clone()).unwrap_or_else(|| "Untitled".into()));
        let title = name.unwrap_or_else(|| release::title().to_owned());
        let body = shorten(body);
        if cfg!(target_os = "macos") {
            return show_with_osascript(title, body, cx);
        }
        let tag: SharedString = thread.as_ref().map_or_else(|| APP_TAG.to_owned(), tag_of).into();
        let actions = if kind == Kind::Finished { Action::ALL.map(Action::button).to_vec() } else { vec![] };
        // Here and not at startup, as gpui would have it: on Windows a window opened after this
        // no longer belongs to the taskbar pin of an install whose shortcut lacks the identity.
        cx.set_app_identity(&format!("dev.sebba.{}", release::app()), release::title());
        cx.show_system_notification(SystemNotification {
            tag: tag.clone(),
            title: title.into(),
            body: if cfg!(target_os = "linux") { escape_markup(&body) } else { body }.into(),
            actions,
        });
        self.notified.insert(tag);
    }

    fn on_notification_response(&mut self, response: &SystemNotificationResponse, cx: &mut Context<Self>) {
        let Some(ThreadRef { host, id }) = thread_of(&response.tag) else { return self.bring_forward(cx) };
        let Some(t) = self.summary(&host, &id) else { return self.bring_forward(cx) };
        let action = response.action_id.as_deref().and_then(Action::parse).filter(|_| self.status(&host, t) == Status::Done);
        let archive_asks_first = t.workspace.is_some();
        if action.is_none() || (action == Some(Action::Archive) && archive_asks_first) {
            self.bring_forward(cx);
            self.show_thread(&host, &id, cx);
        }
        match action {
            Some(Action::Snooze) => self.set_snoozed(&host, &id, true, cx),
            Some(Action::Pin) => self.set_pinned(&host, &id, true, cx),
            Some(Action::Archive) => {
                self.menu_dismissed = false;
                self.set_archived(&host, &id, true, ThreadAt::Header, cx);
            }
            None => {}
        }
    }

    pub fn bring_forward(&self, cx: &mut Context<Self>) {
        self.window.update(cx, |_, window, _| window.activate_window()).ok();
    }

    fn toggle_notification(&mut self, channel: Channel, kind: Kind, cx: &mut Context<Self>) {
        self.edit_config(|c| c.notifications.toggle(channel, kind), cx);
    }
}

pub fn listen(window: &mut Window, cx: &mut Context<Dirigent>) {
    let this = cx.weak_entity();
    cx.on_system_notification_response(move |response, cx| {
        this.update(cx, |this, cx| this.on_notification_response(&response, cx)).ok();
    });
    cx.observe_window_activation(window, |this, window, cx| {
        if window.is_window_active() {
            this.notified.drain().for_each(|tag| cx.dismiss_system_notification(&tag).detach());
        }
    })
    .detach();
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Archive,
    Snooze,
    Pin,
}

impl Action {
    const ALL: [Action; 3] = [Action::Archive, Action::Snooze, Action::Pin];

    fn label(self) -> &'static str {
        match self {
            Action::Archive => "Archive",
            Action::Snooze => "Snooze",
            Action::Pin => "Pin",
        }
    }

    fn button(self) -> SystemNotificationAction {
        SystemNotificationAction { id: self.label().into(), label: self.label().into() }
    }

    fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.label() == id)
    }
}

fn tag_of(thread: &ThreadRef) -> String {
    format!("{}\n{}", thread.host, thread.id)
}

fn thread_of(tag: &str) -> Option<ThreadRef> {
    let (host, id) = tag.split_once('\n')?;
    Some(ThreadRef { host: host.to_owned(), id: id.to_owned() })
}

fn outcome(reply: Option<&Assistant>, run_ended: bool) -> Option<(Kind, String)> {
    let finished = || (Kind::Finished, "Finished".to_owned());
    match reply.map(|r| (r.stop, r)) {
        Some((Stop::Aborted, _)) => None,
        Some((Stop::Error, r)) => Some((Kind::Message, format!("Failed: {}", r.error.as_deref().unwrap_or("the model gave no reason")))),
        Some((Stop::End | Stop::MaxTokens, r)) => {
            let said = text_of(&r.content);
            Some(if said.trim().is_empty() { finished() } else { (Kind::Finished, said) })
        }
        Some((Stop::ToolUse, _)) | None => run_ended.then(finished),
    }
}

fn shorten(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(BODY_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line,
    }
}

fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// macOS takes notifications from an app bundle alone, which Dirigent is not yet. These come
/// from Script Editor: they have no buttons, and a click doesn't reach us.
fn show_with_osascript(title: String, body: String, cx: &App) {
    const SCRIPT: &str = "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv)\nend run";
    cx.background_spawn(async move {
        match std::process::Command::new("osascript").args(["-e", SCRIPT, "--", &title, &body]).output() {
            Ok(out) if !out.status.success() => tracing::warn!("osascript: {}", String::from_utf8_lossy(&out.stderr).trim()),
            Ok(_) => {}
            Err(e) => tracing::warn!("run osascript: {e}"),
        }
    })
    .detach();
}

pub fn render(this: &Dirigent, cx: &mut Context<Dirigent>) -> Div {
    let t = theme::t();
    let channels: Vec<Channel> = [Channel::Icon, Channel::System].into_iter().filter(|c| c.supported(cx)).collect();
    let line = |label: &'static str| {
        div().flex().flex_row().items_center().min_h(u(28.)).py_2().child(div().flex_1().min_w_0().text_color(rgba(t.fg_1)).child(label))
    };
    let cell = || div().w(u(COLUMN_W)).flex_shrink_0().flex().justify_end();
    let head = line("").children(channels.iter().map(|c| cell().text_size(text::sm()).text_color(rgba(t.fg_2)).child(c.label())));
    let rows: Vec<Div> = Kind::ALL
        .into_iter()
        .map(|kind| {
            let switches = channels.iter().map(|&channel| {
                let id = SharedString::from(format!("notify/{channel:?}/{kind:?}"));
                let on = this.config.notifications.has(channel, kind);
                cell().child(switch(id, on, cx, move |this, cx| this.toggle_notification(channel, kind, cx)))
            });
            line(kind.label()).children(switches.collect::<Vec<_>>())
        })
        .collect();
    let note = (!Channel::Icon.supported(cx))
        .then(|| div().pt_2().text_size(text::sm()).text_color(rgba(t.fg_2)).child("Apps can't flash their taskbar icon on Wayland."));
    section("While Dirigent isn't in focus", theme::stack().child(head).children(rows).children(note))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirigent_protocol::transcript::{Api, Block};

    fn reply(stop: Stop, text: &str, error: Option<&str>) -> Assistant {
        Assistant {
            content: vec![Block::text(text)],
            model: "m".into(),
            provider: String::new(),
            api: Api::Anthropic,
            effort: None,
            usage: Default::default(),
            stop,
            error: error.map(str::to_owned),
            duration_ms: 0,
        }
    }

    #[test]
    fn a_run_is_announced_by_how_it_ended() {
        let of = |reply: Assistant| outcome(Some(&reply), true);
        assert_eq!(of(reply(Stop::End, "All done.", None)), Some((Kind::Finished, "All done.".into())));
        assert_eq!(of(reply(Stop::End, " \n", None)), Some((Kind::Finished, "Finished".into())));
        assert_eq!(of(reply(Stop::Error, "", Some("overloaded"))), Some((Kind::Message, "Failed: overloaded".into())));
        assert_eq!(of(reply(Stop::Aborted, "half a re", None)), None);
    }

    #[test]
    fn a_run_whose_last_reply_the_desktop_missed_is_announced_only_if_it_ended() {
        let working = reply(Stop::ToolUse, "Let me look.", None);
        for missed in [None, Some(&working)] {
            assert_eq!(outcome(missed, true), Some((Kind::Finished, "Finished".into())));
            assert_eq!(outcome(missed, false), None);
        }
    }

    #[test]
    fn a_long_body_is_one_short_line() {
        assert_eq!(shorten("One\n\n  two"), "One two");
        assert_eq!(shorten(&"é".repeat(BODY_CHARS)), "é".repeat(BODY_CHARS));
        assert_eq!(shorten(&"é".repeat(BODY_CHARS + 1)), format!("{}…", "é".repeat(BODY_CHARS)));
    }

    #[test]
    fn a_tag_names_its_thread() {
        let thread = ThreadRef { host: "box".into(), id: "t1".into() };
        assert_eq!(thread_of(&tag_of(&thread)), Some(thread));
        assert_eq!(thread_of(APP_TAG), None);
    }
}
