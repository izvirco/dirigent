use crate::{Service, platform, server};
use std::collections::HashMap;
use std::io::{Error, ErrorKind, Result};
use std::net::IpAddr;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

const ASK_EVERY: Duration = Duration::from_secs(30);
const ASK_EVERY_NOT_INSTALLED: Duration = Duration::from_secs(60);

pub async fn serve(svc: Arc<Service>, port: u16) {
    let mut listeners = Listeners { svc, port, by_ip: HashMap::new() };
    loop {
        let wait = match ips().await {
            Ok(ips) => {
                listeners.follow(&ips).await;
                ASK_EVERY
            }
            Err(e) => {
                debug!("no tailscale addresses: {e}");
                if e.kind() == ErrorKind::NotFound { ASK_EVERY_NOT_INSTALLED } else { ASK_EVERY }
            }
        };
        tokio::time::sleep(wait).await;
    }
}

async fn ips() -> Result<Vec<IpAddr>> {
    let mut ask = tokio::process::Command::from(platform::command("tailscale"));
    let out = ask.arg("ip").stdin(Stdio::null()).output().await?;
    if !out.status.success() {
        return Err(Error::other(String::from_utf8_lossy(&out.stderr).trim().to_owned()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect())
}

struct Listeners {
    svc: Arc<Service>,
    port: u16,
    by_ip: HashMap<IpAddr, Option<JoinHandle<anyhow::Result<()>>>>,
}

impl Listeners {
    async fn follow(&mut self, ips: &[IpAddr]) {
        for serving in self.by_ip.extract_if(|ip, _| !ips.contains(ip)).filter_map(|(_, serving)| serving) {
            serving.abort();
        }
        for &ip in ips {
            if let Some(Some(_)) = self.by_ip.get(&ip) {
                continue;
            }
            // `tailscale ip` also names addresses the machine doesn't have: after `tailscale down`,
            // without IPv6, and with userspace networking.
            match server::bind(vec![((ip, self.port).into(), None)], false).await {
                Ok(bound) => {
                    self.by_ip.insert(ip, Some(tokio::spawn(server::serve(self.svc.clone(), bound))));
                }
                Err(e) => {
                    let first_try = self.by_ip.insert(ip, None).is_none();
                    if first_try {
                        warn!("not listening on tailscale's {ip}, trying again until it works: {e:#}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentDirs;

    #[tokio::test]
    async fn listens_on_addresses_as_they_come_and_go() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = AgentDirs { config: dir.path().join("config"), data: dir.path().join("data") };
        let storage = crate::open_storage(&dirs.data).unwrap();
        let another_program = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = another_program.local_addr().unwrap().port();
        let mut listeners = Listeners { svc: Service::new(dirs, storage).unwrap(), port, by_ip: HashMap::new() };
        let answers = async || tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws")).await.is_ok();
        let here = IpAddr::from([127, 0, 0, 1]);
        let not_on_this_machine = IpAddr::from([192, 0, 2, 1]);

        listeners.follow(&[not_on_this_machine, here]).await;
        drop(another_program);
        assert!(!answers().await, "the port was taken");
        for _ in 0..2 {
            listeners.follow(&[not_on_this_machine, here]).await;
            assert!(answers().await);
        }
        listeners.follow(&[not_on_this_machine]).await;
        assert!(!answers().await, "the address is no longer tailscale's");
    }
}
