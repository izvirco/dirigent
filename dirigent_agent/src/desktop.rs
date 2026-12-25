use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const ANSWERS: Duration = Duration::from_secs(2);
const VARS: [&str; 6] = ["WAYLAND_DISPLAY", "DISPLAY", "XAUTHORITY", "NIRI_SOCKET", "SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE"];

#[derive(Debug, PartialEq)]
pub(crate) struct DesktopEnv(HashMap<&'static str, String>);

impl DesktopEnv {
    pub(crate) fn of(var: impl Fn(&str) -> Option<String>) -> Self {
        Self(VARS.into_iter().filter_map(|name| Some((name, var(name).filter(|value| !value.is_empty())?))).collect())
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    pub(crate) fn has_a_display(&self) -> bool {
        self.has("WAYLAND_DISPLAY") || self.has("DISPLAY")
    }

    pub(crate) fn lead(&self, program: &mut Command) {
        for name in VARS {
            match self.0.get(name) {
                Some(value) => program.env(name, value),
                None => program.env_remove(name),
            };
        }
    }
}

fn systemd_started_us() -> bool {
    std::env::var("SYSTEMD_EXEC_PID").is_ok_and(|pid| pid == std::process::id().to_string())
}

pub(crate) async fn newer_than_ours() -> Option<DesktopEnv> {
    if !systemd_started_us() {
        return None;
    }
    let session = asked_of_systemd().await.inspect_err(|e| tracing::warn!("the desktop session is not known: {e:#}"));
    session.ok().filter(DesktopEnv::has_a_display)
}

pub(crate) async fn now() -> DesktopEnv {
    newer_than_ours().await.unwrap_or_else(|| DesktopEnv::of(|name| std::env::var(name).ok()))
}

async fn asked_of_systemd() -> Result<DesktopEnv> {
    let mut ask = Command::new("busctl");
    ask.args(["--user", "--json=short", "get-property", "org.freedesktop.systemd1", "/org/freedesktop/systemd1"]);
    ask.args(["org.freedesktop.systemd1.Manager", "Environment"]).stdin(Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(ANSWERS, ask.output()).await.context("systemd does not answer")?.context("run busctl")?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr).trim());
    said(&out.stdout)
}

fn said(property: &[u8]) -> Result<DesktopEnv> {
    #[derive(Deserialize)]
    struct Property {
        data: Vec<String>,
    }
    let Property { data } = serde_json::from_slice(property)?;
    let vars: HashMap<_, _> = data.iter().filter_map(|var| var.split_once('=')).collect();
    Ok(DesktopEnv::of(|name| vars.get(name).map(|value| (*value).to_owned())))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_program_is_led_to_the_session_of_now_and_to_nothing_of_the_one_before() {
        let desktop = said(br#"{"type":"as","data":["LANG=C","WAYLAND_DISPLAY=wayland-1","DISPLAY=:3","XAUTHORITY="]}"#).unwrap();
        let mut env = Command::new("env");
        env.env_clear().envs([("KEPT", "yes"), ("DISPLAY", ":2"), ("NIRI_SOCKET", "/gone.sock"), ("XAUTHORITY", "/gone")]);
        env.env("PATH", std::env::var_os("PATH").unwrap());
        desktop.lead(&mut env);
        let out = String::from_utf8(env.output().await.unwrap().stdout).unwrap();
        let mut vars: Vec<_> = out.lines().filter(|var| !var.starts_with("PATH=")).collect();
        vars.sort_unstable();
        assert_eq!(vars, ["DISPLAY=:3", "KEPT=yes", "WAYLAND_DISPLAY=wayland-1"]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_service_follows_the_user_into_each_session() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let busctl = dir.path().join("busctl");
        std::fs::write(&busctl, "#!/bin/sh\ncat \"${0%/*}/session\"\n").unwrap();
        std::fs::set_permissions(&busctl, PermissionsExt::from_mode(0o755)).unwrap();
        let started_by_systemd = r#"SYSTEMD_EXEC_PID=$$ exec "$0" --exact desktop::tests::inside_the_service --ignored --nocapture"#;
        let mut service = Command::new("sh");
        service.args(["-c", started_by_systemd]).arg(std::env::current_exe().unwrap()).env("DISPLAY", ":1").env("FAKE_SYSTEMD", dir.path());
        service.env("PATH", format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap()));
        let out = service.output().await.unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&out.stderr));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "run by a_service_follows_the_user_into_each_session"]
    async fn inside_the_service() {
        use crate::mcp::tests::{STDIO_SERVER, sh};
        use crate::testing::{Script, session};
        use serde_json::json;
        use tokio_util::sync::CancellationToken;

        let dir = std::path::PathBuf::from(std::env::var_os("FAKE_SYSTEMD").unwrap());
        let enter = |vars: &[&str]| std::fs::write(dir.join("session"), json!({"type": "as", "data": vars}).to_string()).unwrap();
        let dirs = crate::config::Dirs { config: dir.join("config"), data: dir.join("data") };
        crate::config::Config::update(&dirs, |config| {
            config.mcp = [("desk".to_owned(), sh(&format!("GREETING=$DISPLAY\n{STDIO_SERVER}")))].into();
            Ok(())
        })
        .unwrap();
        let (_, session) = session(&dir, Script::new(vec![]));
        session.env.shell_env.write().unwrap().insert("DISPLAY".into(), ":2".into());
        let command = async || {
            let job = session.spawn("echo $DISPLAY", None, &CancellationToken::new()).await.unwrap();
            job.exited().await;
            std::fs::read_to_string(&job.log).unwrap()
        };
        let mcp = async || {
            session.mcp.connect("desk", Duration::from_secs(20)).await.unwrap();
            let tool = session.mcp.tools().into_iter().find(|tool| tool.spec().name.ends_with("where_am_i")).unwrap();
            let call = crate::tool::Call { id: "call".into(), cancel: CancellationToken::new(), script: false };
            tool.call(json!({}), &call).await.unwrap().as_text().to_owned()
        };

        enter(&["LANG=C"]);
        assert_eq!(command().await, ":2\n");
        assert!(mcp().await.starts_with(":1 from "));

        enter(&["DISPLAY=:3"]);
        assert_eq!(command().await, ":3\n");
        let on_3 = mcp().await;
        assert!(on_3.starts_with(":3 from "), "{on_3}");
        assert_eq!(mcp().await, on_3, "it was started again on the same desktop");

        enter(&["DISPLAY=:4"]);
        assert_eq!(command().await, ":4\n");
        assert!(mcp().await.starts_with(":4 from "));
    }
}
