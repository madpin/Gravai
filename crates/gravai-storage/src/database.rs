//! Database connection and CRUD operations.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

use crate::migrations;

/// Bookmark notes are short annotations, bounded by Unicode scalar count.
fn bookmark_note(note: Option<&str>) -> Result<Option<&str>, rusqlite::Error> {
    let note = note.map(str::trim).filter(|s| !s.is_empty());
    if note.is_some_and(|s| s.chars().count() > 500) {
        return Err(rusqlite::Error::InvalidParameterName(
            "Bookmark notes are limited to 500 characters".into(),
        ));
    }
    Ok(note)
}

/// A session record from the database.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub duration_seconds: Option<f64>,
    pub title: Option<String>,
    pub meeting_app: Option<String>,
    pub state: String,
}

/// An utterance record from the database.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UtteranceRecord {
    pub id: i64,
    pub session_id: String,
    pub timestamp: String,
    pub source: String,
    pub speaker: Option<String>,
    pub text: String,
    pub confidence: Option<f64>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sentiment_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sentiment_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emotions_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrected_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correction_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correction_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrected_at: Option<String>,
}

/// A knowledge base entry for transcript correction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeEntry {
    pub id: i64,
    pub category: String,
    pub name: String,
    /// JSON array of likely ASR misspellings, e.g. `["joe pinto", "Joao Pinto"]`
    pub aliases: Option<String>,
    pub context: Option<String>,
    pub active: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// A stored voice vector for one transcript line.
#[derive(Debug, Clone)]
pub struct SpeakerEmbeddingRow {
    pub utterance_id: i64,
    pub embedding: Vec<f32>,
    pub locked: bool,
    pub speaker: Option<String>,
    pub start_ms: i64,
}

/// A saved voice. `embedding_sum` is the sum of every confirmed sample.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceProfileRecord {
    pub id: i64,
    pub name: String,
    pub line_count: i64,
    pub session_count: i64,
    pub created_at: String,
    pub updated_at: String,
    /// Voice data stays in the backend.
    #[serde(skip)]
    pub embedding_sum: Vec<f32>,
}

/// One speaker in one session that taught a profile its voice.
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceSampleLink {
    pub profile_id: i64,
    pub speaker: String,
}

fn embedding_blob(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn embedding_from_blob(bytes: &[u8]) -> Vec<f32> {
    let (chunks, _) = bytes.as_chunks::<4>();
    chunks
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect()
}

/// A bookmark record anchored to a session timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookmarkRecord {
    pub id: i64,
    pub session_id: String,
    pub offset_ms: i64,
    pub note: Option<String>,
    pub created_at: String,
}

/// Durable audio lifecycle status, separate from transcript/session content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioArchivalRecord {
    pub session_id: String,
    pub replay_path: Option<String>,
    pub mime: Option<String>,
    pub state: String,
    pub raw_deleted_at: Option<String>,
    pub error: Option<String>,
}

/// A persisted meeting summary for a session.
///
/// `key_decisions`, `action_items`, `open_questions` are stored as JSON
/// strings in the DB (matching the schema in `001_initial.sql`). The
/// Tauri layer parses them back into structured arrays before returning
/// to the frontend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryRecord {
    pub id: i64,
    pub session_id: String,
    pub tldr: Option<String>,
    pub key_decisions: Option<String>,
    pub action_items: Option<String>,
    pub open_questions: Option<String>,
    pub created_at: String,
    pub provider: Option<String>,
}

/// Main database handle.
///
/// `Connection` is `Send` but not `Sync`, so we wrap it in an internal
/// `Mutex` to make `Arc<Database>` shareable across threads. Locks are
/// held only for the duration of each statement (or query iteration),
/// which is short enough that contention is negligible for the access
/// patterns in this app (≤ 1 write per utterance, infrequent reads).
pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    /// Open (or create) the database at the given path, running migrations.
    pub fn open(path: &std::path::Path) -> Result<Self, rusqlite::Error> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=5000;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-20000;",
        )?;
        migrations::run_migrations(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Open an in-memory database (for testing).
    pub fn open_in_memory() -> Result<Self, rusqlite::Error> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        migrations::run_migrations(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    // -- Sessions --

    pub fn create_session(&self, session: &SessionRecord) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (id, started_at, ended_at, duration_seconds, title, meeting_app, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                session.id,
                session.started_at,
                session.ended_at,
                session.duration_seconds,
                session.title,
                session.meeting_app,
                session.state,
            ],
        )?;
        Ok(())
    }

    pub fn update_session_state(
        &self,
        session_id: &str,
        state: &str,
        ended_at: Option<&str>,
        duration_seconds: Option<f64>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET state = ?1, ended_at = ?2, duration_seconds = ?3 WHERE id = ?4",
            params![state, ended_at, duration_seconds, session_id],
        )?;
        Ok(())
    }

    /// Reopen a stopped session and invalidate its summary in one transaction.
    /// Transcript rows, speaker edits, bookmarks and original metadata are retained.
    pub fn reopen_session(&self, session_id: &str, duration: f64) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE sessions SET state = 'recording', ended_at = NULL, duration_seconds = ?2 WHERE id = ?1 AND state = 'stopped'",
            params![session_id, duration],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute(
            "DELETE FROM session_summaries WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.execute(
            "DELETE FROM session_audio_archival WHERE session_id=?1",
            [session_id],
        )?;
        tx.commit()
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, started_at, ended_at, duration_seconds, title, meeting_app, state
             FROM sessions WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![session_id], |row| {
            Ok(SessionRecord {
                id: row.get(0)?,
                started_at: row.get(1)?,
                ended_at: row.get(2)?,
                duration_seconds: row.get(3)?,
                title: row.get(4)?,
                meeting_app: row.get(5)?,
                state: row.get(6)?,
            })
        })?;
        match rows.next() {
            Some(Ok(record)) => Ok(Some(record)),
            Some(Err(e)) => Err(e),
            None => Ok(None),
        }
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, started_at, ended_at, duration_seconds, title, meeting_app, state
             FROM sessions ORDER BY started_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SessionRecord {
                id: row.get(0)?,
                started_at: row.get(1)?,
                ended_at: row.get(2)?,
                duration_seconds: row.get(3)?,
                title: row.get(4)?,
                meeting_app: row.get(5)?,
                state: row.get(6)?,
            })
        })?;
        rows.collect()
    }

    /// Store the settings a recording started with (JSON).
    pub fn set_session_snapshot(
        &self,
        session_id: &str,
        snapshot_json: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET config_snapshot = ?1 WHERE id = ?2",
            params![snapshot_json, session_id],
        )?;
        Ok(())
    }

    /// Settings a recording started with, if it was recorded with a snapshot.
    pub fn get_session_snapshot(
        &self,
        session_id: &str,
    ) -> Result<Option<String>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT config_snapshot FROM sessions WHERE id = ?1")?;
        let mut rows =
            stmt.query_map(params![session_id], |row| row.get::<_, Option<String>>(0))?;
        match rows.next() {
            Some(row) => row,
            None => Ok(None),
        }
    }

    /// Newest recordings that have a snapshot: `(session, snapshot_json)`.
    pub fn recent_session_snapshots(
        &self,
        limit: usize,
    ) -> Result<Vec<(SessionRecord, String)>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, started_at, ended_at, duration_seconds, title, meeting_app, state, config_snapshot
             FROM sessions WHERE config_snapshot IS NOT NULL
             ORDER BY started_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok((
                SessionRecord {
                    id: row.get(0)?,
                    started_at: row.get(1)?,
                    ended_at: row.get(2)?,
                    duration_seconds: row.get(3)?,
                    title: row.get(4)?,
                    meeting_app: row.get(5)?,
                    state: row.get(6)?,
                },
                row.get(7)?,
            ))
        })?;
        rows.collect()
    }

    pub fn delete_session(&self, session_id: &str) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let count = conn.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])?;
        Ok(count > 0)
    }

    /// Rename a session — sets the `title` column for the given session ID.
    pub fn rename_session(&self, session_id: &str, title: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET title = ?1 WHERE id = ?2",
            params![title, session_id],
        )?;
        Ok(())
    }

    pub fn set_audio_archival(&self, audio: &AudioArchivalRecord) -> Result<(), rusqlite::Error> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO session_audio_archival (session_id,replay_path,mime,state,raw_deleted_at,error)
             VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(session_id) DO UPDATE SET
             replay_path=excluded.replay_path,mime=excluded.mime,state=excluded.state,
             raw_deleted_at=excluded.raw_deleted_at,error=excluded.error",
            params![audio.session_id,audio.replay_path,audio.mime,audio.state,audio.raw_deleted_at,audio.error])?;
        Ok(())
    }

    pub fn audio_archival(&self, id: &str) -> Result<Option<AudioArchivalRecord>, rusqlite::Error> {
        use rusqlite::OptionalExtension;
        self.conn.lock().unwrap().query_row(
            "SELECT session_id,replay_path,mime,state,raw_deleted_at,error FROM session_audio_archival WHERE session_id=?1",
            [id], |r| Ok(AudioArchivalRecord { session_id:r.get(0)?,replay_path:r.get(1)?,mime:r.get(2)?,state:r.get(3)?,raw_deleted_at:r.get(4)?,error:r.get(5)? })).optional()
    }

    // -- Bookmarks --

    pub fn insert_bookmark(
        &self,
        session_id: &str,
        offset_ms: i64,
        note: Option<&str>,
    ) -> Result<i64, rusqlite::Error> {
        if offset_ms < 0 {
            return Err(rusqlite::Error::InvalidParameterName(
                "Bookmark offset must be nonnegative".into(),
            ));
        }
        let note = bookmark_note(note)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO session_bookmarks (session_id, offset_ms, note) VALUES (?1, ?2, ?3)",
            params![session_id, offset_ms, note],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_bookmarks(&self, session_id: &str) -> Result<Vec<BookmarkRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, offset_ms, note, created_at
             FROM session_bookmarks WHERE session_id = ?1 ORDER BY offset_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(BookmarkRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                offset_ms: row.get(2)?,
                note: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?;
        rows.collect()
    }

    pub fn delete_bookmark(&self, id: i64) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let count = conn.execute("DELETE FROM session_bookmarks WHERE id = ?1", params![id])?;
        Ok(count > 0)
    }

    /// Update a bookmark's note. Trims whitespace; an empty (or all-whitespace)
    /// result clears the note to NULL rather than storing an empty string.
    /// Returns `false` if no bookmark has this id.
    pub fn update_bookmark_note(
        &self,
        id: i64,
        note: Option<&str>,
    ) -> Result<bool, rusqlite::Error> {
        let trimmed = bookmark_note(note)?;
        let conn = self.conn.lock().unwrap();
        let count = conn.execute(
            "UPDATE session_bookmarks SET note = ?1 WHERE id = ?2",
            params![trimmed, id],
        )?;
        Ok(count > 0)
    }

    // -- Session summaries --

    /// Insert or replace the summary for a session. We delete any prior
    /// summary first so a session always has at most one row — re-running
    /// "Generate Summary" overwrites instead of accumulating.
    pub fn upsert_session_summary(
        &self,
        session_id: &str,
        tldr: Option<&str>,
        key_decisions_json: Option<&str>,
        action_items_json: Option<&str>,
        open_questions_json: Option<&str>,
        provider: Option<&str>,
    ) -> Result<i64, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM session_summaries WHERE session_id = ?1",
            params![session_id],
        )?;
        conn.execute(
            "INSERT INTO session_summaries
                (session_id, tldr, key_decisions, action_items, open_questions, provider)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                session_id,
                tldr,
                key_decisions_json,
                action_items_json,
                open_questions_json,
                provider,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Fetch the latest summary for a session, if any.
    pub fn get_session_summary(
        &self,
        session_id: &str,
    ) -> Result<Option<SummaryRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, tldr, key_decisions, action_items, open_questions, created_at, provider
             FROM session_summaries WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![session_id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(SummaryRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                tldr: row.get(2)?,
                key_decisions: row.get(3)?,
                action_items: row.get(4)?,
                open_questions: row.get(5)?,
                created_at: row.get(6)?,
                provider: row.get(7)?,
            }))
        } else {
            Ok(None)
        }
    }

    // -- Utterances --

    pub fn insert_utterance(&self, u: &UtteranceRecord) -> Result<i64, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO utterances (session_id, timestamp, source, speaker, text, confidence, start_ms, end_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                u.session_id,
                u.timestamp,
                u.source,
                u.speaker,
                u.text,
                u.confidence,
                u.start_ms,
                u.end_ms,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_utterances(
        &self,
        session_id: &str,
    ) -> Result<Vec<UtteranceRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, timestamp, source, speaker, text, confidence, start_ms, end_ms,
                    sentiment_label, sentiment_score, emotions_json,
                    corrected_text, correction_status, correction_provider, corrected_at
             FROM utterances WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(UtteranceRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                timestamp: row.get(2)?,
                source: row.get(3)?,
                speaker: row.get(4)?,
                text: row.get(5)?,
                confidence: row.get(6)?,
                start_ms: row.get(7)?,
                end_ms: row.get(8)?,
                sentiment_label: row.get(9)?,
                sentiment_score: row.get(10)?,
                emotions_json: row.get(11)?,
                corrected_text: row.get(12)?,
                correction_status: row.get(13)?,
                correction_provider: row.get(14)?,
                corrected_at: row.get(15)?,
            })
        })?;
        rows.collect()
    }

    /// Fetch utterances added after a given row id (exclusive). Used for incremental live-poll.
    pub fn get_utterances_since(
        &self,
        session_id: &str,
        after_id: i64,
    ) -> Result<Vec<UtteranceRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, timestamp, source, speaker, text, confidence, start_ms, end_ms,
                    sentiment_label, sentiment_score, emotions_json,
                    corrected_text, correction_status, correction_provider, corrected_at
             FROM utterances WHERE session_id = ?1 AND id > ?2 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id, after_id], |row| {
            Ok(UtteranceRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                timestamp: row.get(2)?,
                source: row.get(3)?,
                speaker: row.get(4)?,
                text: row.get(5)?,
                confidence: row.get(6)?,
                start_ms: row.get(7)?,
                end_ms: row.get(8)?,
                sentiment_label: row.get(9)?,
                sentiment_score: row.get(10)?,
                emotions_json: row.get(11)?,
                corrected_text: row.get(12)?,
                correction_status: row.get(13)?,
                correction_provider: row.get(14)?,
                corrected_at: row.get(15)?,
            })
        })?;
        rows.collect()
    }

    /// Full-text search across all utterances.
    pub fn search_utterances(&self, query: &str) -> Result<Vec<UtteranceRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT u.id, u.session_id, u.timestamp, u.source, u.speaker, u.text, u.confidence, u.start_ms, u.end_ms
             FROM utterances u
             JOIN utterances_fts fts ON u.id = fts.rowid
             WHERE utterances_fts MATCH ?1
             ORDER BY rank",
        )?;
        let rows = stmt.query_map(params![query], |row| {
            Ok(UtteranceRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                timestamp: row.get(2)?,
                source: row.get(3)?,
                speaker: row.get(4)?,
                text: row.get(5)?,
                confidence: row.get(6)?,
                start_ms: row.get(7)?,
                end_ms: row.get(8)?,
                sentiment_label: None,
                sentiment_score: None,
                emotions_json: None,
                corrected_text: None,
                correction_status: None,
                correction_provider: None,
                corrected_at: None,
            })
        })?;
        rows.collect()
    }

    /// Update correction fields on an existing utterance (by row id).
    pub fn update_utterance_correction(
        &self,
        id: i64,
        corrected_text: &str,
        provider: &str,
        status: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE utterances SET corrected_text = ?1, correction_provider = ?2, \
             correction_status = ?3, corrected_at = datetime('now') WHERE id = ?4",
            params![corrected_text, provider, status, id],
        )?;
        Ok(())
    }

    /// Mark an utterance correction as failed without overwriting corrected_text.
    /// Called on LLM error so we record the failure but preserve the original displayed text.
    pub fn mark_utterance_correction_error(
        &self,
        id: i64,
        provider: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE utterances SET correction_status = 'error', correction_provider = ?1, \
             corrected_at = datetime('now') WHERE id = ?2",
            params![provider, id],
        )?;
        Ok(())
    }

    /// Mark utterances as pending correction.
    pub fn mark_utterances_correction_pending(&self, ids: &[i64]) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        for id in ids {
            conn.execute(
                "UPDATE utterances SET correction_status = 'pending' WHERE id = ?1",
                params![id],
            )?;
        }
        Ok(())
    }

    /// Fetch specific utterances by their ids (for correction batching).
    pub fn get_utterances_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<Vec<UtteranceRecord>, rusqlite::Error> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let placeholders: String = ids
            .iter()
            .enumerate()
            .map(|(i, _)| {
                if i == 0 {
                    "?1".to_string()
                } else {
                    format!("?{}", i + 1)
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id, session_id, timestamp, source, speaker, text, confidence, start_ms, end_ms,
                    sentiment_label, sentiment_score, emotions_json,
                    corrected_text, correction_status, correction_provider, corrected_at
             FROM utterances WHERE id IN ({}) ORDER BY id ASC",
            placeholders
        );
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = ids
            .iter()
            .map(|id| id as &dyn rusqlite::types::ToSql)
            .collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok(UtteranceRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                timestamp: row.get(2)?,
                source: row.get(3)?,
                speaker: row.get(4)?,
                text: row.get(5)?,
                confidence: row.get(6)?,
                start_ms: row.get(7)?,
                end_ms: row.get(8)?,
                sentiment_label: row.get(9)?,
                sentiment_score: row.get(10)?,
                emotions_json: row.get(11)?,
                corrected_text: row.get(12)?,
                correction_status: row.get(13)?,
                correction_provider: row.get(14)?,
                corrected_at: row.get(15)?,
            })
        })?;
        rows.collect()
    }

    /// Update sentiment fields on an existing utterance (by row id).
    pub fn update_utterance_sentiment(
        &self,
        id: i64,
        label: &str,
        score: f64,
        emotions_json: Option<&str>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE utterances SET sentiment_label = ?1, sentiment_score = ?2, emotions_json = ?3 WHERE id = ?4",
            params![label, score, emotions_json, id],
        )?;
        Ok(())
    }

    /// Fetch utterances with sentiment data for a session (only system-audio utterances with sentiment).
    pub fn get_session_sentiment(
        &self,
        session_id: &str,
    ) -> Result<Vec<UtteranceRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, timestamp, source, speaker, text, confidence, start_ms, end_ms,
                    sentiment_label, sentiment_score, emotions_json,
                    corrected_text, correction_status, correction_provider, corrected_at
             FROM utterances
             WHERE session_id = ?1 AND source = 'system' AND sentiment_label IS NOT NULL
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(UtteranceRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                timestamp: row.get(2)?,
                source: row.get(3)?,
                speaker: row.get(4)?,
                text: row.get(5)?,
                confidence: row.get(6)?,
                start_ms: row.get(7)?,
                end_ms: row.get(8)?,
                sentiment_label: row.get(9)?,
                sentiment_score: row.get(10)?,
                emotions_json: row.get(11)?,
                corrected_text: row.get(12)?,
                correction_status: row.get(13)?,
                correction_provider: row.get(14)?,
                corrected_at: row.get(15)?,
            })
        })?;
        rows.collect()
    }

    /// Rename a speaker within a session — bulk-updates all matching utterances.
    /// Returns the number of rows updated.
    pub fn rename_speaker_in_session(
        &self,
        session_id: &str,
        old_speaker: &str,
        new_speaker: &str,
    ) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let count = conn.execute(
            "UPDATE utterances SET speaker = ?1 WHERE session_id = ?2 AND speaker = ?3",
            params![new_speaker, session_id, old_speaker],
        )?;
        Ok(count)
    }

    /// Replace the speaker on one utterance.
    pub fn update_utterance_speaker(&self, id: i64, speaker: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE utterances SET speaker = ?1 WHERE id = ?2",
            params![speaker, id],
        )?;
        Ok(())
    }

    /// Store the voice vector for a system-audio line. A later rename can lock it.
    pub fn insert_speaker_embedding(
        &self,
        utterance_id: i64,
        embedding: &[f32],
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO utterance_speaker_embeddings (utterance_id, embedding, locked)
             VALUES (?1, ?2, 0)
             ON CONFLICT(utterance_id) DO UPDATE SET embedding = excluded.embedding",
            params![utterance_id, embedding_blob(embedding)],
        )?;
        Ok(())
    }

    /// Keep the user's name when speakers are clustered again at the end of a recording.
    pub fn lock_speaker_embeddings(
        &self,
        session_id: &str,
        speaker: &str,
    ) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let count = conn.execute(
            "UPDATE utterance_speaker_embeddings SET locked = 1
             WHERE utterance_id IN (
                SELECT id FROM utterances WHERE session_id = ?1 AND speaker = ?2
             )",
            params![session_id, speaker],
        )?;
        Ok(count)
    }

    /// Voice vectors for one session, in utterance order.
    pub fn speaker_embeddings_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<SpeakerEmbeddingRow>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT e.utterance_id, e.embedding, e.locked, u.speaker, u.start_ms
             FROM utterance_speaker_embeddings e
             JOIN utterances u ON u.id = e.utterance_id
             WHERE u.session_id = ?1
             ORDER BY u.id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            let blob: Vec<u8> = row.get(1)?;
            let locked: i64 = row.get(2)?;
            Ok(SpeakerEmbeddingRow {
                utterance_id: row.get(0)?,
                embedding: embedding_from_blob(&blob),
                locked: locked != 0,
                speaker: row.get(3)?,
                start_ms: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            })
        })?;
        rows.collect()
    }

    // -- Voice profiles --

    /// Every saved voice, by name, with its summed voice vector.
    pub fn list_voice_profiles(&self) -> Result<Vec<VoiceProfileRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT p.id, p.name, p.created_at, p.updated_at, s.embedding_sum, s.line_count
             FROM voice_profiles p
             LEFT JOIN voice_profile_samples s ON s.profile_id = p.id
             ORDER BY p.name COLLATE NOCASE ASC, p.id ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut profiles: Vec<VoiceProfileRecord> = Vec::new();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            if profiles.last().is_none_or(|profile| profile.id != id) {
                profiles.push(VoiceProfileRecord {
                    id,
                    name: row.get(1)?,
                    line_count: 0,
                    session_count: 0,
                    created_at: row.get(2)?,
                    updated_at: row.get(3)?,
                    embedding_sum: Vec::new(),
                });
            }
            let Some(blob) = row.get::<_, Option<Vec<u8>>>(4)? else {
                continue;
            };
            let sample = embedding_from_blob(&blob);
            let profile = profiles.last_mut().expect("pushed above");
            if profile.embedding_sum.is_empty() {
                profile.embedding_sum = sample;
            } else if profile.embedding_sum.len() == sample.len() {
                for (total, value) in profile.embedding_sum.iter_mut().zip(sample) {
                    *total += value;
                }
            } else {
                // A sample from a different voice model cannot be added.
                continue;
            }
            profile.line_count += row.get::<_, i64>(5)?;
            profile.session_count += 1;
        }
        Ok(profiles)
    }

    /// The id of the saved voice with this name, ignoring case.
    pub fn voice_profile_id_by_name(&self, name: &str) -> Result<Option<i64>, rusqlite::Error> {
        use rusqlite::OptionalExtension;
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id FROM voice_profiles WHERE name = ?1",
            params![name.trim()],
            |row| row.get(0),
        )
        .optional()
    }

    /// The saved voice's name.
    pub fn voice_profile_name(&self, id: i64) -> Result<Option<String>, rusqlite::Error> {
        use rusqlite::OptionalExtension;
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT name FROM voice_profiles WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
    }

    /// Find or create the saved voice called `name`. Returns its id.
    pub fn ensure_voice_profile(&self, name: &str) -> Result<i64, rusqlite::Error> {
        let name = name.trim();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO voice_profiles (name) VALUES (?1) ON CONFLICT(name) DO NOTHING",
            params![name],
        )?;
        conn.query_row(
            "SELECT id FROM voice_profiles WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )
    }

    /// Store what one speaker in one session sounds like for a profile.
    /// Replaces that session's earlier sample, so confirming twice counts once.
    pub fn upsert_voice_sample(
        &self,
        profile_id: i64,
        session_id: &str,
        speaker: &str,
        embedding_sum: &[f32],
        line_count: usize,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO voice_profile_samples
                (profile_id, session_id, speaker, embedding_sum, line_count)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(profile_id, session_id) DO UPDATE SET
                speaker = excluded.speaker,
                embedding_sum = excluded.embedding_sum,
                line_count = excluded.line_count,
                updated_at = datetime('now')",
            params![
                profile_id,
                session_id,
                speaker,
                embedding_blob(embedding_sum),
                line_count as i64
            ],
        )?;
        conn.execute(
            "UPDATE voice_profiles SET updated_at = datetime('now') WHERE id = ?1",
            params![profile_id],
        )?;
        Ok(())
    }

    /// Profiles that learned from a speaker in this session.
    pub fn voice_samples_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<VoiceSampleLink>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT profile_id, speaker FROM voice_profile_samples
             WHERE session_id = ?1 ORDER BY profile_id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(VoiceSampleLink {
                profile_id: row.get(0)?,
                speaker: row.get(1)?,
            })
        })?;
        rows.collect()
    }

    /// Forget what `speaker` in this session taught any profile. A profile
    /// left with no samples is deleted. Returns how many samples were removed.
    pub fn withdraw_voice_samples(
        &self,
        session_id: &str,
        speaker: &str,
    ) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let removed = conn.execute(
            "DELETE FROM voice_profile_samples WHERE session_id = ?1 AND speaker = ?2",
            params![session_id, speaker],
        )?;
        if removed > 0 {
            conn.execute(
                "DELETE FROM voice_profiles
                 WHERE id NOT IN (SELECT DISTINCT profile_id FROM voice_profile_samples)",
                [],
            )?;
        }
        Ok(removed)
    }

    /// Forget one profile's sample from one session. Used when a speaker no
    /// longer has any voiced lines after relabeling.
    pub fn delete_voice_sample(
        &self,
        profile_id: i64,
        session_id: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM voice_profile_samples WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
        )?;
        conn.execute(
            "DELETE FROM voice_profiles WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM voice_profile_samples WHERE profile_id = ?1)",
            params![profile_id],
        )?;
        Ok(())
    }

    /// Rename a saved voice. Past transcripts keep the names they had.
    pub fn rename_voice_profile(&self, id: i64, name: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE voice_profiles SET name = ?1, updated_at = datetime('now') WHERE id = ?2",
            params![name.trim(), id],
        )?;
        Ok(())
    }

    pub fn delete_voice_profile(&self, id: i64) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let count = conn.execute("DELETE FROM voice_profiles WHERE id = ?1", params![id])?;
        Ok(count > 0)
    }

    /// Forget every saved voice.
    pub fn delete_all_voice_profiles(&self) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM voice_profiles", [])
    }

    /// "Not this person" for one speaker in one session.
    pub fn dismiss_voice_suggestion(
        &self,
        session_id: &str,
        speaker: &str,
        profile_id: i64,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO voice_suggestion_dismissals (session_id, speaker, profile_id)
             VALUES (?1, ?2, ?3)",
            params![session_id, speaker, profile_id],
        )?;
        Ok(())
    }

    /// (speaker, profile id) pairs the user said no to in this session.
    pub fn voice_dismissals_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<(String, i64)>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT speaker, profile_id FROM voice_suggestion_dismissals WHERE session_id = ?1",
        )?;
        let rows = stmt.query_map(params![session_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    /// Return all distinct non-null, non-empty speaker names across all sessions.
    pub fn get_distinct_speakers(&self) -> Result<Vec<String>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT speaker FROM utterances \
             WHERE speaker IS NOT NULL AND speaker != '' \
             ORDER BY speaker ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect()
    }

    // -- Embeddings --

    pub fn store_embedding(
        &self,
        utterance_id: i64,
        session_id: &str,
        vector: &[f32],
    ) -> Result<(), rusqlite::Error> {
        let blob: Vec<u8> = vector.iter().flat_map(|f| f.to_le_bytes()).collect();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO embeddings (utterance_id, session_id, vector, dimension) VALUES (?1, ?2, ?3, ?4)",
            params![utterance_id, session_id, blob, vector.len() as i32],
        )?;
        Ok(())
    }

    /// Find utterances by cosine similarity to a query vector. Returns (utterance, score).
    pub fn semantic_search(
        &self,
        query_vec: &[f32],
        limit: usize,
    ) -> Result<Vec<(UtteranceRecord, f64)>, rusqlite::Error> {
        // Load all embeddings and compute cosine similarity in Rust
        // (SQLite doesn't have native vector operations)
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT e.utterance_id, e.vector, u.id, u.session_id, u.timestamp, u.source, u.speaker, u.text, u.confidence, u.start_ms, u.end_ms
             FROM embeddings e JOIN utterances u ON e.utterance_id = u.id",
        )?;
        let mut results: Vec<(UtteranceRecord, f64)> = stmt
            .query_map([], |row| {
                let blob: Vec<u8> = row.get(1)?;
                let record = UtteranceRecord {
                    id: row.get(2)?,
                    session_id: row.get(3)?,
                    timestamp: row.get(4)?,
                    source: row.get(5)?,
                    speaker: row.get(6)?,
                    text: row.get(7)?,
                    confidence: row.get(8)?,
                    start_ms: row.get(9)?,
                    end_ms: row.get(10)?,
                    sentiment_label: None,
                    sentiment_score: None,
                    emotions_json: None,
                    corrected_text: None,
                    correction_status: None,
                    correction_provider: None,
                    corrected_at: None,
                };
                Ok((record, blob))
            })?
            .filter_map(|r| r.ok())
            .filter_map(|(record, blob)| {
                let stored: Vec<f32> = blob
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c))
                    .collect();
                let score = cosine_similarity(query_vec, &stored);
                if score > 0.0 {
                    Some((record, score))
                } else {
                    None
                }
            })
            .collect();

        results.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        results.truncate(limit);
        Ok(results)
    }

    // -- Advanced search with filters --

    pub fn search_sessions_filtered(
        &self,
        _query: Option<&str>,
        date_from: Option<&str>,
        date_to: Option<&str>,
        meeting_app: Option<&str>,
    ) -> Result<Vec<SessionRecord>, rusqlite::Error> {
        let mut sql = String::from(
            "SELECT id, started_at, ended_at, duration_seconds, title, meeting_app, state FROM sessions WHERE 1=1",
        );
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(from) = date_from {
            sql.push_str(" AND started_at >= ?");
            param_values.push(Box::new(from.to_string()));
        }
        if let Some(to) = date_to {
            sql.push_str(" AND started_at <= ?");
            param_values.push(Box::new(to.to_string()));
        }
        if let Some(app) = meeting_app {
            sql.push_str(" AND meeting_app = ?");
            param_values.push(Box::new(app.to_string()));
        }
        sql.push_str(" ORDER BY started_at DESC");

        let params: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok(SessionRecord {
                id: row.get(0)?,
                started_at: row.get(1)?,
                ended_at: row.get(2)?,
                duration_seconds: row.get(3)?,
                title: row.get(4)?,
                meeting_app: row.get(5)?,
                state: row.get(6)?,
            })
        })?;
        rows.collect()
    }

    // -- Chat conversations --

    pub fn create_conversation(
        &self,
        session_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<String, rusqlite::Error> {
        let id = uuid::Uuid::new_v4().to_string();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO chat_conversations (id, title, session_id) VALUES (?1, ?2, ?3)",
            params![id, title, session_id],
        )?;
        Ok(id)
    }

    pub fn list_conversations(&self) -> Result<Vec<serde_json::Value>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, session_id, created_at, updated_at \
             FROM chat_conversations ORDER BY updated_at DESC LIMIT 100",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "title": row.get::<_, Option<String>>(1)?,
                "session_id": row.get::<_, Option<String>>(2)?,
                "created_at": row.get::<_, String>(3)?,
                "updated_at": row.get::<_, String>(4)?,
            }))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn delete_conversation(&self, id: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM chat_conversations WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn rename_conversation(&self, id: &str, title: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chat_conversations SET title = ?1, updated_at = datetime('now') WHERE id = ?2",
            params![title, id],
        )?;
        Ok(())
    }

    // -- Chat messages --

    pub fn save_chat_message(
        &self,
        conversation_id: Option<&str>,
        session_id: Option<&str>,
        role: &str,
        content: &str,
        citations: Option<&str>,
    ) -> Result<i64, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO chat_messages (conversation_id, session_id, role, content, citations) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![conversation_id, session_id, role, content, citations],
        )?;
        if let Some(cid) = conversation_id {
            let _ = conn.execute(
                "UPDATE chat_conversations SET updated_at = datetime('now') WHERE id = ?1",
                params![cid],
            );
        }
        Ok(conn.last_insert_rowid())
    }

    // -- Knowledge entries --

    pub fn insert_knowledge_entry(&self, entry: &KnowledgeEntry) -> Result<i64, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO knowledge_entries (category, name, aliases, context, active) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                entry.category,
                entry.name,
                entry.aliases,
                entry.context,
                entry.active as i64
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn update_knowledge_entry(&self, entry: &KnowledgeEntry) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let count = conn.execute(
            "UPDATE knowledge_entries SET category = ?1, name = ?2, aliases = ?3, \
             context = ?4, active = ?5, updated_at = datetime('now') WHERE id = ?6",
            params![
                entry.category,
                entry.name,
                entry.aliases,
                entry.context,
                entry.active as i64,
                entry.id
            ],
        )?;
        Ok(count > 0)
    }

    pub fn list_knowledge_entries(
        &self,
        active_only: bool,
    ) -> Result<Vec<KnowledgeEntry>, rusqlite::Error> {
        let sql = if active_only {
            "SELECT id, category, name, aliases, context, active, created_at, updated_at \
             FROM knowledge_entries WHERE active = 1 ORDER BY category, name"
        } else {
            "SELECT id, category, name, aliases, context, active, created_at, updated_at \
             FROM knowledge_entries ORDER BY category, name"
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            Ok(KnowledgeEntry {
                id: row.get(0)?,
                category: row.get(1)?,
                name: row.get(2)?,
                aliases: row.get(3)?,
                context: row.get(4)?,
                active: row.get::<_, i64>(5)? != 0,
                created_at: row.get(6)?,
                updated_at: row.get(7)?,
            })
        })?;
        rows.collect()
    }

    pub fn delete_knowledge_entry(&self, id: i64) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let count = conn.execute("DELETE FROM knowledge_entries WHERE id = ?1", params![id])?;
        Ok(count > 0)
    }

    pub fn get_chat_history(
        &self,
        conversation_id: Option<&str>,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, rusqlite::Error> {
        let (sql, param): (&str, Vec<Box<dyn rusqlite::types::ToSql>>) =
            if let Some(cid) = conversation_id {
                (
                    "SELECT role, content, citations, created_at FROM chat_messages \
                     WHERE conversation_id = ?1 ORDER BY id ASC LIMIT ?2",
                    vec![Box::new(cid.to_string()), Box::new(limit as i64)],
                )
            } else if let Some(sid) = session_id {
                (
                    "SELECT role, content, citations, created_at FROM chat_messages \
                     WHERE session_id = ?1 ORDER BY id ASC LIMIT ?2",
                    vec![Box::new(sid.to_string()), Box::new(limit as i64)],
                )
            } else {
                (
                    "SELECT role, content, citations, created_at FROM chat_messages \
                     WHERE session_id IS NULL AND conversation_id IS NULL ORDER BY id ASC LIMIT ?1",
                    vec![Box::new(limit as i64)],
                )
            };
        let params: Vec<&dyn rusqlite::types::ToSql> = param.iter().map(|p| p.as_ref()).collect();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params.as_slice(), |row| {
            let citations_str: Option<String> = row.get(2)?;
            Ok(serde_json::json!({
                "role": row.get::<_, String>(0)?,
                "content": row.get::<_, String>(1)?,
                "citations": citations_str.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()),
                "created_at": row.get::<_, String>(3)?,
            }))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f64 = a.iter().zip(b).map(|(x, y)| *x as f64 * *y as f64).sum();
    let mag_a: f64 = a
        .iter()
        .map(|x| (*x as f64) * (*x as f64))
        .sum::<f64>()
        .sqrt();
    let mag_b: f64 = b
        .iter()
        .map(|x| (*x as f64) * (*x as f64))
        .sum::<f64>()
        .sqrt();
    if mag_a < 1e-10 || mag_b < 1e-10 {
        return 0.0;
    }
    dot / (mag_a * mag_b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_preserves_session_and_bookmarks_but_invalidates_summary() {
        let db = Database::open_in_memory().unwrap();
        db.create_session(&SessionRecord {
            id: "continued".into(),
            started_at: "2026-01-01T12:00:00Z".into(),
            ended_at: Some("2026-01-01T12:01:00Z".into()),
            duration_seconds: Some(60.0),
            title: Some("Original title".into()),
            meeting_app: Some("Zoom".into()),
            state: "stopped".into(),
        })
        .unwrap();
        db.insert_bookmark("continued", 30_000, Some("Keep this"))
            .unwrap();
        db.upsert_session_summary("continued", Some("Old summary"), None, None, None, None)
            .unwrap();
        db.conn.lock().unwrap().execute(
            "INSERT INTO utterances (session_id, timestamp, source, speaker, text) VALUES ('continued', '2026-01-01T12:00:10Z', 'microphone', 'Alice', 'Keep this transcript')", [],
        ).unwrap();
        db.reopen_session("continued", 60.0).unwrap();
        let record = db.get_session("continued").unwrap().unwrap();
        assert_eq!(record.state, "recording");
        let transcript = db.get_utterances("continued").unwrap();
        assert_eq!(transcript.len(), 1);
        assert_eq!(transcript[0].text, "Keep this transcript");
        assert_eq!(transcript[0].speaker.as_deref(), Some("Alice"));
        assert_eq!(record.title.as_deref(), Some("Original title"));
        assert_eq!(record.started_at, "2026-01-01T12:00:00Z");
        assert_eq!(record.duration_seconds, Some(60.0));
        assert!(record.ended_at.is_none());
        assert!(db.get_session_summary("continued").unwrap().is_none());
        assert_eq!(db.list_bookmarks("continued").unwrap()[0].offset_ms, 30_000);
        assert!(db.reopen_session("continued", 60.0).is_err());
        assert!(db.reopen_session("missing", 60.0).is_err());
        assert_eq!(db.list_sessions().unwrap().len(), 1);
    }

    #[test]
    fn create_and_query_session() {
        let db = Database::open_in_memory().unwrap();

        let session = SessionRecord {
            id: "test-001".into(),
            started_at: "2026-04-06T12:00:00Z".into(),
            ended_at: None,
            duration_seconds: None,
            title: Some("Test Meeting".into()),
            meeting_app: Some("zoom".into()),
            state: "recording".into(),
        };
        db.create_session(&session).unwrap();

        let fetched = db.get_session("test-001").unwrap().unwrap();
        assert_eq!(fetched.title.unwrap(), "Test Meeting");
        assert_eq!(fetched.state, "recording");

        let all = db.list_sessions().unwrap();
        assert_eq!(all.len(), 1);
    }

    #[test]
    fn insert_and_search_utterances() {
        let db = Database::open_in_memory().unwrap();

        db.create_session(&SessionRecord {
            id: "s1".into(),
            started_at: "2026-04-06T12:00:00Z".into(),
            ended_at: None,
            duration_seconds: None,
            title: None,
            meeting_app: None,
            state: "recording".into(),
        })
        .unwrap();

        let id = db
            .insert_utterance(&UtteranceRecord {
                id: 0, // auto-assigned
                session_id: "s1".into(),
                timestamp: "2026-04-06T12:00:05Z".into(),
                source: "microphone".into(),
                speaker: Some("Thiago".into()),
                text: "Let's discuss the AWS migration plan".into(),
                confidence: Some(0.95),
                start_ms: Some(5000),
                end_ms: Some(8000),
                sentiment_label: None,
                sentiment_score: None,
                emotions_json: None,
                corrected_text: None,
                correction_status: None,
                correction_provider: None,
                corrected_at: None,
            })
            .unwrap();
        assert!(id > 0);

        let utterances = db.get_utterances("s1").unwrap();
        assert_eq!(utterances.len(), 1);
        assert_eq!(utterances[0].text, "Let's discuss the AWS migration plan");

        let results = db.search_utterances("AWS migration").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].session_id, "s1");
    }

    #[test]
    fn delete_session_cascades() {
        let db = Database::open_in_memory().unwrap();

        db.create_session(&SessionRecord {
            id: "s2".into(),
            started_at: "2026-04-06T12:00:00Z".into(),
            ended_at: None,
            duration_seconds: None,
            title: None,
            meeting_app: None,
            state: "stopped".into(),
        })
        .unwrap();

        db.insert_utterance(&UtteranceRecord {
            id: 0,
            session_id: "s2".into(),
            timestamp: "2026-04-06T12:00:01Z".into(),
            source: "mic".into(),
            speaker: None,
            text: "test utterance".into(),
            confidence: None,
            start_ms: None,
            end_ms: None,
            sentiment_label: None,
            sentiment_score: None,
            emotions_json: None,
            corrected_text: None,
            correction_status: None,
            correction_provider: None,
            corrected_at: None,
        })
        .unwrap();

        assert!(db.delete_session("s2").unwrap());
        assert!(db.get_session("s2").unwrap().is_none());
        assert!(db.get_utterances("s2").unwrap().is_empty());
    }

    #[test]
    fn bookmark_crud() {
        let db = Database::open_in_memory().unwrap();

        db.create_session(&SessionRecord {
            id: "s3".into(),
            started_at: "2026-04-06T12:00:00Z".into(),
            ended_at: None,
            duration_seconds: None,
            title: None,
            meeting_app: None,
            state: "recording".into(),
        })
        .unwrap();

        let id1 = db.insert_bookmark("s3", 5000, Some("decision")).unwrap();
        let id2 = db.insert_bookmark("s3", 12000, None).unwrap();
        assert!(id1 > 0);
        assert!(id2 > id1);

        let bookmarks = db.list_bookmarks("s3").unwrap();
        assert_eq!(bookmarks.len(), 2);
        assert_eq!(bookmarks[0].offset_ms, 5000);
        assert_eq!(bookmarks[0].note.as_deref(), Some("decision"));
        assert_eq!(bookmarks[1].offset_ms, 12000);
        assert!(bookmarks[1].note.is_none());

        assert!(db.delete_bookmark(id1).unwrap());
        assert!(!db.delete_bookmark(id1).unwrap()); // already deleted
        assert_eq!(db.list_bookmarks("s3").unwrap().len(), 1);
    }

    #[test]
    fn update_bookmark_note_trims_and_clears() {
        let db = Database::open_in_memory().unwrap();
        db.create_session(&SessionRecord {
            id: "s5".into(),
            started_at: "2026-04-06T12:00:00Z".into(),
            ended_at: None,
            duration_seconds: None,
            title: None,
            meeting_app: None,
            state: "recording".into(),
        })
        .unwrap();

        let id = db.insert_bookmark("s5", 1000, None).unwrap();

        // Set a note, trimming surrounding whitespace.
        assert!(db.update_bookmark_note(id, Some("  hello  ")).unwrap());
        assert_eq!(
            db.list_bookmarks("s5").unwrap()[0].note.as_deref(),
            Some("hello")
        );

        // An empty/whitespace-only note clears it back to NULL.
        assert!(db.update_bookmark_note(id, Some("   ")).unwrap());
        assert!(db.list_bookmarks("s5").unwrap()[0].note.is_none());

        assert!(db.update_bookmark_note(id, Some("done")).unwrap());
        assert!(db.update_bookmark_note(id, None).unwrap());
        assert!(db.list_bookmarks("s5").unwrap()[0].note.is_none());

        // Unknown id reports no match.
        assert!(!db.update_bookmark_note(999_999, Some("x")).unwrap());
    }

    #[test]
    fn bookmark_cascade_on_session_delete() {
        let db = Database::open_in_memory().unwrap();

        db.create_session(&SessionRecord {
            id: "s4".into(),
            started_at: "2026-04-06T12:00:00Z".into(),
            ended_at: None,
            duration_seconds: None,
            title: None,
            meeting_app: None,
            state: "recording".into(),
        })
        .unwrap();

        db.insert_bookmark("s4", 1000, Some("test")).unwrap();
        assert!(db.delete_session("s4").unwrap());
        assert!(db.list_bookmarks("s4").unwrap().is_empty());
    }

    #[test]
    fn shared_arc_concurrent_inserts() {
        use std::sync::Arc;
        use std::thread;

        let db = Arc::new(Database::open_in_memory().unwrap());

        db.create_session(&SessionRecord {
            id: "sc".into(),
            started_at: "2026-04-06T12:00:00Z".into(),
            ended_at: None,
            duration_seconds: None,
            title: None,
            meeting_app: None,
            state: "recording".into(),
        })
        .unwrap();

        let handles: Vec<_> = (0..4)
            .map(|t| {
                let db = db.clone();
                thread::spawn(move || {
                    for i in 0..25 {
                        db.insert_utterance(&UtteranceRecord {
                            id: 0,
                            session_id: "sc".into(),
                            timestamp: "2026-04-06T12:00:00Z".into(),
                            source: "microphone".into(),
                            speaker: None,
                            text: format!("thread {t} chunk {i} concurrency check"),
                            confidence: None,
                            start_ms: None,
                            end_ms: None,
                            sentiment_label: None,
                            sentiment_score: None,
                            emotions_json: None,
                            corrected_text: None,
                            correction_status: None,
                            correction_provider: None,
                            corrected_at: None,
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let all = db.get_utterances("sc").unwrap();
        assert_eq!(all.len(), 100);

        // FTS5 triggers still fire under the shared connection.
        let hits = db.search_utterances("concurrency").unwrap();
        assert_eq!(hits.len(), 100);
    }

    #[test]
    fn session_snapshot_round_trip_and_recents() {
        let db = Database::open_in_memory().unwrap();
        for (id, at) in [
            ("a", "2026-11-01T10:00:00Z"),
            ("b", "2026-11-02T10:00:00Z"),
            ("c", "2026-11-03T10:00:00Z"),
        ] {
            db.create_session(&SessionRecord {
                id: id.into(),
                started_at: at.into(),
                ended_at: None,
                duration_seconds: None,
                title: None,
                meeting_app: None,
                state: "stopped".into(),
            })
            .unwrap();
        }
        assert_eq!(db.get_session_snapshot("a").unwrap(), None);
        db.set_session_snapshot("a", r#"{"x":1}"#).unwrap();
        db.set_session_snapshot("c", r#"{"x":3}"#).unwrap();
        assert_eq!(
            db.get_session_snapshot("a").unwrap().as_deref(),
            Some(r#"{"x":1}"#)
        );
        let recent = db.recent_session_snapshots(8).unwrap();
        let ids: Vec<_> = recent.iter().map(|(s, _)| s.id.as_str()).collect();
        assert_eq!(ids, vec!["c", "a"]);
        assert_eq!(db.get_session_snapshot("missing").unwrap(), None);
    }

    #[test]
    fn speaker_embedding_roundtrip_and_lock() {
        let db = Database::open_in_memory().unwrap();
        db.create_session(&SessionRecord {
            id: "voices".into(),
            started_at: "2026-04-06T12:00:00Z".into(),
            ended_at: None,
            duration_seconds: None,
            title: None,
            meeting_app: None,
            state: "recording".into(),
        })
        .unwrap();
        let id = db
            .insert_utterance(&UtteranceRecord {
                id: 0,
                session_id: "voices".into(),
                timestamp: "2026-04-06T12:00:01Z".into(),
                source: "system_audio".into(),
                speaker: Some("Remote 1".into()),
                text: "hello".into(),
                confidence: None,
                start_ms: Some(100),
                end_ms: Some(800),
                sentiment_label: None,
                sentiment_score: None,
                emotions_json: None,
                corrected_text: None,
                correction_status: None,
                correction_provider: None,
                corrected_at: None,
            })
            .unwrap();
        db.insert_speaker_embedding(id, &[1.0, 0.5, -0.25]).unwrap();
        let rows = db.speaker_embeddings_for_session("voices").unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].locked);
        assert_eq!(rows[0].embedding, vec![1.0, 0.5, -0.25]);
        db.rename_speaker_in_session("voices", "Remote 1", "Alex")
            .unwrap();
        assert_eq!(db.lock_speaker_embeddings("voices", "Alex").unwrap(), 1);
        let locked = db.speaker_embeddings_for_session("voices").unwrap();
        assert!(locked[0].locked);
        assert_eq!(locked[0].speaker.as_deref(), Some("Alex"));
        db.update_utterance_speaker(id, "Remote 2").unwrap();
        assert_eq!(
            db.get_utterances("voices").unwrap()[0].speaker.as_deref(),
            Some("Remote 2")
        );
    }
}

#[cfg(test)]
mod live_accessibility_tests {
    use super::*;
    fn session(db: &Database) {
        db.create_session(&SessionRecord {
            id: "audio".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
            ended_at: Some("2026-01-01T01:00:00Z".into()),
            duration_seconds: Some(3600.0),
            title: None,
            meeting_app: None,
            state: "stopped".into(),
        })
        .unwrap();
    }
    #[test]
    fn bookmark_unicode_limits_and_normalization() {
        let db = Database::open_in_memory().unwrap();
        session(&db);
        let full = "é".repeat(500);
        let id = db.insert_bookmark("audio", 0, Some(&full)).unwrap();
        assert!(db
            .insert_bookmark("audio", 0, Some(&"é".repeat(501)))
            .is_err());
        assert!(db.insert_bookmark("audio", -1, None).is_err());
        assert!(db.update_bookmark_note(id, Some(&"x".repeat(501))).is_err());
        assert_eq!(
            db.list_bookmarks("audio").unwrap()[0].note.as_deref(),
            Some(full.as_str())
        );
        db.insert_bookmark("audio", 0, Some("  ")).unwrap();
        assert!(db.list_bookmarks("audio").unwrap()[1].note.is_none());
    }
    #[test]
    fn audio_state_upsert_retains_session_bookmarks_and_summary() {
        let db = Database::open_in_memory().unwrap();
        session(&db);
        db.insert_bookmark("audio", 10, Some("decision")).unwrap();
        db.upsert_session_summary("audio", Some("summary"), None, None, None, None)
            .unwrap();
        let mut record = AudioArchivalRecord {
            session_id: "audio".into(),
            replay_path: Some("archive.m4a".into()),
            mime: Some("audio/mp4".into()),
            state: "compressed".into(),
            raw_deleted_at: None,
            error: None,
        };
        db.set_audio_archival(&record).unwrap();
        record.raw_deleted_at = Some("2026-02-01T00:00:00Z".into());
        db.set_audio_archival(&record).unwrap();
        assert_eq!(
            db.audio_archival("audio").unwrap().unwrap().raw_deleted_at,
            record.raw_deleted_at
        );
        assert_eq!(db.list_bookmarks("audio").unwrap().len(), 1);
        assert!(db.get_session_summary("audio").unwrap().is_some());
        assert!(db.get_session("audio").unwrap().is_some());
        db.delete_session("audio").unwrap();
        assert!(db.audio_archival("audio").unwrap().is_none());
    }

    #[test]
    fn file_database_migration_and_bookmarks_survive_reopen() {
        let path = std::env::temp_dir().join(format!(
            "gravai-bookmarks-{}.db",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        {
            let db = Database::open(&path).unwrap();
            session(&db);
            db.insert_bookmark("audio", 42, Some("persisted")).unwrap();
        }
        {
            let db = Database::open(&path).unwrap();
            assert_eq!(db.list_bookmarks("audio").unwrap()[0].offset_ms, 42);
            assert!(db.audio_archival("audio").unwrap().is_none());
        }
        let _ = std::fs::remove_file(path);
    }
}
