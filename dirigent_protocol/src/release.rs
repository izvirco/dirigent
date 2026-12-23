//! Releases and self-update: what `dirigent_api` serves at
//! `/api/v0/updates/{channel}/{platform}` and the desktop's `update.rs` checks every few
//! minutes, and how those checks count installs (`Count`). Everything here is a contract with
//! every installed version: change it additively.

use serde::{Deserialize, Serialize};

/// This build's version, semver. The release workflow bakes it in (`DIRIGENT_BUILD_VERSION`
/// at compile time): the workspace version on `stable`, and on `nightly` a prerelease of it
/// named by its build time, `0.0.10-nightly.202611151432`, so the draft version can have
/// any number of nightlies, each newer than the last and all older than its release. Dev
/// and nix builds are the workspace version. (`dirigent_auth` doesn't depend on this crate:
/// its user agent names the workspace version.)
pub const VERSION: &str = match option_env!("DIRIGENT_BUILD_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Whether this build is a nightly: an app of its own, which installs and runs next to a
/// stable one and shares nothing with it (`app`; `packaging/README.md` has all of it). The
/// version alone says so, to the packaging too.
pub fn nightly() -> bool {
    VERSION.contains("-nightly.")
}

/// What this build is called wherever a stable and a nightly one would meet: its data and
/// config dirs, its window class. `dirigent`, or `dirigent-nightly`.
pub fn app() -> &'static str {
    if nightly() { "dirigent-nightly" } else { "dirigent" }
}

pub fn title() -> &'static str {
    if nightly() { "Dirigent Nightly" } else { "Dirigent" }
}

/// A channel's current release for one platform. `dirigent_api publish` writes it to the
/// bucket's `channels/{channel}/{platform}.json` and the api serves it as is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Release {
    /// Semver, compared against the running build's `VERSION`.
    pub version: String,
    /// The installer to download: the setup exe (Windows) or the tarball (Linux). Its
    /// minisign signature is at `{url}.minisig`.
    pub url: String,
    #[serde(default)]
    pub notes: String,
}

/// The minisign public keys releases are signed with. The desktop installs nothing signed
/// by another key. Rotating: ship the new key next to the old one, sign with the new one
/// once every install has it, then drop the old one. The secret key is the release
/// workflow's `DIRIGENT_SIGNING_KEY`.
pub const KEYS: &[&str] = &["RWT82xTuCE1EejF1X7w7AlD8DJdb3VVsT33rDa94gewvnwteQIjTkzIQ"];

/// The signed (trusted) comment of a release's signature: it binds the signature to the
/// version and platform, so an older signed installer can't be passed off as a newer one.
pub fn trusted_comment(version: &str, platform: &str) -> String {
    format!("dirigent {version} {platform}")
}

/// This build's platform as releases name it: `windows-x86_64`, `linux-x86_64`, ...
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// A channel or platform name: it becomes part of urls and bucket keys.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// What checks for updates: a desktop, or a remote host's service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Install {
    Desktop,
    Service,
}

impl Install {
    /// The user agent of this build's update checks: `Dirigent/<version> (<platform>)` from a
    /// desktop, `Dirigent/<version> (<platform>; service)` from a service. The api reads the
    /// install and the version back from it (`checked_by`).
    pub fn user_agent(self) -> String {
        let who = match self {
            Install::Desktop => "",
            Install::Service => "; service",
        };
        format!("Dirigent/{VERSION} ({}{who})", platform())
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Install::Desktop => "desktop",
            Install::Service => "service",
        }
    }
}

/// The install and the version an update check's user agent names (`Install::user_agent`).
pub fn checked_by(user_agent: &str) -> Option<(Install, &str)> {
    let (version, rest) = user_agent.strip_prefix("Dirigent/")?.split_once(" (")?;
    let install = if rest.ends_with("; service)") { Install::Service } else { Install::Desktop };
    Some((install, version))
}

/// How the api counts installs with no id: an install's first update check of a UTC day asks
/// to be counted, with `?count=day`, or `?count=week` when it is also its first of the week
/// (UTC, Monday to Sunday).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Count {
    Day,
    Week,
}

impl Count {
    /// What a check `today` counts, when the install last counted on `last` (`today()`'s days).
    pub fn since(last: Option<i64>, today: i64) -> Option<Self> {
        match last {
            Some(last) if last == today => None,
            Some(last) if week_start(last) == week_start(today) => Some(Count::Day),
            _ => Some(Count::Week),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Count::Day => "day",
            Count::Week => "week",
        }
    }

    /// Anything else counts nothing: a newer install may ask for a count this api doesn't know.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "day" => Some(Count::Day),
            "week" => Some(Count::Week),
            _ => None,
        }
    }
}

/// Today, UTC, in days since 1970-01-01.
pub fn today() -> i64 {
    std::time::UNIX_EPOCH.elapsed().map_or(0, |d| (d.as_secs() / 86_400) as i64)
}

/// The Monday that starts `day`'s week. 1970-01-01 was a Thursday.
pub fn week_start(day: i64) -> i64 {
    day - (day + 3).rem_euclid(7)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONDAY: i64 = 20_780;

    #[test]
    fn an_install_counts_once_a_day_and_once_a_week() {
        assert_eq!(week_start(MONDAY + 6), MONDAY);
        assert_eq!(week_start(MONDAY + 7), MONDAY + 7);
        assert_eq!(Count::since(None, MONDAY + 2), Some(Count::Week));
        assert_eq!(Count::since(Some(MONDAY + 2), MONDAY + 2), None);
        assert_eq!(Count::since(Some(MONDAY), MONDAY + 6), Some(Count::Day));
        assert_eq!(Count::since(Some(MONDAY + 6), MONDAY + 7), Some(Count::Week));
        assert_eq!(Count::since(Some(MONDAY - 30), MONDAY + 1), Some(Count::Week));
        assert_eq!(Count::parse(Count::Week.as_str()), Some(Count::Week));
        assert_eq!(Count::parse("month"), None);
    }

    #[test]
    fn a_user_agent_names_the_install() {
        assert_eq!(checked_by(&Install::Desktop.user_agent()), Some((Install::Desktop, VERSION)));
        assert_eq!(checked_by(&Install::Service.user_agent()), Some((Install::Service, VERSION)));
        assert_eq!(checked_by("curl/8.0"), None);
    }
}
