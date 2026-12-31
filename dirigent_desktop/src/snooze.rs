use crate::app::{Dirigent, Menu, ThreadAt};
use crate::icons::icon;
use crate::menu::{self, Side};
use crate::settings::{field, row, section, text_button};
use crate::theme::{self, text, u};
use crate::usage::local;
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime, TimeDelta, TimeZone, Weekday};
use dirigent_protocol::ThreadSummary;
use gpui::{AnyElement, Context, Div, SharedString, Window, div, prelude::*, rgba};

pub const EXAMPLES: &str = "45m, 14:30 or mon 9:00";
const MORNING: NaiveTime = NaiveTime::from_hms_opt(9, 0, 0).unwrap();
const PICKER_W: f32 = 240.;
const LIST_H: f32 = 240.;

pub fn until(timer: &str, now: i64) -> Option<i64> {
    let (timer, now) = (timer.trim().to_lowercase(), local(now));
    let at = match duration(&timer) {
        Some(duration) => now.checked_add_signed(duration)?,
        None => moment(&timer, now)?,
    };
    (at > now).then(|| at.timestamp_millis())
}

fn duration(timer: &str) -> Option<TimeDelta> {
    let (mut minutes, mut rest) = (0i64, timer);
    while !rest.is_empty() {
        let (count, after) = rest.split_at(rest.find(|c: char| !c.is_ascii_digit())?);
        let after = after.trim_start();
        let (unit, after) = after.split_at(after.find(|c: char| !c.is_alphabetic()).unwrap_or(after.len()));
        let unit = match unit {
            "m" | "min" | "mins" | "minute" | "minutes" => 1,
            "h" | "hr" | "hrs" | "hour" | "hours" => 60,
            "d" | "day" | "days" => 24 * 60,
            "w" | "week" | "weeks" => 7 * 24 * 60,
            _ => return None,
        };
        minutes = minutes.checked_add(count.parse::<i64>().ok()?.checked_mul(unit)?)?;
        rest = after.trim_start();
    }
    TimeDelta::try_minutes(minutes)
}

fn moment(timer: &str, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let clock = |word: &str| NaiveTime::parse_from_str(word, "%H:%M").ok();
    let (day, time) = match *timer.split_whitespace().collect::<Vec<_>>() {
        [day, time] => (Some(day), clock(time)?),
        [word] => clock(word).map_or((Some(word), MORNING), |time| (None, time)),
        _ => return None,
    };
    let today = now.date_naive();
    let this_week_and_its_day_next_week = today.iter_days().take(8);
    let days: Vec<NaiveDate> = match day {
        None => this_week_and_its_day_next_week.collect(),
        Some("today") => vec![today],
        Some("tomorrow") => vec![today.succ_opt()?],
        Some(day) => match day.parse::<Weekday>() {
            Ok(weekday) => this_week_and_its_day_next_week.filter(|d| d.weekday() == weekday).collect(),
            Err(_) => vec![day.parse().ok()?],
        },
    };
    days.into_iter().filter_map(|day| Local.from_local_datetime(&day.and_time(time)).earliest()).find(|at| *at > now)
}

pub fn when(at: i64, now: i64) -> String {
    let (at, now) = (local(at), local(now));
    let format = match (at.date_naive() - now.date_naive()).num_days() {
        ..=0 => "%H:%M",
        1..7 => "%a %H:%M",
        _ => "%b %-d %H:%M",
    };
    at.format(format).to_string()
}

pub fn tip(t: &ThreadSummary, now: i64) -> String {
    match t.snoozed_until {
        Some(at) => format!("Wake (snoozed until {})", when(at, now)),
        None if t.snoozed => "Wake".into(),
        None => "Snooze".into(),
    }
}

fn soonest_first(timers: &[String], now: i64) -> Vec<(&String, Option<i64>)> {
    let mut timers: Vec<_> = timers.iter().map(|timer| (timer, until(timer, now))).collect();
    timers.sort_by_key(|(_, at)| *at);
    timers
}

pub fn popup(host: &str, id: &str, at: ThreadAt, side: Side, this: &Dirigent, cx: &mut Context<Dirigent>) -> Option<AnyElement> {
    let open = Menu::Snooze { host: host.to_owned(), id: id.to_owned(), at, pointer: None };
    (this.menu.as_ref() == Some(&open)).then(|| menu::popup(side, vec![picker(host, id, this, cx)], cx))
}

pub fn picker(host: &str, id: &str, this: &Dirigent, cx: &mut Context<Dirigent>) -> AnyElement {
    let now = this.clock;
    let typed = this.snooze_input.read(cx).text().trim().to_owned();
    let item = |label: &str, until: Option<i64>, cx: &mut Context<Dirigent>| {
        let (host, id) = (host.to_owned(), id.to_owned());
        let pick = move |this: &mut Dirigent, _: &mut Window, cx: &mut Context<Dirigent>| {
            this.close_menu(cx);
            this.snooze(&host, &id, until, cx)
        };
        let detail = until.map(|at| when(at, now)).unwrap_or_default();
        menu::stop(menu::row(format!("snooze-for/{label}")), false, pick, cx)
            .child(div().min_w_0().truncate().child(label.to_owned()))
            .child(div().ml_auto().flex_shrink_0().text_color(rgba(theme::t().fg_1)).text_size(text::sm()).child(detail))
            .into_any()
    };
    let list = menu::results("snooze-list", LIST_H, cx, |cx| {
        if !typed.is_empty() {
            return vec![match until(&typed, now) {
                Some(at) => item(&typed, Some(at), cx),
                None => menu::header(format!("Try {EXAMPLES}")),
            }];
        }
        let timers = soonest_first(&this.config.snooze.timers, now);
        let mut items: Vec<_> = timers.into_iter().filter_map(|(timer, at)| Some(item(timer, Some(at?), cx))).collect();
        items.push(item("Until I wake it", None, cx));
        items
    });
    div()
        .w(u(this.menu_width(PICKER_W)))
        .flex()
        .flex_col()
        .child(menu::search(this.snooze_input.clone()))
        .child(menu::separator())
        .child(list)
        .into_any()
}

pub fn settings(this: &Dirigent, cx: &mut Context<Dirigent>) -> Div {
    let t = theme::t();
    let timers = soonest_first(&this.config.snooze.timers, this.clock).into_iter().map(|(timer, at)| {
        let removed = timer.clone();
        let remove = div()
            .id(SharedString::from(format!("snooze-timer-x/{timer}")))
            .size(u(18.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_sm()
            .cursor_pointer()
            .hover(|d| d.bg(rgba(t.hover)))
            .on_click(cx.listener(move |this, _, _, cx| this.remove_snooze_timer(&removed, cx)))
            .child(icon("x", t.fg_1).size(u(12.)));
        div()
            .h(u(26.))
            .pl_2p5()
            .pr_1()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .rounded_md()
            .bg(rgba(t.raised))
            .border_1()
            .border_color(rgba(t.line))
            .text_size(text::sm())
            .when(at.is_none(), |d| d.child(icon("triangle-alert", t.warn)))
            .child(timer.clone())
            .child(remove)
    });
    let timers = div().flex().flex_row().flex_wrap().justify_end().gap_1p5().children(timers.collect::<Vec<_>>());
    let add = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(field(this.settings.snooze_timer.clone()))
        .child(text_button("snooze-timer-add", "Add").on_click(cx.listener(|this, _, _, cx| this.add_snooze_timer(cx))));
    section("Snooze", theme::stack().child(row("Timers", timers)).child(row("New timer", add)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const THURSDAY_AT_14: &str = "2026-12-31 14:00";

    fn ms(at: &str) -> i64 {
        let at = chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M").unwrap();
        Local.from_local_datetime(&at).unwrap().timestamp_millis()
    }

    fn ends(timer: &str) -> Option<String> {
        until(timer, ms(THURSDAY_AT_14)).map(|at| local(at).format("%Y-%m-%d %H:%M").to_string())
    }

    #[test]
    fn a_timer_is_a_duration_or_the_next_such_moment() {
        for (timer, end) in [
            ("45m", "2026-12-31 14:45"),
            ("1 hour", "2026-12-31 15:00"),
            ("6 Hours", "2026-12-31 20:00"),
            ("1h30m", "2026-12-31 15:30"),
            (" 1 day 2 h ", "2027-01-01 16:00"),
            ("2w", "2027-01-14 14:00"),
            ("14:30", "2026-12-31 14:30"),
            ("9:00", "2027-01-01 09:00"),
            ("14:00", "2027-01-01 14:00"),
            ("today 18:00", "2026-12-31 18:00"),
            ("tomorrow", "2027-01-01 09:00"),
            ("Tomorrow 8:15", "2027-01-01 08:15"),
            ("mon", "2027-01-04 09:00"),
            ("thursday 16:00", "2026-12-31 16:00"),
            ("thu 9:00", "2027-01-07 09:00"),
            ("2027-02-03", "2027-02-03 09:00"),
            ("2027-02-03 10:00", "2027-02-03 10:00"),
        ] {
            assert_eq!(ends(timer).as_deref(), Some(end), "{timer}");
        }
    }

    #[test]
    fn what_is_no_time_to_come_is_no_timer() {
        for timer in
            ["", "1", "0m", "h", "1x", "soon", "25:00", "today 9:00", "2026-12-30", "mon 9:00 10:00", "99999999999999999w", "9999999999w"]
        {
            assert_eq!(ends(timer), None, "{timer}");
        }
    }

    #[test]
    fn a_time_names_its_day_unless_it_is_today() {
        let named = |at: &str| when(ms(at), ms(THURSDAY_AT_14));
        assert_eq!(named("2026-12-31 20:00"), "20:00");
        assert_eq!(named("2027-01-01 09:00"), "Fri 09:00");
        assert_eq!(named("2027-01-06 09:00"), "Wed 09:00");
        assert_eq!(named("2027-01-07 09:00"), "Jan 7 09:00");
    }

    #[test]
    fn timers_go_soonest_first() {
        let timers = ["1 day", "9:00", "1 hour"].map(String::from);
        let order: Vec<_> = soonest_first(&timers, ms(THURSDAY_AT_14)).into_iter().map(|(timer, _)| timer.as_str()).collect();
        assert_eq!(order, ["1 hour", "9:00", "1 day"]);
    }
}
