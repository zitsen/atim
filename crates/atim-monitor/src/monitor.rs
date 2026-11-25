use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use atim_core::error::Result;
use atim_core::message::{NewMessage, SessionId};
use tokio::sync::{Mutex, mpsc};

/// Path to the mimo SQLite database (if it exists).
fn mimo_db_path() -> Option<PathBuf> {
    let home = home::home_dir()?;
    let p = home.join(".local/share/mimocode/mimocode.db");
    if p.exists() { Some(p) } else { None }
}

/// Newest history timestamp in the mimo store, for seeding its watermark.
async fn newest_mimo_history_time() -> Option<i64> {
    let db_path = mimo_db_path()?;
    tokio::task::spawn_blocking(move || {
        let db = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        db.query_row(
            "SELECT COALESCE(MAX(time_created), 0) FROM history_fts",
            [],
            |r| r.get::<_, i64>(0),
        )
        .ok()
    })
    .await
    .ok()
    .flatten()
}

/// Timestamp of the newest part in the OpenCode store.
#[allow(dead_code)]
async fn newest_part_time() -> Option<i64> {
    let db_path = opencode_db_path()?;
    tokio::task::spawn_blocking(move || {
        let db = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        // `session_v2` marks the 2.x schema. Do NOT key off
        // `session_message`: 1.x already ships that table (empty and unused),
        // so its presence would send 1.x readers down the v2 query path and
        // silently stop delivering replies.
        let has_v2 = db
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_v2'",
                [],
                |_| Ok(()),
            )
            .is_ok();
        if has_v2 {
            db.query_row(
                "SELECT COALESCE(MAX(time_updated), 0) FROM session_message",
                [],
                |r| r.get::<_, i64>(0),
            )
            .ok()
        } else {
            db.query_row("SELECT COALESCE(MAX(time_updated), 0) FROM part", [], |r| {
                r.get::<_, i64>(0)
            })
            .ok()
        }
    })
    .await
    .ok()
    .flatten()
}

/// Path to the OpenCode SQLite session store.
fn opencode_db_path() -> Option<PathBuf> {
    let home = home::home_dir()?;
    let p = home.join(".local/share/opencode/opencode.db");
    if p.exists() { Some(p) } else { None }
}

/// Polling interval for JSONL file changes.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Save byte offsets to disk every N cycles.
const SAVE_INTERVAL_CYCLES: u32 = 30;

/// Largest batch of messages handed over in one go.
///
/// A storm can leave thousands of entries behind a single poll cycle. Handing
/// those over as one batch makes one delivery call do unbounded work, which
/// delays the tick that drives repeat counters and storm digests. Batches are
/// capped here so every delivery call stays bounded; the outbound queue paces
/// whatever follows.
const MAX_BATCH: usize = 200;

/// Hand `messages` to the server in batches of at most [`MAX_BATCH`].
fn send_in_batches(tx: &mpsc::UnboundedSender<MonitorEvent>, messages: Vec<NewMessage>) {
    let mut rest = messages;
    while !rest.is_empty() {
        let take = rest.len().min(MAX_BATCH);
        let batch: Vec<NewMessage> = rest.drain(..take).collect();
        if tx.send(MonitorEvent::NewMessages(batch)).is_err() {
            return; // server is gone; the rest is not going anywhere
        }
    }
}

/// Result produced by the monitor.
pub enum MonitorEvent {
    /// New messages from a session JSONL.
    NewMessages(Vec<NewMessage>),
    /// The session map has changed (new session created).
    SessionMapChanged,
}

/// Monitors session JSONL logs for new messages via byte-offset polling.
///
/// JSONL files are stored by Claude Code under `~/.claude/projects/<slug>/`.
/// The monitor searches this directory tree for session files.
pub struct SessionMonitor {
    /// Path to the session_map.json (window_id → session_id).
    session_map_path: PathBuf,
    /// Path to state.json (window_states, a secondary source of session_ids).
    state_path: PathBuf,
    /// Path to monitor_state.json (persisted byte offsets).
    monitor_state_path: PathBuf,
    /// Known jsonl path per session_id (cached after first search).
    jsonl_cache: Arc<Mutex<HashMap<String, PathBuf>>>,
    /// Byte offsets per session (shared with state persistence).
    byte_offsets: Arc<Mutex<HashMap<String, u64>>>,
    /// Poll interval for JSONL files.
    poll_interval: Duration,
    /// Snapshot of the last known session IDs — used to detect new sessions.
    last_known_sessions: Vec<String>,
    /// Cycle counter for periodic offset saving.
    save_counter: u32,
    /// Path to sessions.json (V2 mirror, replaces state.json window_states).
    sessions_path: PathBuf,
}

/// Resolve the path to a session's JSONL file.
///
/// Checks multiple agent-specific paths:
/// 1. `~/.claude/projects/<slug>/<session_id>.jsonl` (Claude Code)
/// 2. `~/.copilot/session-state/<session_id>/events.jsonl` (Copilot CLI)
pub async fn resolve_jsonl(session_id: &str) -> Option<PathBuf> {
    let home = home::home_dir()?;

    // 1. Check Claude Code paths
    let claude_dir = Path::new(&home).join(".claude").join("projects");
    if claude_dir.exists() {
        let mut dir = tokio::fs::read_dir(&claude_dir).await.ok()?;
        while let Some(entry) = dir.next_entry().await.ok()? {
            if entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                let path = entry.path().join(format!("{session_id}.jsonl"));
                if path.exists() {
                    return Some(path);
                }
            }
        }
    }

    // 2. Check Copilot CLI paths
    let copilot_path = Path::new(&home)
        .join(".copilot")
        .join("session-state")
        .join(session_id)
        .join("events.jsonl");
    if copilot_path.exists() {
        return Some(copilot_path);
    }

    // 3. Check Codex CLI paths — ~/.codex/sessions/YYYY/MM/DD/rollout-*-SESSION_ID.jsonl
    let codex_dir = Path::new(&home).join(".codex").join("sessions");
    if codex_dir.is_dir() {
        // Walk date directories to find the file
        if let Ok(mut year_dir) = tokio::fs::read_dir(&codex_dir).await {
            while let Ok(Some(year_entry)) = year_dir.next_entry().await {
                if !year_entry
                    .file_type()
                    .await
                    .map(|t| t.is_dir())
                    .unwrap_or(false)
                {
                    continue;
                }
                if let Ok(mut month_dir) = tokio::fs::read_dir(year_entry.path()).await {
                    while let Ok(Some(month_entry)) = month_dir.next_entry().await {
                        if !month_entry
                            .file_type()
                            .await
                            .map(|t| t.is_dir())
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        if let Ok(mut day_dir) = tokio::fs::read_dir(month_entry.path()).await {
                            while let Ok(Some(day_entry)) = day_dir.next_entry().await {
                                if !day_entry
                                    .file_type()
                                    .await
                                    .map(|t| t.is_dir())
                                    .unwrap_or(false)
                                {
                                    continue;
                                }
                                if let Ok(mut file_dir) =
                                    tokio::fs::read_dir(day_entry.path()).await
                                {
                                    while let Ok(Some(file_entry)) = file_dir.next_entry().await {
                                        let fname = file_entry.file_name();
                                        let fname_str = fname.to_string_lossy();
                                        if fname_str.ends_with(&format!("{session_id}.jsonl")) {
                                            return Some(file_entry.path());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    None
}

/// Discover a Codex session ID by matching the CWD from JSONL metadata.
/// Scans `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` for the most recently
/// modified file whose `session_meta.cwd` matches the given `cwd`.
pub async fn discover_codex_session(cwd: &str) -> Option<(String, PathBuf)> {
    let home = home::home_dir()?;
    let codex_dir = home.join(".codex").join("sessions");
    if !codex_dir.is_dir() {
        return None;
    }

    let mut best: Option<(String, PathBuf, std::time::SystemTime)> = None;

    // Walk YYYY/MM/DD directories
    let mut year_dir = tokio::fs::read_dir(&codex_dir).await.ok()?;
    while let Some(year_entry) = year_dir.next_entry().await.ok()? {
        if !year_entry
            .file_type()
            .await
            .map(|t| t.is_dir())
            .unwrap_or(false)
        {
            continue;
        }
        let mut month_dir = tokio::fs::read_dir(year_entry.path()).await.ok()?;
        while let Some(month_entry) = month_dir.next_entry().await.ok()? {
            if !month_entry
                .file_type()
                .await
                .map(|t| t.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let mut day_dir = tokio::fs::read_dir(month_entry.path()).await.ok()?;
            while let Some(day_entry) = day_dir.next_entry().await.ok()? {
                if !day_entry
                    .file_type()
                    .await
                    .map(|t| t.is_dir())
                    .unwrap_or(false)
                {
                    continue;
                }
                let mut file_dir = tokio::fs::read_dir(day_entry.path()).await.ok()?;
                while let Some(file_entry) = file_dir.next_entry().await.ok()? {
                    let path = file_entry.path();
                    let fname = file_entry.file_name().to_string_lossy().to_string();
                    if !fname.starts_with("rollout-") || !fname.ends_with(".jsonl") {
                        continue;
                    }
                    // Check modification time
                    let meta = tokio::fs::metadata(&path).await.ok()?;
                    let modified = meta.modified().ok()?;
                    // Read session metadata to check CWD
                    if let Ok(session_meta) =
                        atim_parser::codex_jsonl::CodexJsonlParser::read_meta(&path).await
                        && session_meta.cwd == cwd
                        && (best.is_none() || modified > best.as_ref().unwrap().2)
                    {
                        best = Some((session_meta.session_id, path.clone(), modified));
                    }
                }
            }
        }
    }

    best.map(|(sid, path, _)| (sid, path))
}

impl SessionMonitor {
    /// Create a new session monitor.
    ///
    /// * `atim_dir` — the `~/.atim` directory (contains session_map.json, state.json, sessions.json)
    /// * `byte_offsets` — shared offset map, usually loaded from monitor_state.json
    /// * `poll_interval_secs` — how often to poll (default 2.0)
    pub fn new(
        atim_dir: PathBuf,
        byte_offsets: Arc<Mutex<HashMap<String, u64>>>,
        poll_interval_secs: f64,
    ) -> Self {
        Self {
            session_map_path: atim_dir.join("session_map.json"),
            state_path: atim_dir.join("state.json"),
            monitor_state_path: atim_dir.join("monitor_state.json"),
            sessions_path: atim_dir.join("sessions.json"),
            jsonl_cache: Arc::new(Mutex::new(HashMap::new())),
            byte_offsets,
            poll_interval: if poll_interval_secs > 0.0 {
                Duration::from_secs_f64(poll_interval_secs)
            } else {
                DEFAULT_POLL_INTERVAL
            },
            last_known_sessions: Vec::new(),
            save_counter: 0,
        }
    }

    /// Run the monitor loop, sending events into the provided channel.
    ///
    /// This loops forever (or until the channel closes / an unrecoverable error).
    pub async fn run(mut self, tx: mpsc::UnboundedSender<MonitorEvent>) -> Result<()> {
        loop {
            // 1. Check for new sessions in the session map
            if let Err(e) = self.check_session_map(&tx).await {
                tracing::warn!("Session map check failed: {e}");
            }

            // 2. Poll all known session JSONL files
            if let Err(e) = self.poll_sessions(&tx).await {
                tracing::warn!("Session poll failed: {e}");
            }

            // 2b. Poll mimo SQLite DB for new messages
            if let Err(e) = self.poll_mimo_db(&tx).await {
                tracing::debug!("Mimo DB poll failed: {e}");
            }

            // 2c. Poll the OpenCode SQLite DB for new messages
            if let Err(e) = self.poll_opencode_db(&tx).await {
                tracing::debug!("OpenCode DB poll failed: {e}");
            }

            // 3. Periodically persist byte offsets
            self.save_counter += 1;
            if self.save_counter.is_multiple_of(SAVE_INTERVAL_CYCLES) {
                self.save_offsets().await;
            }

            tokio::time::sleep(self.poll_interval).await;
        }
    }

    /// Collect all known session_ids from session_map.json (transient hook output)
    /// and sessions.json (V2 store mirror).
    async fn collect_known_sessions(&self) -> Vec<String> {
        let mut sessions = Vec::new();

        // Primary source: session_map.json (SessionStart hook writes here).
        // This is a transient pipe — server deletes it after reading, but
        // the monitor may catch it before the server does.
        if self.session_map_path.exists()
            && let Ok(data) = tokio::fs::read_to_string(&self.session_map_path).await
            && let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&data)
        {
            for sid in map.values() {
                if !sid.is_empty() && !sessions.contains(sid) {
                    sessions.push(sid.clone());
                }
            }
        }

        // Secondary source: sessions.json (V2 mirror written by save_runtime).
        // Contains all known sessions keyed by session_id.
        if self.sessions_path.exists()
            && let Ok(data) = tokio::fs::read_to_string(&self.sessions_path).await
            && let Ok(parsed) = serde_json::from_str::<
                std::collections::HashMap<String, atim_core::session::SessionInfo>,
            >(&data)
        {
            for sid in parsed.keys() {
                if !sid.is_empty() && !sessions.contains(sid) {
                    sessions.push(sid.clone());
                }
            }
        }

        // Tertiary source: state.json window_states (V1 legacy, for backward compat).
        if self.state_path.exists()
            && let Ok(data) = tokio::fs::read_to_string(&self.state_path).await
            && let Ok(state) = serde_json::from_str::<serde_json::Value>(&data)
            && let Some(ws) = state.get("window_states").and_then(|v| v.as_object())
        {
            for entry in ws.values() {
                if let Some(sid) = entry.get("session_id").and_then(|v| v.as_str())
                    && !sid.is_empty()
                    && !sessions.contains(&sid.to_string())
                {
                    sessions.push(sid.to_string());
                }
            }
        }

        sessions
    }

    /// Check the session map for new or removed sessions.
    async fn check_session_map(&mut self, tx: &mpsc::UnboundedSender<MonitorEvent>) -> Result<()> {
        let current_sessions: Vec<String> = self.collect_known_sessions().await;

        // Detect new sessions
        let mut found_new = false;
        for session_id in &current_sessions {
            if !self.last_known_sessions.contains(session_id) {
                found_new = true;
                // Register initial byte offset (file end, so we don't replay history)
                let path = resolve_jsonl(session_id).await;
                match path {
                    Some(p) => {
                        if let Ok(meta) = tokio::fs::metadata(&p).await {
                            let file_len = meta.len();
                            let mut offsets = self.byte_offsets.lock().await;
                            offsets.entry(session_id.clone()).or_insert(file_len);
                            // Cache the resolved path
                            self.jsonl_cache.lock().await.insert(session_id.clone(), p);
                            tracing::info!(
                                "[monitor] New session {session_id}: jsonl exists, offset set to {file_len}",
                            );
                        }
                    }
                    None => {
                        tracing::info!(
                            "[monitor] New session {session_id}: no jsonl yet, waiting...",
                        );
                    }
                }
                let _ = tx.send(MonitorEvent::SessionMapChanged);
            }
        }

        if found_new {
            tracing::info!(
                "New sessions detected: {:?}",
                current_sessions
                    .iter()
                    .filter(|s| !self.last_known_sessions.contains(*s))
                    .collect::<Vec<_>>()
            );
        }

        // Clean up stale sessions — remove sessions whose JSONL no longer exists.
        // This avoids purging filesystem-discovered sessions (which wouldn't be in
        // current_sessions since they're not in session_map.json or state.json).
        //
        // Sessions kept in another store are not stale just because they have no
        // JSONL: OpenCode keeps its sessions in SQLite and the DB poller finds
        // them by these keys, so removing one here silently stops its delivery
        // after the next cycle.
        {
            let mut offsets = self.byte_offsets.lock().await;
            let tracked: Vec<String> = offsets.keys().cloned().collect();
            for id in &tracked {
                if id.starts_with("__") || id.starts_with("ses_") {
                    continue;
                }
                if !current_sessions.contains(id) && resolve_jsonl(id).await.is_none() {
                    offsets.remove(id);
                    tracing::debug!("[monitor] Removed stale session {id}");
                }
            }
        }

        // CRITICAL: actually track known sessions so we don't re-detect them next cycle
        self.last_known_sessions = current_sessions;

        Ok(())
    }

    /// Poll the mimo SQLite DB for new messages from mimo agent sessions.
    async fn poll_mimo_db(&mut self, tx: &mpsc::UnboundedSender<MonitorEvent>) -> Result<()> {
        let db_path = match mimo_db_path() {
            Some(p) => p,
            None => return Ok(()),
        };

        let mimo_offset_key = "__mimo_last_time";

        // Same as the OpenCode poll: the watermark lives only in memory, so a
        // restart would replay the session's whole history. Seed from the store.
        let last_time: i64 = {
            let offsets = self.byte_offsets.lock().await;
            match offsets.get(mimo_offset_key) {
                Some(&t) => t as i64,
                None => newest_mimo_history_time().await.unwrap_or(0),
            }
        };

        // Collect known session IDs before entering spawn_blocking
        let known_sessions: Vec<String> = {
            let offsets = self.byte_offsets.lock().await;
            offsets
                .keys()
                .filter(|k| !k.starts_with("__"))
                .cloned()
                .collect()
        };

        if known_sessions.is_empty() {
            return Ok(());
        }

        // rusqlite Connection is !Send, so run the entire query in a blocking task.
        #[allow(clippy::type_complexity)]
        let rows = tokio::task::spawn_blocking(
            move || -> Result<Vec<(String, String, String, String, i64)>> {
                let db = rusqlite::Connection::open_with_flags(
                    &db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .map_err(|e| atim_core::error::Error::State(format!("mimo open: {e}")))?;

                // Build a SQL IN clause for known sessions
                let placeholders: String = known_sessions
                    .iter()
                    .enumerate()
                    .map(|(i, _)| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(",");

                let sql = format!(
                    "SELECT message_id, session_id, kind, body, time_created
                     FROM history_fts
                     WHERE time_created > ?1
                       AND session_id IN ({placeholders})
                       AND kind IN ('user_text', 'assistant_text')
                     ORDER BY time_created ASC"
                );

                let mut stmt = db
                    .prepare(&sql)
                    .map_err(|e| atim_core::error::Error::State(format!("mimo prepare: {e}")))?;

                // Build params: last_time + all known session IDs
                let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(last_time)];
                for sid in &known_sessions {
                    params.push(Box::new(sid.clone()));
                }
                let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                    params.iter().map(|p| p.as_ref()).collect();

                let rows: Vec<(String, String, String, String, i64)> = stmt
                    .query_map(param_refs.as_slice(), |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })
                    .map_err(|e| atim_core::error::Error::State(format!("mimo query: {e}")))?
                    .filter_map(|r| r.ok())
                    .collect();

                Ok(rows)
            },
        )
        .await
        .map_err(|e| atim_core::error::Error::State(format!("mimo task: {e}")))??;

        if rows.is_empty() {
            return Ok(());
        }

        let mut max_time: i64 = last_time;
        let mut messages = Vec::new();

        for (msg_id, session_id, kind, body, time) in &rows {
            if *time > max_time {
                max_time = *time;
            }

            // Filter out mimo internal/system messages
            let body_trimmed = body.trim();
            if body_trimmed.starts_with("<system-reminder>")
                || body_trimmed.starts_with("Checkpoint updated")
                || body_trimmed.starts_with("<command-message>")
                || body_trimmed.starts_with("<command-name>")
                || body_trimmed.starts_with("<local-command")
                || body_trimmed.is_empty()
            {
                continue;
            }

            let role = if kind.starts_with("user") {
                "user".to_string()
            } else {
                "assistant".to_string()
            };

            messages.push(NewMessage {
                session_id: SessionId(session_id.clone()),
                text: body.clone(),
                is_complete: true,
                content_type: atim_core::message::ContentType::Text,
                tool_use_id: Some(msg_id.clone()),
                role,
                tool_name: None,
                image_data: None,
                raw_input: None,
            });
        }

        // Advance offset
        {
            let mut offsets = self.byte_offsets.lock().await;
            offsets.insert(mimo_offset_key.to_string(), max_time as u64);
        }

        if !messages.is_empty() {
            tracing::info!("[monitor] Mimo DB: {} new messages", messages.len());
            send_in_batches(tx, messages);
        }

        Ok(())
    }

    /// Poll the OpenCode SQLite store for new assistant text parts.
    ///
    /// Same shape as the mimo DB poll: only sessions atim already tracks (i.e.
    /// ones bound to a window) are queried, the high-water timestamp lives in
    /// `byte_offsets` under `__opencode_last_time`, and only assistant text
    /// parts are delivered — the user's own prompts are not echoed back.
    async fn poll_opencode_db(&self, tx: &mpsc::UnboundedSender<MonitorEvent>) -> Result<()> {
        let db_path = match opencode_db_path() {
            Some(p) => p,
            None => return Ok(()),
        };

        let offset_key = "__opencode_last_time";

        // The watermark is only in memory, so after a restart it would be 0 and
        // every part the session ever produced would be delivered again — the
        // user sees the whole history replayed as one long message. Seed it from
        // the newest part already in the store instead: a fresh session has none,
        // so nothing is replayed and only genuinely new output follows.
        let existing = {
            let offsets = self.byte_offsets.lock().await;
            offsets.get(offset_key).copied()
        };
        let last_time: i64 = match existing {
            Some(t) => t as i64,
            None => {
                // Seed just before the monitor starts instead of from the
                // global newest message: the newest row may already be the
                // reply we are about to deliver (the TUI writes it before the
                // first poll), and a busy unrelated session keeps moving the
                // global max past a quiet session's replies.
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let t = now_ms.saturating_sub(2000).max(0);
                self.byte_offsets
                    .lock()
                    .await
                    .insert(offset_key.to_string(), t as u64);
                t
            }
        };

        let known_sessions: Vec<String> = {
            let offsets = self.byte_offsets.lock().await;
            offsets
                .keys()
                .filter(|k| !k.starts_with("__"))
                .cloned()
                .collect()
        };

        if known_sessions.is_empty() {
            tracing::debug!("[monitor] OpenCode DB: no known sessions yet, skipping");
            return Ok(());
        }

        // rusqlite Connection is !Send, so run the query in a blocking task.
        #[allow(clippy::type_complexity)]
        let rows =
            tokio::task::spawn_blocking(move || -> Result<Vec<(String, String, String, i64)>> {
                let db = rusqlite::Connection::open_with_flags(
                    &db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .map_err(|e| atim_core::error::Error::State(format!("opencode open: {e}")))?;

                let placeholders: String = known_sessions
                    .iter()
                    .enumerate()
                    .map(|(i, _)| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(",");

                // Same 2.x marker as `newest_part_time` / the session table
                // lookup: 1.x also has an empty `session_message` table.
                let has_v2 = db
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_v2'",
                        [],
                        |_| Ok(()),
                    )
                    .is_ok();
                // 2.4 moved the assistant text out of `session_message.data`
                // (`content` is empty) into the `session_part` rows. Older 2.x
                // builds kept it inline, so support both shapes.
                let has_parts = db
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_part'",
                        [],
                        |_| Ok(()),
                    )
                    .is_ok();

                let sql = if has_v2 && has_parts {
                    format!(
                        "SELECT sp.message_id || ':' || sp.ordinal, sp.session_id,
                                json_extract(sp.data, '$.text'), sp.time_updated
                         FROM session_part sp
                         JOIN session_message sm ON sm.id = sp.message_id
                         WHERE sp.time_updated > ?1
                           AND sp.session_id IN ({placeholders})
                           AND sp.type = 'text'
                           AND sm.type = 'assistant'
                           AND json_extract(sm.data, '$.time.completed') IS NOT NULL
                         ORDER BY sp.time_updated ASC"
                    )
                } else if has_v2 {
                    format!(
                        "SELECT sm.id, sm.session_id, sm.data, sm.time_updated
                         FROM session_message sm
                         WHERE sm.time_updated > ?1
                           AND sm.session_id IN ({placeholders})
                           AND sm.type = 'assistant'
                           AND json_extract(sm.data, '$.time.completed') IS NOT NULL
                         ORDER BY sm.time_updated ASC"
                    )
                } else {
                    format!(
                        "SELECT p.id, p.session_id, json_extract(p.data, '$.text'), p.time_updated
                         FROM part p JOIN message m ON m.id = p.message_id
                         WHERE p.time_updated > ?1
                           AND p.session_id IN ({placeholders})
                           AND json_extract(p.data, '$.type') = 'text'
                           AND json_extract(m.data, '$.role') = 'assistant'
                         ORDER BY p.time_updated ASC"
                    )
                };

                let mut stmt = db.prepare(&sql).map_err(|e| {
                    atim_core::error::Error::State(format!("opencode prepare: {e}"))
                })?;

                let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(last_time)];
                for sid in &known_sessions {
                    params.push(Box::new(sid.clone()));
                }
                let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                    params.iter().map(|p| p.as_ref()).collect();

                let rows: Vec<(String, String, String, i64)> = if has_v2 && !has_parts {
                    let mapped = stmt
                        .query_map(param_refs.as_slice(), |row| {
                            let data: String = row.get(2)?;
                            let text = serde_json::from_str::<serde_json::Value>(&data)
                                .ok()
                                .and_then(|v| {
                                    v.get("content").and_then(|c| c.as_array()).map(|parts| {
                                        parts
                                            .iter()
                                            .filter(|p| {
                                                p.get("type").and_then(|t| t.as_str())
                                                    == Some("text")
                                            })
                                            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                                            .collect::<Vec<_>>()
                                            .join("\n\n")
                                    })
                                })
                                .unwrap_or_default();
                            Ok((row.get(0)?, row.get(1)?, text, row.get(3)?))
                        })
                        .map_err(|e| {
                            atim_core::error::Error::State(format!("opencode query: {e}"))
                        })?;
                    mapped.filter_map(|r| r.ok()).collect()
                } else {
                    let mapped = stmt
                        .query_map(param_refs.as_slice(), |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                        })
                        .map_err(|e| {
                            atim_core::error::Error::State(format!("opencode query: {e}"))
                        })?;
                    mapped.filter_map(|r| r.ok()).collect()
                };

                Ok(rows)
            })
            .await
            .map_err(|e| atim_core::error::Error::State(format!("opencode task: {e}")))??;

        if rows.is_empty() {
            return Ok(());
        }

        let mut max_time: i64 = last_time;
        let mut messages = Vec::new();

        for (msg_id, session_id, text, time) in &rows {
            if *time > max_time {
                max_time = *time;
            }

            let body = text.trim();
            if body.is_empty() {
                continue;
            }

            messages.push(NewMessage {
                session_id: SessionId(session_id.clone()),
                text: body.to_string(),
                is_complete: true,
                content_type: atim_core::message::ContentType::Text,
                tool_use_id: Some(msg_id.clone()),
                role: "assistant".to_string(),
                tool_name: None,
                image_data: None,
                raw_input: None,
            });
        }

        // Advance the high-water mark
        {
            let mut offsets = self.byte_offsets.lock().await;
            offsets.insert(offset_key.to_string(), max_time as u64);
        }

        if !messages.is_empty() {
            tracing::info!("[monitor] OpenCode DB: {} new messages", messages.len());
            send_in_batches(tx, messages);
        }

        Ok(())
    }

    /// Poll all known sessions for new JSONL content.
    async fn poll_sessions(&self, tx: &mpsc::UnboundedSender<MonitorEvent>) -> Result<()> {
        // Collect sessions from byte_offsets + catch any from session_map not yet tracked
        let mut session_ids: Vec<String> = {
            let offsets = self.byte_offsets.lock().await;
            offsets
                .keys()
                .filter(|sid| !sid.is_empty())
                .cloned()
                .collect()
        };
        // Check if any sessions from session_map.json or state.json are missing from
        // byte_offsets (jsonl appeared late, or session not in session_map).
        let all_known = self.collect_known_sessions().await;
        for sid in &all_known {
            if !session_ids.contains(sid)
                && let Some(path) = resolve_jsonl(sid).await
            {
                if let Ok(meta) = tokio::fs::metadata(&path).await {
                    let file_len = meta.len();
                    let mut offsets = self.byte_offsets.lock().await;
                    offsets.entry(sid.clone()).or_insert(file_len);
                    self.jsonl_cache.lock().await.insert(sid.clone(), path);
                    tracing::info!(
                        "[monitor] Late-caught session {sid}: jsonl exists, offset set to {file_len}",
                    );
                }
                session_ids.push(sid.clone());
            }
        }

        // Phase 3: Scan filesystem for untracked JSONL files.
        // 3a: Claude Code sessions — ~/.claude/projects/<slug>/<session_id>.jsonl.
        if let Some(home) = home::home_dir() {
            let claude_dir = Path::new(&home).join(".claude").join("projects");
            if claude_dir.exists()
                && let Ok(mut dir) = tokio::fs::read_dir(&claude_dir).await
            {
                while let Ok(Some(entry)) = dir.next_entry().await {
                    let Ok(ft) = entry.file_type().await else {
                        continue;
                    };
                    if !ft.is_dir() {
                        continue;
                    }
                    let slug_dir = entry.path();
                    let Ok(mut slug_reader) = tokio::fs::read_dir(&slug_dir).await else {
                        continue;
                    };
                    while let Ok(Some(file_entry)) = slug_reader.next_entry().await {
                        let path = file_entry.path();
                        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                            continue;
                        }
                        let Some(session_id) = path.file_stem().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        let sid_str = session_id.to_string();
                        // Skip if already tracked
                        if session_ids.contains(&sid_str) || all_known.contains(&sid_str) {
                            continue;
                        }
                        {
                            let offsets = self.byte_offsets.lock().await;
                            if offsets.contains_key(&sid_str) {
                                continue;
                            }
                        }
                        // Only track files modified within the last hour
                        if let Ok(meta) = tokio::fs::metadata(&path).await {
                            let is_recent = meta
                                .modified()
                                .map(|m| m.elapsed().map(|e| e.as_secs() < 3600).unwrap_or(true))
                                .unwrap_or(true);
                            if !is_recent {
                                continue;
                            }
                            let file_len = meta.len();
                            let mut offsets = self.byte_offsets.lock().await;
                            offsets.insert(sid_str.clone(), file_len);
                            self.jsonl_cache
                                .lock()
                                .await
                                .insert(sid_str.clone(), path.clone());
                            tracing::info!(
                                "[monitor] Discovered untracked session {sid_str} via fs scan (slug: {:?})",
                                slug_dir.file_name(),
                            );
                            session_ids.push(sid_str);
                        }
                    }
                }
            }
        }

        // 3b: Copilot CLI sessions — ~/.copilot/session-state/<uuid>/events.jsonl.
        if let Some(home) = home::home_dir() {
            let copilot_dir = Path::new(&home).join(".copilot").join("session-state");
            if copilot_dir.is_dir()
                && let Ok(mut dir) = tokio::fs::read_dir(&copilot_dir).await
            {
                while let Ok(Some(entry)) = dir.next_entry().await {
                    let Ok(ft) = entry.file_type().await else {
                        continue;
                    };
                    if !ft.is_dir() {
                        continue;
                    }
                    let fname = entry.file_name();
                    let Some(sid) = fname.to_str() else {
                        continue;
                    };
                    let sid_str = sid.to_string();
                    if sid.len() != 36 || !sid.contains('-') {
                        continue;
                    }
                    let path = entry.path().join("events.jsonl");
                    if session_ids.contains(&sid_str) || all_known.contains(&sid_str) {
                        continue;
                    }
                    {
                        let offsets = self.byte_offsets.lock().await;
                        if offsets.contains_key(&sid_str) {
                            continue;
                        }
                    }
                    if let Ok(meta) = tokio::fs::metadata(&path).await {
                        let is_recent = meta
                            .modified()
                            .map(|m| m.elapsed().map(|e| e.as_secs() < 3600).unwrap_or(true))
                            .unwrap_or(true);
                        if !is_recent {
                            continue;
                        }
                        let file_len = meta.len();
                        let mut offsets = self.byte_offsets.lock().await;
                        offsets.insert(sid_str.clone(), file_len);
                        self.jsonl_cache
                            .lock()
                            .await
                            .insert(sid_str.clone(), path.clone());
                        tracing::info!(
                            "[monitor] Discovered untracked Copilot session {sid_str} via fs scan"
                        );
                        session_ids.push(sid_str);
                    }
                }
            }
        }

        // 3c: Codex CLI sessions — ~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl
        //
        // This walk runs on every poll tick (every ~2s) and covers the whole
        // session history, so it must stay quiet: only a session that is
        // actually new deserves a log line. Logging each directory visited and
        // each rollout file seen emitted ~130 lines per tick — several million
        // per day — and buried every other message in the journal.
        if let Some(home) = home::home_dir() {
            let codex_sessions_dir = Path::new(&home).join(".codex").join("sessions");
            if codex_sessions_dir.is_dir() {
                // Walk YYYY/MM/DD subdirectories
                if let Ok(mut year_dir) = tokio::fs::read_dir(&codex_sessions_dir).await {
                    while let Ok(Some(year_entry)) = year_dir.next_entry().await {
                        let year_is_dir = year_entry
                            .file_type()
                            .await
                            .map(|t| t.is_dir())
                            .unwrap_or(false);
                        if !year_is_dir {
                            continue;
                        }
                        if let Ok(mut month_dir) = tokio::fs::read_dir(year_entry.path()).await {
                            while let Ok(Some(month_entry)) = month_dir.next_entry().await {
                                let month_is_dir = month_entry
                                    .file_type()
                                    .await
                                    .map(|t| t.is_dir())
                                    .unwrap_or(false);
                                if !month_is_dir {
                                    continue;
                                }
                                if let Ok(mut day_dir) =
                                    tokio::fs::read_dir(month_entry.path()).await
                                {
                                    while let Ok(Some(day_entry)) = day_dir.next_entry().await {
                                        let day_is_dir = day_entry
                                            .file_type()
                                            .await
                                            .map(|t| t.is_dir())
                                            .unwrap_or(false);
                                        if !day_is_dir {
                                            continue;
                                        }
                                        if let Ok(mut file_dir) =
                                            tokio::fs::read_dir(day_entry.path()).await
                                        {
                                            while let Ok(Some(file_entry)) =
                                                file_dir.next_entry().await
                                            {
                                                let path = file_entry.path();
                                                let fname = file_entry.file_name();
                                                let fname_str = fname.to_string_lossy();
                                                // Match rollout-*.jsonl files
                                                if !fname_str.starts_with("rollout-")
                                                    || !fname_str.ends_with(".jsonl")
                                                {
                                                    continue;
                                                }
                                                // Extract session ID from filename
                                                let name_no_ext = &fname_str[..fname_str.len() - 6];
                                                let sid_str = if name_no_ext.len() >= 36 {
                                                    let candidate =
                                                        &name_no_ext[name_no_ext.len() - 36..];
                                                    if candidate
                                                        .chars()
                                                        .filter(|c| *c == '-')
                                                        .count()
                                                        == 4
                                                        && candidate.len() == 36
                                                    {
                                                        candidate.to_string()
                                                    } else {
                                                        continue;
                                                    }
                                                } else {
                                                    continue;
                                                };

                                                if session_ids.contains(&sid_str)
                                                    || all_known.contains(&sid_str)
                                                {
                                                    continue;
                                                }
                                                {
                                                    let offsets = self.byte_offsets.lock().await;
                                                    if offsets.contains_key(&sid_str) {
                                                        continue;
                                                    }
                                                }
                                                if let Ok(meta) = tokio::fs::metadata(&path).await {
                                                    let is_recent = meta
                                                        .modified()
                                                        .map(|m| {
                                                            m.elapsed()
                                                                .map(|e| e.as_secs() < 3600)
                                                                .unwrap_or(true)
                                                        })
                                                        .unwrap_or(true);
                                                    if !is_recent {
                                                        continue;
                                                    }
                                                    let file_len = meta.len();
                                                    let mut offsets =
                                                        self.byte_offsets.lock().await;
                                                    offsets.insert(sid_str.clone(), file_len);
                                                    self.jsonl_cache
                                                        .lock()
                                                        .await
                                                        .insert(sid_str.clone(), path.clone());
                                                    tracing::info!(
                                                        "[monitor] Discovered untracked Codex session {sid_str} via fs scan"
                                                    );
                                                    session_ids.push(sid_str);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Resolve jsonl path for each session — try cache first, then search
        async fn jsonl_path(
            cache: &Arc<Mutex<HashMap<String, PathBuf>>>,
            session_id: &str,
        ) -> Option<PathBuf> {
            let cache_lock = cache.lock().await;
            if let Some(path) = cache_lock.get(session_id)
                && path.exists()
            {
                return Some(path.clone());
            }
            drop(cache_lock);
            // Cache miss — search and cache the result
            if let Some(path) = resolve_jsonl(session_id).await {
                cache
                    .lock()
                    .await
                    .insert(session_id.to_string(), path.clone());
                Some(path)
            } else {
                None
            }
        }

        for session_id in &session_ids {
            let path = match jsonl_path(&self.jsonl_cache, session_id).await {
                Some(p) => p,
                None => continue,
            };

            let offset = {
                let offsets = self.byte_offsets.lock().await;
                offsets.get(session_id).copied().unwrap_or(0)
            };

            let (entries, new_offset) = match atim_parser::read_jsonl(&path, offset).await {
                Ok(v) => v,
                Err(e) => {
                    // Isolate per-session failures (e.g. transient EIO on a
                    // mounted filesystem) so one bad session doesn't drop all
                    // others in this poll cycle. Re-queue the session for the
                    // next poll instead of advancing its offset.
                    tracing::warn!(
                        "[monitor] Failed to read {session_id}.jsonl: {e} (will retry next poll)"
                    );
                    continue;
                }
            };

            // Always advance the byte offset past processed data, even when
            // entries is empty (e.g. thinking-only or metadata-only lines).
            // This prevents getting stuck on lines that never produce entries.
            if new_offset > offset {
                let mut offsets = self.byte_offsets.lock().await;
                offsets.insert(session_id.clone(), new_offset);
            }

            if !entries.is_empty() {
                tracing::info!(
                    "[monitor] Parsed {} new entries from {session_id}.jsonl (offset {offset} → {new_offset})",
                    entries.len(),
                );

                let mut messages = Vec::new();
                for entry in entries {
                    let is_complete = matches!(
                        entry.content_type,
                        atim_core::message::ContentType::ToolResult
                            | atim_core::message::ContentType::Text
                            | atim_core::message::ContentType::ToolUse
                    );
                    messages.push(NewMessage {
                        session_id: SessionId(session_id.clone()),
                        text: entry.text,
                        is_complete,
                        content_type: entry.content_type,
                        tool_use_id: entry.tool_use_id,
                        role: entry.role,
                        tool_name: entry.tool_name,
                        image_data: entry.image_data,
                        raw_input: entry.raw_input,
                    });
                }

                if !messages.is_empty() {
                    send_in_batches(tx, messages);
                }
            }
        }

        Ok(())
    }
    /// Save current byte offsets to disk atomically.
    async fn save_offsets(&self) {
        let offsets = self.byte_offsets.lock().await;
        if let Ok(data) = serde_json::to_string_pretty(&*offsets) {
            // Write to temp then rename for atomicity
            let tmp_path = self.monitor_state_path.with_extension("json.tmp");
            if tokio::fs::write(&tmp_path, &data).await.is_ok()
                && tokio::fs::rename(&tmp_path, &self.monitor_state_path)
                    .await
                    .is_ok()
            {
                tracing::debug!("[monitor] Saved {} byte offsets", offsets.len());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atim_core::message::ContentType;

    fn msg(text: &str) -> NewMessage {
        NewMessage {
            session_id: SessionId("sid".to_string()),
            text: text.to_string(),
            is_complete: true,
            content_type: ContentType::ToolUse,
            tool_use_id: None,
            role: "assistant".to_string(),
            tool_name: None,
            image_data: None,
            raw_input: None,
        }
    }

    /// Drain every batch the sender produced.
    fn drain(rx: &mut mpsc::UnboundedReceiver<MonitorEvent>) -> Vec<usize> {
        let mut sizes = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                MonitorEvent::NewMessages(batch) => sizes.push(batch.len()),
                MonitorEvent::SessionMapChanged => panic!("unexpected event"),
            }
        }
        sizes
    }

    #[tokio::test]
    async fn test_no_batch_exceeds_the_cap() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let n = MAX_BATCH * 2 + 7;
        send_in_batches(&tx, (0..n).map(|i| msg(&i.to_string())).collect());

        let sizes = drain(&mut rx);
        assert!(
            sizes.iter().all(|s| *s <= MAX_BATCH),
            "batches must stay under the cap: {sizes:?}"
        );
    }

    #[tokio::test]
    async fn test_capping_loses_nothing() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let n = MAX_BATCH * 2 + 7;
        send_in_batches(&tx, (0..n).map(|i| msg(&i.to_string())).collect());

        let sizes = drain(&mut rx);
        assert_eq!(sizes.iter().sum::<usize>(), n, "every message must arrive");
        assert_eq!(sizes.len(), 3, "expected ceil({n}/{MAX_BATCH}) batches");
    }

    #[tokio::test]
    async fn test_a_small_batch_passes_through_untouched() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        send_in_batches(&tx, vec![msg("a"), msg("b")]);
        assert_eq!(drain(&mut rx), vec![2]);
    }

    #[tokio::test]
    async fn test_nothing_in_means_nothing_out() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        send_in_batches(&tx, Vec::new());
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn test_stops_when_the_server_is_gone() {
        // Dropping the receiver must not loop forever on the remainder.
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        send_in_batches(
            &tx,
            (0..(MAX_BATCH * 3)).map(|i| msg(&i.to_string())).collect(),
        );
    }
}
