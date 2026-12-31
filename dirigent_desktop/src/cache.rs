use crate::attachments::Attachment;
use crate::drafts::Options;
use crate::input::Content;
use crate::outbox::Change;
use anyhow::Result;
use dirigent_protocol::release::VERSION;
use dirigent_protocol::transcript::{Assistant, Body, Entry};
use dirigent_protocol::{EntryRef, ImageSizes, ListPoint, ModelInfo, Project, ThreadSummary};
use dirigent_service::images::upright_size;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS projects (
    host TEXT NOT NULL, id TEXT NOT NULL, path TEXT NOT NULL, origin TEXT, created_at INTEGER NOT NULL,
    PRIMARY KEY (host, id)
);
CREATE TABLE IF NOT EXISTS links (host TEXT NOT NULL, project_id TEXT NOT NULL, group_key TEXT NOT NULL, PRIMARY KEY (host, project_id));
CREATE TABLE IF NOT EXISTS project_names (group_key TEXT PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS threads (
    host TEXT NOT NULL, id TEXT NOT NULL, project_id TEXT, cwd TEXT NOT NULL, name TEXT,
    model TEXT, thinking_level TEXT,
    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, entry_count INTEGER NOT NULL, last_run_ms INTEGER,
    archived INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (host, id)
);
CREATE TABLE IF NOT EXISTS list_points (host TEXT PRIMARY KEY, list TEXT NOT NULL, rev INTEGER NOT NULL, version TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS transcript (
    host TEXT NOT NULL, thread_id TEXT NOT NULL, seq INTEGER NOT NULL, json TEXT NOT NULL,
    PRIMARY KEY (host, thread_id, seq)
);
CREATE TABLE IF NOT EXISTS models (host TEXT PRIMARY KEY, json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS outbox (host TEXT PRIMARY KEY, json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, mime TEXT NOT NULL, bytes BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS blob_sizes (id TEXT PRIMARY KEY, width INTEGER NOT NULL, height INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS seen (host TEXT NOT NULL, thread_id TEXT NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY (host, thread_id));
CREATE TABLE IF NOT EXISTS snoozed (host TEXT NOT NULL, thread_id TEXT NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY (host, thread_id));
CREATE TABLE IF NOT EXISTS pinned (host TEXT NOT NULL, thread_id TEXT NOT NULL, PRIMARY KEY (host, thread_id));
CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS drafts (
    host TEXT NOT NULL, thread_id TEXT NOT NULL, text TEXT NOT NULL,
    sel_start INTEGER NOT NULL, sel_end INTEGER NOT NULL, reversed INTEGER NOT NULL,
    PRIMARY KEY (host, thread_id)
);
CREATE TABLE IF NOT EXISTS draft_images (
    host TEXT NOT NULL, thread_id TEXT NOT NULL, n INTEGER NOT NULL, mime TEXT NOT NULL, bytes BLOB NOT NULL,
    PRIMARY KEY (host, thread_id, n)
);
";

const PER_THREAD: [&str; 3] = ["transcript", "drafts", "draft_images"];

const HOST_TABLES: [&str; 12] = [
    "projects",
    "links",
    "threads",
    "list_points",
    "transcript",
    "models",
    "outbox",
    "seen",
    "snoozed",
    "pinned",
    "drafts",
    "draft_images",
];

const COLUMNS: &[(&str, &str, &str)] = &[
    ("threads", "workspace", "TEXT"),
    ("threads", "parent_id", "TEXT"),
    ("threads", "snoozed", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "prompted_at", "INTEGER"),
    ("threads", "pinned", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "seen_at", "INTEGER"),
    ("threads", "pinned_entries", "TEXT"),
    ("threads", "spend", "TEXT"),
    ("threads", "forked_from", "TEXT"),
    ("threads", "parent_service", "TEXT"),
    ("threads", "summary", "TEXT"),
    ("threads", "snoozed_until", "INTEGER"),
    ("drafts", "options", "TEXT"),
    ("draft_images", "file", "TEXT"),
];

fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let exists = stmt.query_map([], |r| r.get::<_, String>(1))?.any(|c| c.is_ok_and(|c| c == column));
    if !exists {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"), [])?;
    }
    Ok(())
}

pub struct Cache {
    conn: Connection,
    listed: HashMap<String, Listed>,
}

pub struct Reader {
    conn: Connection,
}

pub struct History {
    pub entries: Vec<Entry>,
    pub whole: bool,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self { conn: Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)? })
    }

    pub fn history(&self, host: &str, thread_id: &str, last: Option<usize>) -> Result<History> {
        history(&self.conn, host, thread_id, last)
    }

    pub fn image_size(&self, id: &str) -> Option<[u32; 2]> {
        let mut stmt = self.conn.prepare_cached("SELECT width, height FROM blob_sizes WHERE id = ?1").ok()?;
        stmt.query_row([id], |r| Ok([r.get(0)?, r.get(1)?])).optional().ok().flatten()
    }
}

fn history(conn: &Connection, host: &str, thread_id: &str, last: Option<usize>) -> Result<History> {
    let newest_first = "SELECT json FROM transcript WHERE host = ?1 AND thread_id = ?2 ORDER BY seq DESC LIMIT ?3";
    let no_limit = -1;
    let mut stmt = conn.prepare_cached(newest_first)?;
    let mut rows = stmt.query(params![host, thread_id, last.map_or(no_limit, |n| n as i64)])?;
    let (mut entries, mut read) = (vec![], 0);
    while let Some(row) = rows.next()? {
        read += 1;
        entries.extend(serde_json::from_str::<Entry>(row.get_ref(0)?.as_str()?).ok());
    }
    entries.reverse();
    Ok(History { entries, whole: last != Some(read) })
}

#[derive(Debug, PartialEq)]
pub struct Gap {
    pub after: Option<EntryRef>,
}

pub struct EntryRow {
    seq: i64,
    json: String,
}

impl EntryRow {
    pub fn of(entry: &Entry) -> Result<Self> {
        Ok(Self { seq: entry.seq as i64, json: serde_json::to_string(entry)? })
    }
}

struct Listed {
    threads: Vec<ThreadSummary>,
    at: Option<ListPoint>,
}

impl Cache {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn fill_the_disk(&self) {
        self.conn.execute_batch("PRAGMA max_page_count = 1").unwrap();
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    pub fn path(&self) -> PathBuf {
        self.conn.path().map(PathBuf::from).unwrap_or_default()
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        for (table, column, decl) in COLUMNS {
            ensure_column(&conn, table, column, decl)?;
        }
        Ok(Self { conn, listed: HashMap::new() })
    }

    pub fn remove_host(&mut self, host: &str) -> Result<()> {
        self.listed.remove(host);
        for table in HOST_TABLES {
            self.conn.execute(&format!("DELETE FROM {table} WHERE host = ?1"), [host])?;
        }
        Ok(())
    }

    pub fn forget_lists(&mut self, host: &str) -> Result<()> {
        self.listed.remove(host);
        for table in ["projects", "threads", "list_points"] {
            self.conn.execute(&format!("DELETE FROM {table} WHERE host = ?1"), [host])?;
        }
        Ok(())
    }

    pub fn rename_host(&mut self, old: &str, new: &str) -> Result<()> {
        self.listed.clear();
        let tx = self.conn.transaction()?;
        for table in HOST_TABLES {
            tx.execute(&format!("DELETE FROM {table} WHERE host = ?1"), [new])?;
            tx.execute(&format!("UPDATE {table} SET host = ?2 WHERE host = ?1"), [old, new])?;
        }
        tx.execute(
            "UPDATE drafts SET options = json_set(options, '$.target.host', ?2) WHERE options ->> '$.target.host' = ?1",
            [old, new],
        )?;
        tx.execute("UPDATE draft_images SET file = json_set(file, '$.saved.host', ?2) WHERE file ->> '$.saved.host' = ?1", [old, new])?;
        tx.commit()?;
        Ok(())
    }

    pub fn projects(&self, host: &str) -> Result<Vec<Project>> {
        let mut stmt = self.conn.prepare("SELECT id, path, origin, created_at FROM projects WHERE host = ?1 ORDER BY path")?;
        let rows = stmt.query_map([host], |r| Ok(Project { id: r.get(0)?, path: r.get(1)?, origin: r.get(2)?, created_at: r.get(3)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_projects(&mut self, host: &str, projects: &[Project]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM projects WHERE host = ?1", [host])?;
        for p in projects {
            tx.execute(
                "INSERT INTO projects (host, id, path, origin, created_at) VALUES (?1,?2,?3,?4,?5)",
                params![host, p.id, p.path, p.origin, p.created_at],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn links(&self) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.conn.prepare("SELECT host, project_id, group_key FROM links")?;
        Ok(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_link(&self, host: &str, project_id: &str, group_key: Option<&str>) -> Result<()> {
        match group_key {
            Some(k) => self
                .conn
                .execute("INSERT OR REPLACE INTO links (host, project_id, group_key) VALUES (?1, ?2, ?3)", params![host, project_id, k])?,
            None => self.conn.execute("DELETE FROM links WHERE host = ?1 AND project_id = ?2", params![host, project_id])?,
        };
        Ok(())
    }

    pub fn project_names(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare("SELECT group_key, name FROM project_names")?;
        Ok(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_project_name(&self, group_key: &str, name: Option<&str>) -> Result<()> {
        match name {
            Some(n) => {
                self.conn.execute("INSERT OR REPLACE INTO project_names (group_key, name) VALUES (?1, ?2)", params![group_key, n])?
            }
            None => self.conn.execute("DELETE FROM project_names WHERE group_key = ?1", [group_key])?,
        };
        Ok(())
    }

    pub fn threads(&self, host: &str) -> Result<Vec<ThreadSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, project_id, cwd, name, model, thinking_level, created_at, updated_at, entry_count, archived, last_run_ms, workspace,
                    parent_id, snoozed, prompted_at, pinned, seen_at, pinned_entries, spend, forked_from, parent_service, snoozed_until
             FROM threads WHERE host = ?1 ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([host], |r| {
            Ok(ThreadSummary {
                id: r.get(0)?,
                project_id: r.get(1)?,
                cwd: r.get(2)?,
                name: r.get(3)?,
                model: r.get(4)?,
                effort: r.get(5)?,
                created_at: r.get(6)?,
                updated_at: r.get(7)?,
                entry_count: r.get::<_, i64>(8)? as u64,
                running_since: None,
                last_run_ms: r.get(10)?,
                archived: r.get(9)?,
                asks: vec![],
                workspace: r.get(11)?,
                workspace_missing: false,
                parent_id: r.get(12)?,
                parent_service: r.get(20)?,
                snoozed: r.get(13)?,
                snoozed_until: r.get(21)?,
                pinned: r.get(15)?,
                seen_at: r.get(16)?,
                pinned_entries: r.get::<_, Option<String>>(17)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
                prompted_at: r.get(14)?,
                jobs: 0,
                free_jobs: 0,
                awaits_remote: false,
                spend: r.get::<_, Option<String>>(18)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
                forked_from: r.get::<_, Option<String>>(19)?.and_then(|s| serde_json::from_str(&s).ok()),
                setup: None,
                compacting_since: None,
                screen: false,
                locked: false,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list_point(&mut self, host: &str) -> Option<ListPoint> {
        if !self.listed.contains_key(host)
            && let Some(listed) = self.list_this_version_stored_whole(host)
        {
            self.listed.insert(host.to_owned(), listed);
        }
        self.listed.get(host)?.at.clone()
    }

    fn list_this_version_stored_whole(&self, host: &str) -> Option<Listed> {
        let point = "SELECT list, rev FROM list_points WHERE host = ?1 AND version = ?2";
        let at = |r: &rusqlite::Row| Ok(ListPoint { list: r.get(0)?, rev: r.get::<_, i64>(1)? as u64 });
        let at = self.conn.query_row(point, params![host, VERSION], at).ok()?;
        let mut stmt = self.conn.prepare("SELECT summary FROM threads WHERE host = ?1 ORDER BY updated_at DESC").ok()?;
        let summaries = stmt.query_map([host], |r| r.get::<_, String>(0)).ok()?;
        let threads = summaries.map(|json| serde_json::from_str(&json.ok()?).ok()).collect::<Option<_>>()?;
        Some(Listed { threads, at: Some(at) })
    }

    pub fn change_threads(
        &mut self,
        host: &str,
        changed: Vec<ThreadSummary>,
        gone: &[String],
        from: u64,
        at: ListPoint,
    ) -> Result<Option<Vec<ThreadSummary>>> {
        let builds_on = |l: &&Listed| l.at.as_ref().is_some_and(|held| held.list == at.list && held.rev >= from);
        let Some(listed) = self.listed.get(host).filter(builds_on) else { return Ok(None) };
        let replaced: HashSet<&str> = changed.iter().map(|t| &t.id).chain(gone).map(String::as_str).collect();
        let mut threads: Vec<_> = listed.threads.iter().filter(|t| !replaced.contains(t.id.as_str())).cloned().collect();
        threads.extend(changed);
        threads.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        self.set_threads(host, &threads, Some(at))?;
        Ok(Some(threads))
    }

    pub fn set_threads(&mut self, host: &str, threads: &[ThreadSummary], at: Option<ListPoint>) -> Result<()> {
        let before = self.listed.remove(host).map(|l| l.threads);
        let known: HashMap<&str, &ThreadSummary> = before.iter().flatten().map(|t| (t.id.as_str(), t)).collect();
        let listed: HashSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
        let gone: Vec<&str> = known.keys().copied().filter(|id| !listed.contains(id)).collect();
        let tx = self.conn.transaction()?;
        if before.is_none() {
            tx.execute("DELETE FROM threads WHERE host = ?1", [host])?;
        }
        for id in &gone {
            tx.execute("DELETE FROM threads WHERE host = ?1 AND id = ?2", [host, id])?;
        }
        {
            let mut put = tx.prepare(
                "INSERT OR REPLACE INTO threads (host, id, project_id, cwd, name, model, thinking_level, created_at, updated_at, entry_count, archived, last_run_ms, workspace, parent_id, snoozed, prompted_at, pinned, seen_at, pinned_entries, spend, forked_from, parent_service, summary, snoozed_until)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
            )?;
            for t in threads.iter().filter(|t| known.get(t.id.as_str()).is_none_or(|k| k != t)) {
                put.execute(params![
                    host,
                    t.id,
                    t.project_id,
                    t.cwd,
                    t.name,
                    t.model,
                    t.effort,
                    t.created_at,
                    t.updated_at,
                    t.entry_count as i64,
                    t.archived,
                    t.last_run_ms,
                    t.workspace,
                    t.parent_id,
                    t.snoozed,
                    t.prompted_at,
                    t.pinned,
                    t.seen_at,
                    serde_json::to_string(&t.pinned_entries)?,
                    serde_json::to_string(&t.spend)?,
                    t.forked_from.as_ref().map(serde_json::to_string).transpose()?,
                    t.parent_service,
                    serde_json::to_string(t)?,
                    t.snoozed_until
                ])?;
            }
        }
        if before.is_none() || !gone.is_empty() {
            for table in PER_THREAD {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE host = ?1 AND thread_id NOT IN (SELECT id FROM threads WHERE host = ?1)"),
                    [host],
                )?;
            }
        }
        tx.execute("DELETE FROM list_points WHERE host = ?1", [host])?;
        if let Some(at) = &at {
            tx.execute(
                "INSERT INTO list_points (host, list, rev, version) VALUES (?1, ?2, ?3, ?4)",
                params![host, at.list, at.rev as i64, VERSION],
            )?;
        }
        tx.commit()?;
        self.listed.insert(host.to_owned(), Listed { threads: threads.to_vec(), at });
        Ok(())
    }

    pub fn threads_behind(&self, host: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM threads t WHERE host = ?1 AND archived = 0
                AND (pinned OR parent_id IS NULL
                    OR parent_service IS NOT NULL AND NOT EXISTS (SELECT 1 FROM threads WHERE id = t.parent_id))
                AND entry_count > (SELECT COUNT(*) FROM transcript WHERE host = t.host AND thread_id = t.id)
             ORDER BY updated_at DESC LIMIT 20",
        )?;
        Ok(stmt.query_map([host], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn first_gap(&self, host: &str, thread_id: &str) -> Result<Option<Gap>> {
        let entries = "SELECT entry_count FROM threads WHERE host = ?1 AND id = ?2";
        let Some(entries) = self.conn.query_row(entries, params![host, thread_id], |r| r.get::<_, i64>(0)).optional()? else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare("SELECT seq FROM transcript WHERE host = ?1 AND thread_id = ?2 ORDER BY seq")?;
        let seqs = stmt.query_map(params![host, thread_id], |r| r.get::<_, i64>(0))?;
        let held = seqs.zip(0..).take_while(|(seq, n)| seq.as_ref().is_ok_and(|seq| seq == n)).count() as i64;
        if held >= entries {
            return Ok(None);
        }
        let last = "SELECT json_extract(json, '$.id') FROM transcript WHERE host = ?1 AND thread_id = ?2 AND seq = ?3";
        let last = self.conn.query_row(last, params![host, thread_id, held - 1], |r| r.get(0)).optional()?;
        Ok(Some(Gap { after: last.map(|id| EntryRef { seq: held as u64 - 1, id }) }))
    }

    pub fn last_reply(&self, host: &str, thread_id: &str) -> Option<(i64, Assistant)> {
        let last = "SELECT json FROM transcript WHERE host = ?1 AND thread_id = ?2 AND json_extract(json, '$.body.type') = 'assistant'
                    ORDER BY seq DESC LIMIT 1";
        let json: String = self.conn.query_row(last, params![host, thread_id], |r| r.get(0)).ok()?;
        let entry: Entry = serde_json::from_str(&json).ok()?;
        match entry.body {
            Body::Assistant(reply) => Some((entry.at, reply)),
            _ => None,
        }
    }

    /// Replaces the cached entries after `after` (from the first, without it) up to the last of
    /// `entries` with `entries`. Cached entries past that last one stay: they are pushes that
    /// arrived before the reply.
    pub fn set_entries(&mut self, host: &str, thread_id: &str, after: Option<u64>, entries: &[EntryRow]) -> Result<()> {
        let (after, end) = (after.map_or(-1, |s| s as i64), entries.last().map_or(-1, |e| e.seq));
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM transcript WHERE host = ?1 AND thread_id = ?2 AND seq > ?3 AND seq <= ?4",
            params![host, thread_id, after, end],
        )?;
        {
            let mut put = tx.prepare("INSERT INTO transcript (host, thread_id, seq, json) VALUES (?1,?2,?3,?4)")?;
            for e in entries {
                put.execute(params![host, thread_id, e.seq, e.json])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remove_entries(&self, host: &str, thread_id: &str, after: Option<u64>, to: u64) -> Result<()> {
        let after = after.map_or(-1, |s| s as i64);
        self.conn.execute(
            "DELETE FROM transcript WHERE host = ?1 AND thread_id = ?2 AND seq > ?3 AND seq <= ?4",
            params![host, thread_id, after, to as i64],
        )?;
        Ok(())
    }

    pub fn add_entry(&self, host: &str, thread_id: &str, entry: &Entry) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO transcript (host, thread_id, seq, json) VALUES (?1,?2,?3,?4)",
            params![host, thread_id, entry.seq as i64, serde_json::to_string(entry)?],
        )?;
        Ok(())
    }

    pub fn blob(&self, id: &str) -> Option<(String, Vec<u8>)> {
        self.conn.query_row("SELECT mime, bytes FROM blobs WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok().flatten()
    }

    pub fn put_blob(&self, id: &str, mime: &str, bytes: &[u8]) -> Result<()> {
        self.conn.execute("INSERT OR IGNORE INTO blobs (id, mime, bytes) VALUES (?1, ?2, ?3)", params![id, mime, bytes])?;
        self.put_image_sizes(&upright_size(bytes).map(|size| (id.to_owned(), size)).into_iter().collect())
    }

    pub fn put_image_sizes(&self, sizes: &ImageSizes) -> Result<()> {
        for (id, [w, h]) in sizes {
            self.conn.execute("INSERT OR IGNORE INTO blob_sizes (id, width, height) VALUES (?1, ?2, ?3)", params![id, w, h])?;
        }
        Ok(())
    }

    pub fn models(&self, host: &str) -> Vec<ModelInfo> {
        self.conn
            .query_row("SELECT json FROM models WHERE host = ?1", [host], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn set_models(&self, host: &str, models: &[ModelInfo]) -> Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO models (host, json) VALUES (?1, ?2)", params![host, serde_json::to_string(models)?])?;
        Ok(())
    }

    pub fn outbox(&self, host: &str) -> Vec<Change> {
        let stored: Vec<serde_json::Value> = self
            .conn
            .query_row("SELECT json FROM outbox WHERE host = ?1", [host], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        stored.into_iter().filter_map(|change| serde_json::from_value(change).ok()).collect()
    }

    pub fn set_outbox(&self, host: &str, changes: &[Change]) -> Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO outbox (host, json) VALUES (?1, ?2)", params![host, serde_json::to_string(changes)?])?;
        Ok(())
    }

    pub fn take_legacy_seen(&self, host: &str) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.thread_id, s.updated_at FROM seen s JOIN threads t ON t.host = s.host AND t.id = s.thread_id
             WHERE s.host = ?1 AND t.archived = 0",
        )?;
        let marks = stmt.query_map([host], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        self.conn.execute("DELETE FROM seen WHERE host = ?1", [host])?;
        Ok(marks)
    }

    pub fn take_legacy_snoozes(&self, host: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.thread_id FROM snoozed s JOIN threads t ON t.host = s.host AND t.id = s.thread_id
             WHERE s.host = ?1 AND t.updated_at <= s.updated_at",
        )?;
        let ids = stmt.query_map([host], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        self.conn.execute("DELETE FROM snoozed WHERE host = ?1", [host])?;
        Ok(ids)
    }

    pub fn take_legacy_pins(&self, host: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT p.thread_id FROM pinned p JOIN threads t ON t.host = p.host AND t.id = p.thread_id WHERE p.host = ?1")?;
        let ids = stmt.query_map([host], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        self.conn.execute("DELETE FROM pinned WHERE host = ?1", [host])?;
        Ok(ids)
    }

    pub fn draft(&self, host: &str, thread_id: &str) -> Option<(Content, Vec<Attachment>)> {
        let content = self
            .conn
            .query_row(
                "SELECT text, sel_start, sel_end, reversed FROM drafts WHERE host = ?1 AND thread_id = ?2",
                params![host, thread_id],
                |r| {
                    Ok(Content {
                        text: r.get(0)?,
                        selection: r.get::<_, i64>(1)? as usize..r.get::<_, i64>(2)? as usize,
                        reversed: r.get(3)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()?;
        let mut stmt =
            self.conn.prepare("SELECT n, mime, bytes, file FROM draft_images WHERE host = ?1 AND thread_id = ?2 ORDER BY n").ok()?;
        let attachments = stmt
            .query_map(params![host, thread_id], |r| {
                Ok(Attachment::from_row(r.get(0)?, &r.get::<_, String>(1)?, r.get(2)?, r.get::<_, Option<String>>(3)?.as_deref()))
            })
            .map(|rows| rows.filter_map(|r| r.ok().flatten()).collect())
            .unwrap_or_default();
        Some((content, attachments))
    }

    pub fn drafts_newest_first(&self, host: &str) -> Result<Vec<(String, String, Option<Options>)>> {
        let mut stmt = self.conn.prepare("SELECT thread_id, text, options FROM drafts WHERE host = ?1 ORDER BY thread_id DESC")?;
        let options = |json: Option<String>| serde_json::from_str(&json?).ok();
        Ok(stmt.query_map([host], |r| Ok((r.get(0)?, r.get(1)?, options(r.get(2)?))))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_draft(
        &mut self,
        host: &str,
        thread_id: &str,
        content: &Content,
        attachments: &[Attachment],
        options: Option<&Options>,
    ) -> Result<()> {
        let options = options.map(serde_json::to_string).transpose()?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO drafts (host, thread_id, text, sel_start, sel_end, reversed, options) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![host, thread_id, content.text, content.selection.start as i64, content.selection.end as i64, content.reversed, options],
        )?;
        let keep: Vec<String> = attachments.iter().map(|a| a.n.to_string()).collect();
        tx.execute(
            &format!("DELETE FROM draft_images WHERE host = ?1 AND thread_id = ?2 AND n NOT IN ({})", keep.join(",")),
            params![host, thread_id],
        )?;
        for a in attachments {
            let (mime, bytes, file) = a.to_row();
            let same = "SELECT EXISTS (SELECT 1 FROM draft_images WHERE host = ?1 AND thread_id = ?2 AND n = ?3 AND file = ?4)";
            if tx.query_row(same, params![host, thread_id, a.n, file], |r| r.get(0))? {
                continue;
            }
            tx.execute(
                "INSERT OR REPLACE INTO draft_images (host, thread_id, n, mime, bytes, file) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![host, thread_id, a.n, mime, bytes, file],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remove_draft(&self, host: &str, thread_id: &str) -> Result<()> {
        for table in ["drafts", "draft_images"] {
            self.conn.execute(&format!("DELETE FROM {table} WHERE host = ?1 AND thread_id = ?2"), params![host, thread_id])?;
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.conn.query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO kv (key, value) VALUES (?1, ?2)", params![key, value])?;
        Ok(())
    }

    pub fn remove(&self, key: &str) -> Result<()> {
        self.conn.execute("DELETE FROM kv WHERE key = ?1", [key])?;
        Ok(())
    }

    pub fn kv_empty(&self) -> bool {
        self.conn.query_row("SELECT NOT EXISTS (SELECT 1 FROM kv)", [], |r| r.get(0)).unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachments::{Content as Attached, Saved};
    use crate::pictures::Blob;

    #[test]
    fn renaming_a_host_keeps_its_cache() {
        let mut c = Cache::in_memory().unwrap();
        c.set_threads("old", &[thread("t1")], None).unwrap();
        c.set_link("old", "p1", Some("g")).unwrap();
        c.set_threads("new", &[thread("stale")], None).unwrap();
        c.rename_host("old", "new").unwrap();
        assert!(c.threads("old").unwrap().is_empty());
        assert_eq!(c.threads("new").unwrap().iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["t1"]);
        assert_eq!(c.links().unwrap(), [("new".to_owned(), "p1".to_owned(), "g".to_owned())]);
    }

    fn entries(cache: &Cache, thread_id: &str) -> Vec<Entry> {
        history(&cache.conn, "h", thread_id, None).unwrap().entries
    }

    fn thread(id: &str) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            project_id: None,
            cwd: "/p".into(),
            name: None,
            model: None,
            effort: None,
            created_at: 0,
            updated_at: 0,
            entry_count: 0,
            running_since: None,
            last_run_ms: None,
            archived: false,
            asks: vec![],
            workspace: None,
            workspace_missing: false,
            parent_id: None,
            parent_service: None,
            snoozed: false,
            snoozed_until: None,
            pinned: false,
            seen_at: None,
            pinned_entries: vec![],
            prompted_at: None,
            jobs: 0,
            free_jobs: 0,
            awaits_remote: false,
            spend: Default::default(),
            forked_from: None,
            setup: None,
            compacting_since: None,
            screen: false,
            locked: false,
        }
    }

    #[test]
    fn the_outbox_keeps_its_order_and_follows_its_host() {
        let mut cache = Cache::in_memory().unwrap();
        let changes = [
            Change::Pin { thread_id: "t".into(), pinned: true },
            Change::RemoveProject { project_id: "p".into() },
            Change::Pin { thread_id: "t".into(), pinned: false },
        ];
        cache.set_outbox("h", &changes).unwrap();
        assert_eq!(cache.outbox("h"), changes);
        assert!(cache.outbox("other").is_empty());

        cache.set_outbox("h", &changes[1..]).unwrap();
        assert_eq!(cache.outbox("h"), changes[1..]);

        cache.rename_host("h", "renamed").unwrap();
        assert!(cache.outbox("h").is_empty());
        assert_eq!(cache.outbox("renamed"), changes[1..]);

        cache.remove_host("renamed").unwrap();
        assert!(cache.outbox("renamed").is_empty());
    }

    #[test]
    fn changes_stored_by_an_earlier_build_still_read() {
        let cache = Cache::in_memory().unwrap();
        let stored = r#"[
            {"type":"remove_project","project_id":"p"},
            {"type":"archive","thread_id":"t","archived":true,"updated_at":5},
            {"type":"delete","thread_id":"t"},
            {"type":"rename","thread_id":"t","name":"n"},
            {"type":"pin","thread_id":"t","pinned":true},
            {"type":"snooze","thread_id":"t","snoozed":true,"updated_at":5},
            {"type":"seen","thread_id":"t","updated_at":5},
            {"type":"pin_message","thread_id":"t","entry_id":"e","pinned":true}
        ]"#;
        cache.conn.execute("INSERT INTO outbox VALUES ('h', ?1)", [stored]).unwrap();
        let t = || "t".to_owned();
        let read = [
            Change::RemoveProject { project_id: "p".into() },
            Change::Archive { thread_id: t(), archived: true, updated_at: 5 },
            Change::Delete { thread_id: t() },
            Change::Rename { thread_id: t(), name: "n".into() },
            Change::Pin { thread_id: t(), pinned: true },
            Change::Snooze { thread_id: t(), snoozed: true, until: None, updated_at: 5 },
            Change::Seen { thread_id: t(), updated_at: 5 },
            Change::PinMessage { thread_id: t(), entry_id: "e".into(), pinned: true },
        ];
        assert_eq!(cache.outbox("h"), read);
    }

    #[test]
    fn a_stored_change_that_no_longer_reads_is_dropped() {
        let cache = Cache::in_memory().unwrap();
        let stored = r#"[{"type":"from_a_newer_build"},{"type":"delete","thread_id":"t"}]"#;
        cache.conn.execute("INSERT INTO outbox VALUES ('h', ?1)", [stored]).unwrap();
        assert_eq!(cache.outbox("h"), [Change::Delete { thread_id: "t".into() }]);
    }

    #[test]
    fn legacy_snoozes_are_handed_over_once() {
        let mut cache = Cache::in_memory().unwrap();
        let mut t = thread("t");
        t.updated_at = 5;
        let mut u = thread("u");
        u.updated_at = 9;
        cache.set_threads("h", &[t, u], None).unwrap();
        cache.conn.execute("INSERT INTO snoozed VALUES ('h', 't', 5), ('h', 'u', 7), ('h', 'gone', 1)", []).unwrap();
        assert_eq!(cache.take_legacy_snoozes("h").unwrap(), vec!["t".to_owned()]);
        assert!(cache.take_legacy_snoozes("h").unwrap().is_empty());
    }

    #[test]
    fn legacy_pins_and_seen_marks_are_handed_over_once() {
        let mut cache = Cache::in_memory().unwrap();
        let mut old = thread("old");
        old.archived = true;
        cache.set_threads("h", &[thread("t"), old], None).unwrap();
        cache.conn.execute("INSERT INTO pinned VALUES ('h', 't'), ('h', 'gone')", []).unwrap();
        cache.conn.execute("INSERT INTO seen VALUES ('h', 't', 5), ('h', 'old', 7), ('h', 'gone', 1)", []).unwrap();
        assert_eq!(cache.take_legacy_pins("h").unwrap(), vec!["t".to_owned()]);
        assert!(cache.take_legacy_pins("h").unwrap().is_empty());
        assert_eq!(cache.take_legacy_seen("h").unwrap(), vec![("t".to_owned(), 5)]);
        assert!(cache.take_legacy_seen("h").unwrap().is_empty());
    }

    #[test]
    fn a_later_list_replaces_the_one_before() {
        let mut cache = Cache::in_memory().unwrap();
        cache.set_threads("h", &[thread("same"), thread("renamed"), thread("gone")], None).unwrap();
        let entry =
            Entry { seq: 0, id: "e".into(), parent_id: None, at: 0, body: dirigent_protocol::transcript::Body::User { content: vec![] } };
        for id in ["same", "gone"] {
            cache.add_entry("h", id, &entry).unwrap();
        }

        let mut renamed = thread("renamed");
        renamed.name = Some("a name".into());
        let mut list = [thread("new"), renamed, thread("same")];
        cache.set_threads("h", &list, None).unwrap();

        let mut cached = cache.threads("h").unwrap();
        cached.sort_by(|a, b| a.id.cmp(&b.id));
        list.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(cached, list);
        assert_eq!(entries(&cache, "same").len(), 1);
        assert!(entries(&cache, "gone").is_empty());
    }

    #[test]
    fn a_change_replaces_the_threads_it_names() {
        let mut cache = Cache::in_memory().unwrap();
        let at = |rev| ListPoint { list: "l".into(), rev };
        let thread = |id: &str, updated_at| ThreadSummary { updated_at, ..thread(id) };
        assert_eq!(cache.change_threads("h", vec![thread("t", 1)], &[], 0, at(1)).unwrap(), None, "no list to change");
        assert_eq!(cache.list_point("h"), None);

        cache.set_threads("h", &[thread("c", 3), thread("b", 2), thread("a", 1)], Some(at(4))).unwrap();
        let changed = cache.change_threads("h", vec![thread("a", 5), thread("d", 4)], &["b".into()], 4, at(6)).unwrap().unwrap();
        assert_eq!(changed, [thread("a", 5), thread("d", 4), thread("c", 3)]);
        assert_eq!(cache.threads("h").unwrap(), changed);
        assert_eq!(cache.list_point("h"), Some(at(6)));
        assert_eq!(cache.change_threads("h", vec![], &[], 7, at(8)).unwrap(), None, "the change to 7 never came");
        let restarted = ListPoint { list: "m".into(), rev: 7 };
        assert_eq!(cache.change_threads("h", vec![], &[], 0, restarted).unwrap(), None, "another list");
    }

    #[test]
    fn a_list_outlives_the_app_only_whole() {
        let restart = |cache: Cache| Cache::init(cache.conn).unwrap();
        let at = |rev| ListPoint { list: "l".into(), rev };
        let running = ThreadSummary { running_since: Some(3), jobs: 2, updated_at: 9, ..thread("running") };
        let mut cache = Cache::in_memory().unwrap();
        cache.set_threads("h", &[thread("a"), running.clone()], Some(at(4))).unwrap();
        cache.set_threads("from_before_points", &[thread("b")], None).unwrap();

        let mut cache = restart(cache);
        assert_eq!(cache.list_point("from_before_points"), None);
        assert_eq!(cache.list_point("h"), Some(at(4)));
        let changed = cache.change_threads("h", vec![thread("new")], &["a".into()], 4, at(6)).unwrap().unwrap();
        assert_eq!(changed, [running, thread("new")]);

        let mut cache = restart(cache);
        assert_eq!(cache.list_point("h"), Some(at(6)));
        cache.conn.execute("UPDATE threads SET summary = NULL WHERE id = 'new'", []).unwrap();
        let mut cache = restart(cache);
        assert_eq!(cache.list_point("h"), None, "an older build wrote a row");
        cache.set_threads("h", &[thread("a")], Some(at(7))).unwrap();
        cache.conn.execute("UPDATE list_points SET version = '0.0.1'", []).unwrap();
        assert_eq!(restart(cache).list_point("h"), None, "another version wrote the list");
    }

    #[test]
    fn thread_state_round_trips() {
        let mut cache = Cache::in_memory().unwrap();
        let mut t = thread("t");
        t.pinned = true;
        t.seen_at = Some(3);
        t.pinned_entries = vec!["e1".into(), "e2".into()];
        t.spend = dirigent_protocol::Spend { input: 1200, output: 30, cached: 900, cost: 0.25 };
        t.forked_from = Some(dirigent_protocol::ForkedFrom { thread_id: "s".into(), entry_id: "e1".into() });
        t.parent_id = Some("p".into());
        t.parent_service = Some("5f0c".into());
        cache.set_threads("h", std::slice::from_ref(&t), None).unwrap();
        assert_eq!(cache.threads("h").unwrap(), vec![t]);
    }

    #[test]
    fn entries_past_a_snapshot_stay_unless_stale() {
        let mut cache = Cache::in_memory().unwrap();
        let entry = |seq| Entry {
            seq,
            id: format!("e{seq}"),
            parent_id: None,
            at: 0,
            body: dirigent_protocol::transcript::Body::User { content: vec![] },
        };
        for seq in [0, 2, 3] {
            cache.add_entry("h", "t", &entry(seq)).unwrap();
        }
        let rows = |entries: &[Entry]| entries.iter().map(|e| EntryRow::of(e).unwrap()).collect::<Vec<_>>();
        let ids = |cache: &Cache| entries(cache, "t").into_iter().map(|e| e.id).collect::<Vec<_>>();
        cache.set_entries("h", "t", None, &rows(&[entry(0), entry(1), entry(2)])).unwrap();
        assert_eq!(ids(&cache), ["e0", "e1", "e2", "e3"]);
        cache.remove_entries("h", "t", Some(2), 3).unwrap();
        assert_eq!(ids(&cache), ["e0", "e1", "e2"]);
        let host_s = |seq| Entry { id: format!("h{seq}"), ..entry(seq) };
        cache.set_entries("h", "t", Some(0), &rows(&[host_s(1)])).unwrap();
        assert_eq!(ids(&cache), ["e0", "h1", "e2"], "only those after `after`, up to the last");
        cache.set_entries("h", "t", Some(2), &[]).unwrap();
        assert_eq!(ids(&cache), ["e0", "h1", "e2"]);
    }

    #[test]
    fn a_thread_with_a_gap_is_behind() {
        let mut cache = Cache::in_memory().unwrap();
        let body = || Body::User { content: vec![] };
        let entry = |seq: u64| Entry { seq, id: format!("e{seq}"), parent_id: None, at: 0, body: body() };
        let with = |id: &str, updated_at| ThreadSummary { entry_count: 4, updated_at, ..thread(id) };
        let child = |id: &str, parent: &str| ThreadSummary { parent_id: Some(parent.into()), ..with(id, 0) };
        let elsewhere = |id: &str, parent: &str| ThreadSummary { parent_service: Some("s".into()), ..child(id, parent) };
        let threads = [
            with("empty", 1),
            with("gap", 2),
            with("whole", 3),
            ThreadSummary { archived: true, ..with("archived", 4) },
            child("child", "empty"),
            ThreadSummary { pinned: true, updated_at: 5, ..child("pinned", "empty") },
            elsewhere("known_parent", "p"),
            ThreadSummary { updated_at: 6, ..elsewhere("unknown_parent", "nowhere") },
        ];
        cache.set_threads("h", &threads, None).unwrap();
        cache.set_threads("other", &[with("p", 1)], None).unwrap();
        for (id, seqs) in [("whole", vec![0, 1, 2, 3]), ("gap", vec![0, 1, 3])] {
            seqs.into_iter().for_each(|seq| cache.add_entry("h", id, &entry(seq)).unwrap());
        }
        assert_eq!(cache.threads_behind("h").unwrap(), ["unknown_parent", "pinned", "gap", "empty"]);
        let gap = |cache: &Cache, id| cache.first_gap("h", id).unwrap();
        assert_eq!(gap(&cache, "gap"), Some(Gap { after: Some(EntryRef { seq: 1, id: "e1".into() }) }));
        assert_eq!(gap(&cache, "empty"), Some(Gap { after: None }));
        assert_eq!(gap(&cache, "whole"), None);
        assert_eq!(gap(&cache, "deleted"), None);
        cache.add_entry("h", "gap", &entry(2)).unwrap();
        assert_eq!(gap(&cache, "gap"), None);
    }

    #[test]
    fn a_reader_waits_for_no_write() {
        let dir = std::env::temp_dir().join(format!("dirigent-cache-{}", uuid::Uuid::new_v4()));
        let mut cache = Cache::open(&dir.join("desktop.db")).unwrap();
        let entry = |seq| Entry { seq, id: format!("e{seq}"), parent_id: None, at: 0, body: Body::User { content: vec![] } };
        (0..3).for_each(|seq| cache.add_entry("h", "t", &entry(seq)).unwrap());
        cache.put_image_sizes(&[("a".to_owned(), [3, 4])].into()).unwrap();
        let reader = Reader::open(&cache.path()).unwrap();
        let writing = cache.conn.transaction().unwrap();
        writing.execute("DELETE FROM transcript", []).unwrap();
        let read = |last| {
            let history = reader.history("h", "t", last).unwrap();
            (history.entries.iter().map(|e| e.seq).collect::<Vec<_>>(), history.whole)
        };
        assert_eq!(read(None), (vec![0, 1, 2], true));
        assert_eq!(read(Some(4)), (vec![0, 1, 2], true));
        assert_eq!(read(Some(2)), (vec![1, 2], false));
        assert_eq!((reader.image_size("a"), reader.image_size("b")), (Some([3, 4]), None));
        writing.commit().unwrap();
        assert_eq!(read(None), (vec![], true));
        drop((reader, cache));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn last_reply_is_found_behind_what_came_after_it() {
        use dirigent_protocol::transcript::{Api, Notice, Stop};
        let cache = Cache::in_memory().unwrap();
        let entry = |seq, body| Entry { seq, id: format!("e{seq}"), parent_id: None, at: 10 + seq as i64, body };
        let reply = |stop| Assistant {
            content: vec![],
            model: "m".into(),
            provider: String::new(),
            api: Api::Anthropic,
            effort: None,
            usage: Default::default(),
            stop,
            error: None,
            duration_ms: 0,
        };
        cache.add_entry("h", "t", &entry(0, Body::User { content: vec![] })).unwrap();
        assert_eq!(cache.last_reply("h", "t"), None);
        cache.add_entry("h", "t", &entry(1, Body::Assistant(reply(Stop::ToolUse)))).unwrap();
        cache.add_entry("h", "t", &entry(2, Body::Assistant(reply(Stop::Aborted)))).unwrap();
        cache.add_entry("h", "t", &entry(3, Body::Notice(Notice::Info { text: "a job ended".into() }))).unwrap();
        assert_eq!(cache.last_reply("h", "t"), Some((12, reply(Stop::Aborted))));
        assert_eq!(cache.last_reply("h", "other"), None);
    }

    #[test]
    fn drafts_round_trip_and_follow_their_thread() {
        let mut cache = Cache::in_memory().unwrap();
        let content = Content { text: "see [image-1], [file-2] and [file-3]".into(), selection: 4..13, reversed: true };
        let image = Attached::Image(Blob::from_bytes("image/png", b"one".to_vec()).unwrap());
        let mut attached = [
            Attachment::new(1, image, None),
            Attachment::new(2, Attached::File { name: "a.pdf".into(), picked: Some("/home/a.pdf".into()) }, None),
            Attachment::saved_file(3, "h", "/d/b.pdf"),
        ];
        cache.set_draft("h", "t", &content, &attached, None).unwrap();
        cache.set_draft("", "", &Content { text: "new".into(), ..Default::default() }, &[], None).unwrap();

        let (got, got_attached) = cache.draft("h", "t").unwrap();
        assert_eq!(got, content);
        let rows = |attached: &[Attachment]| attached.iter().map(|a| (a.n, format!("{:?}", a.to_row()))).collect::<Vec<_>>();
        assert_eq!(rows(&got_attached), rows(&attached));

        attached[1].saved = Some(Saved { host: "h".into(), path: "/d/a.pdf".into() });
        cache.set_draft("h", "t", &content, &attached, None).unwrap();
        assert_eq!(rows(&cache.draft("h", "t").unwrap().1), rows(&attached));

        cache.set_draft("h", "t", &content, &attached[1..], None).unwrap();
        assert_eq!(cache.draft("h", "t").unwrap().1.len(), 2);

        cache.set_threads("h", &[thread("other")], None).unwrap();
        assert!(cache.draft("h", "t").is_none());
        assert_eq!(cache.draft("", "").unwrap().0.text, "new");

        cache.remove_draft("", "").unwrap();
        assert!(cache.draft("", "").is_none());
    }

    #[test]
    fn a_host_taken_for_another_name_of_local_loses_nothing_the_user_made() {
        let mut cache = Cache::in_memory().unwrap();
        let project = Project { id: "p".into(), path: "/p".into(), origin: None, created_at: 0 };
        for host in ["local", "box"] {
            cache.set_projects(host, std::slice::from_ref(&project)).unwrap();
            cache.set_threads(host, &[thread("t")], None).unwrap();
            cache.set_draft(host, "t", &Content { text: "half a message".into(), ..Default::default() }, &[], None).unwrap();
            cache.set_link(host, "p", Some("group")).unwrap();
        }
        let kept = |cache: &Cache, host: &str| {
            let linked = cache.links().unwrap().iter().any(|(h, ..)| h == host);
            (cache.threads(host).unwrap().len(), cache.projects(host).unwrap().len(), cache.draft(host, "t").is_some(), linked)
        };
        cache.forget_lists("box").unwrap();
        assert_eq!(kept(&cache, "box"), (0, 0, true, true), "its threads would show a second time at the next start");
        assert_eq!(kept(&cache, "local"), (1, 1, true, true));
        cache.set_threads("box", &[thread("t")], None).unwrap();
        assert_eq!(kept(&cache, "box"), (1, 0, true, true), "it was another host after all");
    }

    #[test]
    fn new_threads_keep_their_options_and_follow_a_renamed_host() {
        let mut cache = Cache::in_memory().unwrap();
        let on = |host: &str| Options {
            target: Some(crate::app::Target { host: host.into(), project_id: "p".into() }),
            model: Some("m".into()),
            effort: Some("high".into()),
            isolate: true,
            base: Some("main".into()),
        };
        let text = |text: &str| Content { text: text.into(), ..Default::default() };
        cache.set_draft("", "", &text("typed in 0.0.13"), &[], None).unwrap();
        cache.set_draft("", "1", &text("first"), &[], Some(&on("old"))).unwrap();
        cache.set_draft("", "2", &text("second"), &[], Some(&on("other"))).unwrap();
        cache.set_draft("old", "t", &text("in a thread"), &[], None).unwrap();

        cache.rename_host("old", "new").unwrap();
        let drafts = cache.drafts_newest_first("").unwrap();
        let expected = [("2", "second", Some(on("other"))), ("1", "first", Some(on("new"))), ("", "typed in 0.0.13", None)];
        assert_eq!(drafts, expected.map(|(id, text, options)| (id.to_owned(), text.to_owned(), options)));
    }
}
