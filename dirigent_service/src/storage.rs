use anyhow::{Context, Result};
use dirigent_protocol::transcript::{self, Assistant, Body, Entry, Stop, StoredEntry, Usage, stored_for_clients, text_of};
use dirigent_protocol::{
    Ask, EntryRef, ForkedFrom, ImageSizes, Notify, Project, ProxySample, Report, SearchHit, Spend, ThreadSummary, UsageBucket, prompt_title,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    origin TEXT,
    created_at INTEGER NOT NULL,
    deleted_at INTEGER
);
CREATE TABLE IF NOT EXISTS threads (
    id TEXT PRIMARY KEY,
    project_id TEXT,
    cwd TEXT NOT NULL,
    workspace TEXT,
    name TEXT,
    renamed INTEGER NOT NULL DEFAULT 0,
    model TEXT,
    effort TEXT,
    tools TEXT,
    parent_id TEXT,
    report TEXT,
    notify TEXT,
    forked_from TEXT,
    forked_at TEXT,
    locked INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    prompted_at INTEGER,
    last_run_ms INTEGER,
    archived_at INTEGER,
    pinned INTEGER NOT NULL DEFAULT 0,
    snoozed_at INTEGER,
    seen_at INTEGER,
    spend_cost REAL NOT NULL DEFAULT 0,
    spend_input INTEGER NOT NULL DEFAULT 0,
    spend_output INTEGER NOT NULL DEFAULT 0,
    spend_cached INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS entries (
    thread_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    id TEXT NOT NULL,
    parent_id TEXT,
    at INTEGER NOT NULL,
    kind TEXT NOT NULL,
    json TEXT NOT NULL,
    PRIMARY KEY (thread_id, seq)
);
CREATE TABLE IF NOT EXISTS blobs (
    id TEXT PRIMARY KEY,
    mime TEXT NOT NULL,
    bytes BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS blob_sizes (
    id TEXT PRIMARY KEY,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS usage (
    at INTEGER NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    input INTEGER NOT NULL,
    output INTEGER NOT NULL,
    cache_read INTEGER NOT NULL,
    cache_write INTEGER NOT NULL,
    cost REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS usage_at ON usage (at);
CREATE TABLE IF NOT EXISTS asks (
    thread_id TEXT NOT NULL,
    id TEXT NOT NULL,
    json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (thread_id, id)
);
CREATE VIRTUAL TABLE IF NOT EXISTS entries_fts USING fts5 (thread_id UNINDEXED, text);
CREATE TABLE IF NOT EXISTS message_pins (
    thread_id TEXT NOT NULL,
    entry_id TEXT NOT NULL,
    PRIMARY KEY (thread_id, entry_id)
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS api_keys (
    name TEXT PRIMARY KEY,
    hash TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS proxy_samples (
    at INTEGER NOT NULL,
    account TEXT NOT NULL,
    name TEXT NOT NULL,
    used REAL NOT NULL,
    PRIMARY KEY (at, account, name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS remote_children (
    thread_id TEXT PRIMARY KEY,
    parent_id TEXT NOT NULL,
    host TEXT NOT NULL,
    name TEXT,
    report TEXT,
    notify TEXT,
    seen TEXT,
    state TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS remote_children_parent ON remote_children (parent_id);
";

pub const PIECE: usize = 128 << 10;

const WRITES_THAT_CHANGE_SUMMARIES: &[(&str, &str)] = &[
    ("INSERT ON threads", "VALUES (new.id)"),
    ("UPDATE ON threads", "VALUES (new.id)"),
    ("DELETE ON threads", "VALUES (old.id)"),
    ("INSERT ON entries", "VALUES (new.thread_id)"),
    ("INSERT ON asks", "VALUES (new.thread_id)"),
    ("DELETE ON asks", "VALUES (old.thread_id)"),
    ("INSERT ON message_pins", "VALUES (new.thread_id)"),
    ("DELETE ON message_pins", "VALUES (old.thread_id)"),
    ("INSERT ON projects", "SELECT id FROM threads WHERE project_id = new.id"),
    ("UPDATE ON projects", "SELECT id FROM threads WHERE project_id = new.id"),
];

const COLUMNS: &[(&str, &str, &str)] = &[
    ("threads", "parent_service", "TEXT"),
    ("threads", "resumes", "INTEGER"),
    ("threads", "archive_when_done", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "snoozed_until", "INTEGER"),
];

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteChild {
    pub thread_id: String,
    pub parent_id: String,
    pub host: String,
    pub name: Option<String>,
    pub report: Report,
    pub notify: Notify,
    pub seen: Option<String>,
    pub state: Awaited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Awaited {
    Working,
    Asking,
    Settled,
}

impl Awaited {
    fn as_str(self) -> &'static str {
        match self {
            Awaited::Working => "working",
            Awaited::Asking => "asking",
            Awaited::Settled => "settled",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "working" => Awaited::Working,
            "asking" => Awaited::Asking,
            _ => Awaited::Settled,
        }
    }
}

pub struct Storage {
    conn: Connection,
}

pub struct ForClients {
    pub entries: Vec<StoredEntry>,
    pub after: Option<u64>,
    pub images: Vec<String>,
}

impl Storage {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        let pis = conn.prepare("SELECT 1 FROM pragma_table_info('threads') WHERE name = 'thinking_level'")?.exists([])?;
        anyhow::ensure!(!pis, "{} is from Dirigent 0.0.9 or older: start Dirigent 0.0.10 on it once, which converts it", path.display());
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    pub fn open_to_read(path: &Path) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).with_context(|| format!("open {}", path.display()))?;
        Ok(Self { conn })
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        for (table, column, decl) in COLUMNS {
            let exists = conn.prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1"))?.exists([column])?;
            if !exists {
                conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"), [])?;
            }
        }
        conn.execute_batch(
            "PRAGMA temp_store = MEMORY;
             CREATE TEMP TABLE changed (id TEXT PRIMARY KEY) WITHOUT ROWID;
             INSERT INTO changed SELECT id FROM threads;",
        )?;
        for (n, (write, threads)) in WRITES_THAT_CHANGE_SUMMARIES.iter().enumerate() {
            conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER changed_{n} AFTER {write} BEGIN INSERT OR IGNORE INTO changed {threads}; END"
            ))?;
        }
        Ok(Self { conn })
    }

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let mut stmt = self.conn.prepare("SELECT id, path, origin, created_at FROM projects WHERE deleted_at IS NULL ORDER BY path")?;
        let rows = stmt.query_map([], |r| Ok(Project { id: r.get(0)?, path: r.get(1)?, origin: r.get(2)?, created_at: r.get(3)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_or_add_project(&self, id: &str, path: &str, origin: Option<&str>, now: i64) -> Result<Project> {
        // `C:\Work\x` and `c:\work\x` are one directory on Windows.
        let same = if cfg!(windows) { "path = ?1 COLLATE NOCASE" } else { "path = ?1" };
        let existing = self
            .conn
            .query_row(
                &format!(
                    "SELECT id, path, origin, created_at FROM projects WHERE deleted_at IS NULL AND {same} ORDER BY created_at LIMIT 1"
                ),
                [path],
                |r| Ok(Project { id: r.get(0)?, path: r.get(1)?, origin: r.get(2)?, created_at: r.get(3)? }),
            )
            .optional()?;
        if let Some(project) = existing {
            return Ok(project);
        }
        self.conn.execute("INSERT INTO projects (id, path, origin, created_at) VALUES (?1, ?2, ?3, ?4)", params![id, path, origin, now])?;
        Ok(Project { id: id.into(), path: path.into(), origin: origin.map(str::to_owned), created_at: now })
    }

    pub fn remove_project(&self, id: &str, now: i64) -> Result<()> {
        self.conn.execute("UPDATE projects SET deleted_at = ?2 WHERE id = ?1", params![id, now])?;
        Ok(())
    }

    pub fn project_path(&self, id: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT path FROM projects WHERE id = ?1 AND deleted_at IS NULL", [id], |r| r.get(0)).optional()?)
    }

    pub fn thread_project_path_incl_deleted(&self, thread_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT p.path FROM threads t JOIN projects p ON p.id = t.project_id WHERE t.id = ?1", [thread_id], |r| r.get(0))
            .optional()?)
    }

    pub fn set_cwd(&self, id: &str, cwd: &str, workspace: Option<&str>) -> Result<()> {
        let n = self.conn.execute("UPDATE threads SET cwd = ?2, workspace = ?3 WHERE id = ?1", params![id, cwd, workspace])?;
        anyhow::ensure!(n == 1, "no such thread");
        Ok(())
    }

    pub fn thread_workspace(&self, id: &str) -> Result<Option<String>> {
        let ws: Option<Option<String>> =
            self.conn.query_row("SELECT workspace FROM threads WHERE id = ?1", [id], |r| r.get(0)).optional()?;
        Ok(ws.flatten())
    }

    pub fn last_entry_id(&self, thread_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT id FROM entries WHERE thread_id = ?1 ORDER BY seq DESC LIMIT 1", [thread_id], |r| r.get(0))
            .optional()?)
    }

    #[cfg(test)]
    pub fn list_threads(&self) -> Result<Vec<ThreadSummary>> {
        self.summaries("IS NOT NULL", &[])
    }

    pub fn thread(&self, id: &str) -> Result<Option<ThreadSummary>> {
        Ok(self.summaries("= ?1", &[id])?.pop())
    }

    pub fn take_changed_threads(&self) -> Result<(Vec<ThreadSummary>, Vec<String>)> {
        let threads = self.summaries("IN (SELECT id FROM changed)", &[])?;
        let mut stmt = self.conn.prepare_cached("SELECT id FROM changed WHERE id NOT IN (SELECT id FROM threads)")?;
        let gone = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        self.conn.execute("DELETE FROM changed", [])?;
        Ok((threads, gone))
    }

    pub fn workspaces(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached("SELECT id, workspace FROM threads WHERE workspace IS NOT NULL")?;
        Ok(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    fn summaries(&self, ids: &str, bind: &[&str]) -> Result<Vec<ThreadSummary>> {
        let bind = || rusqlite::params_from_iter(bind);
        let mut asks: HashMap<String, Vec<Ask>> = HashMap::new();
        let mut stmt =
            self.conn.prepare_cached(&format!("SELECT thread_id, json FROM asks WHERE thread_id {ids} ORDER BY created_at, rowid"))?;
        for row in stmt.query_map(bind(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (thread_id, json) = row?;
            if let Ok(ask) = serde_json::from_str(&json) {
                asks.entry(thread_id).or_default().push(ask);
            }
        }
        let mut pins: HashMap<String, Vec<String>> = HashMap::new();
        let mut stmt =
            self.conn.prepare_cached(&format!("SELECT thread_id, entry_id FROM message_pins WHERE thread_id {ids} ORDER BY rowid"))?;
        for row in stmt.query_map(bind(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (thread_id, entry_id) = row?;
            pins.entry(thread_id).or_default().push(entry_id);
        }
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT t.id, p.id, t.cwd, t.name, t.model, t.effort, t.created_at, t.updated_at,
                    (SELECT COALESCE(MAX(e.seq) + 1, 0) FROM entries e WHERE e.thread_id = t.id), t.archived_at IS NOT NULL, t.last_run_ms, t.workspace,
                    t.parent_id, t.snoozed_at IS NOT NULL AND t.updated_at <= t.snoozed_at, t.prompted_at, t.pinned, t.seen_at,
                    t.spend_cost, t.spend_input, t.spend_output, t.spend_cached, t.forked_from, t.forked_at, t.locked, t.parent_service,
                    IIF(t.updated_at <= t.snoozed_at, t.snoozed_until, NULL)
             FROM threads t LEFT JOIN projects p ON p.id = t.project_id AND p.deleted_at IS NULL
             WHERE t.id {ids}
             ORDER BY t.updated_at DESC",
        ))?;
        let rows = stmt.query_map(bind(), |r| {
            let id: String = r.get(0)?;
            Ok(ThreadSummary {
                asks: asks.remove(&id).unwrap_or_default(),
                pinned_entries: pins.remove(&id).unwrap_or_default(),
                id,
                project_id: r.get(1)?,
                cwd: r.get(2)?,
                name: r.get(3)?,
                model: r.get(4)?,
                effort: r.get(5)?,
                created_at: r.get(6)?,
                updated_at: r.get(7)?,
                entry_count: r.get::<_, i64>(8)? as u64,
                archived: r.get(9)?,
                last_run_ms: r.get(10)?,
                workspace: r.get(11)?,
                parent_id: r.get(12)?,
                snoozed: r.get(13)?,
                prompted_at: r.get(14)?,
                pinned: r.get(15)?,
                seen_at: r.get(16)?,
                spend: Spend {
                    cost: r.get(17)?,
                    input: r.get::<_, i64>(18)? as u64,
                    output: r.get::<_, i64>(19)? as u64,
                    cached: r.get::<_, i64>(20)? as u64,
                },
                forked_from: r
                    .get::<_, Option<String>>(21)?
                    .zip(r.get::<_, Option<String>>(22)?)
                    .map(|(thread_id, entry_id)| ForkedFrom { thread_id, entry_id }),
                locked: r.get(23)?,
                parent_service: r.get(24)?,
                snoozed_until: r.get(25)?,
                ..Default::default()
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_tools(&self, id: &str, tools: &[String]) -> Result<()> {
        self.conn.execute("UPDATE threads SET tools = ?2 WHERE id = ?1", params![id, serde_json::to_string(tools)?])?;
        Ok(())
    }

    pub fn thread_tools(&self, id: &str) -> Result<Vec<String>> {
        let json: Option<Option<String>> = self.conn.query_row("SELECT tools FROM threads WHERE id = ?1", [id], |r| r.get(0)).optional()?;
        Ok(json.flatten().and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default())
    }

    pub fn add_ask(&self, thread_id: &str, ask: &Ask, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO asks (thread_id, id, json, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![thread_id, ask.id, serde_json::to_string(ask)?, now],
        )?;
        Ok(())
    }

    pub fn take_ask(&self, thread_id: &str, ask_id: &str) -> Result<Option<Ask>> {
        let json: Option<String> = self
            .conn
            .query_row("SELECT json FROM asks WHERE thread_id = ?1 AND id = ?2", params![thread_id, ask_id], |r| r.get(0))
            .optional()?;
        self.conn.execute("DELETE FROM asks WHERE thread_id = ?1 AND id = ?2", params![thread_id, ask_id])?;
        Ok(json.map(|j| serde_json::from_str(&j)).transpose()?)
    }

    pub fn set_prompted(&self, id: &str, model: Option<&str>, effort: Option<&str>, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE threads SET prompted_at = ?2, model = COALESCE(?3, model), effort = COALESCE(?4, effort) WHERE id = ?1",
            params![id, now, model, effort],
        )?;
        Ok(())
    }

    pub fn set_prompt_title_unless_named(&self, id: &str, prompt: &str) -> Result<()> {
        self.conn.execute("UPDATE threads SET name = ?2 WHERE id = ?1 AND name IS NULL", params![id, prompt_title(prompt)])?;
        Ok(())
    }

    pub fn set_model(&self, id: &str, model: Option<&str>, effort: Option<&str>) -> Result<()> {
        self.conn.execute("UPDATE threads SET model = ?2, effort = ?3 WHERE id = ?1", params![id, model, effort])?;
        Ok(())
    }

    pub fn set_last_run(&self, id: &str, ms: i64) -> Result<()> {
        self.conn.execute("UPDATE threads SET last_run_ms = ?2 WHERE id = ?1", params![id, ms])?;
        Ok(())
    }

    pub fn set_working(&self, id: &str, working: bool) -> Result<bool> {
        let sql = if working {
            "UPDATE threads SET resumes = 0 WHERE id = ?1 AND resumes IS NULL"
        } else {
            "UPDATE threads SET resumes = NULL WHERE id = ?1 AND resumes IS NOT NULL"
        };
        Ok(self.conn.execute(sql, [id])? == 1)
    }

    pub fn cut_off_unless_copied(&self, data: &Path) -> Result<Vec<String>> {
        let data = data.to_string_lossy();
        let owner: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key = 'data_dir'", [], |r| r.get(0)).optional()?;
        if owner.as_deref() != Some(&*data) {
            self.conn.execute("UPDATE threads SET resumes = NULL", [])?;
            self.conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('data_dir', ?1)", [data])?;
        }
        let mut stmt = self.conn.prepare("SELECT id FROM threads WHERE resumes IS NOT NULL")?;
        Ok(stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn count_resume(&self, id: &str) -> Result<Option<u32>> {
        let sql = "UPDATE threads SET resumes = resumes + 1 WHERE id = ?1 AND resumes IS NOT NULL RETURNING resumes";
        Ok(self.conn.query_row(sql, [id], |r| r.get(0)).optional()?)
    }

    pub fn forget_resumes(&self) -> Result<()> {
        self.conn.execute("UPDATE threads SET resumes = 0 WHERE resumes IS NOT NULL", [])?;
        Ok(())
    }

    pub fn set_archived(&self, id: &str, archived: bool, now: i64) -> Result<()> {
        let n = self.conn.execute("UPDATE threads SET archived_at = ?2 WHERE id = ?1", params![id, archived.then_some(now)])?;
        anyhow::ensure!(n == 1, "no such thread");
        Ok(())
    }

    pub fn unarchive(&self, id: &str) -> Result<bool> {
        let n = self.conn.execute("UPDATE threads SET archived_at = NULL WHERE id = ?1 AND archived_at IS NOT NULL", [id])?;
        Ok(n == 1)
    }

    pub fn set_archive_when_done(&self, id: &str, archive: bool) -> Result<()> {
        self.conn.execute("UPDATE threads SET archive_when_done = ?2 WHERE id = ?1", params![id, archive])?;
        Ok(())
    }

    pub fn archive_when_done(&self, id: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT archive_when_done FROM threads WHERE id = ?1", [id], |r| r.get(0)).optional()?.unwrap_or(false))
    }

    pub fn snooze(&self, id: &str, until: Option<i64>) -> Result<()> {
        let n = self.conn.execute("UPDATE threads SET snoozed_at = updated_at, snoozed_until = ?2 WHERE id = ?1", params![id, until])?;
        anyhow::ensure!(n == 1, "no such thread");
        Ok(())
    }

    pub fn wake(&self, id: &str) -> Result<()> {
        let n = self.conn.execute("UPDATE threads SET snoozed_at = NULL, snoozed_until = NULL WHERE id = ?1", [id])?;
        anyhow::ensure!(n == 1, "no such thread");
        Ok(())
    }

    pub fn wake_due_as_unread(&self, now: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE threads SET seen_at = IIF(updated_at <= snoozed_at AND archived_at IS NULL, NULL, seen_at), snoozed_at = NULL, snoozed_until = NULL
             WHERE snoozed_until <= ?1",
            [now],
        )?)
    }

    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        let n = self.conn.execute("UPDATE threads SET pinned = ?2 WHERE id = ?1", params![id, pinned])?;
        anyhow::ensure!(n == 1, "no such thread");
        Ok(())
    }

    pub fn set_name(&self, id: &str, name: &str) -> Result<()> {
        let n = self.conn.execute("UPDATE threads SET name = ?2, renamed = 1 WHERE id = ?1", params![id, name])?;
        anyhow::ensure!(n == 1, "no such thread");
        Ok(())
    }

    pub fn set_title_unless_renamed(&self, id: &str, title: &str) -> Result<()> {
        self.conn.execute("UPDATE threads SET name = ?2 WHERE id = ?1 AND renamed = 0", params![id, title])?;
        Ok(())
    }

    pub fn set_message_pin(&self, thread_id: &str, entry_id: &str, pinned: bool) -> Result<()> {
        anyhow::ensure!(self.thread_cwd(thread_id)?.is_some(), "no such thread");
        let sql = if pinned {
            "INSERT OR IGNORE INTO message_pins (thread_id, entry_id) VALUES (?1, ?2)"
        } else {
            "DELETE FROM message_pins WHERE thread_id = ?1 AND entry_id = ?2"
        };
        self.conn.execute(sql, params![thread_id, entry_id])?;
        Ok(())
    }

    pub fn set_seen(&self, id: &str, updated_at: i64) -> Result<bool> {
        let n = self
            .conn
            .execute("UPDATE threads SET seen_at = ?2 WHERE id = ?1 AND (seen_at IS NULL OR seen_at < ?2)", params![id, updated_at])?;
        Ok(n == 1)
    }

    pub fn local_parent(&self, id: &str) -> Result<Option<String>> {
        let p: Option<Option<String>> =
            self.conn.query_row("SELECT parent_id FROM threads WHERE id = ?1 AND parent_service IS NULL", [id], |r| r.get(0)).optional()?;
        Ok(p.flatten())
    }

    pub fn set_parent_service(&self, id: &str, host: &str) -> Result<()> {
        let n = self.conn.execute("UPDATE threads SET parent_service = ?2 WHERE id = ?1", params![id, host])?;
        anyhow::ensure!(n == 1, "no such thread");
        Ok(())
    }

    pub fn add_remote_child(&self, c: &RemoteChild) -> Result<()> {
        self.conn.execute(
            "INSERT INTO remote_children (thread_id, parent_id, host, name, report, notify, seen, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![c.thread_id, c.parent_id, c.host, c.name, word(c.report)?, word(c.notify)?, c.seen, c.state.as_str()],
        )?;
        Ok(())
    }

    pub fn remote_child(&self, thread_id: &str) -> Result<Option<RemoteChild>> {
        Ok(self.remote_children_where("thread_id = ?1", thread_id)?.pop())
    }

    pub fn remote_children(&self, parent_id: &str) -> Result<Vec<RemoteChild>> {
        self.remote_children_where("parent_id = ?1", parent_id)
    }

    pub fn awaited_remote_children(&self) -> Result<Vec<RemoteChild>> {
        self.remote_children_where("state <> ?1", Awaited::Settled.as_str())
    }

    fn remote_children_where(&self, filter: &str, value: &str) -> Result<Vec<RemoteChild>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT thread_id, parent_id, host, name, report, notify, seen, state FROM remote_children WHERE {filter} ORDER BY rowid"
        ))?;
        let rows = stmt.query_map([value], |r| {
            Ok(RemoteChild {
                thread_id: r.get(0)?,
                parent_id: r.get(1)?,
                host: r.get(2)?,
                name: r.get(3)?,
                report: parse(r.get(4)?),
                notify: parse(r.get(5)?),
                seen: r.get(6)?,
                state: Awaited::parse(&r.get::<_, String>(7)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn awaiting_remote(&self) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT DISTINCT parent_id FROM remote_children WHERE state = ?1")?;
        let rows = stmt.query_map([Awaited::Working.as_str()], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_remote_state(&self, thread_id: &str, state: Awaited) -> Result<bool> {
        let n = self.conn.execute("UPDATE remote_children SET state = ?2 WHERE thread_id = ?1", params![thread_id, state.as_str()])?;
        Ok(n == 1)
    }

    pub fn set_remote_settled(&self, thread_id: &str, seen: Option<&str>, name: Option<&str>, state: Awaited) -> Result<()> {
        self.conn.execute(
            "UPDATE remote_children SET seen = ?2, name = COALESCE(?3, name), state = ?4 WHERE thread_id = ?1",
            params![thread_id, seen, name, state.as_str()],
        )?;
        Ok(())
    }

    pub fn remove_remote_child(&self, thread_id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM remote_children WHERE thread_id = ?1", [thread_id])?;
        Ok(())
    }

    pub fn thread_locked(&self, id: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT locked FROM threads WHERE id = ?1", [id], |r| r.get(0)).optional()?.unwrap_or(false))
    }

    pub fn set_report(&self, id: &str, report: Report, notify: Notify) -> Result<()> {
        self.conn.execute("UPDATE threads SET report = ?2, notify = ?3 WHERE id = ?1", params![id, word(report)?, word(notify)?])?;
        Ok(())
    }

    pub fn report(&self, id: &str) -> Result<(Report, Notify)> {
        let (report, notify): (Option<String>, Option<String>) =
            self.conn.query_row("SELECT report, notify FROM threads WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok((parse(report), parse(notify)))
    }

    pub fn family(&self, id: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "WITH RECURSIVE f(id) AS (SELECT ?1 UNION SELECT t.id FROM threads t JOIN f ON t.parent_id = f.id) SELECT id FROM f",
        )?;
        Ok(stmt.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn depth(&self, id: &str) -> Result<usize> {
        let mut depth = 0;
        let mut cur = self.local_parent(id)?;
        while let Some(p) = cur {
            depth += 1;
            if depth > 64 {
                break;
            }
            cur = self.local_parent(&p)?;
        }
        Ok(depth)
    }

    pub fn last_answer(&self, thread_id: &str) -> Result<Option<Assistant>> {
        let mut stmt = self.conn.prepare("SELECT seq, id, parent_id, at, json FROM entries WHERE thread_id = ?1 ORDER BY seq DESC")?;
        let mut rows = stmt.query([thread_id])?;
        let mut next: Option<String> = None;
        while let Some(r) = rows.next()? {
            let on_another_branch = next.is_some() && next.as_deref() != Some(r.get_ref("id")?.as_str()?);
            if on_another_branch {
                continue;
            }
            let entry = entry(r, r.get_ref("json")?.as_str()?)?;
            next = match entry.body {
                Body::Assistant(answer) => return Ok(Some(answer)),
                Body::User { .. } => None,
                _ => entry.parent_id,
            };
            if next.is_none() {
                break;
            }
        }
        Ok(None)
    }

    pub fn conversation(&self, thread_id: &str) -> Result<(Vec<String>, Option<String>)> {
        let entries = self.get_thread(thread_id)?.ok_or_else(|| anyhow::anyhow!("no such thread"))?;
        let branch = current_branch(&entries);
        let said = |text: &String| !text.trim().is_empty();
        let prompts = branch.iter().filter_map(|e| match &e.body {
            Body::User { content } => Some(text_of(content)).filter(said),
            _ => None,
        });
        let reply = branch.iter().rev().copied().filter_map(answer).find_map(final_reply).filter(said);
        Ok((prompts.collect(), reply))
    }

    pub fn search(&self, query: &str, limit: u64) -> Result<Vec<SearchHit>> {
        // Quote each word so punctuation in the query can't break FTS5's syntax.
        let terms: Vec<String> = query.split_whitespace().map(|w| format!("\"{}\"*", w.replace('"', "\"\""))).collect();
        if terms.is_empty() {
            return Ok(vec![]);
        }
        // `snippet` can't be aggregated, so the best rows come out message by message and
        // the first one per thread wins.
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, snippet(entries_fts, 1, '', '', '\u{2026}', 16)
             FROM entries_fts WHERE entries_fts MATCH ?1 ORDER BY rank LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![terms.join(" "), (limit * 20) as i64], |r| {
            Ok(SearchHit { thread_id: r.get(0)?, snippet: r.get::<_, String>(1)?.split_whitespace().collect::<Vec<_>>().join(" ") })
        })?;
        let mut hits: Vec<SearchHit> = vec![];
        for hit in rows {
            let hit = hit?;
            if !hits.iter().any(|h| h.thread_id == hit.thread_id) {
                hits.push(hit);
            }
            if hits.len() as u64 >= limit {
                break;
            }
        }
        Ok(hits)
    }

    pub fn delete_thread(&self, id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM entries WHERE thread_id = ?1", [id])?;
        self.conn.execute("DELETE FROM entries_fts WHERE thread_id = ?1", [id])?;
        self.conn.execute("DELETE FROM asks WHERE thread_id = ?1", [id])?;
        self.conn.execute("DELETE FROM message_pins WHERE thread_id = ?1", [id])?;
        self.conn.execute("DELETE FROM remote_children WHERE parent_id = ?1", [id])?;
        let n = self.conn.execute("DELETE FROM threads WHERE id = ?1", [id])?;
        anyhow::ensure!(n == 1, "no such thread");
        Ok(())
    }

    pub fn create_thread(
        &self,
        id: &str,
        project_id: &str,
        cwd: &str,
        parent: Option<&str>,
        name: Option<&str>,
        now: i64,
    ) -> Result<ThreadSummary> {
        self.conn.execute(
            "INSERT INTO threads (id, project_id, cwd, parent_id, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![id, project_id, cwd, parent, name, now],
        )?;
        Ok(ThreadSummary {
            id: id.into(),
            project_id: Some(project_id.into()),
            cwd: cwd.into(),
            name: name.map(str::to_owned),
            created_at: now,
            updated_at: now,
            parent_id: parent.map(str::to_owned),
            ..Default::default()
        })
    }

    pub fn fork_thread(&self, src: &str, entry_id: &str, id: &str, now: i64) -> Result<ThreadSummary> {
        let entries = self.get_thread(src)?.ok_or_else(|| anyhow::anyhow!("no such thread"))?;
        let branch = transcript::branch(&entries, entry_id);
        anyhow::ensure!(!branch.is_empty(), "no such entry in the thread");
        let unread = branch.iter().any(|e| e.body == Body::Unknown);
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO threads (id, project_id, cwd, name, model, effort, tools, locked, created_at, updated_at, forked_from, forked_at)
             SELECT ?1, project_id, cwd, name, model, effort, tools, locked AND ?2, ?3, ?3, id, ?4 FROM threads WHERE id = ?5",
            params![id, unread, now, entry_id, src],
        )?;
        for (seq, e) in branch.iter().enumerate() {
            tx.prepare_cached(
                "INSERT INTO entries (thread_id, seq, id, parent_id, at, kind, json)
                 SELECT ?1, ?2, id, parent_id, at, kind, json FROM entries WHERE thread_id = ?3 AND seq = ?4",
            )?
            .execute(params![id, seq as i64, src, e.seq as i64])?;
            index_text(&tx, id, &e.body)?;
        }
        tx.commit()?;
        self.thread(id)?.ok_or_else(|| anyhow::anyhow!("fork vanished"))
    }

    pub fn is_user_message(&self, thread_id: &str, entry_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM entries WHERE thread_id = ?1 AND id = ?2 AND kind = 'user')",
            params![thread_id, entry_id],
            |r| r.get(0),
        )?)
    }

    pub fn thread_model(&self, id: &str) -> Result<(Option<String>, Option<String>)> {
        let row = self.conn.query_row("SELECT model, effort FROM threads WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)));
        Ok(row.optional()?.unwrap_or_default())
    }

    pub fn thread_cwd(&self, id: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT cwd FROM threads WHERE id = ?1", [id], |r| r.get(0)).optional()?)
    }

    pub fn get_thread(&self, id: &str) -> Result<Option<Vec<Entry>>> {
        if self.thread_cwd(id)?.is_none() {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare("SELECT seq, id, parent_id, at, json FROM entries WHERE thread_id = ?1 ORDER BY seq")?;
        let entries = stmt.query_map([id], |r| entry(r, r.get_ref(4)?.as_str()?))?;
        Ok(Some(entries.collect::<rusqlite::Result<_>>()?))
    }

    pub fn for_clients(&self, thread_id: &str, after: Option<&EntryRef>, bytes: usize) -> Result<Option<ForClients>> {
        if self.thread_cwd(thread_id)?.is_none() {
            return Ok(None);
        }
        let mut entry_at = self.conn.prepare("SELECT 1 FROM entries WHERE thread_id = ?1 AND seq = ?2 AND id = ?3")?;
        let after = match after {
            Some(after) if entry_at.exists(params![thread_id, after.seq as i64, after.id])? => Some(after.seq),
            _ => None,
        };
        let mut stmt =
            self.conn.prepare("SELECT seq, id, parent_id, at, kind, json FROM entries WHERE thread_id = ?1 AND seq > ?2 ORDER BY seq")?;
        let mut rows = stmt.query(params![thread_id, after.map_or(-1, |seq| seq as i64)])?;
        let (mut entries, mut images, mut read) = (vec![], vec![], 0);
        while read < bytes
            && let Some(r) = rows.next()?
        {
            let (kind, json) = (r.get_ref(4)?.as_str()?, r.get_ref(5)?.as_str()?);
            read += json.len();
            let body = match stored_for_clients(kind, json) {
                Some(body) => body,
                None => {
                    let entry = entry(r, json)?;
                    images.extend(entry.message_images().into_iter().map(str::to_owned));
                    serde_json::value::to_raw_value(&entry.for_clients().body)?
                }
            };
            entries.push(StoredEntry { seq: r.get::<_, i64>(0)? as u64, id: r.get(1)?, parent_id: r.get(2)?, at: r.get(3)?, body });
        }
        Ok(Some(ForClients { entries, after, images }))
    }

    pub fn append_entry(&self, thread_id: &str, mut entry: Entry, now: i64) -> Result<Entry> {
        let tx = self.conn.unchecked_transaction()?;
        let exists: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM threads WHERE id = ?1)", [thread_id], |r| r.get(0))?;
        anyhow::ensure!(exists, "no such thread");
        let seq: i64 = tx.query_row("SELECT COALESCE(MAX(seq) + 1, 0) FROM entries WHERE thread_id = ?1", [thread_id], |r| r.get(0))?;
        entry.seq = seq as u64;
        insert_entry(&tx, thread_id, &entry)?;
        index_text(&tx, thread_id, &entry.body)?;
        if let Some((provider, model, usage)) = used(&entry.body) {
            add_usage(&tx, entry.at, provider, model, usage)?;
            add_spend(&tx, thread_id, usage)?;
        }
        if !matches!(entry.body, Body::Store { .. }) {
            tx.execute("UPDATE threads SET updated_at = ?2 WHERE id = ?1", params![thread_id, now])?;
        }
        if matches!(entry.body, Body::User { .. }) {
            self.set_archive_when_done(thread_id, false)?;
        }
        tx.commit()?;
        Ok(entry)
    }

    /// Count a request of the thread's that left no entry (`Out::Spent`).
    pub fn spend(&self, thread_id: &str, at: i64, provider: &str, model: &str, usage: &Usage) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        add_usage(&tx, at, provider, model, usage)?;
        add_spend(&tx, thread_id, usage)?;
        Ok(tx.commit()?)
    }

    pub fn add_key(&self, name: &str, hash: &str, at: i64) -> Result<()> {
        anyhow::ensure!(!name.trim().is_empty(), "a key needs a name");
        let added =
            self.conn.execute("INSERT OR IGNORE INTO api_keys (name, hash, created_at) VALUES (?1, ?2, ?3)", params![name, hash, at])?;
        anyhow::ensure!(added == 1, "a key named {name:?} exists; revoke it first");
        Ok(())
    }

    pub fn key_name(&self, hash: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT name FROM api_keys WHERE hash = ?1", [hash], |r| r.get(0)).optional()?)
    }

    pub fn keys(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare("SELECT name, created_at FROM api_keys ORDER BY created_at")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn revoke_key(&self, name: &str) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM api_keys WHERE name = ?1", [name])? == 1)
    }

    pub fn service_id(&self) -> Result<String> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        self.conn.execute("INSERT OR IGNORE INTO meta (key, value) VALUES ('service_id', ?1)", [&id])?;
        Ok(self.conn.query_row("SELECT value FROM meta WHERE key = 'service_id'", [], |r| r.get(0))?)
    }

    pub fn add_proxy_samples(&self, at: i64, samples: &[(&str, &str, f64)], keep_from: i64) -> Result<()> {
        let mut add = self.conn.prepare_cached("INSERT OR REPLACE INTO proxy_samples (at, account, name, used) VALUES (?1, ?2, ?3, ?4)")?;
        for (account, name, used) in samples {
            add.execute(params![at, account, name, used])?;
        }
        self.conn.execute("DELETE FROM proxy_samples WHERE at < ?1", [keep_from])?;
        Ok(())
    }

    pub fn proxy_samples(&self, since: i64, until: i64, bucket: i64) -> Result<Vec<ProxySample>> {
        anyhow::ensure!(bucket > 0, "bucket must be positive");
        let mut stmt = self.conn.prepare(
            "SELECT ?1 + ((at - ?1) / ?3) * ?3 AS start, account, name, MAX(used)
             FROM proxy_samples WHERE at >= ?1 AND at < ?2
             GROUP BY start, account, name ORDER BY start",
        )?;
        let rows = stmt.query_map(params![since, until, bucket], |r| {
            Ok(ProxySample { start: r.get(0)?, account: r.get(1)?, limit: r.get(2)?, used: r.get(3)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn usage(&self, since: i64, until: i64, bucket: i64) -> Result<Vec<UsageBucket>> {
        anyhow::ensure!(bucket > 0, "bucket must be positive");
        let mut stmt = self.conn.prepare(
            "SELECT ?1 + ((at - ?1) / ?3) * ?3 AS start, provider, model,
                    SUM(input), SUM(output), SUM(cache_read), SUM(cache_write), SUM(cost), COUNT(*)
             FROM usage WHERE at >= ?1 AND at < ?2
             GROUP BY start, provider, model ORDER BY start",
        )?;
        let rows = stmt.query_map(params![since, until, bucket], |r| {
            Ok(UsageBucket {
                start: r.get(0)?,
                provider: r.get(1)?,
                model: r.get(2)?,
                input: r.get::<_, i64>(3)? as u64,
                output: r.get::<_, i64>(4)? as u64,
                cache_read: r.get::<_, i64>(5)? as u64,
                cache_write: r.get::<_, i64>(6)? as u64,
                cost: r.get(7)?,
                messages: r.get::<_, i64>(8)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn put_blob(&self, mime: &str, bytes: &[u8]) -> Result<String> {
        let id: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        self.conn.execute("INSERT OR IGNORE INTO blobs (id, mime, bytes) VALUES (?1, ?2, ?3)", params![id, mime, bytes])?;
        Ok(id)
    }

    pub fn image_size(&self, id: &str) -> Result<Option<[u32; 2]>> {
        let mut stmt = self.conn.prepare_cached("SELECT width, height FROM blob_sizes WHERE id = ?1")?;
        Ok(stmt.query_row([id], |r| Ok([r.get(0)?, r.get(1)?])).optional()?)
    }

    pub fn put_image_sizes(&self, sizes: &ImageSizes) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (id, [w, h]) in sizes {
            tx.execute("INSERT OR IGNORE INTO blob_sizes (id, width, height) VALUES (?1, ?2, ?3)", params![id, w, h])?;
        }
        Ok(tx.commit()?)
    }

    pub fn blob(&self, id: &str) -> Result<Option<(String, Vec<u8>)>> {
        Ok(self.conn.query_row("SELECT mime, bytes FROM blobs WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
    }
}

fn entry(row: &Row, json: &str) -> rusqlite::Result<Entry> {
    Ok(Entry {
        seq: row.get::<_, i64>("seq")? as u64,
        id: row.get("id")?,
        parent_id: row.get("parent_id")?,
        at: row.get("at")?,
        body: serde_json::from_str(json).unwrap_or(Body::Unknown),
    })
}

fn word<T: serde::Serialize>(value: T) -> Result<Option<String>> {
    Ok(serde_json::to_value(value)?.as_str().map(str::to_owned))
}

fn parse<T: serde::de::DeserializeOwned + Default>(s: Option<String>) -> T {
    s.and_then(|s| serde_json::from_value(Value::String(s)).ok()).unwrap_or_default()
}

fn current_branch(entries: &[Entry]) -> Vec<&Entry> {
    entries.last().map(|last| transcript::branch(entries, &last.id)).unwrap_or_default()
}

fn answer(entry: &Entry) -> Option<&Assistant> {
    if let Body::Assistant(a) = &entry.body { Some(a) } else { None }
}

pub fn final_reply(a: &Assistant) -> Option<String> {
    matches!(a.stop, Stop::End | Stop::MaxTokens).then(|| text_of(&a.content))
}

fn insert_entry(conn: &Connection, thread_id: &str, entry: &Entry) -> Result<()> {
    let json = serde_json::to_value(&entry.body)?;
    let kind = json.get("type").and_then(Value::as_str).unwrap_or_default();
    conn.prepare_cached("INSERT INTO entries (thread_id, seq, id, parent_id, at, kind, json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?
        .execute(params![thread_id, entry.seq as i64, entry.id, entry.parent_id, entry.at, kind, json.to_string()])?;
    Ok(())
}

fn index_text(conn: &Connection, thread_id: &str, body: &Body) -> Result<()> {
    let text = match body {
        Body::User { content } => text_of(content),
        Body::Assistant(a) => text_of(&a.content),
        _ => return Ok(()),
    };
    if !text.trim().is_empty() {
        conn.prepare_cached("INSERT INTO entries_fts (thread_id, text) VALUES (?1, ?2)")?.execute(params![thread_id, text])?;
    }
    Ok(())
}

fn used(body: &Body) -> Option<(&str, &str, &Usage)> {
    match body {
        // MUST KILL: type: agent-closed turns are told by empty provider and zero usage; give them a marker of their own
        Body::Assistant(a) if a.provider.is_empty() && a.usage == Usage::default() => None,
        Body::Assistant(a) => Some((&a.provider, &a.model, &a.usage)),
        Body::Compaction { model, usage, .. } => Some((maker(model), model, usage)),
        _ => None,
    }
}

fn add_usage(conn: &Connection, at: i64, provider: &str, model: &str, usage: &Usage) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO usage (at, provider, model, input, output, cache_read, cache_write, cost) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![
        at,
        provider,
        model,
        usage.input as i64,
        usage.output as i64,
        usage.cache_read as i64,
        usage.cache_write as i64,
        usage.cost.total()
    ])?;
    Ok(())
}

fn add_spend(conn: &Connection, thread_id: &str, usage: &Usage) -> Result<()> {
    conn.prepare_cached(
        "UPDATE threads SET spend_cost = spend_cost + ?2, spend_input = spend_input + ?3, spend_output = spend_output + ?4,
                            spend_cached = spend_cached + ?5
         WHERE id = ?1",
    )?
    .execute(params![thread_id, usage.cost.total(), usage.prompt() as i64, usage.output as i64, usage.cache_read as i64])?;
    Ok(())
}

// MUST KILL: type: Body::Compaction names no provider, so its usage is filed under one guessed from the model id; store the provider
fn maker(model: &str) -> &'static str {
    let o_series = model.strip_prefix('o').is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    if model.starts_with("claude") {
        "anthropic"
    } else if model.starts_with("gpt") || model.starts_with("codex") || o_series {
        "openai"
    } else if model.starts_with("gemini") {
        "google"
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirigent_protocol::Question;
    use dirigent_protocol::transcript::{Api, Block, Cost, Notice, ToolResult};
    use serde_json::json;

    fn entry(id: &str, parent: Option<&str>, at: i64, body: Body) -> Entry {
        Entry { seq: 0, id: id.into(), parent_id: parent.map(str::to_owned), at, body }
    }

    fn user(id: &str, parent: Option<&str>, text: &str) -> Entry {
        entry(id, parent, 1, Body::User { content: vec![Block::text(text)] })
    }

    fn reply(id: &str, parent: &str, at: i64, stop: Stop, text: &str, input: u64, cost: f64) -> Entry {
        let usage = Usage { input, output: 10, cache_read: 100, cache_write: 5, cost: Cost { input: cost, ..Cost::default() } };
        let content = vec![Block::Thinking { text: "hm".into(), signature: None, redacted: false }, Block::text(text)];
        let a = Assistant {
            content,
            model: "m".into(),
            provider: "anthropic".into(),
            api: Api::Anthropic,
            effort: None,
            usage,
            stop,
            error: None,
            duration_ms: 0,
        };
        entry(id, Some(parent), at, Body::Assistant(a))
    }

    fn by_id(s: &Storage, id: &str) -> ThreadSummary {
        s.list_threads().unwrap().into_iter().find(|t| t.id == id).unwrap()
    }

    #[test]
    fn a_db_of_pis_is_refused_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("service.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, thinking_level TEXT); INSERT INTO threads VALUES ('t', 'high')")
            .unwrap();
        drop(conn);
        let before = std::fs::read(&db).unwrap();
        let refused = Storage::open(&db).err().expect("a db of pi's is not opened").to_string();
        assert!(refused.ends_with("is from Dirigent 0.0.9 or older: start Dirigent 0.0.10 on it once, which converts it"), "{refused}");
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }

    #[test]
    fn asks_and_tools_live_with_the_thread() {
        let s = Storage::in_memory().unwrap();
        s.create_thread("t1", "p", "/x", None, None, 0).unwrap();
        assert!(s.thread_tools("t1").unwrap().is_empty());
        s.set_tools("t1", &["ask_user".into()]).unwrap();
        assert_eq!(s.thread_tools("t1").unwrap(), ["ask_user"]);
        assert_eq!(s.report("t1").unwrap(), (Report::Reply, Notify::Asap));
        s.set_report("t1", Report::Done, Notify::WhenIdle).unwrap();
        assert_eq!(s.report("t1").unwrap(), (Report::Done, Notify::WhenIdle));
        let ask =
            Ask { id: "a1".into(), questions: vec![Question { text: "db?".into(), options: vec![], allow_custom: false, multi: false }] };
        s.add_ask("t1", &ask, 5).unwrap();
        assert_eq!(s.list_threads().unwrap()[0].asks, vec![ask.clone()]);
        assert_eq!(s.take_ask("t1", "a1").unwrap(), Some(ask));
        assert_eq!(s.take_ask("t1", "a1").unwrap(), None);
        assert!(!s.list_threads().unwrap()[0].asking());
    }

    #[test]
    fn adding_a_path_twice_keeps_one_project() {
        let s = Storage::in_memory().unwrap();
        let first = s.get_or_add_project("p1", "/x", None, 1).unwrap();
        assert_eq!(s.get_or_add_project("p2", "/x", None, 2).unwrap(), first);
        assert_eq!(s.list_projects().unwrap(), [first]);
        s.remove_project("p1", 3).unwrap();
        assert_eq!(s.get_or_add_project("p3", "/x", None, 4).unwrap().id, "p3");
    }

    #[test]
    fn roundtrip_thread_and_entries() {
        let s = Storage::in_memory().unwrap();
        s.get_or_add_project("p1", "/x", Some("github.com/a/b"), 9).unwrap();
        s.create_thread("t1", "p1", "/x", None, None, 10).unwrap();
        s.set_prompted("t1", Some("claude-opus-5-5"), Some("high"), 10).unwrap();
        s.set_prompt_title_unless_named("t1", "  hello  \nworld").unwrap();
        assert_eq!(s.list_threads().unwrap()[0].name.as_deref(), Some("hello"));
        s.set_prompted("t1", None, Some("low"), 10).unwrap();
        s.set_prompt_title_unless_named("t1", "later").unwrap();
        assert_eq!(s.list_threads().unwrap()[0].name.as_deref(), Some("hello"));
        let blob = s.put_blob("image/png", &[1, 2, 3]).unwrap();
        assert_eq!(blob, "039058c6f2c0cb492c533b0a4d14ef77cc0f78abccced5287d84a1a2011cfb81");
        assert_eq!(s.put_blob("image/png", &[1, 2, 3]).unwrap(), blob);
        assert_eq!(s.blob(&blob).unwrap(), Some(("image/png".to_owned(), vec![1, 2, 3])));

        let image = Block::image("image/png", blob);
        let call =
            Block::ToolCall { id: "c".into(), name: "edit".into(), input: json!({"path":"a.rs","edits":[{"oldText":"x","newText":"y"}]}) };
        let calls = Assistant {
            content: vec![call],
            model: "claude-opus-5-5".into(),
            provider: "anthropic".into(),
            api: Api::Anthropic,
            effort: Some("high".into()),
            usage: Usage::default(),
            stop: Stop::ToolUse,
            error: None,
            duration_ms: 5,
        };
        let result =
            ToolResult { call_id: "c".into(), tool: "edit".into(), content: vec![Block::text("ok")], is_error: false, duration_ms: 3 };
        let appended = [
            entry("a", None, 11, Body::User { content: vec![Block::text("hello\nworld"), image] }),
            entry("b", Some("a"), 12, Body::Assistant(calls)),
            entry("c", Some("b"), 12, Body::ToolResult(result)),
            entry("d", Some("c"), 12, Body::Notice(Notice::Info { text: "moved".into() })),
        ];
        for (seq, e) in appended.iter().enumerate() {
            assert_eq!(s.append_entry("t1", e.clone(), 12).unwrap(), Entry { seq: seq as u64, ..e.clone() });
        }
        let entries = s.get_thread("t1").unwrap().unwrap();
        assert_eq!(entries.iter().map(|e| Entry { seq: 0, ..e.clone() }).collect::<Vec<_>>(), appended);
        let Body::Assistant(a) = &entries[1].body else { panic!("not a reply") };
        assert!(serde_json::to_string(&a.content).unwrap().contains(r#"{"path":"a.rs","edits":[{"oldText":"x","newText":"y"}]}"#));
        let kinds: Vec<String> = s
            .conn
            .prepare("SELECT kind FROM entries ORDER BY seq")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(kinds, ["user", "assistant", "tool_result", "notice"]);

        let threads = s.list_threads().unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!((threads[0].model.as_deref(), threads[0].effort.as_deref()), (Some("claude-opus-5-5"), Some("low")));
        assert_eq!(threads[0].project_id.as_deref(), Some("p1"));
        assert_eq!((threads[0].entry_count, threads[0].updated_at, threads[0].locked), (4, 12, false));
        assert!(s.get_thread("nope").unwrap().is_none());
        let after = |seq, id: &str| {
            let sent = s.for_clients("t1", Some(&EntryRef { seq, id: id.into() }), usize::MAX).unwrap().unwrap();
            (sent.after, sent.entries.into_iter().map(|e| e.id).collect::<Vec<_>>().concat())
        };
        assert_eq!(after(1, "b"), (Some(1), "cd".into()));
        assert_eq!(after(3, "d"), (Some(3), String::new()));
        assert_eq!(after(1, "a"), (None, "abcd".into()), "another entry at that seq");
        assert_eq!(after(4, "e"), (None, "abcd".into()), "no entry at that seq");
        assert!(s.for_clients("nope", Some(&EntryRef { seq: 0, id: "a".into() }), usize::MAX).unwrap().is_none());
        s.set_title_unless_renamed("t1", "Greeting").unwrap();
        assert_eq!(s.list_threads().unwrap()[0].name.as_deref(), Some("Greeting"));
        s.append_entry("t1", entry("w", Some("d"), 21, Body::Store { values: [("k".to_owned(), json!(1))].into() }), 21).unwrap();
        assert_eq!(s.list_threads().unwrap()[0].updated_at, 12);

        s.set_cwd("t1", "/ws/t1", Some("/ws/t1")).unwrap();
        assert_eq!(s.thread_workspace("t1").unwrap().as_deref(), Some("/ws/t1"));
        assert_eq!(s.list_threads().unwrap()[0].cwd, "/ws/t1");
        assert_eq!(s.last_entry_id("t1").unwrap().as_deref(), Some("w"));

        s.remove_project("p1", 13).unwrap();
        assert!(s.list_projects().unwrap().is_empty());
        assert_eq!(s.list_threads().unwrap()[0].project_id, None);
        assert_eq!(s.thread_project_path_incl_deleted("t1").unwrap().as_deref(), Some("/x"));

        s.set_archived("t1", true, 14).unwrap();
        assert!(s.list_threads().unwrap()[0].archived);
        s.set_archived("t1", false, 15).unwrap();
        assert!(!s.list_threads().unwrap()[0].archived);
        assert!(!s.unarchive("t1").unwrap());
        s.set_archived("t1", true, 16).unwrap();
        assert!(s.unarchive("t1").unwrap());
        assert!(!s.list_threads().unwrap()[0].archived);
        s.delete_thread("t1").unwrap();
        assert!(s.list_threads().unwrap().is_empty());
        assert!(s.get_thread("t1").unwrap().is_none());
        assert!(s.delete_thread("t1").is_err());
    }

    #[test]
    fn clients_get_the_entries_that_are_stored_and_their_images() {
        let s = Storage::in_memory().unwrap();
        s.create_thread("t", "p", "/x", None, None, 1).unwrap();
        let image = |blob: &str| Block::image("image/png", blob);
        let mut linked = reply("b", "a", 2, Stop::End, "see ![it](it.png)", 0, 0.);
        if let Body::Assistant(a) = &mut linked.body {
            a.content = vec![Block::Text { text: "see ![it](it.png)".into(), blobs: [("it.png".to_owned(), "linked".to_owned())].into() }];
        }
        let shot = ToolResult { call_id: "c".into(), tool: "x".into(), content: vec![image("shot")], is_error: false, duration_ms: 0 };
        let sent = [
            entry("a", None, 1, Body::User { content: vec![Block::text("look"), image("attached")] }),
            linked,
            reply("c", "b", 3, Stop::ToolUse, "on it", 0, 0.),
            entry("d", Some("c"), 4, Body::ToolResult(shot)),
            entry("e", Some("d"), 5, Body::Notice(Notice::Info { text: "moved".into() })),
        ];
        let stored = sent.map(|e| s.append_entry("t", e, 1).unwrap());
        s.conn.execute("INSERT INTO entries VALUES ('t', 5, 'f', 'e', 6, 'hologram', '{\"type\":\"hologram\"}')", []).unwrap();
        s.conn.execute("INSERT INTO entries VALUES ('t', 6, 'g', 'f', 7, 'assistant', 'no json')", []).unwrap();
        let got = s.for_clients("t", None, usize::MAX).unwrap().unwrap();
        assert_eq!(got.images, ["attached", "linked"], "a tool's images show once it is opened");
        let got: Vec<Entry> = serde_json::from_str(&serde_json::to_string(&got.entries).unwrap()).unwrap();
        let unread =
            [Entry { seq: 5, ..entry("f", Some("e"), 6, Body::Unknown) }, Entry { seq: 6, ..entry("g", Some("f"), 7, Body::Unknown) }];
        assert_eq!(got, stored.into_iter().map(Entry::for_clients).chain(unread).collect::<Vec<_>>());
    }

    #[test]
    fn a_connection_to_read_with_sees_what_the_other_wrote_and_does_not_wait_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("service.db");
        let s = Storage::open(&db).unwrap();
        s.create_thread("t", "p", "/x", None, None, 1).unwrap();
        s.append_entry("t", user("a", None, "hi"), 1).unwrap();
        let writing = s.conn.unchecked_transaction().unwrap();
        writing.execute("DELETE FROM entries", []).unwrap();
        let reader = Storage::open_to_read(&db).unwrap();
        assert_eq!(reader.get_thread("t").unwrap().unwrap().len(), 1);
        writing.commit().unwrap();
        assert!(reader.get_thread("t").unwrap().unwrap().is_empty());
        assert!(reader.set_pinned("t", true).is_err());
    }

    #[test]
    fn fork_copies_a_branch() {
        let s = Storage::in_memory().unwrap();
        s.create_thread("src", "p", "/ws/src", None, Some("Bug hunt"), 1).unwrap();
        s.set_tools("src", &["ask_user".into()]).unwrap();
        s.set_prompted("src", Some("x"), Some("high"), 2).unwrap();
        s.append_entry("src", user("u1", None, "find the bug"), 3).unwrap();
        s.append_entry("src", reply("r1", "u1", 4, Stop::End, "found it", 5, 0.5), 4).unwrap();
        s.append_entry("src", user("u2", None, "find the other bug"), 5).unwrap();
        s.append_entry("src", reply("r2", "u2", 6, Stop::End, "found it", 5, 0.5), 6).unwrap();
        assert!(s.is_user_message("src", "u1").unwrap() && !s.is_user_message("src", "r1").unwrap());

        let fork = s.fork_thread("src", "r1", "f", 10).unwrap();
        assert_eq!(fork.forked_from, Some(ForkedFrom { thread_id: "src".into(), entry_id: "r1".into() }));
        assert_eq!((fork.cwd.as_str(), fork.name.as_deref(), fork.model.as_deref()), ("/ws/src", Some("Bug hunt"), Some("x")));
        assert_eq!((fork.parent_id, fork.workspace, fork.updated_at, fork.effort.as_deref()), (None, None, 10, Some("high")));
        assert_eq!(fork.spend, Spend::default());
        assert_eq!(s.thread_tools("f").unwrap(), ["ask_user"]);
        let source = s.get_thread("src").unwrap().unwrap();
        let entries = s.get_thread("f").unwrap().unwrap();
        assert_eq!(entries.iter().map(|e| (e.seq, e.id.as_str())).collect::<Vec<_>>(), [(0, "u1"), (1, "r1")]);
        assert_eq!(entries[1].body, source[1].body);
        assert_eq!(s.search("find bug", 10).unwrap().len(), 2);
        assert_eq!(s.usage(0, 100, 100).unwrap()[0].messages, 2);
        assert!(s.fork_thread("src", "nope", "g", 10).is_err());

        s.append_entry("src", entry("x", Some("r2"), 7, Body::Unknown), 7).unwrap();
        s.conn.execute("UPDATE threads SET locked = 1 WHERE id = 'src'", []).unwrap();
        assert!(s.thread_locked("src").unwrap() && by_id(&s, "src").locked && !s.thread_locked("f").unwrap());
        assert!(s.fork_thread("src", "x", "locked", 11).unwrap().locked);
        assert!(!s.fork_thread("src", "r2", "free", 11).unwrap().locked);
    }

    #[test]
    fn lineage_snooze_and_search() {
        let s = Storage::in_memory().unwrap();
        s.create_thread("root", "p", "/x", None, None, 1).unwrap();
        s.create_thread("kid", "p", "/x", Some("root"), Some("Review"), 2).unwrap();
        s.create_thread("grandkid", "p", "/x", Some("kid"), None, 3).unwrap();
        assert_eq!(s.depth("root").unwrap(), 0);
        assert_eq!(s.depth("grandkid").unwrap(), 2);
        assert_eq!(s.local_parent("kid").unwrap().as_deref(), Some("root"));
        let mut family = s.family("root").unwrap();
        family.sort();
        assert_eq!(family, ["grandkid", "kid", "root"]);
        assert_eq!(s.family("grandkid").unwrap(), ["grandkid"]);

        s.snooze("root", None).unwrap();
        assert!(by_id(&s, "root").snoozed);
        s.append_entry("root", user("u", None, "find the sqlite bug"), 50).unwrap();
        assert!(!by_id(&s, "root").snoozed);
        s.snooze("root", None).unwrap();
        s.wake("root").unwrap();
        assert!(!by_id(&s, "root").snoozed);

        s.set_pinned("root", true).unwrap();
        s.set_message_pin("root", "u", true).unwrap();
        s.set_message_pin("root", "u", true).unwrap();
        assert!(s.set_message_pin("nope", "u", true).is_err());
        assert!(s.set_seen("root", 50).unwrap());
        assert!(!s.set_seen("root", 50).unwrap());
        assert!(!s.set_seen("root", 40).unwrap());
        let t = by_id(&s, "root");
        assert!(t.pinned && t.seen_at == Some(50) && t.pinned_entries == ["u"]);
        s.set_message_pin("root", "u", false).unwrap();
        assert!(by_id(&s, "root").pinned_entries.is_empty());

        s.append_entry("root", reply("a1", "u", 51, Stop::ToolUse, "looking at storage.rs", 0, 0.), 51).unwrap();
        s.append_entry("root", reply("a2", "a1", 52, Stop::End, "The bug is a missing index on usage.at", 0, 0.), 52).unwrap();
        s.append_entry("kid", user("k", None, "write docs"), 53).unwrap();
        let answered = |id: &str| s.last_answer(id).unwrap().map(|a| (a.stop, text_of(&a.content)));
        assert_eq!(answered("root"), Some((Stop::End, "The bug is a missing index on usage.at".into())));
        assert_eq!(answered("kid"), None);
        assert_eq!(answered("nope"), None);
        s.set_prompted("kid", None, None, 60).unwrap();
        s.set_prompt_title_unless_named("kid", "write docs").unwrap();
        assert_eq!(by_id(&s, "kid").name.as_deref(), Some("Review"));
        assert_eq!(by_id(&s, "kid").prompted_at, Some(60));
        s.append_entry("root", user("u2", Some("a2"), "and again"), 54).unwrap();
        s.append_entry("root", reply("a3", "u2", 55, Stop::Aborted, "The bug is", 0, 0.), 55).unwrap();
        assert_eq!(answered("root"), Some((Stop::Aborted, "The bug is".into())));
        let (prompts, reply) = s.conversation("root").unwrap();
        assert_eq!(prompts, ["find the sqlite bug", "and again"]);
        assert_eq!(reply.as_deref(), Some("The bug is a missing index on usage.at"));
        s.append_entry("root", user("u3", Some("a2"), "once more"), 56).unwrap();
        assert_eq!(s.conversation("root").unwrap().0, ["find the sqlite bug", "once more"]);
        s.set_name("root", "Missing usage index").unwrap();
        assert_eq!(by_id(&s, "root").name.as_deref(), Some("Missing usage index"));
        s.set_title_unless_renamed("root", "Sqlite bug").unwrap();
        assert_eq!(by_id(&s, "root").name.as_deref(), Some("Missing usage index"));
        assert!(s.set_name("nope", "x").is_err());
        let hits = s.search("sqlite", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].thread_id, "root");
        assert!(hits[0].snippet.contains("sqlite"));
        assert_eq!(s.search("docs", 10).unwrap()[0].thread_id, "kid");
        assert!(s.search("hm", 10).unwrap().is_empty());
        assert!(s.search("\"weird) syntax", 10).unwrap().is_empty());
        assert_eq!(s.search("", 10).unwrap().len(), 0);
        s.delete_thread("root").unwrap();
        assert!(s.search("index", 10).unwrap().is_empty());
        s.append_entry("root", user("late", None, "the index again"), 60).unwrap_err();
        assert!(s.search("index", 10).unwrap().is_empty());
    }

    #[test]
    fn a_sub_agent_of_another_hosts_thread_has_no_parent_here() {
        let s = Storage::in_memory().unwrap();
        s.create_thread("root", "p", "/x", None, None, 1).unwrap();
        s.create_thread("kid", "p", "/x", Some("root"), None, 2).unwrap();
        s.create_thread("far", "p", "/x", Some("theirs"), None, 3).unwrap();
        s.set_parent_service("far", "5f0c").unwrap();
        assert!(s.set_parent_service("nope", "5f0c").is_err());
        let far = by_id(&s, "far");
        assert_eq!((far.parent_id.as_deref(), far.parent_service.as_deref()), (Some("theirs"), Some("5f0c")));
        assert_eq!(by_id(&s, "kid").parent_service, None);
        assert_eq!(s.thread("far").unwrap(), Some(far));
        assert_eq!(s.thread("nope").unwrap(), None);
        assert_eq!(s.local_parent("far").unwrap(), None);
        assert_eq!(s.local_parent("kid").unwrap().as_deref(), Some("root"));
        s.create_thread("farkid", "p", "/x", Some("far"), None, 4).unwrap();
        assert_eq!((s.depth("far").unwrap(), s.depth("farkid").unwrap()), (0, 1));
    }

    #[test]
    fn remote_children_live_with_their_parent() {
        let s = Storage::in_memory().unwrap();
        s.create_thread("p", "proj", "/x", None, None, 1).unwrap();
        s.create_thread("q", "proj", "/x", None, None, 1).unwrap();
        let row = |id: &str, parent: &str| RemoteChild {
            thread_id: id.into(),
            parent_id: parent.into(),
            host: "box".into(),
            name: Some("Review".into()),
            report: Report::Done,
            notify: Notify::WhenIdle,
            seen: None,
            state: Awaited::Working,
        };
        s.add_remote_child(&row("r1", "p")).unwrap();
        s.add_remote_child(&row("r2", "p")).unwrap();
        s.add_remote_child(&row("r3", "q")).unwrap();
        assert!(s.add_remote_child(&row("r1", "q")).is_err());
        assert_eq!(s.remote_child("r1").unwrap(), Some(row("r1", "p")));
        assert_eq!(s.remote_children("p").unwrap(), [row("r1", "p"), row("r2", "p")]);
        assert_eq!(s.awaiting_remote().unwrap(), ["p".to_owned(), "q".to_owned()].into());

        s.set_remote_settled("r3", Some("e7"), None, Awaited::Asking).unwrap();
        let asking = RemoteChild { seen: Some("e7".into()), state: Awaited::Asking, ..row("r3", "q") };
        assert_eq!(s.remote_child("r3").unwrap(), Some(asking));
        assert_eq!(s.awaiting_remote().unwrap(), ["p".to_owned()].into());
        s.set_remote_settled("r2", Some("e9"), Some("Renamed"), Awaited::Settled).unwrap();
        assert_eq!(s.remote_child("r2").unwrap().unwrap().name.as_deref(), Some("Renamed"));
        let awaited: Vec<String> = s.awaited_remote_children().unwrap().into_iter().map(|c| c.thread_id).collect();
        assert_eq!(awaited, ["r1", "r3"]);
        assert!(s.set_remote_state("r2", Awaited::Working).unwrap());
        assert!(!s.set_remote_state("nope", Awaited::Working).unwrap());
        assert_eq!(s.awaited_remote_children().unwrap().len(), 3);

        s.remove_remote_child("r3").unwrap();
        assert_eq!(s.remote_child("r3").unwrap(), None);
        s.delete_thread("p").unwrap();
        assert!(s.remote_children("p").unwrap().is_empty());
        assert!(s.awaited_remote_children().unwrap().is_empty());
    }

    #[test]
    fn a_db_from_before_remote_sub_agents_opens() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("service.db");
        let s = Storage::open(&db).unwrap();
        s.create_thread("t", "p", "/x", None, None, 1).unwrap();
        s.conn.execute_batch("ALTER TABLE threads DROP COLUMN parent_service; DROP TABLE remote_children").unwrap();
        drop(s);
        let s = Storage::open(&db).unwrap();
        assert_eq!(by_id(&s, "t").parent_service, None);
        s.set_parent_service("t", "5f0c").unwrap();
        assert_eq!(by_id(&s, "t").parent_service.as_deref(), Some("5f0c"));
        assert!(s.awaited_remote_children().unwrap().is_empty());
    }

    #[test]
    fn a_change_to_what_a_summary_says_names_the_thread_whatever_made_it() {
        let s = Storage::in_memory().unwrap();
        s.get_or_add_project("p", "/x", None, 1).unwrap();
        for id in ["t", "u"] {
            s.create_thread(id, "p", "/x", None, None, 1).unwrap();
        }
        let ask = Ask { id: "a".into(), questions: vec![] };
        let usage = Usage { input: 2, ..Usage::default() };
        let ws = Some("/ws");
        let store = || entry("s", Some("e"), 3, Body::Store { values: Default::default() });
        type Write<'a> = Box<dyn Fn() -> Result<()> + 'a>;
        let writes: Vec<(&str, Write)> = vec![
            ("create", Box::new(|| s.create_thread("v", "p", "/x", Some("t"), None, 1).map(drop))),
            ("parent service", Box::new(|| s.set_parent_service("v", "5f0c"))),
            ("prompted", Box::new(|| s.set_prompted("t", Some("m"), Some("high"), 2))),
            ("prompt title", Box::new(|| s.set_prompt_title_unless_named("t", "hi"))),
            ("title", Box::new(|| s.set_title_unless_renamed("t", "Greeting"))),
            ("name", Box::new(|| s.set_name("t", "Hello"))),
            ("model", Box::new(|| s.set_model("t", Some("n"), None))),
            ("entry", Box::new(|| s.append_entry("t", user("e", None, "hi"), 3).map(drop))),
            ("an entry that is no news", Box::new(|| s.append_entry("t", store(), 3).map(drop))),
            ("spend", Box::new(|| s.spend("t", 3, "p", "m", &usage))),
            ("last run", Box::new(|| s.set_last_run("t", 5))),
            ("ask", Box::new(|| s.add_ask("t", &ask, 4))),
            ("answer", Box::new(|| s.take_ask("t", "a").map(drop))),
            ("pin", Box::new(|| s.set_pinned("t", true))),
            ("pin a message", Box::new(|| s.set_message_pin("t", "e", true))),
            ("unpin a message", Box::new(|| s.set_message_pin("t", "e", false))),
            ("seen", Box::new(|| s.set_seen("t", 3).map(drop))),
            ("snooze", Box::new(|| s.snooze("t", None))),
            ("snooze with a timer", Box::new(|| s.snooze("t", Some(9)))),
            ("the timer's end", Box::new(|| s.wake_due_as_unread(9).map(drop))),
            ("cwd", Box::new(|| s.set_cwd("t", "/ws", ws))),
            ("archive", Box::new(|| s.set_archived("t", true, 6))),
            ("unarchive", Box::new(|| s.unarchive("t").map(drop))),
            ("fork", Box::new(|| s.fork_thread("t", "e", "f", 7).map(drop))),
            ("remove the project", Box::new(|| s.remove_project("p", 8))),
            ("delete", Box::new(|| s.delete_thread("t"))),
        ];
        let list = || s.list_threads().unwrap().into_iter().map(|t| (t.id.clone(), t)).collect::<HashMap<_, _>>();
        let mut held = HashMap::new();
        let mut catch_up = || {
            let (threads, gone) = s.take_changed_threads().unwrap();
            gone.iter().for_each(|id| drop(held.remove(id)));
            held.extend(threads.into_iter().map(|t| (t.id.clone(), t)));
            held.clone()
        };
        assert_eq!(catch_up(), list());
        for (name, write) in writes {
            let before = list();
            write().unwrap();
            assert_ne!(list(), before, "{name} is no change");
            assert_eq!(catch_up(), list(), "{name}");
            assert_eq!(s.take_changed_threads().unwrap(), (vec![], vec![]), "{name}");
        }
    }

    #[test]
    fn a_snoozed_thread_wakes_unread_when_its_timer_ends() {
        let s = Storage::in_memory().unwrap();
        for id in ["timed", "later", "no timer", "went on", "archived"] {
            s.create_thread(id, "p", "/x", None, None, 1).unwrap();
            s.set_seen(id, 1).unwrap();
        }
        s.snooze("timed", Some(100)).unwrap();
        s.snooze("later", Some(200)).unwrap();
        s.snooze("no timer", None).unwrap();
        s.snooze("archived", Some(100)).unwrap();
        s.set_archived("archived", true, 2).unwrap();
        s.snooze("went on", Some(100)).unwrap();
        s.append_entry("went on", user("u", None, "hi"), 50).unwrap();
        s.set_seen("went on", 50).unwrap();
        let state = |id: &str| {
            let t = by_id(&s, id);
            (t.snoozed, t.snoozed_until, t.seen_at)
        };
        assert_eq!(state("went on"), (false, None, Some(50)));

        assert_eq!(s.wake_due_as_unread(99).unwrap(), 0);
        assert_eq!(state("timed"), (true, Some(100), Some(1)));
        s.wake_due_as_unread(100).unwrap();
        assert_eq!(state("timed"), (false, None, None));
        assert_eq!(state("later"), (true, Some(200), Some(1)));
        assert_eq!(state("no timer"), (true, None, Some(1)));
        assert_eq!(state("archived"), (false, None, Some(1)));
        assert_eq!(state("went on"), (false, None, Some(50)));

        s.snooze("later", None).unwrap();
        assert_eq!(s.wake_due_as_unread(300).unwrap(), 0);
        assert!(by_id(&s, "later").snoozed);
    }

    #[test]
    fn service_id_is_made_once() {
        let s = Storage::in_memory().unwrap();
        let id = s.service_id().unwrap();
        assert_eq!(id.len(), 32);
        assert_eq!(s.service_id().unwrap(), id);
    }

    #[test]
    fn proxy_samples_keep_the_slots_peak() {
        let s = Storage::in_memory().unwrap();
        s.add_proxy_samples(100, &[("a", "5h", 0.2), ("a", "7d", 0.1)], 0).unwrap();
        s.add_proxy_samples(100, &[("a", "5h", 0.3)], 0).unwrap();
        s.add_proxy_samples(200, &[("a", "5h", 0.9)], 0).unwrap();
        s.add_proxy_samples(1100, &[("a", "5h", 0.)], 0).unwrap();
        let got = s.proxy_samples(0, 2000, 1000).unwrap();
        let row = |start: i64, limit: &str, used: f64| ProxySample { start, account: "a".into(), limit: limit.into(), used };
        assert_eq!(got, [row(0, "5h", 0.9), row(0, "7d", 0.1), row(1000, "5h", 0.)]);
        s.add_proxy_samples(1200, &[("a", "5h", 0.5)], 1000).unwrap();
        assert_eq!(s.proxy_samples(0, 2000, 1000).unwrap(), [row(1000, "5h", 0.5)]);
    }

    #[test]
    fn usage_is_counted_as_entries_are_appended() {
        let s = Storage::in_memory().unwrap();
        s.create_thread("t1", "p", "/x", None, None, 0).unwrap();
        s.append_entry("t1", user("u", None, "hi"), 1).unwrap();
        s.append_entry("t1", reply("a", "u", 1000, Stop::ToolUse, "", 1, 0.5), 1).unwrap();
        s.append_entry("t1", reply("b", "a", 1500, Stop::ToolUse, "", 2, 0.25), 1).unwrap();
        let usage = Usage { input: 4, output: 10, cache_read: 100, cache_write: 5, cost: Cost { output: 1.0, ..Cost::default() } };
        let compaction =
            Body::Compaction { summary: "so far".into(), first_kept: "b".into(), tokens_before: 9, model: "claude-x".into(), usage };
        s.append_entry("t1", entry("c", Some("b"), 2500, compaction), 1).unwrap();
        s.append_entry("t1", reply("d", "c", 9000, Stop::End, "done", 8, 1.0), 1).unwrap();
        let mut closed = reply("e", "d", 2600, Stop::Aborted, "", 0, 0.);
        if let Body::Assistant(a) = &mut closed.body {
            (a.provider, a.usage) = (String::new(), Usage::default());
        }
        s.append_entry("t1", closed, 1).unwrap();
        let b = s.usage(0, 5000, 1000).unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!((b[0].start, b[0].provider.as_str(), b[0].model.as_str()), (1000, "anthropic", "m"));
        assert_eq!((b[0].input, b[0].cost, b[0].messages), (3, 0.75, 2));
        assert_eq!(
            (b[1].start, b[1].provider.as_str(), b[1].model.as_str(), b[1].input, b[1].cache_read),
            (2000, "anthropic", "claude-x", 4, 100)
        );
        let want = Spend { input: 15 + 4 * 105, output: 40, cached: 400, cost: 2.75 };
        assert_eq!(s.list_threads().unwrap()[0].spend, want);
        s.delete_thread("t1").unwrap();
        assert_eq!(s.usage(0, 10_000, 10_000).unwrap().iter().map(|b| b.messages).sum::<u64>(), 4);
    }

    #[test]
    fn a_request_that_left_no_entry_is_counted_too() {
        let s = Storage::in_memory().unwrap();
        s.create_thread("t1", "p", "/x", None, None, 0).unwrap();
        let usage = Usage { input: 2, output: 1, cache_read: 100, cache_write: 0, cost: Cost { cache_read: 0.5, ..Cost::default() } };
        s.spend("t1", 1000, "anthropic", "m", &usage).unwrap();
        let b = s.usage(0, 5000, 1000).unwrap();
        assert_eq!((b[0].model.as_str(), b[0].cache_read, b[0].cost, b[0].messages), ("m", 100, 0.5, 1));
        assert_eq!(s.list_threads().unwrap()[0].spend, Spend { input: 102, output: 1, cached: 100, cost: 0.5 });
    }
}
