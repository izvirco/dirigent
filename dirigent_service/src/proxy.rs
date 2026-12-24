use crate::Service;
use crate::now;
use dirigent_agent::config;
use dirigent_protocol::{Proxy, ProxyAccount, ProxyLimit, ProxySample, ProxyUpdate};
use serde_json::Value;
use std::sync::Mutex;
use std::time::Duration;
use tracing::{info, warn};

pub const SAMPLE_MS: i64 = 5 * 60_000;
const KEEP_MS: i64 = 35 * 24 * 60 * 60_000;
pub const FRESH_MS: i64 = 10_000;
/// The proxy asks GitHub every time it is asked for its latest release.
const LATEST_MS: i64 = 6 * 60 * 60_000;
/// CLIProxyAPI publishes more than one patch release a day.
const OUTDATED_BY_PATCHES: u64 = 10;
const TIMEOUT: Duration = Duration::from_secs(10);
/// Anthropic's rate-limit headers: `<prefix><limit>-utilization` and `<prefix><limit>-reset`.
const ANTHROPIC: &str = "anthropic-ratelimit-unified-";
/// Codex's: `<prefix><slot>-used-percent` and so on, for the slots `primary` and `secondary`.
const CODEX: &str = "x-codex-";

fn set(proxy: &mut config::Proxy, url: &str, key: &str, management_key: &str) -> anyhow::Result<()> {
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        *proxy = config::Proxy::default();
        return Ok(());
    }
    anyhow::ensure!(url.starts_with("http://") || url.starts_with("https://"), "The address starts with http:// or https://");
    let held = if proxy.url == url { proxy.clone() } else { config::Proxy::default() };
    let or_held = |typed: &str, held: String| if typed.trim().is_empty() { held } else { typed.trim().to_owned() };
    let api_key = or_held(key, held.api_key);
    anyhow::ensure!(!api_key.is_empty(), "The proxy's API key is needed");
    *proxy = config::Proxy { url: url.to_owned(), api_key, management_key: or_held(management_key, held.management_key) };
    Ok(())
}

#[derive(Default)]
pub struct Poller {
    state: Mutex<State>,
    busy: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct State {
    accounts: Vec<ProxyAccount>,
    error: Option<String>,
    asked_at: i64,
    refused: bool,
    running: Option<String>,
    latest: Option<String>,
    latest_asked_at: i64,
}

struct Seen {
    accounts: Vec<ProxyAccount>,
    running: Option<String>,
    latest: Option<String>,
}

struct Failure {
    message: String,
    refused: bool,
}

impl State {
    fn latest_is_due(&self, now: i64) -> bool {
        now - self.latest_asked_at >= LATEST_MS
    }

    fn record(&mut self, result: Result<Seen, Failure>, asked_latest: bool, at: i64) {
        self.asked_at = at;
        match result {
            Ok(seen) => {
                if self.error.take().is_some() {
                    info!("proxy: answering again");
                }
                self.accounts = seen.accounts;
                self.running = seen.running;
                if asked_latest {
                    self.latest_asked_at = at;
                    info!(running = self.running.as_deref(), latest = seen.latest.as_deref(), "proxy: asked for the latest release");
                }
                self.latest = seen.latest.or(self.latest.take());
            }
            Err(f) => {
                if self.error.as_deref() != Some(&f.message) {
                    warn!("proxy: {}", f.message);
                }
                self.refused = f.refused;
                self.error = Some(f.message);
            }
        }
    }

    fn update(&self) -> Option<ProxyUpdate> {
        if self.error.is_some() {
            return None;
        }
        outdated(self.running.as_deref()?, self.latest.as_deref()?)
    }
}

impl Service {
    pub(crate) async fn poll_proxy(&self, max_age: i64) {
        let _busy = self.proxy.busy.lock().await;
        let ask_latest = {
            let state = self.proxy.state.lock().unwrap();
            if state.refused || now() - state.asked_at < max_age {
                return;
            }
            state.latest_is_due(now())
        };
        let Ok(config::Proxy { url, management_key: key, .. }) = config::Proxy::load(&self.agent.dirs) else { return };
        if key.is_empty() {
            return;
        }
        let result = tokio::task::spawn_blocking(move || fetch(&url, &key, ask_latest))
            .await
            .unwrap_or_else(|e| Err(Failure { message: format!("{e}"), refused: false }));
        let at = now();
        if let Ok(seen) = &result {
            let samples: Vec<(&str, &str, f64)> =
                seen.accounts.iter().flat_map(|a| a.limits.iter().map(move |l| (a.id.as_str(), l.name.as_str(), l.used_at(at)))).collect();
            if let Err(e) = self.storage.lock().unwrap().add_proxy_samples(at - at % SAMPLE_MS, &samples, at - KEEP_MS) {
                warn!("proxy: keeping the limits: {e:#}");
            }
        }
        self.proxy.state.lock().unwrap().record(result, ask_latest, at);
    }

    pub(crate) async fn set_proxy(&self, url: &str, key: &str, management_key: &str) -> anyhow::Result<()> {
        config::Proxy::update(&self.agent.dirs, |proxy| set(proxy, url, key, management_key))?;
        info!(url = url.trim(), "proxy set");
        *self.proxy.state.lock().unwrap() = State::default();
        self.poll_proxy(0).await;
        Ok(())
    }

    pub(crate) async fn proxy(&self, samples: Vec<ProxySample>, ask: bool) -> Proxy {
        let declared = config::declared(&self.agent.dirs.proxy_file());
        let held = match config::Proxy::load(&self.agent.dirs) {
            Ok(held) => held,
            Err(e) => return Proxy { declared, models_error: Some(format!("{e:#}")), ..Proxy::default() },
        };
        let served = match (held.url.is_empty(), ask) {
            (true, _) => Ok(vec![]),
            (false, true) => self.models.refresh().await,
            (false, false) => self.models.models().await,
        };
        let (models, models_error) = match served {
            Ok(models) => (models.len() as u32, None),
            Err(e) => (0, Some(format!("{e:#}"))),
        };
        let management_key = !held.management_key.is_empty();
        let state = self.proxy.state.lock().unwrap();
        Proxy {
            url: held.url,
            declared,
            key: !held.api_key.is_empty(),
            management_key,
            models,
            models_error,
            error: state.error.clone(),
            accounts: state.accounts.clone(),
            samples,
            update: state.update().filter(|_| management_key),
        }
    }
}

/// CLIProxyAPI names the release it runs `8.0.75` (`v8.0.75` in its Docker image), and the
/// latest one by its tag, `v8.0.77`.
fn outdated(running: &str, latest: &str) -> Option<ProxyUpdate> {
    let release = |version: &str| version.split('.').map(|n| n.parse::<u64>().ok()).collect::<Option<Vec<u64>>>();
    let (running, latest) = (running.trim_start_matches('v'), latest.trim_start_matches('v'));
    let mut tolerated = release(running)?;
    *tolerated.last_mut()? += OUTDATED_BY_PATCHES - 1;
    (release(latest)? > tolerated).then(|| ProxyUpdate { running: running.to_owned(), latest: latest.to_owned() })
}

fn fetch(url: &str, key: &str, ask_latest: bool) -> Result<Seen, Failure> {
    let fail = |message: String| Failure { message, refused: false };
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .user_agent(format!("Dirigent/{}", dirigent_protocol::release::VERSION))
            .timeout_global(Some(TIMEOUT))
            // The proxy says why in the body.
            .http_status_as_error(false)
            .build(),
    );
    let get = |route: &str| agent.get(format!("{url}/v8/management/{route}")).header("Authorization", format!("Bearer {key}")).call();
    let mut res = get("credentials").map_err(|e| fail(format!("Can't reach the proxy at {url}: {e}")))?;
    let status = res.status().as_u16();
    let running = res.headers().get("x-cpa-version").and_then(|v| v.to_str().ok()).map(str::to_owned);
    let body: Value = res.body_mut().read_to_string().ok().and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default();
    let said = body.get("error").and_then(Value::as_str).unwrap_or("no reason given");
    match status {
        200 => {
            let accounts = accounts(&body).ok_or_else(|| fail(format!("{url} doesn't answer like a CLIProxyAPI")))?;
            let latest = ask_latest.then(|| get("server/latest-version")).and_then(|res| {
                let release: Value = serde_json::from_str(&res.ok()?.body_mut().read_to_string().ok()?).ok()?;
                Some(release.get("latest-version")?.as_str()?.to_owned())
            });
            Ok(Seen { accounts, running, latest })
        }
        401 => Err(Failure { message: format!("The proxy turned the management key down: {said}"), refused: true }),
        // No management routes at all: a proxy without a management key has none.
        404 => Err(fail(format!("No management API at {url}: the proxy needs a `management.secret-key` in its config"))),
        _ => Err(fail(format!("The proxy answered {status}: {said}"))),
    }
}

fn accounts(body: &Value) -> Option<Vec<ProxyAccount>> {
    Some(body.get("files")?.as_array()?.iter().filter_map(account).collect())
}

fn account(file: &Value) -> Option<ProxyAccount> {
    let text = |key: &str| file.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let flag = |key: &str| file.get(key).and_then(Value::as_bool).unwrap_or(false);
    // The latest reply's limits, then each model's latest: a limit only some models' replies
    // carry (`7d_oi`) stays, as of the newest reply that had it.
    let snapshots =
        file.get("quota").into_iter().chain(file.get("model_quotas").and_then(Value::as_object).into_iter().flat_map(|m| m.values()));
    let mut seen: Vec<(i64, ProxyLimit)> = vec![];
    for snapshot in snapshots {
        let at = snapshot.get("observed_at").and_then(time).unwrap_or(0);
        for limit in limits(snapshot.get("signals"), at) {
            match seen.iter_mut().find(|(_, l)| l.name == limit.name) {
                Some(old) if old.0 >= at => {}
                Some(old) => *old = (at, limit),
                None => seen.push((at, limit)),
            }
        }
    }
    let mut limits: Vec<ProxyLimit> = seen.into_iter().map(|(_, l)| l).collect();
    limits.sort_by(|a, b| a.name.cmp(&b.name));
    Some(ProxyAccount {
        id: text("id")?.to_owned(),
        provider: text("provider").unwrap_or_default().to_owned(),
        name: text("email").or(text("label")).or(text("id"))?.to_owned(),
        disabled: flag("disabled"),
        sign_in: flag("requires_sign_in"),
        // The proxy calls an account that ran out of quota an error too: that is its limits' to show.
        error: (text("status") == Some("error") && !flag("quota_blocked"))
            .then(|| text("status_message").map(reason).unwrap_or_else(|| "It is failing".into())),
        limits,
    })
}

/// Anthropic names its limits: `…-5h-utilization` is a share, `…-5h-reset` unix seconds.
/// Codex has two slots, `primary` and `secondary`, each saying how long its window is
/// (`…-window-minutes`): the 5 hours and the week on Plus, the week alone on the bigger
/// plans. A slot's use is a percent, its reset a time (unix seconds) or seconds after the
/// reply. Its limits are named by their length here (`5h`, `7d`), as Anthropic's are. The
/// limits Codex keeps per model on the side (`x-codex-<model>-…`) are left out.
fn limits(signals: Option<&Value>, at: i64) -> Vec<ProxyLimit> {
    let headers: Vec<(String, &str)> =
        signals.and_then(Value::as_object).into_iter().flatten().filter_map(|(k, v)| Some((k.to_lowercase(), v.as_str()?))).collect();
    let number = |name: String| headers.iter().find(|(k, _)| *k == name)?.1.parse::<f64>().ok().filter(|n| n.is_finite());
    let anthropic = headers.iter().filter_map(|(key, _)| {
        let name = key.strip_prefix(ANTHROPIC)?.strip_suffix("-utilization")?;
        let resets_at = number(format!("{ANTHROPIC}{name}-reset")).map(|s| s as i64 * 1000);
        Some(ProxyLimit { name: name.to_owned(), used: number(key.clone())?, resets_at })
    });
    let codex = ["primary", "secondary"].into_iter().filter_map(|slot| {
        let field = |name: &str| number(format!("{CODEX}{slot}-{name}"));
        let minutes = field("window-minutes")? as i64;
        let after = field("reset-after-seconds").filter(|_| at > 0).map(|s| at + s as i64 * 1000);
        let resets_at = field("reset-at").map(|s| s as i64 * 1000).or(after);
        Some(ProxyLimit { name: span(minutes), used: field("used-percent")? / 100., resets_at })
    });
    anthropic.chain(codex).collect()
}

fn span(minutes: i64) -> String {
    match minutes {
        m if m % 1440 == 0 => format!("{}d", m / 1440),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

fn time(v: &Value) -> Option<i64> {
    Some(chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok()?.timestamp_millis())
}

/// A credential's status message for people: the provider's own words when the proxy kept
/// its whole error reply (`{"error": {"message": ...}}`).
fn reason(message: &str) -> String {
    let inner = serde_json::from_str::<Value>(message).ok().and_then(|v| Some(v.pointer("/error/message")?.as_str()?.to_owned()));
    inner.unwrap_or_else(|| message.chars().take(300).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_key_left_empty_is_the_one_held_for_the_address() {
        let proxy = |url: &str, api_key: &str, management_key: &str| config::Proxy {
            url: url.into(),
            api_key: api_key.into(),
            management_key: management_key.into(),
        };
        let mut held = config::Proxy::default();
        assert!(set(&mut held, "http://p:1", "", "m").is_err());
        assert!(set(&mut held, "p:1", "k", "").is_err());
        assert_eq!(held, config::Proxy::default());
        set(&mut held, " http://p:1/ ", " k1 ", "").unwrap();
        assert_eq!(held, proxy("http://p:1", "k1", ""));
        set(&mut held, "http://p:1", "", " m1 ").unwrap();
        assert_eq!(held, proxy("http://p:1", "k1", "m1"));
        set(&mut held, "http://p:1", "k2", "").unwrap();
        assert_eq!(held, proxy("http://p:1", "k2", "m1"));
        assert!(set(&mut held, "http://q:1", "", "m2").is_err());
        assert_eq!(held, proxy("http://p:1", "k2", "m1"));
        set(&mut held, "http://q:1", "k3", "").unwrap();
        assert_eq!(held, proxy("http://q:1", "k3", ""));
        set(&mut held, "", "k", "m").unwrap();
        assert_eq!(held, config::Proxy::default());
    }

    fn serve(answer: fn(&str) -> (u16, &'static str, &'static str)) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines().map(Result::unwrap);
                let request = lines.next().unwrap();
                lines.find(String::is_empty);
                let (status, headers, body) = answer(request.split(' ').nth(1).unwrap());
                let head = format!("HTTP/1.1 {status} -\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                stream.write_all(format!("{head}{body}").as_bytes()).unwrap();
            }
        });
        url
    }

    #[test]
    fn reads_what_the_proxy_runs_and_the_latest_release() {
        let url = serve(|path| match path {
            "/v8/management/credentials" => (200, "X-CPA-VERSION: 8.0.75\r\n", r#"{"files": []}"#),
            "/v8/management/server/latest-version" => (200, "", r#"{"latest-version": "v8.0.77"}"#),
            _ => (404, "", ""),
        });
        let seen = |ask_latest| fetch(&url, "k", ask_latest).ok().map(|seen| (seen.accounts.len(), seen.running, seen.latest));
        assert_eq!(seen(true), Some((0, Some("8.0.75".into()), Some("v8.0.77".into()))));
        assert_eq!(seen(false), Some((0, Some("8.0.75".into()), None)));

        let offline = serve(|path| match path {
            "/v8/management/credentials" => (200, "", r#"{"files": []}"#),
            _ => (502, "", r#"{"error": "no way to GitHub"}"#),
        });
        assert!(fetch(&offline, "k", true).is_ok_and(|seen| seen.running.is_none() && seen.latest.is_none()));
    }

    #[test]
    fn an_update_is_told_while_the_proxy_answers_and_asked_for_once_in_a_while() {
        let seen = |running: &str, latest: Option<&str>| {
            Ok(Seen { accounts: vec![], running: Some(running.into()), latest: latest.map(str::to_owned) })
        };
        let down = || Err(Failure { message: "down".into(), refused: false });
        let update = Some(ProxyUpdate { running: "8.0.75".into(), latest: "8.0.85".into() });
        let start = 1_800_000_000_000;
        let mut state = State::default();
        assert!(state.latest_is_due(start));
        state.record(down(), true, start);
        assert!(state.latest_is_due(start + 1));

        state.record(seen("8.0.75", Some("v8.0.85")), true, start + 1);
        assert_eq!(state.update(), update);
        assert!(!state.latest_is_due(start + LATEST_MS));
        assert!(state.latest_is_due(start + 1 + LATEST_MS));

        state.record(seen("8.0.75", None), false, start + 2);
        assert_eq!(state.update(), update);
        state.record(down(), false, start + 3);
        assert_eq!(state.update(), None);
        state.record(seen("8.0.75", None), true, start + 1 + LATEST_MS);
        assert_eq!(state.update(), update);
        assert!(!state.latest_is_due(start + 2 + LATEST_MS));

        state.record(seen("8.0.85", None), false, start + 3 + LATEST_MS);
        assert_eq!(state.update(), None);
    }

    #[test]
    fn a_proxy_is_outdated_ten_patch_releases_or_a_minor_one_behind() {
        let update = |running: &str, latest: &str| outdated(running, latest).map(|u| (u.running, u.latest));
        assert_eq!(update("8.0.75", "v8.0.85"), Some(("8.0.75".into(), "8.0.85".into())));
        assert_eq!(update("v8.0.75", "v8.0.85"), Some(("8.0.75".into(), "8.0.85".into())));
        assert_eq!(update("8.0.99", "v8.1.0"), Some(("8.0.99".into(), "8.1.0".into())));
        assert_eq!(update("8.9.99", "v9.0.0"), Some(("8.9.99".into(), "9.0.0".into())));
        assert_eq!(update("8.0.75", "v8.0.84"), None);
        assert_eq!(update("8.0.85", "v8.0.85"), None);
        assert_eq!(update("8.1.0", "v8.0.85"), None);
        assert_eq!(update("dev", "v8.0.85"), None);
        assert_eq!(update("8.0.75-3-g75b1575", "v8.0.85"), None);
    }

    #[test]
    fn reads_the_proxys_accounts() {
        let rate_limited = "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Try again later.\"}}";
        let limited = json!({
            "id": "a@example.com.json", "provider": "claude", "email": "a@example.com", "label": "a@example.com",
            "status": "error", "disabled": false, "requires_sign_in": false, "unavailable": true, "quota_blocked": true,
            "status_message": rate_limited,
            "quota": {"observed_at": "2026-11-10T05:36:59.153986554Z", "signals": {
                "Anthropic-Ratelimit-Unified-5h-Reset": "1794292800",
                "Anthropic-Ratelimit-Unified-5h-Status": "rejected",
                "Anthropic-Ratelimit-Unified-5h-Utilization": "1.0",
                "Anthropic-Ratelimit-Unified-7d-Reset": "1794304800",
                "Anthropic-Ratelimit-Unified-7d-Utilization": "0.31",
                "Anthropic-Ratelimit-Unified-Fallback-Percentage": "0.5",
                "Retry-After": "3780",
            }},
            "model_quotas": {"claude-fable-5-2": {"observed_at": "2026-11-10T05:00:00Z", "signals": {
                "Anthropic-Ratelimit-Unified-7d-Reset": "1794304800",
                "Anthropic-Ratelimit-Unified-7d-Utilization": "0.25",
                "Anthropic-Ratelimit-Unified-7d_oi-Reset": "1794304800",
                "Anthropic-Ratelimit-Unified-7d_oi-Utilization": "0.42",
            }}},
        });
        let idle =
            json!({"id": "b.json", "provider": "claude", "label": "b", "status": "active", "cooldowns": [], "quota": {"signals": {}}});
        let failing =
            json!({"id": "c.json", "provider": "codex", "email": "c@example.com", "status": "error", "status_message": "token expired"});
        let plus = json!({"id": "d.json", "provider": "codex", "email": "d@example.com", "status": "active",
        "quota": {"observed_at": "2026-11-10T05:00:00Z", "signals": {
            "X-Codex-Plan-Type": "plus",
            "X-Codex-Primary-Used-Percent": "3",
            "X-Codex-Primary-Window-Minutes": "300",
            "X-Codex-Primary-Reset-After-Seconds": "10148",
            "X-Codex-Primary-Reset-At": "1794300000",
            "X-Codex-Secondary-Used-Percent": "63",
            "X-Codex-Secondary-Window-Minutes": "10080",
            "X-Codex-Secondary-Reset-After-Seconds": "60",
            "X-Codex-Bengalfox-Limit-Name": "GPT-5.3-Codex-Spark",
            "X-Codex-Bengalfox-Primary-Used-Percent": "35",
            "X-Codex-Bengalfox-Primary-Window-Minutes": "300",
        }}});
        let pro = json!({"id": "e.json", "provider": "codex", "email": "e@example.com", "status": "active",
        "quota": {"observed_at": "2026-11-10T05:00:00Z", "signals": {
            "X-Codex-Plan-Type": "pro",
            "X-Codex-Primary-Used-Percent": "51",
            "X-Codex-Primary-Window-Minutes": "10080",
            "X-Codex-Primary-Reset-At": "1794800000",
        }}});
        let got = accounts(&json!({"files": [limited, idle, failing, plus, pro, {"provider": "claude"}]})).unwrap();
        let limit = |name: &str, used: f64, resets_at: i64| ProxyLimit { name: name.into(), used, resets_at: Some(resets_at) };
        assert_eq!(
            got,
            [
                ProxyAccount {
                    id: "a@example.com.json".into(),
                    provider: "claude".into(),
                    name: "a@example.com".into(),
                    limits: vec![
                        limit("5h", 1., 1_794_292_800_000),
                        limit("7d", 0.31, 1_794_304_800_000),
                        limit("7d_oi", 0.42, 1_794_304_800_000)
                    ],
                    ..ProxyAccount::default()
                },
                ProxyAccount { id: "b.json".into(), provider: "claude".into(), name: "b".into(), ..ProxyAccount::default() },
                ProxyAccount {
                    id: "c.json".into(),
                    provider: "codex".into(),
                    name: "c@example.com".into(),
                    error: Some("token expired".into()),
                    ..ProxyAccount::default()
                },
                ProxyAccount {
                    id: "d.json".into(),
                    provider: "codex".into(),
                    name: "d@example.com".into(),
                    limits: vec![limit("5h", 0.03, 1_794_300_000_000), limit("7d", 0.63, 1_794_286_860_000)],
                    ..ProxyAccount::default()
                },
                ProxyAccount {
                    id: "e.json".into(),
                    provider: "codex".into(),
                    name: "e@example.com".into(),
                    limits: vec![limit("7d", 0.51, 1_794_800_000_000)],
                    ..ProxyAccount::default()
                },
            ]
        );
        assert_eq!([span(300), span(10080), span(90)], ["5h", "7d", "90m"]);
        assert_eq!(accounts(&json!({"endpoints": []})), None);
        assert_eq!(reason(rate_limited), "Try again later.");
    }
}
