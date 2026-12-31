use crate::app::{Dirigent, Menu, Modal};
use crate::icons::icon;
use crate::input::{self, Submitted, TextInput};
use crate::menu::{self, Side};
use crate::net::{HostStatus, RUNS_A_SERVICE};
use crate::projects::HostState;
use crate::settings::{self, field, kept_in, name_cell, section};
use crate::theme::{self, text, u};
use dirigent_service::hosts::{self, Auth, Host};
use gpui::{AnyElement, Context, Div, Entity, Focusable, FontWeight, SharedString, Stateful, div, prelude::*, rgba};
use std::collections::BTreeMap;

const ROW_H: f32 = 38.;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HostAuth {
    None,
    Key,
    Forge,
}

impl HostAuth {
    const ALL: [HostAuth; 3] = [HostAuth::None, HostAuth::Key, HostAuth::Forge];

    fn of(host: &Host) -> Self {
        match host.auth {
            Auth::None => HostAuth::None,
            Auth::Key(_) => HostAuth::Key,
            Auth::Forge => HostAuth::Forge,
        }
    }

    fn label(self) -> &'static str {
        match self {
            HostAuth::None => "none",
            HostAuth::Key => "API key",
            HostAuth::Forge => "forge account",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            // Android has no `ssh` to run.
            HostAuth::None if RUNS_A_SERVICE => "tailscale, ssh or plain ws",
            HostAuth::None => "tailscale or plain ws",
            HostAuth::Key => "a public host's key",
            HostAuth::Forge => "a public host signed in as you",
        }
    }

    fn tag(self) -> Option<&'static str> {
        match self {
            HostAuth::None => None,
            HostAuth::Key => Some("API key"),
            HostAuth::Forge => Some("forge"),
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            HostAuth::None if RUNS_A_SERVICE => "host, ssh://user@host or ws://host:7777/ws",
            HostAuth::None => "host or ws://host:7777/ws",
            HostAuth::Key | HostAuth::Forge => "wss://host/ws",
        }
    }
}

pub struct Form {
    pub editing: Option<String>,
    pub auth: HostAuth,
    pub error: Option<String>,
}

pub struct State {
    pub name: Entity<TextInput>,
    pub url: Entity<TextInput>,
    pub key: Entity<TextInput>,
    pub form: Option<Form>,
}

impl State {
    pub fn new(cx: &mut Context<Dirigent>) -> Self {
        let name = cx.new(|cx| TextInput::new(cx, "hostname", true));
        let url = cx.new(|cx| TextInput::new(cx, HostAuth::None.placeholder(), true));
        let key = cx.new(|cx| {
            let mut key = TextInput::new(cx, "dk_…", true);
            key.set_secret(true, cx);
            key
        });
        for input in [&name, &url, &key] {
            cx.subscribe(input, |this, _, _: &Submitted, cx| this.save_host_form(cx)).detach();
            cx.subscribe(input, |this, _, _: &input::UserEdited, cx| {
                if let Some(form) = this.hosts_tab.form.as_mut().filter(|f| f.error.is_some()) {
                    form.error = None;
                    cx.notify();
                }
            })
            .detach();
        }
        Self { name, url, key, form: None }
    }

    pub fn inputs(&self) -> [Entity<TextInput>; 3] {
        [self.name.clone(), self.url.clone(), self.key.clone()]
    }
}

impl Dirigent {
    pub fn add_host_form(&mut self, auth: HostAuth, cx: &mut Context<Self>) {
        self.open_host_form(None, auth, ["", "", ""], cx);
    }

    pub fn edit_host_form(&mut self, name: &str, cx: &mut Context<Self>) {
        let entry = |h: &HostState| h.listed_as.get(name).or((h.name == name).then_some(&h.config)).cloned();
        let Some(host) = self.hosts.iter().find_map(entry) else { return };
        let key = match &host.auth {
            Auth::Key(key) => key.clone(),
            _ => String::new(),
        };
        self.open_host_form(Some(name.to_owned()), HostAuth::of(&host), [name, &host.url, &key], cx);
    }

    fn open_host_form(&mut self, editing: Option<String>, auth: HostAuth, [name, url, key]: [&str; 3], cx: &mut Context<Self>) {
        self.menu = None;
        let tab = &self.hosts_tab;
        for (input, text) in [(&tab.name, name), (&tab.url, url), (&tab.key, key)] {
            self.set_input(input, text, cx);
        }
        self.hosts_tab.url.update(cx, |i, cx| i.set_placeholder(auth.placeholder(), cx));
        self.hosts_tab.form = Some(Form { editing, auth, error: None });
        self.focus(self.hosts_tab.name.focus_handle(cx), cx);
        cx.notify();
    }

    pub fn set_host_auth(&mut self, auth: HostAuth, cx: &mut Context<Self>) {
        self.menu = None;
        let Some(form) = &mut self.hosts_tab.form else { return };
        let changed = form.auth != auth;
        form.auth = auth;
        form.error = None;
        self.hosts_tab.url.update(cx, |i, cx| i.set_placeholder(auth.placeholder(), cx));
        if changed && auth == HostAuth::Key {
            self.focus(self.hosts_tab.key.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub fn save_host_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.hosts_tab.form else { return };
        let text = |input: &Entity<TextInput>| input.read(cx).text().to_owned();
        let (name, url, key) = (text(&self.hosts_tab.name), text(&self.hosts_tab.url), text(&self.hosts_tab.key));
        let editing = form.editing.clone();
        let saved = host_from(&name, &url, form.auth, &key).and_then(|(name, host)| {
            let mut list = hosts::load().map_err(|e| format!("{e:#}"))?;
            put(&mut list, editing.as_deref(), name.clone(), host)?;
            hosts::save(&list).map_err(|e| format!("{e:#}"))?;
            Ok(name)
        });
        match saved {
            Ok(name) => {
                match editing.filter(|old| *old != name) {
                    Some(old) => self.rename_host(&old, &name, cx),
                    None => self.sync_hosts(cx),
                }
                // MUST KILL: rearchitect: rename_host should not take the focus, so close_host_form need not come after it
                self.close_host_form(cx);
            }
            Err(e) => {
                if let Some(form) = &mut self.hosts_tab.form {
                    form.error = Some(e);
                }
                cx.notify();
            }
        }
    }

    pub fn close_host_form(&mut self, cx: &mut Context<Self>) {
        if self.hosts_tab.form.take().is_some() {
            self.menu = None;
            self.focus_root(cx);
            cx.notify();
        }
    }

    pub fn close_host_form_on_escape(&mut self, cx: &mut Context<Self>) -> bool {
        let on_tab = self.modal == Some(Modal::Settings) && self.settings.tab == settings::Tab::Hosts;
        if !on_tab || self.hosts_tab.form.is_none() {
            return false;
        }
        self.close_host_form(cx);
        true
    }

    pub fn remove_host(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.hosts_tab.form.as_ref().is_some_and(|f| f.editing.as_deref() == Some(name)) {
            self.close_host_form(cx);
        }
        let saved = hosts::load().and_then(|mut list| {
            list.remove(name);
            hosts::save(&list)
        });
        match saved {
            Ok(()) => self.sync_hosts(cx),
            Err(e) => self.toast(format!("{e:#}"), cx),
        }
    }
}

fn host_from(name: &str, address: &str, auth: HostAuth, key: &str) -> Result<(String, Host), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Give the host a name".into());
    }
    if name == hosts::LOCAL {
        return Err("`local` is this machine: pick another name".into());
    }
    if address.trim().is_empty() {
        return Err("Enter the host's address".into());
    }
    let url = hosts::normalize(address).map_err(|e| format!("Address: {e}"))?;
    let auth = match (auth, key.trim()) {
        (HostAuth::None, _) => Auth::None,
        (HostAuth::Key, "") => return Err("Paste the host's API key".into()),
        (HostAuth::Key, key) => Auth::Key(key.to_owned()),
        (HostAuth::Forge, _) => Auth::Forge,
    };
    Ok((name.to_owned(), Host { url, auth }))
}

fn put(list: &mut BTreeMap<String, Host>, editing: Option<&str>, name: String, host: Host) -> Result<(), String> {
    if editing != Some(name.as_str()) && list.contains_key(&name) {
        return Err(format!("There's already a host named {name}"));
    }
    if let Some(old) = editing {
        list.remove(old);
    }
    list.insert(name, host);
    Ok(())
}

pub fn render(this: &Dirigent, cx: &mut Context<Dirigent>) -> Vec<Div> {
    let path = hosts::path();
    kept_in(&path, dirigent_service::declared(&path), vec![section("Hosts", list(this, cx))])
}

pub fn list(this: &Dirigent, cx: &mut Context<Dirigent>) -> Div {
    let declared = dirigent_service::declared(&hosts::path());
    let form = this.hosts_tab.form.as_ref();
    let editing = form.and_then(|f| f.editing.as_deref());
    let rows: Vec<AnyElement> = this
        .hosts
        .iter()
        .map(|h| match form {
            Some(f) if editing == Some(h.shown_name()) => form_card(this, f, cx).into_any_element(),
            _ => {
                let entry = Some(h.shown_name()).filter(|name| *name != hosts::LOCAL && !declared);
                row(this, h, entry.map(str::to_owned), cx).into_any_element()
            }
        })
        .collect();
    let in_rows = editing.is_some_and(|e| this.hosts.iter().any(|h| h.shown_name() == e));
    let below = match form {
        Some(f) if !in_rows => Some(form_card(this, f, cx).mt_2()),
        Some(_) => None,
        None if declared => None,
        None => Some(div().flex().flex_row().pt_3().child(add_button(this, cx))),
    };
    theme::stack().children(rows).children(below)
}

fn address(h: &HostState) -> String {
    let mut listed_as = h.listed_as.keys().map(String::as_str);
    match (listed_as.next(), listed_as.collect::<Vec<_>>()) {
        (None, _) => h.config.url.clone(),
        (Some(_), others) if others.is_empty() => "this machine".into(),
        (Some(_), others) => format!("this machine, also listed as {}", others.join(", ")),
    }
}

fn row(this: &Dirigent, h: &HostState, entry: Option<String>, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let t = theme::t();
    let name = h.name.clone();
    let state = state(this, h, cx);
    let auth = HostAuth::of(&h.config).tag();
    let line = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_3()
        .h(u(ROW_H))
        .child(theme::dot(state.dot))
        .child(name_cell(h.shown_name().to_owned(), 110.))
        .when(!theme::compact(), |d| {
            d.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(this.fonts.mono.clone())
                    .text_size(text::sm())
                    .text_color(rgba(t.fg_1))
                    .child(address(h)),
            )
            .child(div().w(u(64.)).flex_shrink_0().text_size(text::sm()).text_color(rgba(t.fg_2)).children(auth))
        })
        .child(div().when(!theme::compact(), |d| d.min_w(u(104.))).flex_shrink_0().flex().flex_row().child(state.word))
        .child(actions(entry.as_deref(), cx));
    let error = state.error.map(|e| {
        let under_the_name = theme::dot(state.dot).invisible();
        let text = div().flex_1().min_w_0().text_size(text::sm()).text_color(rgba(t.error)).child(e);
        div().flex().flex_row().gap_3().mt(u(-6.)).pb_2().child(under_the_name).child(text)
    });
    theme::stack()
        .id(SharedString::from(format!("host/{name}")))
        .group("host-row")
        .px_2()
        .rounded_md()
        .when_some(entry, |d, entry| {
            d.cursor_pointer().hover(|d| d.bg(rgba(t.hover))).on_click(cx.listener(move |this, _, _, cx| this.edit_host_form(&entry, cx)))
        })
        .child(line)
        .children(error)
}

struct RowState {
    dot: u32,
    word: AnyElement,
    error: Option<String>,
}

fn state(this: &Dirigent, h: &HostState, cx: &mut Context<Dirigent>) -> RowState {
    let t = theme::t();
    let word = |text: &'static str, color: u32| div().text_size(text::sm()).text_color(rgba(color)).child(text).into_any_element();
    let signed_out = h.config.auth == Auth::Forge && this.forge.status.signed_in().is_none();
    match (&h.error, h.status) {
        (_, HostStatus::Connected) => RowState { dot: t.done, word: word("connected", t.fg_2), error: None },
        _ if signed_out => {
            RowState { dot: t.warn, word: forge_link("not signed in", h.name.clone(), t.warn, cx).into_any_element(), error: None }
        }
        (Some(e), _) => RowState { dot: t.error, word: word("error", t.error), error: Some(e.clone()) },
        (None, HostStatus::Connecting) => RowState { dot: t.warn, word: word("connecting", t.fg_2), error: None },
        (None, HostStatus::Disconnected) => RowState { dot: t.error, word: word("disconnected", t.fg_2), error: None },
    }
}

fn actions(entry: Option<&str>, cx: &mut Context<Dirigent>) -> Div {
    let t = theme::t();
    let button = |id: String, icon_name: &'static str| {
        div()
            .id(SharedString::from(id))
            .size(u(24.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .hover(|d| d.bg(rgba(t.line)))
            .child(icon(icon_name, t.fg_1))
    };
    theme::revealed(div(), "host-row", false).w(u(48.)).flex_shrink_0().flex().flex_row().when_some(entry, |d, name| {
        let (edit, remove) = (name.to_owned(), name.to_owned());
        d.child(button(format!("edit-host/{name}"), "pencil").tooltip(theme::tooltip(format!("Edit {name}"))).on_click(cx.listener(
            move |this, _, _, cx| {
                cx.stop_propagation();
                this.edit_host_form(&edit, cx)
            },
        )))
        .child(button(format!("rm-host/{name}"), "x").tooltip(theme::tooltip(format!("Remove {name}"))).on_click(cx.listener(
            move |this, _, _, cx| {
                cx.stop_propagation();
                this.remove_host(&remove, cx)
            },
        )))
    })
}

fn add_button(this: &Dirigent, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let open = this.menu == Some(Menu::AddHost);
    let menu = open.then(|| {
        let mut items = vec![menu::header("Auth")];
        items.extend(HostAuth::ALL.into_iter().map(|a| {
            menu::item(format!("add-host/{}", a.label()), a.label(), a.hint(), false, move |this, cx| this.add_host_form(a, cx), cx)
        }));
        menu::popup(Side::Below { trigger_h: 26. }, items, cx)
    });
    theme::button("add-host", "plus", "Add host")
        .when(open, |d| d.bg(rgba(theme::t().hover)))
        .child(icon("chevron-down", theme::t().fg_2).size(u(12.)))
        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::AddHost, cx)))
        .children(menu)
}

fn form_card(this: &Dirigent, f: &Form, cx: &mut Context<Dirigent>) -> Div {
    let t = theme::t();
    let tab = &this.hosts_tab;
    let title = match &f.editing {
        Some(name) => format!("Edit {name}"),
        None => "New host".to_owned(),
    };
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(div().font_weight(FontWeight::MEDIUM).child(title))
        .child(auth_chip(this, f, cx));
    let line = |label: &'static str, input: &Entity<TextInput>| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .child(div().w(u(72.)).flex_shrink_0().text_color(rgba(t.fg_1)).child(label))
            .child(field(input.clone()).flex_1())
    };
    let signed_out = f.auth == HostAuth::Forge && this.forge.status.signed_in().is_none();
    let note = match &f.error {
        Some(e) => Some(div().truncate().text_color(rgba(t.error)).child(e.clone()).into_any_element()),
        None if signed_out => Some(
            div()
                .flex()
                .flex_row()
                .gap_1p5()
                .child(div().text_color(rgba(t.warn)).child("Not signed in to the forge."))
                .child(forge_link("Open Forge providers", "form".into(), t.accent_ink, cx))
                .into_any_element(),
        ),
        None => None,
    };
    let save = if f.editing.is_some() { "Save" } else { "Add host" };
    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .pt_1()
        .child(div().flex_1().min_w_0().text_size(text::sm()).children(note))
        .child(settings::text_button("host-form-cancel", "Cancel").on_click(cx.listener(|this, _, _, cx| this.close_host_form(cx))))
        .child(settings::primary_button("host-form-save", save).on_click(cx.listener(|this, _, _, cx| this.save_host_form(cx))));
    theme::stack()
        .gap_2p5()
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(rgba(t.line))
        .bg(rgba(t.raised))
        .child(header)
        .child(line("Name", &tab.name))
        .child(line("Address", &tab.url))
        .when(f.auth == HostAuth::Key, |d| d.child(line("API key", &tab.key)))
        .child(footer)
}

fn forge_link(label: &'static str, id: String, color: u32, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    div()
        .id(SharedString::from(format!("forge-link/{id}")))
        .cursor_pointer()
        .text_size(text::sm())
        .text_color(rgba(color))
        .hover(|d| d.underline())
        .tooltip(theme::tooltip("Sign in to the forge in Settings › Forge providers"))
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.open_forge_settings(cx)
        }))
        .child(label)
}

fn auth_chip(this: &Dirigent, f: &Form, cx: &mut Context<Dirigent>) -> Stateful<Div> {
    let open = this.menu == Some(Menu::HostAuth);
    let menu = open.then(|| {
        let items = HostAuth::ALL
            .into_iter()
            .map(|a| {
                menu::item(
                    format!("host-auth/{}", a.label()),
                    a.label(),
                    a.hint(),
                    a == f.auth,
                    move |this, cx| this.set_host_auth(a, cx),
                    cx,
                )
            })
            .collect();
        menu::popup(Side::BelowRight { trigger_h: 26. }, items, cx)
    });
    theme::labeled_chip("host-auth", "Auth", f.auth.label(), f.auth == HostAuth::None, open)
        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::HostAuth, cx)))
        .children(menu)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(entries: &[(&str, &str)]) -> BTreeMap<String, Host> {
        entries.iter().map(|(n, u)| (n.to_string(), Host::new(u.to_string()))).collect()
    }

    #[test]
    fn form_fields_make_a_host() {
        let (name, host) = host_from(" box ", "ssh://seb@box/7800", HostAuth::None, "dk_ignored").unwrap();
        assert_eq!((name.as_str(), host), ("box", Host::new("ssh://seb@box/7800".into())));
        let (_, host) = host_from("prod", "wss://d.example.com", HostAuth::Key, " dk_abc ").unwrap();
        assert_eq!(host, Host { url: "wss://d.example.com/ws".into(), auth: Auth::Key("dk_abc".into()) });
        let (_, host) = host_from("home", "wss://h.example.com/ws", HostAuth::Forge, "dk_ignored").unwrap();
        assert_eq!(host, Host { url: "wss://h.example.com/ws".into(), auth: Auth::Forge });
        for (name, address, auth, key) in [
            ("", "h", HostAuth::None, ""),
            ("local", "h", HostAuth::None, ""),
            ("x", " ", HostAuth::None, ""),
            ("x", "http://h", HostAuth::None, ""),
            ("x", "h", HostAuth::Key, " "),
        ] {
            assert!(host_from(name, address, auth, key).is_err(), "{name:?} {address:?}");
        }
    }

    #[test]
    fn put_adds_edits_and_renames() {
        let mut hosts = list(&[("a", "ws://a:1/ws"), ("b", "ws://b:1/ws")]);
        assert!(put(&mut hosts, None, "a".into(), Host::new("ws://x:1/ws".into())).is_err());
        put(&mut hosts, Some("a"), "a".into(), Host::new("ws://a:2/ws".into())).unwrap();
        assert_eq!(hosts, list(&[("a", "ws://a:2/ws"), ("b", "ws://b:1/ws")]));
        assert!(put(&mut hosts, Some("a"), "b".into(), Host::new("ws://a:2/ws".into())).is_err());
        put(&mut hosts, Some("a"), "c".into(), Host::new("ws://a:2/ws".into())).unwrap();
        assert_eq!(hosts, list(&[("b", "ws://b:1/ws"), ("c", "ws://a:2/ws")]));
        put(&mut hosts, None, "d".into(), Host::new("ws://d:1/ws".into())).unwrap();
        assert_eq!(hosts.len(), 3);
    }
}
