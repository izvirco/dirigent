//! A forge token's audience is the host's url as normalized here (`normalize`), and the
//! remote checks it against its `[public] url` normalized the same way (`auth.rs`): write
//! either as you like (`wss://h/ws`, `WSS://H:443/ws`), they meet.

use anyhow::{Context, Result, bail};
use axum::http::Uri;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::LazyLock;

pub const LOCAL: &str = "local";

pub(crate) const SERVICE_LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

static OWN_NAME: LazyLock<String> = LazyLock::new(crate::platform::host_name);

const HEADER: &str = "# Dirigent hosts. This machine is always there as `local`: an entry for it is another\n\
# name for `local`, so the same file can go on every machine.\n\
# name = \"host[:port]\", a full \"ws://host:port/ws\" / \"wss://…\" url, or\n\
# \"ssh://[user@]host[:ssh port][/service port]\" (an ssh_config alias works; service port\n\
# default 7777). A public service, with an API key: name = { url = \"wss://…/ws\", key = \"dk_…\" }\n\
# or with this machine's forge account (the service signed in to the same one):\n\
# name = { url = \"wss://…/ws\", auth = \"forge\" }\n\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    /// Normalized (`normalize`): `ws://`, `wss://` or `ssh://`.
    pub url: String,
    pub auth: Auth,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Auth {
    #[default]
    None,
    Key(String),
    Forge,
}

impl Host {
    pub fn new(url: String) -> Self {
        Self { url, auth: Auth::None }
    }

    /// Where to connect and the bearer to send: an `ssh://` host through its tunnel
    /// (started on demand, `tunnel::open`), a `ws://` one by this machine's own name at
    /// 127.0.0.1, the others as they are; a forge host with a JWT minted for it now (or
    /// cached: they last ten minutes, and each connect asks again).
    pub async fn endpoint(&self) -> Result<Endpoint> {
        let url = if self.url.starts_with("ssh://") { crate::tunnel::open(&self.url).await? } else { self.past_own_name().await };
        let bearer = match &self.auth {
            Auth::None => None,
            Auth::Key(key) => Some(key.clone()),
            Auth::Forge => {
                let resource = self.url.clone();
                Some(tokio::task::spawn_blocking(move || crate::forge::token(&resource)).await??)
            }
        };
        Ok(Endpoint { url, bearer })
    }

    /// Whether this entry is the service that is `local` on this machine: its address is this
    /// machine at `port()`, or the `[public] url` in `service.toml`. When in doubt it is not:
    /// for a name that doesn't resolve now (ask again before each connect), and for every
    /// `ssh://` address, as a forwarded port of this machine can lead to another.
    pub async fn is_local(&self) -> bool {
        let public_url = crate::auth::load().ok().and_then(|config| config.public?.url);
        self.leads_to(crate::port(), public_url.as_deref()).await
    }

    async fn leads_to(&self, port: u16, public_url: Option<&str>) -> bool {
        if public_url.and_then(|url| normalize(url).ok()).as_ref() == Some(&self.url) {
            return true;
        }
        let Some((name, _, _)) = self.without_tls().filter(|(_, its_port, _)| *its_port == port) else { return false };
        let found = lookup(&name, port).await;
        !found.is_empty() && found.into_iter().all(is_this_machine)
    }

    fn without_tls(&self) -> Option<(String, u16, String)> {
        let uri: Uri = self.url.parse().ok().filter(|uri: &Uri| uri.scheme_str() == Some("ws"))?;
        let path = uri.path_and_query().map(|path| path.to_string())?;
        Some((uri.host()?.trim_matches(['[', ']']).to_owned(), uri.port_u16()?, path))
    }

    async fn past_own_name(&self) -> String {
        match self.without_tls() {
            Some((name, port, path))
                if is_name_of(&name, &OWN_NAME) && lookup(&name, port).await.iter().any(|at| at.ip() == SERVICE_LOOPBACK) =>
            {
                format!("ws://{SERVICE_LOOPBACK}:{port}{path}")
            }
            _ => self.url.clone(),
        }
    }
}

async fn lookup(name: &str, port: u16) -> Vec<SocketAddr> {
    let Ok(found) = tokio::net::lookup_host((name, port)).await else { return vec![] };
    found.map(|at| past_own_loopback(name, &OWN_NAME, at)).collect()
}

/// NixOS and Debian give a machine's own name a loopback address of its own (127.0.0.2,
/// 127.0.1.1).
fn past_own_loopback(name: &str, own_name: &str, at: SocketAddr) -> SocketAddr {
    if at.ip().is_loopback() && is_name_of(name, own_name) { (SERVICE_LOOPBACK, at.port()).into() } else { at }
}

fn is_name_of(name: &str, machine: &str) -> bool {
    name.split('.').next().is_some_and(|first| first.eq_ignore_ascii_case(machine))
}

fn is_this_machine(at: SocketAddr) -> bool {
    let ip = at.ip();
    if ip.is_loopback() {
        let may_be_a_tunnel_to_another = ip != SERVICE_LOOPBACK && ip != IpAddr::V6(Ipv6Addr::LOCALHOST);
        return !may_be_a_tunnel_to_another;
    }
    let any: IpAddr = if ip.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
    let reached_from = UdpSocket::bind((any, 0)).and_then(|socket| {
        socket.connect(at)?;
        socket.local_addr()
    });
    // An OS reaches its own address from that same address.
    reached_from.is_ok_and(|from| from.ip() == ip)
}

/// A host's resolved address: a `ws(s)://` url and the bearer token to connect with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    pub bearer: Option<String>,
}

pub fn path() -> PathBuf {
    crate::config_dir().join("hosts.toml")
}

/// Name → host, normalized. A missing file is an empty list; a broken one is an error so
/// the UI can say so instead of silently dropping hosts.
pub fn load() -> Result<BTreeMap<String, Host>> {
    let path = path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    parse(&text).with_context(|| format!("parse {}", path.display()))
}

fn parse(text: &str) -> Result<BTreeMap<String, Host>> {
    // Its message and line only: toml's own report quotes the line, which may hold a key.
    let mut file: toml::Table = toml::from_str(text).map_err(|e| {
        let line = e.span().map(|s| text[..s.start].matches('\n').count() + 1);
        anyhow::anyhow!("{}{}", e.message().replace('\n', ": "), line.map(|l| format!(" (line {l})")).unwrap_or_default())
    })?;
    let hosts = match file.remove("hosts") {
        None => return Ok(BTreeMap::new()),
        Some(toml::Value::Table(t)) => t,
        Some(_) => bail!("`hosts` must be a table"),
    };
    let mut out = BTreeMap::new();
    for (name, value) in hosts {
        if name == LOCAL {
            continue;
        }
        let host = match value {
            toml::Value::String(url) => Host::new(normalize(&url)?),
            toml::Value::Table(mut t) => {
                let mut string = |field: &str| match t.remove(field) {
                    None => Ok(None),
                    Some(toml::Value::String(s)) => Ok(Some(s)),
                    Some(_) => bail!("{name}.{field} must be a string"),
                };
                let url = string("url")?.with_context(|| format!("{name} has no url"))?;
                let key = string("key")?.filter(|k| !k.is_empty());
                let auth = match (string("auth")?.as_deref(), key) {
                    (None | Some("none"), None) => Auth::None,
                    (None | Some("key"), Some(key)) => Auth::Key(key),
                    (Some("forge"), None) => Auth::Forge,
                    (Some("key"), None) => bail!("{name} has auth = \"key\" but no key"),
                    (Some("forge" | "none"), Some(_)) => bail!("{name} has a key and auth = \"forge\" or \"none\": which one?"),
                    (Some(other), _) => bail!("{name}: unknown auth {other:?} (\"forge\", or a key)"),
                };
                Host { url: normalize(&url)?, auth }
            }
            _ => bail!("{name} must be an address or a table"),
        };
        out.insert(name, host);
    }
    Ok(out)
}

pub fn save(hosts: &BTreeMap<String, Host>) -> Result<()> {
    let path = path();
    dirigent_agent::config::refuse_declared(&path)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_private(&path, &format!("{HEADER}{}", render(hosts))).with_context(|| format!("write {}", path.display()))
}

fn render(hosts: &BTreeMap<String, Host>) -> String {
    let string = |s: &str| toml::Value::String(s.to_owned()).to_string();
    let mut out = String::from("[hosts]\n");
    for (name, host) in hosts {
        let bare = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        let name = if bare { name.clone() } else { string(name) };
        let value = match &host.auth {
            Auth::None => string(&host.url),
            Auth::Key(key) => format!("{{ url = {}, key = {} }}", string(&host.url), string(key)),
            Auth::Forge => format!("{{ url = {}, auth = \"forge\" }}", string(&host.url)),
        };
        out.push_str(&format!("{name} = {value}\n"));
    }
    out
}

pub(crate) fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        // `mode` only applies to a new file: tighten an existing one before writing to it.
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    options.open(path)?.write_all(text.as_bytes())
}

/// `host`, `host:port`, `ws://host:port`, `ws://host:port/ws` → `ws://host:port/ws`.
/// `wss://` is a TLS proxy in front of a public listener: no port means 443, as anywhere
/// (an explicit `:443` is dropped). Scheme and host are lowercased. So an address has one
/// form: what a forge token's audience is matched by (see the module doc).
/// `ssh://…` as `tunnel::Ssh` reads it, written back canonically.
pub fn normalize(input: &str) -> Result<String> {
    let s = input.trim();
    if s.is_empty() {
        bail!("empty host address");
    }
    if s.starts_with("ssh://") {
        return Ok(crate::tunnel::Ssh::parse(s)?.to_string());
    }
    let (scheme, rest) = match s.split_once("://").map(|(scheme, rest)| (scheme.to_ascii_lowercase(), rest)) {
        Some((scheme, rest)) if scheme == "ws" || scheme == "wss" => (scheme, rest),
        Some((scheme, _)) => bail!("unsupported scheme {scheme}://"),
        None => ("ws".to_owned(), s),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/ws"),
    };
    if authority.is_empty() {
        bail!("missing host name");
    }
    let has_port = authority.rsplit_once(':').is_some_and(|(_, p)| !p.is_empty() && !p.contains(']'));
    let authority = authority.to_ascii_lowercase();
    let authority = match authority.strip_suffix(":443") {
        Some(host) if scheme == "wss" => host.to_owned(),
        _ if has_port || scheme == "wss" => authority,
        _ => format!("{authority}:{}", crate::DEFAULT_PORT),
    };
    Ok(format!("{scheme}://{authority}{path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_addresses() {
        assert_eq!(normalize("hetzner").unwrap(), "ws://hetzner:7777/ws");
        assert_eq!(normalize(" hetzner:8000 ").unwrap(), "ws://hetzner:8000/ws");
        assert_eq!(normalize("ws://hetzner:8000").unwrap(), "ws://hetzner:8000/ws");
        assert_eq!(normalize("wss://h.example").unwrap(), "wss://h.example/ws");
        assert_eq!(normalize("wss://h.example:8443/socket").unwrap(), "wss://h.example:8443/socket");
        assert_eq!(normalize("[fd7a::1]").unwrap(), "ws://[fd7a::1]:7777/ws");
        assert_eq!(normalize("[fd7a::1]:80").unwrap(), "ws://[fd7a::1]:80/ws");
        assert_eq!(normalize("ssh://seb@box:22/7777/").unwrap(), "ssh://seb@box:22");
        for same in ["wss://h.example/ws", "wss://h.example:443/ws", "WSS://H.Example/ws", " wss://h.example "] {
            assert_eq!(normalize(same).unwrap(), "wss://h.example/ws", "{same}");
        }
        assert_eq!(normalize("ws://H:443/Path").unwrap(), "ws://h:443/Path");
        assert!(normalize("").is_err());
        assert!(normalize("http://x").is_err());
        assert!(normalize("ws:///ws").is_err());
    }

    #[tokio::test]
    async fn an_entry_is_local_by_where_its_address_leads() {
        let public = Some("wss://Box.example.com:443/ws");
        let local = async |address: &str| Host::new(normalize(address).unwrap()).leads_to(7001, public).await;
        for own in ["127.0.0.1:7001", "localhost:7001", "ws://127.0.0.1:7001/ws", "wss://box.example.com"] {
            assert!(local(own).await, "{own}");
        }
        let another_service_here = ["127.0.0.1:7002", "127.0.0.1", "wss://127.0.0.1:7001/ws"];
        let another_machine = ["192.0.2.1:7001", "no-such-host.invalid:7001", "wss://other.example.com", "ssh://192.0.2.1/7001"];
        let may_lead_to_another_machine = ["127.0.0.5:7001", "ssh://me@127.0.0.1:2222/7001"];
        for other in [&another_service_here[..], &another_machine, &may_lead_to_another_machine].concat() {
            assert!(!local(other).await, "{other}");
        }
    }

    #[test]
    fn a_machines_own_name_leads_to_where_its_services_listen() {
        let leads_to = |name: &str, own_name: &str, ip: &str| {
            past_own_loopback(name, own_name, SocketAddr::new(ip.parse().unwrap(), 7777)).to_string()
        };
        assert_eq!(leads_to("aurora", "Aurora", "127.0.0.2"), "127.0.0.1:7777");
        assert_eq!(leads_to("aurora.example.com", "aurora", "127.0.1.1"), "127.0.0.1:7777");
        assert_eq!(leads_to("tunnel", "aurora", "127.0.0.2"), "127.0.0.2:7777");
        let another_of_the_same_name = "100.64.0.7";
        assert_eq!(leads_to("nixos", "nixos", another_of_the_same_name), "100.64.0.7:7777");
    }

    #[test]
    fn parses_and_round_trips_both_forms() {
        let text = r#"
            [hosts]
            plain = "hetzner"
            box = "ssh://box/7778"
            prod = { url = "wss://d.example.com/ws", key = "dk_abc" }
            home = { url = "wss://home.example.com:443/ws", auth = "forge" }
            open = { url = "h2", auth = "none" }
            local = "ignored"
        "#;
        let hosts = parse(text).unwrap();
        let want = BTreeMap::from([
            ("plain".to_owned(), Host::new("ws://hetzner:7777/ws".into())),
            ("box".to_owned(), Host::new("ssh://box/7778".into())),
            ("prod".to_owned(), Host { url: "wss://d.example.com/ws".into(), auth: Auth::Key("dk_abc".into()) }),
            ("home".to_owned(), Host { url: "wss://home.example.com/ws".into(), auth: Auth::Forge }),
            ("open".to_owned(), Host::new("ws://h2:7777/ws".into())),
        ]);
        assert_eq!(hosts, want);
        let rendered = render(&hosts);
        assert!(rendered.contains("plain = \"ws://hetzner:7777/ws\"\n"), "{rendered}");
        assert!(rendered.contains("prod = { url = \"wss://d.example.com/ws\", key = \"dk_abc\" }\n"), "{rendered}");
        assert!(rendered.contains("home = { url = \"wss://home.example.com/ws\", auth = \"forge\" }\n"), "{rendered}");
        assert_eq!(parse(&format!("{HEADER}{rendered}")).unwrap(), want);
        let odd = BTreeMap::from([("my host".to_owned(), Host::new("ws://h:1/ws".into()))]);
        assert_eq!(parse(&render(&odd)).unwrap(), odd);
        assert!(parse("[hosts]\nx = { key = \"dk_\" }").is_err());
        assert!(parse("[hosts]\nx = 1").is_err());
        for bad in [r#"{ url = "h", auth = "forge", key = "dk_x" }"#, r#"{ url = "h", auth = "key" }"#, r#"{ url = "h", auth = "oidc" }"#] {
            assert!(parse(&format!("[hosts]\nx = {bad}")).is_err(), "{bad}");
        }
        let e = parse("[hosts]\nx = { url = \"a\", key = \"dk_secret\" \n").unwrap_err().to_string();
        assert!(e.contains("line 2") && !e.contains("dk_secret"), "{e}");
    }
}
