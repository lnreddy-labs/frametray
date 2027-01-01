use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use crate::models::{
    CaptureTarget, ContactSheetRecord, ExtractionOptions, FrameRecord, Session,
    SessionEventRecord, SessionStatus, WebhookRecord,
};

/// SQLite + filesystem session store mirroring VoxTray's local-first storage pattern.
#[derive(Clone)]
pub struct Storage {
    conn: Arc<Mutex<Connection>>,
    data_dir: PathBuf,
}

impl Storage {
    pub fn open(data_dir: impl Into<PathBuf>) -> Result<Self> {
        let data_dir = data_dir.into();
        std::fs::create_dir_all(data_dir.join("sessions"))
            .with_context(|| format!("failed to create sessions dir under {}", data_dir.display()))?;

        let db_path = data_dir.join("index.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open SQLite database at {}", db_path.display()))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;

        let storage = Self {
            conn: Arc::new(Mutex::new(conn)),
            data_dir,
        };
        storage.init_schema()?;
        Ok(storage)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn session_dir(&self, session_id: Uuid) -> PathBuf {
        self.data_dir.join("sessions").join(session_id.to_string())
    }

    pub fn ensure_session_dirs(&self, session_id: Uuid) -> Result<(PathBuf, PathBuf, PathBuf)> {
        let root = self.session_dir(session_id);
        let frames = root.join("frames");
        let sheets = root.join("sheets");
        std::fs::create_dir_all(&frames)?;
        std::fs::create_dir_all(&sheets)?;
        Ok((root, frames, sheets))
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                status TEXT NOT NULL,
                tags_json TEXT NOT NULL,
                target_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                ended_at TEXT,
                duration_sec REAL,
                video_path TEXT,
                frame_count INTEGER NOT NULL DEFAULT 0,
                sheet_count INTEGER NOT NULL DEFAULT 0,
                voxtray_session_id TEXT,
                extraction_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS frames (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                frame_index INTEGER NOT NULL,
                timestamp_sec REAL NOT NULL,
                file_path TEXT NOT NULL,
                width INTEGER NOT NULL,
                height INTEGER NOT NULL,
                dhash TEXT NOT NULL,
                diff_score REAL NOT NULL,
                reason TEXT NOT NULL,
                created_at TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_frames_session_idx ON frames(session_id, frame_index);

            CREATE TABLE IF NOT EXISTS sheets (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                sheet_index INTEGER NOT NULL,
                start_sec REAL NOT NULL,
                end_sec REAL NOT NULL,
                cols INTEGER NOT NULL,
                rows INTEGER NOT NULL,
                frame_count INTEGER NOT NULL,
                file_path TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS events (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                timestamp_sec REAL NOT NULL,
                kind TEXT NOT NULL,
                text TEXT NOT NULL,
                metadata_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_events_session_ts ON events(session_id, timestamp_sec);

            CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(
                event_id UNINDEXED,
                session_id UNINDEXED,
                kind,
                text
            );

            CREATE TABLE IF NOT EXISTS webhooks (
                id TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                events_json TEXT NOT NULL,
                secret TEXT,
                enabled INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL
            );
            "#,
        )?;
        Ok(())
    }

    pub fn upsert_session(&self, session: &Session) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO sessions (
                id, title, status, tags_json, target_json, created_at, ended_at,
                duration_sec, video_path, frame_count, sheet_count, voxtray_session_id, extraction_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
            ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                status = excluded.status,
                tags_json = excluded.tags_json,
                ended_at = excluded.ended_at,
                duration_sec = excluded.duration_sec,
                video_path = excluded.video_path,
                frame_count = excluded.frame_count,
                sheet_count = excluded.sheet_count,
                voxtray_session_id = excluded.voxtray_session_id,
                extraction_json = excluded.extraction_json
            "#,
            params![
                session.id.to_string(),
                session.title,
                session.status.as_str(),
                serde_json::to_string(&session.tags)?,
                serde_json::to_string(&session.target)?,
                session.created_at.to_rfc3339(),
                session.ended_at.map(|t| t.to_rfc3339()),
                session.duration_sec,
                session.video_path,
                session.frame_count as i64,
                session.sheet_count as i64,
                session.voxtray_session_id,
                serde_json::to_string(&session.extraction)?,
            ],
        )?;
        Ok(())
    }

    pub fn get_session(&self, session_id: Uuid) -> Result<Option<Session>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, title, status, tags_json, target_json, created_at, ended_at, duration_sec, video_path, frame_count, sheet_count, voxtray_session_id, extraction_json FROM sessions WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![session_id.to_string()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_session(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn list_sessions(&self, limit: usize) -> Result<Vec<Session>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, title, status, tags_json, target_json, created_at, ended_at, duration_sec, video_path, frame_count, sheet_count, voxtray_session_id, extraction_json FROM sessions ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], row_to_session)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn insert_frames(&self, frames: &[FrameRecord]) -> Result<()> {
        let mut conn = self.conn.lock().expect("storage mutex poisoned");
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                r#"
                INSERT INTO frames (
                    id, session_id, frame_index, timestamp_sec, file_path,
                    width, height, dhash, diff_score, reason, created_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                "#,
            )?;
            for f in frames {
                stmt.execute(params![
                    f.id.to_string(),
                    f.session_id.to_string(),
                    f.index as i64,
                    f.timestamp_sec,
                    f.file_path,
                    f.width as i64,
                    f.height as i64,
                    f.dhash,
                    f.diff_score as f64,
                    f.reason,
                    f.created_at.to_rfc3339(),
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_frames(&self, session_id: Uuid) -> Result<Vec<FrameRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, frame_index, timestamp_sec, file_path, width, height, dhash, diff_score, reason, created_at FROM frames WHERE session_id = ?1 ORDER BY frame_index ASC",
        )?;
        let rows = stmt.query_map(params![session_id.to_string()], |row| {
            let id: String = row.get(0)?;
            let sid: String = row.get(1)?;
            let created: String = row.get(10)?;
            Ok(FrameRecord {
                id: Uuid::parse_str(&id).unwrap_or_else(|_| Uuid::nil()),
                session_id: Uuid::parse_str(&sid).unwrap_or_else(|_| Uuid::nil()),
                index: row.get::<_, i64>(2)? as usize,
                timestamp_sec: row.get(3)?,
                file_path: row.get(4)?,
                width: row.get::<_, i64>(5)? as u32,
                height: row.get::<_, i64>(6)? as u32,
                dhash: row.get(7)?,
                diff_score: row.get::<_, f64>(8)? as f32,
                reason: row.get(9)?,
                created_at: parse_dt(&created),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn insert_sheets(&self, sheets: &[ContactSheetRecord]) -> Result<()> {
        let mut conn = self.conn.lock().expect("storage mutex poisoned");
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                r#"
                INSERT INTO sheets (
                    id, session_id, sheet_index, start_sec, end_sec, cols, rows, frame_count, file_path
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                "#,
            )?;
            for s in sheets {
                stmt.execute(params![
                    s.id.to_string(),
                    s.session_id.to_string(),
                    s.index as i64,
                    s.start_sec,
                    s.end_sec,
                    s.cols as i64,
                    s.rows as i64,
                    s.frame_count as i64,
                    s.file_path,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn append_event(&self, event: &SessionEventRecord) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            "INSERT INTO events (id, session_id, timestamp_sec, kind, text, metadata_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                event.id.to_string(),
                event.session_id.to_string(),
                event.timestamp_sec,
                event.kind,
                event.text,
                serde_json::to_string(&event.metadata)?,
                event.created_at.to_rfc3339(),
            ],
        )?;
        conn.execute(
            "INSERT INTO events_fts (event_id, session_id, kind, text) VALUES (?1, ?2, ?3, ?4)",
            params![
                event.id.to_string(),
                event.session_id.to_string(),
                event.kind,
                event.text,
            ],
        )?;
        Ok(())
    }

    pub fn search_events(&self, query: &str, limit: usize) -> Result<Vec<SessionEventRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            r#"
            SELECT e.id, e.session_id, e.timestamp_sec, e.kind, e.text, e.metadata_json, e.created_at
            FROM events_fts f
            JOIN events e ON e.id = f.event_id
            WHERE events_fts MATCH ?1
            ORDER BY bm25(events_fts)
            LIMIT ?2
            "#,
        )?;
        let rows = stmt.query_map(params![query, limit as i64], |row| {
            let id: String = row.get(0)?;
            let sid: String = row.get(1)?;
            let meta: String = row.get(5)?;
            let created: String = row.get(6)?;
            Ok(SessionEventRecord {
                id: Uuid::parse_str(&id).unwrap_or_else(|_| Uuid::nil()),
                session_id: Uuid::parse_str(&sid).unwrap_or_else(|_| Uuid::nil()),
                timestamp_sec: row.get(2)?,
                kind: row.get(3)?,
                text: row.get(4)?,
                metadata: serde_json::from_str(&meta).unwrap_or_default(),
                created_at: parse_dt(&created),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_webhook(&self, hook: &WebhookRecord) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            "INSERT INTO webhooks (id, url, events_json, secret, enabled, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET url=excluded.url, events_json=excluded.events_json, secret=excluded.secret, enabled=excluded.enabled",
            params![
                hook.id.to_string(),
                hook.url,
                serde_json::to_string(&hook.events)?,
                hook.secret,
                if hook.enabled { 1 } else { 0 },
                hook.created_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn delete_session(&self, session_id: Uuid) -> Result<bool> {
        let deleted = {
            let mut conn = self.conn.lock().expect("storage mutex poisoned");
            let tx = conn.transaction()?;
            let sid = session_id.to_string();
            tx.execute("DELETE FROM events_fts WHERE session_id = ?1", params![&sid])?;
            let changed = tx.execute("DELETE FROM sessions WHERE id = ?1", params![&sid])?;
            tx.commit()?;
            changed > 0
        };
        if deleted {
            let dir = self.session_dir(session_id);
            if dir.exists() {
                std::fs::remove_dir_all(&dir).with_context(|| {
                    format!("failed to remove session directory {}", dir.display())
                })?;
            }
        }
        Ok(deleted)
    }

    pub fn list_sessions_filtered(
        &self,
        query: Option<&str>,
        tag: Option<&str>,
        status: Option<SessionStatus>,
        limit: usize,
    ) -> Result<Vec<Session>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let q = query.map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase);
        let t = tag.map(str::trim).filter(|s| !s.is_empty());

        let conn = self.conn.lock().expect("storage mutex poisoned");
        let sessions = if let Some(st) = status {
            let mut stmt = conn.prepare(
                "SELECT id, title, status, tags_json, target_json, created_at, ended_at, duration_sec, video_path, frame_count, sheet_count, voxtray_session_id, extraction_json FROM sessions WHERE status = ?1 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(params![st.as_str()], row_to_session)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, title, status, tags_json, target_json, created_at, ended_at, duration_sec, video_path, frame_count, sheet_count, voxtray_session_id, extraction_json FROM sessions ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map([], row_to_session)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut out = Vec::new();
        for s in sessions {
            if let Some(tag_filter) = t {
                if !s.tags.iter().any(|existing| existing == tag_filter) {
                    continue;
                }
            }
            if let Some(ref q_lower) = q {
                let title_hit = s.title.to_lowercase().contains(q_lower);
                let tag_hit = s.tags.iter().any(|tg| tg.to_lowercase().contains(q_lower));
                let id_hit = s.id.to_string().to_lowercase().contains(q_lower);
                let vox_hit = s
                    .voxtray_session_id
                    .as_deref()
                    .map(|v| v.to_lowercase().contains(q_lower))
                    .unwrap_or(false);
                if !(title_hit || tag_hit || id_hit || vox_hit) {
                    continue;
                }
            }
            out.push(s);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    pub fn search_sessions_by_title(&self, query: &str, limit: usize) -> Result<Vec<Session>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.list_sessions(limit);
        }
        let escaped = trimmed
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");

        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, title, status, tags_json, target_json, created_at, ended_at, duration_sec, video_path, frame_count, sheet_count, voxtray_session_id, extraction_json FROM sessions WHERE LOWER(title) LIKE LOWER(?1) ESCAPE '\\' ORDER BY created_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pattern, limit as i64], row_to_session)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_sheets(&self, session_id: Uuid) -> Result<Vec<ContactSheetRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, sheet_index, start_sec, end_sec, cols, rows, frame_count, file_path FROM sheets WHERE session_id = ?1 ORDER BY sheet_index ASC",
        )?;
        let rows = stmt.query_map(params![session_id.to_string()], |row| {
            let id: String = row.get(0)?;
            let sid: String = row.get(1)?;
            Ok(ContactSheetRecord {
                id: Uuid::parse_str(&id).unwrap_or_else(|_| Uuid::nil()),
                session_id: Uuid::parse_str(&sid).unwrap_or_else(|_| Uuid::nil()),
                index: row.get::<_, i64>(2)? as usize,
                start_sec: row.get(3)?,
                end_sec: row.get(4)?,
                cols: row.get::<_, i64>(5)? as u32,
                rows: row.get::<_, i64>(6)? as u32,
                frame_count: row.get::<_, i64>(7)? as usize,
                file_path: row.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_events(&self, session_id: Uuid) -> Result<Vec<SessionEventRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, timestamp_sec, kind, text, metadata_json, created_at FROM events WHERE session_id = ?1 ORDER BY timestamp_sec ASC, created_at ASC",
        )?;
        let rows = stmt.query_map(params![session_id.to_string()], |row| {
            let id: String = row.get(0)?;
            let sid: String = row.get(1)?;
            let meta: String = row.get(5)?;
            let created: String = row.get(6)?;
            Ok(SessionEventRecord {
                id: Uuid::parse_str(&id).unwrap_or_else(|_| Uuid::nil()),
                session_id: Uuid::parse_str(&sid).unwrap_or_else(|_| Uuid::nil()),
                timestamp_sec: row.get(2)?,
                kind: row.get(3)?,
                text: row.get(4)?,
                metadata: serde_json::from_str(&meta).unwrap_or_default(),
                created_at: parse_dt(&created),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_webhooks(&self) -> Result<Vec<WebhookRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, url, events_json, secret, enabled, created_at FROM webhooks ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_webhook)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_webhook(&self, id: Uuid) -> Result<Option<WebhookRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, url, events_json, secret, enabled, created_at FROM webhooks WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id.to_string()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_webhook(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn delete_webhook(&self, id: Uuid) -> Result<bool> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let changed = conn.execute("DELETE FROM webhooks WHERE id = ?1", params![id.to_string()])?;
        Ok(changed > 0)
    }

    /// Delete recorded `.mkv`/video files older than `older_than_days` that reside
    /// inside FrameTray's `data_dir` (never deletes external user source videos).
    pub fn prune_old_videos(&self, older_than_days: u32) -> Result<usize> {
        let cutoff = Utc::now() - chrono::Duration::days(i64::from(older_than_days));
        let canonical_root = std::fs::canonicalize(&self.data_dir)
            .unwrap_or_else(|_| self.data_dir.clone());

        let candidates: Vec<(String, String, DateTime<Utc>)> = {
            let conn = self.conn.lock().expect("storage mutex poisoned");
            let mut stmt = conn.prepare(
                "SELECT id, video_path, created_at, ended_at FROM sessions WHERE video_path IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |row| {
                let id: String = row.get(0)?;
                let vpath: String = row.get(1)?;
                let created_at: String = row.get(2)?;
                let ended_at: Option<String> = row.get(3)?;
                let ts = ended_at
                    .as_deref()
                    .map(parse_dt)
                    .unwrap_or_else(|| parse_dt(&created_at));
                Ok((id, vpath, ts))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut pruned = 0usize;
        for (sid, vpath_str, ts) in candidates {
            if ts >= cutoff {
                continue;
            }
            let path = PathBuf::from(&vpath_str);
            if !path.is_file() {
                continue;
            }
            let canonical_file = match std::fs::canonicalize(&path) {
                Ok(p) => p,
                Err(_) => continue,
            };
            if !canonical_file.starts_with(&canonical_root) {
                continue;
            }
            if std::fs::remove_file(&canonical_file).is_ok() {
                let conn = self.conn.lock().expect("storage mutex poisoned");
                conn.execute(
                    "UPDATE sessions SET video_path = NULL WHERE id = ?1",
                    params![sid],
                )?;
                pruned += 1;
            }
        }
        Ok(pruned)
    }

    /// Prune ad-hoc screenshot files inside `data_dir/captures/` by age (`retention_hours`)
    /// and maximum retained file count (`max_count`).
    ///
    /// Never follows symlinks or deletes files outside `data_dir/captures/`.
    pub fn prune_captures(&self, retention_hours: u32, max_count: usize) -> Result<usize> {
        let captures_dir = self.data_dir.join("captures");
        if !captures_dir.is_dir() {
            return Ok(0);
        }
        let canonical_captures = std::fs::canonicalize(&captures_dir)
            .unwrap_or_else(|_| captures_dir.clone());

        let cutoff = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(
                u64::from(retention_hours).saturating_mul(3600),
            ))
            .unwrap_or(std::time::UNIX_EPOCH);

        let mut entries: Vec<(PathBuf, std::time::SystemTime, String)> = Vec::new();
        for entry in std::fs::read_dir(&captures_dir)?.flatten() {
            let path = entry.path();
            let sym_meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
                continue;
            }
            let canonical_file = match std::fs::canonicalize(&path) {
                Ok(p) => p,
                Err(_) => continue,
            };
            if !canonical_file.starts_with(&canonical_captures) {
                continue;
            }
            let modified = sym_meta
                .modified()
                .unwrap_or(std::time::UNIX_EPOCH);
            let name = entry.file_name().to_string_lossy().to_string();
            entries.push((canonical_file, modified, name));
        }

        let mut pruned = 0usize;
        let mut remaining = Vec::with_capacity(entries.len());

        // 1. Delete files strictly older than retention_hours.
        for (path, modified, name) in entries {
            if modified < cutoff {
                if std::fs::remove_file(&path).is_ok() {
                    pruned += 1;
                }
            } else {
                remaining.push((path, modified, name));
            }
        }

        // 2. Enforce max_count by removing oldest remaining captures first.
        if remaining.len() > max_count {
            remaining.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
            let to_remove = remaining.len() - max_count;
            for (path, _, _) in remaining.into_iter().take(to_remove) {
                if std::fs::remove_file(&path).is_ok() {
                    pruned += 1;
                }
            }
        }

        Ok(pruned)
    }

    /// Enforce `max_disk_mb` across `data_dir`. If total disk usage exceeds the limit,
    /// deletes oldest files in `data_dir/captures/` first, then oldest inactive `.mkv`
    /// recordings inside `data_dir` without touching active session recordings or external files.
    ///
    /// A `max_disk_mb` of `0` disables the cap and returns `Ok(0)`.
    pub fn enforce_max_disk_mb(&self, max_disk_mb: u64) -> Result<usize> {
        if max_disk_mb == 0 {
            return Ok(0);
        }
        self.enforce_max_disk_bytes(max_disk_mb.saturating_mul(1024 * 1024))
    }

    /// Byte-granularity implementation backing [`Self::enforce_max_disk_mb`].
    pub fn enforce_max_disk_bytes(&self, max_disk_bytes: u64) -> Result<usize> {
        if max_disk_bytes == 0 {
            return Ok(0);
        }
        let mut current = self.total_disk_bytes()?;
        if current <= max_disk_bytes {
            return Ok(0);
        }

        let canonical_root = std::fs::canonicalize(&self.data_dir)
            .unwrap_or_else(|_| self.data_dir.clone());
        let mut deleted = 0usize;

        // Phase 1: Delete oldest ad-hoc captures under `data_dir/captures/` first.
        let captures_dir = self.data_dir.join("captures");
        if captures_dir.is_dir() {
            let canonical_captures = std::fs::canonicalize(&captures_dir)
                .unwrap_or_else(|_| captures_dir.clone());
            let mut cap_files: Vec<(PathBuf, std::time::SystemTime, String, u64)> = Vec::new();
            for entry in std::fs::read_dir(&captures_dir)?.flatten() {
                let path = entry.path();
                let sym_meta = match std::fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
                    continue;
                }
                let canonical_file = match std::fs::canonicalize(&path) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                if !canonical_file.starts_with(&canonical_captures) {
                    continue;
                }
                let modified = sym_meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                let name = entry.file_name().to_string_lossy().to_string();
                cap_files.push((canonical_file, modified, name, sym_meta.len()));
            }
            cap_files.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
            for (path, _, _, len) in cap_files {
                if current <= max_disk_bytes {
                    break;
                }
                if std::fs::remove_file(&path).is_ok() {
                    current = current.saturating_sub(len);
                    deleted += 1;
                }
            }
        }

        if current <= max_disk_bytes {
            return Ok(deleted);
        }

        // Phase 2: Delete oldest inactive `.mkv` recordings inside `data_dir`.
        // Active sessions (`recording`, `paused`, `processing`) are strictly protected.
        let (active_session_ids, db_candidates) = {
            let conn = self.conn.lock().expect("storage mutex poisoned");
            let mut active_stmt = conn.prepare(
                "SELECT id FROM sessions WHERE status IN ('recording', 'paused', 'processing')",
            )?;
            let active_ids: std::collections::HashSet<String> = active_stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;

            let mut stmt = conn.prepare(
                "SELECT id, video_path, created_at, ended_at FROM sessions \
                 WHERE video_path IS NOT NULL AND status NOT IN ('recording', 'paused', 'processing')",
            )?;
            let rows = stmt.query_map([], |row| {
                let id: String = row.get(0)?;
                let vpath: String = row.get(1)?;
                let created_at: String = row.get(2)?;
                let ended_at: Option<String> = row.get(3)?;
                let ts = ended_at
                    .as_deref()
                    .map(parse_dt)
                    .unwrap_or_else(|| parse_dt(&created_at));
                Ok((id, vpath, ts))
            })?;
            let list = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            (active_ids, list)
        };

        let mut mkv_candidates: Vec<(Option<String>, PathBuf, i64, u64)> = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();

        for (sid, vpath_str, ts) in db_candidates {
            let path = PathBuf::from(&vpath_str);
            let is_mkv = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"));
            if !is_mkv {
                continue;
            }
            let sym_meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
                continue;
            }
            let canonical_file = match std::fs::canonicalize(&path) {
                Ok(p) => p,
                Err(_) => continue,
            };
            if !canonical_file.starts_with(&canonical_root) {
                continue;
            }
            if seen_paths.insert(canonical_file.clone()) {
                mkv_candidates.push((Some(sid), canonical_file, ts.timestamp_millis(), sym_meta.len()));
            }
        }

        // Also scan `data_dir/sessions/*/*.mkv` for any untracked inactive `.mkv` files.
        let sessions_dir = self.data_dir.join("sessions");
        if sessions_dir.is_dir() {
            for session_entry in std::fs::read_dir(&sessions_dir)?.flatten() {
                let sdir = session_entry.path();
                if !sdir.is_dir() {
                    continue;
                }
                let dir_name = session_entry.file_name().to_string_lossy().to_string();
                if active_session_ids.contains(&dir_name) {
                    continue;
                }
                for file_entry in std::fs::read_dir(&sdir).into_iter().flatten().flatten() {
                    let path = file_entry.path();
                    let is_mkv = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"));
                    if !is_mkv {
                        continue;
                    }
                    let sym_meta = match std::fs::symlink_metadata(&path) {
                        Ok(m) => m,
                        Err(_) => continue,
                    };
                    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
                        continue;
                    }
                    let canonical_file = match std::fs::canonicalize(&path) {
                        Ok(p) => p,
                        Err(_) => continue,
                    };
                    if !canonical_file.starts_with(&canonical_root) {
                        continue;
                    }
                    if seen_paths.insert(canonical_file.clone()) {
                        let ts_ms = sym_meta
                            .modified()
                            .ok()
                            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0);
                        mkv_candidates.push((None, canonical_file, ts_ms, sym_meta.len()));
                    }
                }
            }
        }

        mkv_candidates.sort_by_key(|(_, _, ts_ms, _)| *ts_ms);

        for (sid_opt, path, _, len) in mkv_candidates {
            if current <= max_disk_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                if let Some(sid) = sid_opt {
                    let conn = self.conn.lock().expect("storage mutex poisoned");
                    let _ = conn.execute(
                        "UPDATE sessions SET video_path = NULL WHERE id = ?1",
                        params![sid],
                    );
                }
                current = current.saturating_sub(len);
                deleted += 1;
            }
        }

        Ok(deleted)
    }

    pub fn total_disk_bytes(&self) -> Result<u64> {
        Ok(dir_size_bytes(&self.data_dir))
    }

    /// Return up to `limit` most recent frames captured/extracted since `since`.
    pub fn list_recent_frames(
        &self,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<FrameRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, frame_index, timestamp_sec, file_path, width, height, dhash, diff_score, reason, created_at FROM frames ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let sid: String = row.get(1)?;
            let created: String = row.get(10)?;
            Ok(FrameRecord {
                id: Uuid::parse_str(&id).unwrap_or_else(|_| Uuid::nil()),
                session_id: Uuid::parse_str(&sid).unwrap_or_else(|_| Uuid::nil()),
                index: row.get::<_, i64>(2)? as usize,
                timestamp_sec: row.get(3)?,
                file_path: row.get(4)?,
                width: row.get::<_, i64>(5)? as u32,
                height: row.get::<_, i64>(6)? as u32,
                dhash: row.get(7)?,
                diff_score: row.get::<_, f64>(8)? as f32,
                reason: row.get(9)?,
                created_at: parse_dt(&created),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            let f = r?;
            if f.created_at >= since {
                out.push(f);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Return up to `limit` most recent timeline events/bookmarks/transcript cues since `since`.
    pub fn list_recent_events(
        &self,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<SessionEventRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, session_id, timestamp_sec, kind, text, metadata_json, created_at FROM events ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let sid: String = row.get(1)?;
            let meta: String = row.get(5)?;
            let created: String = row.get(6)?;
            Ok(SessionEventRecord {
                id: Uuid::parse_str(&id).unwrap_or_else(|_| Uuid::nil()),
                session_id: Uuid::parse_str(&sid).unwrap_or_else(|_| Uuid::nil()),
                timestamp_sec: row.get(2)?,
                kind: row.get(3)?,
                text: row.get(4)?,
                metadata: serde_json::from_str(&meta).unwrap_or_default(),
                created_at: parse_dt(&created),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            let e = r?;
            if e.created_at >= since {
                out.push(e);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Write `manifest.json` atomically inside the session directory.
    pub fn write_manifest(&self, session: &Session, frames: &[FrameRecord], sheets: &[ContactSheetRecord]) -> Result<PathBuf> {
        let (root, _, _) = self.ensure_session_dirs(session.id)?;
        let manifest_path = root.join("manifest.json");
        let tmp_path = root.join("manifest.json.tmp");
        let payload = serde_json::json!({
            "session": session,
            "frames": frames,
            "sheets": sheets,
        });
        std::fs::write(&tmp_path, serde_json::to_vec_pretty(&payload)?)?;
        std::fs::rename(&tmp_path, &manifest_path)?;
        Ok(manifest_path)
    }
}

fn dir_size_bytes(path: &Path) -> u64 {
    let entries = match std::fs::read_dir(path) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_file() {
            total = total.saturating_add(meta.len());
        } else if meta.is_dir() {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
        }
    }
    total
}

fn row_to_webhook(row: &rusqlite::Row<'_>) -> rusqlite::Result<WebhookRecord> {
    let id: String = row.get(0)?;
    let events_json: String = row.get(2)?;
    let enabled: i64 = row.get(4)?;
    let created_at: String = row.get(5)?;
    Ok(WebhookRecord {
        id: Uuid::parse_str(&id).unwrap_or_else(|_| Uuid::nil()),
        url: row.get(1)?,
        events: serde_json::from_str(&events_json).unwrap_or_default(),
        secret: row.get(3)?,
        enabled: enabled != 0,
        created_at: parse_dt(&created_at),
    })
}

fn parse_dt(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let id: String = row.get(0)?;
    let status: String = row.get(2)?;
    let tags_json: String = row.get(3)?;
    let target_json: String = row.get(4)?;
    let created_at: String = row.get(5)?;
    let ended_at: Option<String> = row.get(6)?;
    let extraction_json: String = row.get(12)?;

    Ok(Session {
        id: Uuid::parse_str(&id).unwrap_or_else(|_| Uuid::nil()),
        title: row.get(1)?,
        status: SessionStatus::from_db(&status),
        tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        target: serde_json::from_str::<CaptureTarget>(&target_json).unwrap_or_default(),
        created_at: parse_dt(&created_at),
        ended_at: ended_at.as_deref().map(parse_dt),
        duration_sec: row.get(7)?,
        video_path: row.get(8)?,
        frame_count: row.get::<_, i64>(9)? as usize,
        sheet_count: row.get::<_, i64>(10)? as usize,
        voxtray_session_id: row.get(11)?,
        extraction: serde_json::from_str::<ExtractionOptions>(&extraction_json).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    fn write_file_with_age(path: &Path, bytes: &[u8], age_secs: u64) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
        if age_secs > 0 {
            let mtime = SystemTime::now()
                .checked_sub(Duration::from_secs(age_secs))
                .unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(mtime).unwrap();
        }
    }

    fn make_session(
        id: Uuid,
        status: SessionStatus,
        created_at: DateTime<Utc>,
        video_path: Option<String>,
    ) -> Session {
        Session {
            id,
            title: format!("session-{id}"),
            status,
            tags: Vec::new(),
            target: CaptureTarget::PrimaryDisplay,
            created_at,
            ended_at: if status == SessionStatus::Completed {
                Some(created_at + chrono::Duration::minutes(5))
            } else {
                None
            },
            duration_sec: Some(300.0),
            video_path,
            frame_count: 0,
            sheet_count: 0,
            voxtray_session_id: None,
            extraction: ExtractionOptions::default(),
        }
    }

    #[test]
    fn prune_captures_removes_expired_and_enforces_max_count() {
        let dir = TempDir::new().unwrap();
        let storage = Storage::open(dir.path()).unwrap();
        let caps = dir.path().join("captures");

        // 2 expired captures (>72h old) and 4 recent captures with staggered ages.
        write_file_with_age(&caps.join("shot_old_1.webp"), b"old1", 100 * 3600);
        write_file_with_age(&caps.join("shot_old_2.webp"), b"old2", 80 * 3600);
        write_file_with_age(&caps.join("shot_recent_1.webp"), b"rec1", 400);
        write_file_with_age(&caps.join("shot_recent_2.webp"), b"rec2", 300);
        write_file_with_age(&caps.join("shot_recent_3.webp"), b"rec3", 200);
        write_file_with_age(&caps.join("shot_recent_4.webp"), b"rec4", 100);

        let pruned = storage.prune_captures(72, 2).unwrap();
        assert_eq!(pruned, 4);
        assert!(!caps.join("shot_old_1.webp").exists());
        assert!(!caps.join("shot_old_2.webp").exists());
        assert!(!caps.join("shot_recent_1.webp").exists());
        assert!(!caps.join("shot_recent_2.webp").exists());
        assert!(caps.join("shot_recent_3.webp").exists());
        assert!(caps.join("shot_recent_4.webp").exists());
    }

    #[test]
    fn prune_captures_handles_missing_dir_safely() {
        let dir = TempDir::new().unwrap();
        let storage = Storage::open(dir.path()).unwrap();
        assert_eq!(storage.prune_captures(72, 200).unwrap(), 0);
    }

    #[test]
    fn enforce_max_disk_deletes_captures_first_then_inactive_mkvs_protecting_active() {
        let dir = TempDir::new().unwrap();
        let storage = Storage::open(dir.path()).unwrap();

        // External video outside data_dir must NEVER be deleted.
        let ext_dir = TempDir::new().unwrap();
        let ext_mkv = ext_dir.path().join("external_source.mkv");
        write_file_with_age(&ext_mkv, &vec![7u8; 600_000], 5000);

        // 2 ad-hoc captures (400 KB each = 800 KB)
        let caps = dir.path().join("captures");
        let cap_old = caps.join("shot_1.webp");
        let cap_new = caps.join("shot_2.webp");
        write_file_with_age(&cap_old, &vec![1u8; 400_000], 1000);
        write_file_with_age(&cap_new, &vec![2u8; 400_000], 500);

        // 1 completed old session inside data_dir (600 KB)
        let old_sid = Uuid::new_v4();
        let (old_root, _, _) = storage.ensure_session_dirs(old_sid).unwrap();
        let old_mkv = old_root.join("recording.mkv");
        write_file_with_age(&old_mkv, &vec![3u8; 600_000], 3600);
        let old_sess = make_session(
            old_sid,
            SessionStatus::Completed,
            Utc::now() - chrono::Duration::hours(24),
            Some(old_mkv.to_string_lossy().to_string()),
        );
        storage.upsert_session(&old_sess).unwrap();

        // 1 completed session pointing to external video (must be skipped!)
        let ext_sid = Uuid::new_v4();
        let ext_sess = make_session(
            ext_sid,
            SessionStatus::Completed,
            Utc::now() - chrono::Duration::hours(48),
            Some(ext_mkv.to_string_lossy().to_string()),
        );
        storage.upsert_session(&ext_sess).unwrap();

        // 1 ACTIVE recording session inside data_dir (700 KB — must NEVER be deleted!)
        let active_sid = Uuid::new_v4();
        let (active_root, _, _) = storage.ensure_session_dirs(active_sid).unwrap();
        let active_mkv = active_root.join("recording.mkv");
        write_file_with_age(&active_mkv, &vec![4u8; 700_000], 10);
        let active_sess = make_session(
            active_sid,
            SessionStatus::Recording,
            Utc::now() - chrono::Duration::minutes(2),
            Some(active_mkv.to_string_lossy().to_string()),
        );
        storage.upsert_session(&active_sess).unwrap();

        // Total data_dir is >2.1 MB (captures 800KB + old_mkv 600KB + active_mkv 700KB + sqlite).
        // Enforce 1 MB cap via enforce_max_disk_mb(1):
        // Should delete both captures first, then old_mkv (clearing its video_path),
        // leaving active_mkv (700 KB + sqlite < 1 MB) and external_source.mkv untouched!
        let deleted = storage.enforce_max_disk_mb(1).unwrap();
        assert_eq!(deleted, 3);
        assert!(!cap_old.exists(), "oldest capture should be deleted");
        assert!(!cap_new.exists(), "newer capture should be deleted before mkvs");
        assert!(!old_mkv.exists(), "oldest inactive mkv should be deleted");
        assert!(active_mkv.exists(), "active recording mkv MUST NOT be deleted");
        assert!(ext_mkv.exists(), "external video outside data_dir MUST NOT be deleted");

        let refreshed_old = storage.get_session(old_sid).unwrap().unwrap();
        assert!(
            refreshed_old.video_path.is_none(),
            "deleted mkv session should clear video_path in SQLite"
        );
        let refreshed_active = storage.get_session(active_sid).unwrap().unwrap();
        assert!(refreshed_active.video_path.is_some());
    }

    #[test]
    fn enforce_max_disk_mb_zero_is_noop() {
        let dir = TempDir::new().unwrap();
        let storage = Storage::open(dir.path()).unwrap();
        write_file_with_age(&dir.path().join("captures/shot.webp"), b"hello", 0);
        assert_eq!(storage.enforce_max_disk_mb(0).unwrap(), 0);
        assert!(dir.path().join("captures/shot.webp").exists());
    }
}

