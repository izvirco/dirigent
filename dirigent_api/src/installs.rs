use anyhow::{Context, Result};
use dirigent_protocol::release::{Count, Install, week_start};
use rusqlite::{Connection, params};
use std::path::Path;
use std::sync::Mutex;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS installs (
    period TEXT NOT NULL,
    start TEXT NOT NULL,
    kind TEXT NOT NULL,
    channel TEXT NOT NULL,
    platform TEXT NOT NULL,
    version TEXT NOT NULL,
    n INTEGER NOT NULL,
    PRIMARY KEY (period, start, kind, channel, platform, version)
);
";

pub struct Installs {
    conn: Mutex<Connection>,
}

pub struct Checked<'a> {
    pub install: Install,
    pub channel: &'a str,
    pub platform: &'a str,
    pub version: &'a str,
}

impl Installs {
    pub fn from_env() -> Result<Option<Self>> {
        let Some(db) = std::env::var_os("DIRIGENT_API_DB").filter(|v| !v.is_empty()) else { return Ok(None) };
        Self::open(db.as_ref()).with_context(|| format!("open {}", db.display())).map(Some)
    }

    fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        Self { conn: Mutex::new(conn) }
    }

    #[cfg(test)]
    pub(crate) fn rows(&self) -> Vec<(String, String, String, String, i64)> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT period, start, kind, version, n FROM installs ORDER BY period, start, kind, version").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().map(Result::unwrap).collect()
    }

    pub fn add(&self, count: Count, checked: &Checked, today: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let mut add = conn.prepare_cached(
            "INSERT INTO installs (period, start, kind, channel, platform, version, n)
             VALUES (?1, date(?2 * 86400, 'unixepoch'), ?3, ?4, ?5, ?6, 1)
             ON CONFLICT DO UPDATE SET n = n + 1",
        )?;
        let Checked { install, channel, platform, version } = checked;
        add.execute(params!["day", today, install.as_str(), channel, platform, version])?;
        if count == Count::Week {
            add.execute(params!["week", week_start(today), install.as_str(), channel, platform, version])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THURSDAY: i64 = 20_783;

    #[test]
    fn counts_installs_per_day_and_week() {
        let installs = Installs::in_memory();
        let checked = |install, version| Checked { install, channel: "stable", platform: "linux-x86_64", version };
        installs.add(Count::Week, &checked(Install::Desktop, "0.0.12"), THURSDAY).unwrap();
        installs.add(Count::Week, &checked(Install::Desktop, "0.0.12"), THURSDAY).unwrap();
        installs.add(Count::Week, &checked(Install::Service, "0.0.12"), THURSDAY).unwrap();
        installs.add(Count::Day, &checked(Install::Desktop, "0.0.11"), THURSDAY + 1).unwrap();
        let row = |period: &str, start: &str, kind: &str, version: &str, n| (period.into(), start.into(), kind.into(), version.into(), n);
        assert_eq!(
            installs.rows(),
            [
                row("day", "2026-11-26", "desktop", "0.0.12", 2),
                row("day", "2026-11-26", "service", "0.0.12", 1),
                row("day", "2026-11-27", "desktop", "0.0.11", 1),
                row("week", "2026-11-23", "desktop", "0.0.12", 2),
                row("week", "2026-11-23", "service", "0.0.12", 1),
            ]
        );
    }
}
