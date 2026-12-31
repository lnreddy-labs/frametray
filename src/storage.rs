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
