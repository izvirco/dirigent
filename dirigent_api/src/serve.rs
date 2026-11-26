use crate::bucket::{self, Bucket};
use crate::installs::{Checked, Installs};
use crate::leaderboard::{self, Leaderboard};
use anyhow::{Result, anyhow};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use dirigent_protocol::release::{self, Count, Release, valid_name};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, info};

const CACHE_FOR: Duration = Duration::from_secs(60);

struct Api {
    bucket: Bucket,
    cache: Mutex<HashMap<String, (Instant, Option<Release>)>>,
    installs: Option<Installs>,
}

pub async fn run(bucket: Bucket, bind: SocketAddr, board: Option<Arc<Leaderboard>>, installs: Option<Installs>) -> Result<()> {
    let api = Arc::new(Api { bucket, cache: Mutex::default(), installs });
    let mut app = Router::new()
        .route("/api/v0/updates/{channel}/{platform}", get(updates))
        .route("/api/v0/download/{channel}/{platform}", get(download))
        .with_state(api);
    if let Some(board) = board {
        app = app.merge(leaderboard::router(board));
    }
    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!("listening on http://{bind}");
    axum::serve(listener, app).await?;
    Ok(())
}

#[derive(Deserialize)]
struct Check {
    #[serde(default)]
    count: String,
}

async fn updates(
    State(api): State<Arc<Api>>,
    Path((channel, platform)): Path<(String, String)>,
    Query(check): Query<Check>,
    headers: HeaderMap,
) -> Response {
    let client = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("-");
    debug!(%channel, %platform, %client, "update check");
    match current(&api, &channel, &platform).await {
        Ok(Some(release)) => {
            if let Some(count) = Count::parse(&check.count) {
                api.count(count, &channel, &platform, &release, client);
            }
            ([(header::CACHE_CONTROL, "no-cache")], Json(release)).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(status) => status.into_response(),
    }
}

async fn download(State(api): State<Arc<Api>>, Path((channel, platform)): Path<(String, String)>) -> Response {
    match current(&api, &channel, &platform).await {
        Ok(Some(release)) => Redirect::temporary(&release.url).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(status) => status.into_response(),
    }
}

impl Api {
    fn count(&self, count: Count, channel: &str, platform: &str, release: &Release, user_agent: &str) {
        let Some(installs) = &self.installs else { return };
        let Some((install, version)) = release::checked_by(user_agent) else { return };
        let released = |v: &str| semver::Version::parse(v).ok();
        let known = matches!((released(version), released(&release.version)), (Some(v), Some(r)) if v <= r);
        if version.len() > 64 || !known {
            return;
        }
        if let Err(e) = installs.add(count, &Checked { install, channel, platform, version }, release::today()) {
            error!("count an install: {e:#}");
        }
    }
}

async fn current(api: &Arc<Api>, channel: &str, platform: &str) -> Result<Option<Release>, StatusCode> {
    if !valid_name(channel) || !valid_name(platform) {
        return Ok(None);
    }
    let path = bucket::channel_path(channel, platform);
    if let Some((at, release)) = api.cache.lock().unwrap().get(&path)
        && at.elapsed() < CACHE_FOR
    {
        return Ok(release.clone());
    }
    let url = api.bucket.url(&path);
    let read = tokio::task::spawn_blocking(move || fetch(&url)).await.map_err(|e| anyhow!("{e}")).and_then(|r| r);
    match read {
        Ok(release) => {
            api.cache.lock().unwrap().insert(path, (Instant::now(), release.clone()));
            Ok(release)
        }
        Err(e) => {
            error!("read {path}: {e:#}");
            Err(StatusCode::BAD_GATEWAY)
        }
    }
}

/// GET a channel file. Missing reads as 403 (listing isn't public) or 404.
fn fetch(url: &str) -> Result<Option<Release>> {
    match ureq::get(url).call() {
        Ok(mut res) => Ok(Some(serde_json::from_str(&res.body_mut().read_to_string()?)?)),
        Err(ureq::Error::StatusCode(403 | 404)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api() -> Arc<Api> {
        let release = Release { version: "0.0.12".into(), url: "https://example.invalid/dirigent.tar.gz".into(), notes: String::new() };
        let cache = HashMap::from([
            (bucket::channel_path("stable", "linux-x86_64"), (Instant::now(), Some(release))),
            (bucket::channel_path("stable", "linux-riscv64"), (Instant::now(), None)),
        ]);
        Arc::new(Api { bucket: Bucket::unreachable(), cache: Mutex::new(cache), installs: Some(Installs::in_memory()) })
    }

    async fn check(api: &Arc<Api>, platform: &str, count: &str, user_agent: &str) -> StatusCode {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, user_agent.parse().unwrap());
        let path = Path(("stable".to_owned(), platform.to_owned()));
        updates(State(api.clone()), path, Query(Check { count: count.into() }), headers).await.status()
    }

    #[tokio::test]
    async fn counts_our_checks_of_a_release() {
        let api = api();
        let desktop = "Dirigent/0.0.12 (linux-x86_64)";
        for (platform, count, user_agent) in [
            ("linux-x86_64", "week", desktop),
            ("linux-x86_64", "", desktop),
            ("linux-x86_64", "month", desktop),
            ("linux-x86_64", "day", "Dirigent/0.0.11 (linux-x86_64; service)"),
            ("linux-x86_64", "day", "curl/8.0"),
            ("linux-x86_64", "day", "Dirigent/latest (linux-x86_64)"),
            ("linux-x86_64", "day", "Dirigent/9.9.9 (linux-x86_64)"),
            ("linux-riscv64", "day", desktop),
        ] {
            let status = check(&api, platform, count, user_agent).await;
            assert_eq!(status == StatusCode::OK, platform == "linux-x86_64", "{platform} {count} {user_agent}: {status}");
        }
        let counted: Vec<_> =
            api.installs.as_ref().unwrap().rows().into_iter().map(|(period, _, kind, version, n)| (period, kind, version, n)).collect();
        let row = |period: &str, kind: &str, version: &str| (period.to_owned(), kind.to_owned(), version.to_owned(), 1);
        assert_eq!(counted, [row("day", "desktop", "0.0.12"), row("day", "service", "0.0.11"), row("week", "desktop", "0.0.12")]);
    }
}
