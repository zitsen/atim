use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use atim_core::agent::types::AgentHandle;
use atim_core::card::{ButtonVariant, Card, CardButton};
use atim_core::config::Config;
use atim_core::error::Result;
use atim_core::im::ImAdapter;
use atim_core::images::save_inbound_image;
use atim_core::message::{
    ChatId, CheckItem, CheckStatus, ImEvent, ImEventKind, MessageId, MessageTarget, NewMessage,
    ThreadId, WindowId,
};
use atim_core::message::{InteractiveUi, UiKind};
use atim_core::session::{ChatBinding, RuntimeState, SessionInfo, WindowBinding};
use atim_core::terminal::TerminalManager;
use atim_monitor::monitor::{MonitorEvent, resolve_jsonl};
use atim_queue::chatter_folder::{ChatterFolder, CounterUpdate, FoldKey, FoldPlan, foldable};
use atim_queue::message_queue::MessageQueue;
use atim_queue::outbound_queue::OutboundQueue;
use atim_queue::tool_governor::{self, StormNotice, ToolDecision, ToolStormGuard};
use atim_state::persistence::StateManager;
use tokio::sync::Mutex;
use tokio::sync::mpsc;

use crate::browser;
use crate::browser::{BrowserKey, BrowserMode, DirectoryBrowser};

mod opencode_forms;
mod recovery;
mod update;

/// Key type for per-user pending state: (user_id, thread_id).
/// thread_id serves as the sole chat identifier — for Feishu, thread_id == chat_id.
type UserTriple = (i64, i64);

/// State for a multi-question AskUserQuestion flow.
#[allow(dead_code)]
pub struct PendingAskQuestions {
    /// The question whose card is currently on screen.
    current: serde_json::Value,
    /// Remaining questions after the current one.
    questions: Vec<serde_json::Value>,
    /// Answers collected so far: question_text -> selected_label.
    answers: Vec<(String, String)>,
    /// Total number of questions in this flow, for card numbering.
    total: usize,
    /// The target to send cards to.
    target: MessageTarget,
}
/// Key type for tool_use message tracking: (chat_id, thread_id, tool_use_id).
type ToolUseMsgKey = (i64, i64, String);

/// A forwarded tool call, held until its result edits it in place.
pub struct ToolUseMsg {
    msg_id: MessageId,
    original_text: String,
    /// When the call was forwarded.
    ///
    /// An agent that is interrupted mid-call never sends a result, so these are
    /// swept out on age — otherwise the map grows for as long as the process
    /// runs. See [`TOOL_USE_MSG_TTL`].
    forwarded: std::time::Instant,
}

impl ToolUseMsg {
    fn new(msg_id: MessageId, original_text: String) -> Self {
        Self {
            msg_id,
            original_text,
            forwarded: std::time::Instant::now(),
        }
    }
}

/// How long to wait for a tool result before giving up on its message.
const TOOL_USE_MSG_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// Hard ceiling on tracked tool calls, so a storm of unanswered calls cannot
/// grow the map without limit even inside [`TOOL_USE_MSG_TTL`].
const TOOL_USE_MSG_CAP: usize = 4096;

/// Terminal manager type used by the server.
///
/// On Linux/macOS this is `TmuxManager` (tmux CLI). On Windows it is
/// the ConPTY-based `WindowsTerminalManager`.
pub type TerminalMgr = Arc<dyn TerminalManager>;

/// Claude Code's project directory slug for a working directory: the path
/// with each `/` replaced by `-` (e.g. `/home/u/code/tsdb` →
/// `-home-u-code-tsdb`).
fn cwd_slug(cwd: &str) -> String {
    cwd.trim_end_matches('/')
        .split('/')
        .collect::<Vec<_>>()
        .join("-")
}

/// Whether a Claude project directory slug matches the window's directory.
///
/// Accepts the recorded window cwd (raw or canonicalized) or the pane's
/// current directory: a window may have moved to another checkout since the
/// binding was recorded.
pub(crate) fn session_matches_window_dir(
    project_dir: &str,
    window_cwd: &str,
    pane_cwd: Option<&str>,
) -> bool {
    if project_dir == cwd_slug(window_cwd) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(window_cwd)
        && project_dir == cwd_slug(&canon.to_string_lossy())
    {
        return true;
    }
    pane_cwd.is_some_and(|p| !p.is_empty() && project_dir == cwd_slug(p))
}

/// Callback context stored for each inline-keyboard token:
/// (user_id, thread_id, created_at). Created_at enables stale-token cleanup.
type CallbackCtx = (i64, i64, std::time::Instant);

/// Inbound messages awaiting a real assistant answer, per session.
type PendingReactions = HashMap<String, Vec<(MessageTarget, String)>>;

/// A forum topic that answered the existence probe as gone.
pub struct DeletedTopic {
    chat_id: i64,
    thread_id: i64,
    session_id: String,
}

/// Work the housekeeping task found that has to be applied on the main loop.
///
/// The probes themselves are pure I/O and run in the background, but acting on
/// their findings means rewriting the whole runtime state. That must stay
/// serialized with the IM handlers — which also load-modify-save — or one side
/// silently loses the other's updates.
pub enum Housekeeping {
    TopicsDeleted(Vec<DeletedTopic>),
}

/// The main application server — routes IM events to tmux and monitor
/// events back to IM.
pub struct Server {
    pub config: Config,
    pub state_mgr: StateManager,
    pub tmux_mgr: TerminalMgr,
    /// Message queue for IM message ordering (reserved for future use).
    #[allow(dead_code)]
    pub queue: Arc<Mutex<MessageQueue>>,
    /// Shared byte offsets for monitor (used in pipe handler directly).
    pub byte_offsets: Arc<Mutex<HashMap<String, u64>>>,
    pub im_adapter: Arc<dyn ImAdapter>,
    /// Track topic names by (chat_id, thread_id) from forum_topic_created/edited.
    pub topic_names: Arc<Mutex<HashMap<(i64, i64), String>>>,
    /// Pending user messages awaiting callback selection: (user_id, thread_id) -> text.
    pub pending_messages: Arc<Mutex<HashMap<UserTriple, String>>>,
    /// Directory browser for session creation with project navigation.
    pub browser: DirectoryBrowser,
    /// Tool_use message tracking for in-place editing:
    pub tool_use_msg_ids: Arc<Mutex<HashMap<ToolUseMsgKey, ToolUseMsg>>>,
    /// Status message tracking for status→content conversion:
    /// key = (chat_id, thread_id) -> whether status has been consumed by first content.
    pub status_consumed: Arc<Mutex<HashSet<(i64, i64)>>>,
    /// Pending agent selection per (user_id, thread_id) during setup workflow.
    pub pending_agents: Arc<Mutex<HashMap<UserTriple, String>>>,
    /// Interactive UI detection cache: window_id -> hash of last detected UI content.
    pub last_ui_states: Arc<Mutex<HashMap<String, String>>>,
    /// Pending chat names: (user_id, thread_id) -> IM chat/group name.
    /// Set from the first text message's target.chat_name before any callback
    /// resolves. Used as the window name / binding display_name so the window
    /// reflects the actual chat name instead of a generic "atim-{user_id}".
    pub pending_chat_names: Arc<Mutex<HashMap<UserTriple, String>>>,
    /// Pending rename names: (user_id, thread_id) -> new chat_name.
    /// Set when the rename prompt is shown; consumed by the rename callback.
    pub pending_rename_names: Arc<Mutex<HashMap<UserTriple, String>>>,
    /// Multi-question AskUser state: (user_id, thread_id) -> pending questions.
    pub pending_ask_questions: Arc<Mutex<HashMap<UserTriple, PendingAskQuestions>>>,
    /// Single-question AskUser state: (user_id, thread_id) -> question JSON.
    /// Kept so a click can update the card in place instead of leaving the
    /// buttons live for repeat clicks.
    pub pending_single_questions: Arc<Mutex<HashMap<UserTriple, serde_json::Value>>>,
    /// OpenCode question forms already forwarded to a chat (form_id).
    pub opencode_forms_seen: Arc<Mutex<HashSet<String>>>,
    /// Inbound messages awaiting a real assistant answer:
    /// session_id -> [(chat target, message_id)]. The receipt reaction is
    /// swapped to DONE when the answer is delivered, not when the text is
    /// merely typed into the agent terminal.
    pub pending_reactions: Arc<Mutex<PendingReactions>>,
    /// Callback context tokens for validating inline keyboard callbacks.
    /// Stores (user_id, thread_id, created_at) for each callback token.
    pub callback_contexts: Arc<Mutex<HashMap<String, CallbackCtx>>>,
    /// Track which chat_ids have received the welcome message (in-memory, resets on restart).
    pub welcome_sent: Arc<Mutex<HashSet<i64>>>,
    /// Folds repeated identical tool calls into one message with a counter.
    pub fold: Arc<Mutex<ChatterFolder>>,
    /// Holds tool output back when a chat is being flooded, and summarises it.
    pub tool_governor: Arc<Mutex<ToolStormGuard>>,
}

/// Maximum Telegram message length for merged content.
const MAX_MSG_LEN: usize = 3800;

/// Capacity of the outbound delivery queue (in session-output batches).
///
/// Bounded so a tool storm cannot grow it without limit. One batch is one poll
/// cycle of one session's output, so this is a lot of headroom while still
/// giving `enqueue_session_output` a defined overflow point.
const OUTBOUND_QUEUE_CAP: usize = 256;

/// Match Claude's `Session ID:` and Codex's `Session:` status fields.
static SESSION_ID_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?m)^[ \t]*(?:[│|][ \t]*)?Session(?: ID)?:[ \t]+([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:[ \t]*[│|])?[ \t]*$",
    )
    .expect("SESSION_ID_RE is valid")
});

/// A status modal can redraw the pane instead of appending lines, so compare
/// rendered lines rather than their positions in the capture.
fn session_id_from_status_capture(before: &str, after: &str) -> Option<String> {
    let mut old_lines = std::collections::HashMap::<&str, usize>::new();
    for line in before.lines().map(str::trim) {
        *old_lines.entry(line).or_default() += 1;
    }
    after
        .lines()
        .map(str::trim)
        .filter(|line| match old_lines.get_mut(line) {
            Some(count) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => true,
        })
        .filter_map(|line| SESSION_ID_RE.captures(line).map(|c| c[1].to_string()))
        .last()
}

impl Server {
    /// Generate a short callback context token and store the validation context.
    ///
    /// Returns a hex token that can be embedded in callback_data.
    /// thread_id is the sole chat identifier — for Feishu, thread_id == chat_id.
    /// Each token records its creation time so stale tokens can be cleaned up.
    fn make_callback_token(
        contexts: &mut HashMap<String, CallbackCtx>,
        user_id: i64,
        thread_id: i64,
    ) -> String {
        use std::hash::{Hash, Hasher};
        let counter = contexts.len() as u64;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        user_id.hash(&mut hasher);
        thread_id.hash(&mut hasher);
        counter.hash(&mut hasher);
        let token = format!("{:x}", hasher.finish());
        contexts.insert(
            token.clone(),
            (user_id, thread_id, std::time::Instant::now()),
        );
        token
    }

    /// Validate a callback context token and extract the stored context.
    /// Returns (user_id, thread_id).
    fn validate_callback_token(
        contexts: &mut HashMap<String, CallbackCtx>,
        token: &str,
    ) -> Option<(i64, i64)> {
        let (user_id, thread_id, _created) = contexts.remove(token)?;
        Some((user_id, thread_id))
    }

    /// Remove callback tokens older than `max_age`, preventing unbounded growth
    /// when users never tap the inline keyboard buttons.
    fn cleanup_stale_callback_tokens(
        contexts: &mut HashMap<String, CallbackCtx>,
        max_age: std::time::Duration,
    ) -> usize {
        let cutoff = std::time::Instant::now() - max_age;
        let before = contexts.len();
        contexts.retain(|_, (_, _, created)| *created >= cutoff);
        before - contexts.len()
    }

    /// Run the main event loop, processing IM and monitor events.
    pub async fn run(
        self: Arc<Self>,
        mut im_rx: tokio::sync::mpsc::UnboundedReceiver<ImEvent>,
        monitor_rx: &mut tokio::sync::mpsc::UnboundedReceiver<MonitorEvent>,
    ) -> Result<()> {
        // Session output is rendered and sent on a dedicated task. The main
        // event loop must never block on IM I/O: during a tool storm each send
        // is paced or shed on the delivery task, and every inbound message
        // would otherwise sit unanswered behind the whole storm.
        let out = Arc::new(OutboundQueue::new(OUTBOUND_QUEUE_CAP));
        {
            let server = Arc::clone(&self);
            let out = Arc::clone(&out);
            tokio::spawn(async move {
                // Also drives the upkeep that has to happen even when nothing
                // is arriving: rewriting folded call counters that have gone
                // quiet, and ending tool-output runs (which is where their
                // digest and closing summary come from).
                //
                // No `biased` here on purpose: with one the tick starves exactly
                // during a storm, which is when the run's digest is wanted.
                let mut idle = tokio::time::interval(Duration::from_secs(5));
                idle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        batch = out.pop() => match batch {
                            Some(messages) => {
                                if let Err(e) = server.handle_session_output(messages).await {
                                    tracing::error!("handle_session_output error: {e}");
                                }
                            }
                            None => break,
                        },
                        _ = idle.tick() => {
                            server.flush_fold_counters().await;
                            server.poll_storm_runs().await;
                        }
                    }
                }
                // Ends when `run` closes the queue on shutdown.
            });
        }

        // Inbound events are handled one task per chat: strictly in order within
        // a conversation, but concurrently across conversations. Without this a
        // slow command delays the next message no matter which chat it is for.
        //
        // Safe to run concurrently because every whole-runtime read-modify-write
        // is bracketed by `StateManager::lock_runtime` (see the `save_runtime_locked`
        // call sites). Those spans were checked to be flat and free of nested
        // read-modify-write, so the lock cannot deadlock against itself.
        let lanes: InboundLanes = Arc::new(Mutex::new(HashMap::new()));

        // Periodic housekeeping runs on its own task too. Probing every bound
        // window is pure I/O — a `send_chat_action` per forum topic and a tmux
        // capture per window — and doing that on the main loop stalled inbound
        // messages every few seconds. Acting on the findings is not pure, so
        // those come back here via `house_rx` (see `Housekeeping`).
        let (house_tx, mut house_rx) = tokio::sync::mpsc::unbounded_channel::<Housekeeping>();
        {
            let server = Arc::clone(&self);
            tokio::spawn(async move {
                let mut topic_interval = tokio::time::interval(Duration::from_secs(60));
                let mut ui_interval = tokio::time::interval(Duration::from_secs(5));
                // Clean up stale callback tokens (every 10 min) to prevent
                // unbounded growth when users never tap the inline keyboard buttons.
                let mut cleanup_interval = tokio::time::interval(Duration::from_secs(600));
                for i in [&mut topic_interval, &mut ui_interval, &mut cleanup_interval] {
                    i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                }
                loop {
                    tokio::select! {
                        _ = topic_interval.tick() => {
                            let deleted = server.probe_topic_deletions().await;
                            if !deleted.is_empty()
                                && house_tx.send(Housekeeping::TopicsDeleted(deleted)).is_err()
                            {
                                break; // main loop is gone; nothing left to serve
                            }
                        }
                        _ = ui_interval.tick() => {
                            if let Err(e) = server.probe_interactive_uis().await {
                                tracing::error!("probe_interactive_uis error: {e}");
                            }
                        }
                        _ = cleanup_interval.tick() => {
                            let mut guard = server.callback_contexts.lock().await;
                            let removed = Self::cleanup_stale_callback_tokens(
                                &mut guard,
                                Duration::from_secs(600),
                            );
                            if removed > 0 {
                                tracing::info!("Cleaned up {removed} stale callback tokens");
                            }
                        }
                    }
                }
            });
        }

        loop {
            tokio::select! {
                // `biased` + inbound first: a user's message always wins the
                // poll over timers and over queued monitor work.
                biased;
                Some(event) = im_rx.recv() => {
                    {
                        let server = Arc::clone(&self);
                        let handle = move |ev: ImEvent| {
                            let server = Arc::clone(&server);
                            async move { server.handle_im_event(ev).await }
                        };
                        dispatch_inbound(&lanes, event, handle).await;
                    }
                }
                Some(job) = house_rx.recv() => {
                    if let Err(e) = self.apply_housekeeping(job).await {
                        tracing::error!("apply_housekeeping error: {e}");
                    }
                }
                Some(event) = monitor_rx.recv() => {
                    if let Err(e) = self.handle_monitor_event(event, &out).await {
                        tracing::error!("handle_monitor_event error: {e}");
                    }
                }
                else => break,
            }
        }
        // Let the delivery task drain what is queued and exit.
        out.close();
        Ok(())
    }

    async fn handle_im_event(&self, event: ImEvent) -> Result<()> {
        tracing::debug!(
            "[Feishu] handle_im_event: user_id={:?} kind={}",
            event.user_id,
            event.kind.variant_name()
        );

        // Log full text for Text events to debug multi-line message routing
        if let ImEventKind::Text {
            ref text,
            is_mention,
            is_group,
            message_id: _,
        } = event.kind
        {
            tracing::debug!(
                "[Feishu] Text event: user_id={:?} chat_id={} thread_id={:?} is_mention={is_mention} is_group={is_group} text_len={} text_preview={:?}",
                event.user_id,
                event.target.chat_id.0,
                event.target.thread_id.map(|t| t.0),
                text.len(),
                &text.chars().take(120).collect::<String>(),
            );
        }

        // Check user authorization
        if !self.config.is_user_allowed(event.user_id.0) {
            tracing::warn!("Unauthorized user: {:?}", event.user_id);
            return Ok(());
        }

        match event.kind {
            ImEventKind::Text {
                text,
                is_mention,
                is_group,
                message_id,
            } => {
                // The user is engaging, so end any tool-output run for this chat.
                // A run that got hard-locked — a storm too long to end on its
                // own — only ever ends this way.
                self.tool_governor
                    .lock()
                    .await
                    .note_inbound(storm_key(&event.target));
                self.handle_text_message(
                    event.target,
                    event.user_id.0,
                    &text,
                    is_mention,
                    is_group,
                    message_id,
                )
                .await?;
            }
            ImEventKind::CallbackQuery {
                data,
                msg_id,
                callback_query_id,
            } => {
                self.handle_callback(
                    event.target,
                    event.user_id.0,
                    &data,
                    msg_id,
                    callback_query_id.as_deref(),
                )
                .await?;
            }
            ImEventKind::Photo {
                caption,
                data,
                mime_type,
                is_mention,
                is_group,
                message_id,
            } => {
                if data.is_empty() {
                    // The Telegram adapter doesn't download photo bytes yet.
                    tracing::warn!("Photo message with empty data, skipping");
                    let _ = self
                        .im_adapter
                        .send_message(&event.target, "⚠️ 图片数据为空，无法转发。")
                        .await;
                    return Ok(());
                }
                // Binary payloads can't cross tmux send-keys, so the image is
                // written to disk and the agent receives a prompt referencing
                // the path — its file-reading tool renders the image.
                let path = match save_inbound_image(&self.config.atim_dir, &data, &mime_type).await
                {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::error!("Failed to save inbound image: {e}");
                        let _ = self
                            .im_adapter
                            .send_message(&event.target, &format!("❌ 图片保存失败: {e}"))
                            .await;
                        return Ok(());
                    }
                };
                tracing::info!(
                    "[Feishu] Photo saved: {} ({} KB)",
                    path.display(),
                    data.len() / 1024,
                );
                let mut text = String::new();
                if let Some(cap) = caption.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                    text.push_str(cap);
                    text.push_str("\n\n");
                }
                let _ = std::fmt::Write::write_fmt(
                    &mut text,
                    format_args!("[image] {} ({} KB)", path.display(), data.len() / 1024),
                );
                self.handle_text_message(
                    event.target,
                    event.user_id.0,
                    &text,
                    is_mention,
                    is_group,
                    message_id,
                )
                .await?;
            }
            ImEventKind::File {
                file_name,
                data,
                is_mention,
                is_group,
                message_id,
            } => {
                if data.is_empty() {
                    tracing::warn!("File message with empty data, skipping");
                    let _ = self
                        .im_adapter
                        .send_message(&event.target, "⚠️ 文件数据为空，无法转发。")
                        .await;
                    return Ok(());
                }
                // Same handoff as images: the file is written under
                // ~/.atim/files/ and the agent receives a prompt referencing
                // the path, because binary payloads can't cross send-keys.
                let path = match atim_core::files::save_inbound_file(
                    &self.config.atim_dir,
                    &file_name,
                    &data,
                )
                .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::error!("Failed to save inbound file: {e}");
                        let _ = self
                            .im_adapter
                            .send_message(&event.target, &format!("❌ 文件保存失败: {e}"))
                            .await;
                        return Ok(());
                    }
                };
                tracing::info!(
                    "[Feishu] File saved: {} ({} KB, name={file_name})",
                    path.display(),
                    data.len() / 1024,
                );
                let text = format!(
                    "[file] {} ({}, {} KB)",
                    path.display(),
                    file_name,
                    data.len() / 1024
                );
                self.handle_text_message(
                    event.target,
                    event.user_id.0,
                    &text,
                    is_mention,
                    is_group,
                    message_id,
                )
                .await?;
            }
            ImEventKind::Voice(data) => {
                if data.is_empty() {
                    tracing::warn!("Empty voice data, skipping");
                    return Ok(());
                }
                // Transcription is a multi-second HTTP call and touches no
                // runtime state. Running it here would stall every other
                // inbound message behind it.
                tokio::spawn(run_voice_transcription(
                    self.im_adapter.clone(),
                    event.target.clone(),
                    self.config.openai_api_key.clone(),
                    self.config.openai_base_url.clone(),
                    data,
                ));
            }
            ImEventKind::TopicCreated { name } => {
                let mut names = self.topic_names.lock().await;
                names.insert(
                    (
                        event.target.chat_id.0,
                        event.target.thread_id.map(|t| t.0).unwrap_or(0),
                    ),
                    name,
                );
            }
            ImEventKind::TopicClosed => {
                self.handle_topic_closed(&event.target).await?;
            }
            ImEventKind::TopicEdited { new_name } => {
                self.handle_topic_edited(&event.target, &new_name).await?;
            }
            ImEventKind::BotAdded { .. } => {
                self.handle_bot_added(&event.target).await?;
            }
        }

        Ok(())
    }

    /// Route a monitor event.
    ///
    /// Session output is handed to the delivery task and rendered there — off
    /// the main event loop — so a tool storm cannot starve inbound IM events.
    /// `SessionMapChanged` stays inline: it is a read-modify-write of the whole
    /// runtime state and must not interleave with the IM handlers that do the
    /// same.
    async fn handle_monitor_event(&self, event: MonitorEvent, out: &OutboundQueue) -> Result<()> {
        match event {
            MonitorEvent::NewMessages(messages) => {
                // In-memory only: the queue sheds tool chatter itself when it
                // overflows, and never blocks the event loop on IM I/O.
                out.push(messages).await;
                Ok(())
            }
            MonitorEvent::SessionMapChanged => self.apply_session_map_change().await,
        }
    }

    /// Remember that a chat message is waiting for the agent's answer.
    async fn hold_reaction(&self, session_id: &str, target: &MessageTarget, message_id: &str) {
        if session_id.is_empty() || message_id.is_empty() {
            return;
        }
        let mut pending = self.pending_reactions.lock().await;
        let entry = pending.entry(session_id.to_string()).or_default();
        if entry.len() >= 50 {
            entry.remove(0);
        }
        entry.push((target.clone(), message_id.to_string()));
    }

    /// Swap receipt reactions to DONE once the session actually answered.
    async fn complete_reactions(&self, session_id: &str) {
        let pending = self.pending_reactions.lock().await.remove(session_id);
        if let Some(list) = pending {
            for (target, message_id) in list {
                let _ = self
                    .im_adapter
                    .remove_reaction(&target, &message_id, "Get")
                    .await;
                let _ = self
                    .im_adapter
                    .add_reaction(&target, &message_id, "DONE")
                    .await;
            }
        }
    }

    /// Render and send one batch of session output.
    ///
    /// Runs on the delivery task, never on the main event loop.
    async fn handle_session_output(&self, messages: Vec<NewMessage>) -> Result<()> {
        let rt = self.state_mgr.load_runtime().await?;

        // Filter and group messages by session_id
        let mut by_session: HashMap<String, Vec<&atim_core::message::NewMessage>> = HashMap::new();
        for msg in &messages {
            if msg.session_id.0.is_empty() {
                continue;
            }
            tracing::debug!(
                "[pipe] NewMessage: session_id={}, role={}, content_type={:?}, complete={}, text_len={}",
                msg.session_id.0,
                msg.role,
                msg.content_type,
                msg.is_complete,
                msg.text.len(),
            );

            if msg.role != "assistant"
                && msg.content_type != atim_core::message::ContentType::ToolResult
            {
                continue;
            }
            if !msg.is_complete {
                continue;
            }
            if msg.text.trim().is_empty()
                && msg.content_type != atim_core::message::ContentType::ToolResult
            {
                continue;
            }
            if msg.content_type == atim_core::message::ContentType::Thinking {
                continue;
            }
            by_session
                .entry(msg.session_id.0.clone())
                .or_default()
                .push(msg);
        }

        for (_sid, group) in &by_session {
            // Resolve to chat binding by session_id directly (V2)
            let binding = match rt.chat_bindings.iter().rfind(|cb| cb.session_id == *_sid) {
                Some(cb) => cb.clone(),
                None => {
                    tracing::warn!(
                        "[pipe] No chat_binding for session_id={} (have {} bindings)",
                        _sid,
                        rt.chat_bindings.len(),
                    );
                    continue;
                }
            };

            if !rt.window_bindings.values().any(|wb| wb.session_id == *_sid) {
                tracing::warn!("[pipe] Skipping session_id={_sid}: no matching window binding");
                continue;
            }

            let chat_id = binding.group_chat_id.unwrap_or(binding.chat_id);
            let thread_id_val = binding.thread_id;
            let target = MessageTarget {
                chat_id: ChatId(chat_id),
                thread_id: if thread_id_val != 0 {
                    Some(ThreadId(thread_id_val))
                } else {
                    None
                },
                chat_name: None,
            };

            // Tool chatter is opt-in (send_tool_messages, default off): the
            // assistant's replies and questions are what the chat is for, and
            // tool output is what floods it. When off, tool calls and results
            // never reach the IM — only the assistant's text does. A per-chat
            // setting wins over the global default.
            let send_tools = self.tool_messages_enabled(&binding).await;

            // Fold repeated tool calls before anything is sent: the repeats
            // must never reach the IM at all. See `plan_folds`. Only worth
            // planning when tool output will be delivered.
            let folds = if send_tools {
                let mut folder = self.fold.lock().await;
                plan_folds(group, &mut folder, (chat_id, thread_id_val))
            } else {
                BatchFolds::default()
            };

            // ── P1.3 Status→Content + P1.4 Message Merging ──
            //
            // 1. If this batch has text entries and no status was sent yet
            //    for this response cycle, send "Claude is working..."
            // 2. Merge consecutive Text entries into a single message.
            // 3. The first text flush edits the status message in-place.
            // 4. ToolUse / ToolResult break the merge chain.

            let has_text = group
                .iter()
                .any(|m| m.content_type == atim_core::message::ContentType::Text);
            let status_key = (chat_id, thread_id_val);
            let mut delivered_text = false;

            let mut status_msg_id = if has_text {
                let consumed = self.status_consumed.lock().await;
                if !consumed.contains(&status_key) {
                    drop(consumed);
                    self.im_adapter
                        .send_message(&target, "🤖 Claude is working...")
                        .await
                        .ok()
                } else {
                    drop(consumed);
                    None
                }
            } else {
                None
            };

            let mut merged = String::new();

            macro_rules! flush {
                () => {
                    if !merged.is_empty() {
                        if let Some(mid) = status_msg_id.take() {
                            // First content batch → edit status in-place
                            if let Err(e) =
                                self.im_adapter.edit_message(&target, &mid, &merged).await
                            {
                                tracing::error!("[pipe] Failed to edit status: {e}");
                            }
                            self.status_consumed.lock().await.insert(status_key);
                        } else {
                            if let Err(e) = self.im_adapter.send_message(&target, &merged).await {
                                tracing::error!("[pipe] Failed to send: {e}");
                            }
                        }
                        merged.clear();
                    }
                };
            }

            for msg in group {
                tracing::info!(
                    "[pipe] chat={} thread={:?} content_type={:?} tool_use_id={:?}: {}",
                    target.chat_id.0,
                    target.thread_id,
                    msg.content_type,
                    msg.tool_use_id,
                    msg.text.chars().take(60).collect::<String>(),
                );

                use atim_core::message::ContentType;
                match msg.content_type {
                    ContentType::ToolUse => {
                        // Folded into an earlier identical call — never sent, and
                        // invisible to the reader, so it must not break the text
                        // merge chain the way a shown tool call does.
                        if msg
                            .tool_use_id
                            .as_deref()
                            .is_some_and(|t| folds.skip.contains(t))
                        {
                            continue;
                        }
                        // Tool calls are opt-in. AskUserQuestion stays exempt —
                        // the user has to be able to answer it.
                        let is_ask = msg.tool_name.as_deref() == Some("AskUserQuestion");
                        if !send_tools && !is_ask {
                            continue;
                        }
                        // A flood of tool output is held back and summarised
                        // rather than drowning the chat. Interactive prompts are
                        // exempt — the user has to be able to answer them.
                        if msg.tool_name.as_deref() != Some("AskUserQuestion") {
                            let (decision, notice) = {
                                let mut governor = self.tool_governor.lock().await;
                                governor.observe(
                                    storm_key(&target),
                                    &tool_governor::label_from_summary(&msg.text),
                                    msg.tool_use_id.as_deref(),
                                    std::time::Instant::now(),
                                )
                            };
                            if let Some(notice) = notice {
                                self.post_storm_notice(&target, notice).await;
                            }
                            if decision == ToolDecision::Hold {
                                continue;
                            }
                        }
                        flush!();
                        // AskUserQuestion: send interactive card with option buttons
                        if msg.tool_name.as_deref() == Some("AskUserQuestion")
                            && let Some(ref raw) = msg.raw_input
                            && let Ok(mid) = self
                                .send_ask_user_card(&target, binding.user_id, raw, &msg.text)
                                .await
                        {
                            if let Some(tuid) = &msg.tool_use_id {
                                self.tool_use_msg_ids.lock().await.insert(
                                    (chat_id, thread_id_val, tuid.clone()),
                                    ToolUseMsg::new(mid, msg.text.clone()),
                                );
                            }
                            continue;
                        }
                        // AskUserQuestion without raw_input: skip text summary
                        // (the interactive card already contains all the content)
                        if msg.tool_name.as_deref() == Some("AskUserQuestion") {
                            continue;
                        }
                        // Edit: include diff content in the card
                        if matches!(
                            msg.tool_name.as_deref(),
                            Some("Edit" | "EditTool" | "TextEditTool")
                        ) && let Some(ref raw) = msg.raw_input
                        {
                            let diff_text = build_edit_diff_card(raw, &msg.text);
                            // Tool chatter — sheddable under a tool storm.
                            if let Ok(mid) = self.im_adapter.send_chatter(&target, &diff_text).await
                                && let Some(tuid) = &msg.tool_use_id
                            {
                                self.tool_use_msg_ids.lock().await.insert(
                                    (chat_id, thread_id_val, tuid.clone()),
                                    ToolUseMsg::new(mid, diff_text),
                                );
                            }
                            continue;
                        }
                        if let Some(tuid) = &msg.tool_use_id
                            && let Ok(mid) = self.im_adapter.send_chatter(&target, &msg.text).await
                        {
                            self.tool_use_msg_ids.lock().await.insert(
                                (chat_id, thread_id_val, tuid.clone()),
                                ToolUseMsg::new(mid, msg.text.clone()),
                            );
                        }
                    }
                    ContentType::ToolResult => {
                        // The matching call was folded — its output goes with it.
                        if msg
                            .tool_use_id
                            .as_deref()
                            .is_some_and(|t| folds.skip.contains(t))
                        {
                            continue;
                        }
                        // Tool delivery is opt-in too, and a result without its
                        // call reads like noise. AskUserQuestion results are
                        // exempt along with it.
                        if !send_tools {
                            continue;
                        }
                        // …and so does the output of a call the storm guard held
                        // back, otherwise the chat gets a result with no call in
                        // front of it.
                        if let Some(tuid) = msg.tool_use_id.as_deref()
                            && self
                                .tool_governor
                                .lock()
                                .await
                                .take_held_result(storm_key(&target), tuid)
                        {
                            continue;
                        }
                        flush!();
                        // Take the tracked (message_id, original_text) out of the map
                        // BEFORE awaiting, so we don't hold the lock across network I/O.
                        let tracked = if let Some(tuid) = &msg.tool_use_id {
                            self.tool_use_msg_ids.lock().await.remove(&(
                                chat_id,
                                thread_id_val,
                                tuid.clone(),
                            ))
                        } else {
                            None
                        };
                        if let Some(ToolUseMsg {
                            msg_id: mid,
                            original_text,
                            ..
                        }) = tracked
                        {
                            let is_edit = matches!(
                                msg.tool_name.as_deref(),
                                Some("Edit" | "EditTool" | "TextEditTool")
                            );
                            if !is_edit {
                                let combined = format_tool_result(
                                    &original_text,
                                    &msg.text,
                                    msg.tool_name.as_deref(),
                                );
                                let _ =
                                    self.im_adapter.edit_chatter(&target, &mid, &combined).await;
                                // This message now displays the call and its
                                // output — later identical ones fold onto it.
                                if let Some(key) =
                                    msg.tool_use_id.as_deref().and_then(|t| folds.keys.get(t))
                                {
                                    self.fold.lock().await.bind(key, mid, combined);
                                }
                            }
                        } else {
                            // Tool chatter — sheddable under a tool storm.
                            let _ = self.im_adapter.send_chatter(&target, &msg.text).await;
                        }
                    }
                    _ => {
                        // Text — accumulate for merging.
                        // Tables are handled by each adapter separately:
                        // Telegram converts to card-style, Feishu renders natively.
                        if !msg.text.trim().is_empty() {
                            delivered_text = true;
                        }
                        if !merged.is_empty() {
                            merged.push('\n');
                        }
                        merged.push_str(&msg.text);
                        if merged.len() >= MAX_MSG_LEN {
                            flush!();
                        }
                    }
                }
            }

            flush!();

            if delivered_text {
                self.complete_reactions(_sid).await;
            }

            // Rewrite counters that have fallen far enough behind the true
            // total to be worth an edit. Doubles each time (×2, ×4, …) so a
            // thousand repeats cost about ten edits, not a thousand.
            let updates: Vec<CounterUpdate> = {
                let mut folder = self.fold.lock().await;
                folds
                    .touched
                    .iter()
                    .filter_map(|k| folder.refresh(k))
                    .collect()
            };
            for update in updates {
                let _ = self.edit_fold_counter(&target, &update).await;
            }
        }

        // Persist the updated byte offsets to SQLite so they survive restarts.
        // The monitor updates `byte_offsets` in memory after reading each JSONL
        // batch; this syncs those updates to the DB on every processed event so
        // the server never re-reads already-delivered messages after a restart.
        {
            let offsets = self.byte_offsets.lock().await;
            for sid in by_session.keys() {
                if let Some(&offset) = offsets.get(sid) {
                    let _ = self.state_mgr.upsert_offset(sid, offset).await;
                }
            }
        }
        Ok(())
    }

    /// Tell the chat that the tool-output policy changed.
    ///
    /// Goes out as a normal message, never as chatter: if output is being
    /// withheld the user has to know, so this is not something flood control
    /// may shed.
    async fn post_storm_notice(&self, target: &MessageTarget, notice: StormNotice) {
        if let Err(e) = self
            .im_adapter
            .send_message(target, &tool_governor::render(&notice))
            .await
        {
            tracing::warn!("[pipe] Failed to post tool-output notice: {e}");
        }
    }

    /// Close tool-output runs that have gone quiet, and summarise them.
    ///
    /// Driven by the delivery task's tick so it never runs on the main loop.
    async fn poll_storm_runs(&self) {
        let notices = {
            let mut governor = self.tool_governor.lock().await;
            governor.poll_all(std::time::Instant::now())
        };
        for ((chat_id, thread_id_val), notice) in notices {
            let target = MessageTarget {
                chat_id: ChatId(chat_id),
                thread_id: if thread_id_val != 0 {
                    Some(ThreadId(thread_id_val))
                } else {
                    None
                },
                chat_name: None,
            };
            self.post_storm_notice(&target, notice).await;
        }
    }

    /// Write out a folded call's repeat counter.
    async fn edit_fold_counter(
        &self,
        target: &MessageTarget,
        update: &CounterUpdate,
    ) -> Result<()> {
        self.im_adapter
            .edit_chatter(target, &update.msg_id, &update.text)
            .await
    }

    /// Flush repeat counters for runs that have gone quiet.
    ///
    /// The counter is refreshed on a doubling schedule while repeats stream in,
    /// so the display trails the true total by up to a factor of two. Once a
    /// run stops, this writes the real number. Driven by the delivery task's
    /// tick so it never runs on the main event loop.
    async fn flush_fold_counters(&self) {
        let updates = { self.fold.lock().await.flush_stale() };
        for update in updates {
            let (chat_id, thread_id_val) = update.chat;
            let target = MessageTarget {
                chat_id: ChatId(chat_id),
                thread_id: if thread_id_val != 0 {
                    Some(ThreadId(thread_id_val))
                } else {
                    None
                },
                chat_name: None,
            };
            if let Err(e) = self.edit_fold_counter(&target, &update).await {
                tracing::warn!("[pipe] Failed to flush repeat counter: {e}");
            }
        }
    }

    /// Assign freshly created session IDs to their window and chat bindings.
    ///
    /// Deliberately runs on the main event loop: this is a read-modify-write of
    /// the whole runtime state (`save_runtime` rewrites every table), so it must
    /// not interleave with the IM handlers that do the same.
    async fn apply_session_map_change(&self) -> Result<()> {
        tracing::info!("[pipe] SessionMapChanged — syncing session IDs to window bindings");
        let session_map = self.state_mgr.consume_hook_session_map().await?;
        let _rt_guard = self.state_mgr.lock_runtime().await;
        let mut rt = self.state_mgr.load_runtime().await?;
        let mut synced = 0;
        for (window_id, session_id) in &session_map {
            // The SessionStart hook fires for every Claude session on the
            // host, including sessions outside tmux. Only rebind a window when
            // the session's transcript lives in the window's directory.
            if let Some(wb) = rt.window_bindings.get(window_id)
                && !self.session_belongs_to_window(wb, session_id).await
            {
                tracing::warn!(
                    "[pipe] Ignoring session map entry {window_id} → {session_id}: session does not belong to window '{}' ({})",
                    wb.window_name,
                    wb.cwd,
                );
                continue;
            }
            // Find window_binding by window_id
            if let Some(wb) = rt.window_bindings.get_mut(window_id) {
                // Only assign session_ids for agents that support
                // tracked sessions — skip agents with no JSONL logs.
                if let Some(agent) = self.config.agent_registry.get(&wb.agent_type)
                    && !agent.supports_sessions()
                {
                    continue;
                }
                if wb.session_id.is_empty() {
                    wb.session_id = session_id.clone();
                    synced += 1;
                    tracing::info!("[pipe] Assigned session {session_id} to window {window_id}");
                } else if wb.session_id != *session_id {
                    tracing::debug!(
                        "[pipe] Window {window_id} has session {} but map says {session_id} — updating",
                        wb.session_id,
                    );
                    wb.session_id = session_id.clone();
                    synced += 1;
                }
            } else {
                tracing::warn!(
                    "[pipe] Session map has window {window_id} but no WindowBinding exists for it",
                );
            }
            // Also sync the chat binding's session_id so find_cb() works.
            // Match by display_name == window_name (stable link across session changes).
            // Update when empty (first assignment) or stale (session UUID changed).
            if let Some(wb) = rt.window_bindings.get(window_id) {
                let window_name = wb.window_name.clone();
                if let Some(cb) = rt.chat_bindings.iter_mut().find(|cb| {
                    cb.display_name == window_name
                        && (cb.session_id.is_empty() || cb.session_id != *session_id)
                }) {
                    if cb.session_id.is_empty() {
                        tracing::info!(
                            "[pipe] Assigned session {session_id} to chat binding '{}' (user={} thread={})",
                            cb.display_name,
                            cb.user_id,
                            cb.thread_id,
                        );
                    } else {
                        tracing::info!(
                            "[pipe] Updated stale session {} → {session_id} for chat binding '{}' (user={} thread={})",
                            cb.session_id,
                            cb.display_name,
                            cb.user_id,
                            cb.thread_id,
                        );
                    }
                    cb.session_id = session_id.clone();
                }
            }
        }
        tracing::info!("[pipe] SessionMapChanged: synced {synced} entries");
        self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;
        Ok(())
    }

    /// Whether the session's transcript belongs to the window's directory.
    ///
    /// Claude transcripts live under `~/.claude/projects/<slug-of-cwd>/`. The
    /// SessionStart hook runs for every Claude session on the host, so a
    /// mapping can name a window that is not the session's own (e.g. an SDK
    /// worker started outside tmux). When the project directory cannot be
    /// determined (OpenCode, a transcript not yet written) the mapping is
    /// accepted as before.
    async fn session_belongs_to_window(&self, wb: &WindowBinding, session_id: &str) -> bool {
        if wb.cwd.is_empty() {
            return true;
        }
        let Some(path) = resolve_jsonl(session_id).await else {
            return true;
        };
        let Some(project_dir) = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        else {
            return true;
        };
        let pane_cwd = self
            .tmux_mgr
            .pane_cwd(&WindowId(wb.window_id.clone()))
            .await
            .ok();
        session_matches_window_dir(project_dir, &wb.cwd, pane_cwd.as_deref())
    }

    /// Handle `/send <path>`: deliver a local file into the IM chat.
    ///
    /// Images take the photo channel (the platforms render them inline);
    /// everything else is uploaded as a document. The path is canonicalized
    /// first, so `..` and symlinks cannot dodge the regular-file check.
    async fn handle_send_command(&self, target: &MessageTarget, raw: &str) -> Result<()> {
        const MAX_FILE_BYTES: u64 = 30 * 1024 * 1024;
        const MAX_PHOTO_BYTES: u64 = 10 * 1024 * 1024;

        if raw.is_empty() {
            let _ = self
                .im_adapter
                .send_message(target, "用法：`/send <绝对路径>`（也支持 `~/` 开头）")
                .await;
            return Ok(());
        }

        let path = expand_send_path(raw);
        if !path.is_absolute() {
            let _ = self
                .im_adapter
                .send_message(target, "❌ 请使用绝对路径（或 `~/` 开头的路径）。")
                .await;
            return Ok(());
        }

        let path = match tokio::fs::canonicalize(&path).await {
            Ok(path) => path,
            Err(e) => {
                let _ = self
                    .im_adapter
                    .send_message(target, &format!("❌ 无法访问文件：{e}"))
                    .await;
                return Ok(());
            }
        };

        let meta = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta,
            Err(e) => {
                let _ = self
                    .im_adapter
                    .send_message(target, &format!("❌ 无法读取文件信息：{e}"))
                    .await;
                return Ok(());
            }
        };
        if !meta.is_file() {
            let _ = self
                .im_adapter
                .send_message(target, "❌ 目标不是普通文件。")
                .await;
            return Ok(());
        }
        if meta.len() > MAX_FILE_BYTES {
            let _ = self
                .im_adapter
                .send_message(
                    target,
                    "❌ 文件超过 30 MB 上限（飞书单文件发送上限为 30 MB）。",
                )
                .await;
            return Ok(());
        }

        let data = match tokio::fs::read(&path).await {
            Ok(data) => data,
            Err(e) => {
                let _ = self
                    .im_adapter
                    .send_message(target, &format!("❌ 读取文件失败：{e}"))
                    .await;
                return Ok(());
            }
        };
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());

        let result = if data.len() as u64 <= MAX_PHOTO_BYTES
            && atim_core::images::sniff_image_ext(&data).is_some()
        {
            self.im_adapter.send_photo(target, &filename, &data).await
        } else {
            self.im_adapter.send_file(target, &filename, &data).await
        };
        if let Err(e) = result {
            tracing::warn!("Failed to send file {:?}: {e}", path);
            let _ = self
                .im_adapter
                .send_message(target, &format!("❌ 发送失败：{e}"))
                .await;
        }
        Ok(())
    }

    async fn handle_text_message(
        &self,
        target: MessageTarget,
        user_id: i64,
        text: &str,
        is_mention: bool,
        is_group: bool,
        message_id: Option<String>,
    ) -> Result<()> {
        // Load runtime state to find chat binding (V2)
        let rt = self.state_mgr.load_runtime().await?;

        // ── /atim command (meta-commands, no binding needed) ──
        if let Some(atim_cmd) = text.trim().strip_prefix("/atim ") {
            let subcommand = atim_cmd.trim();
            return self.handle_atim_command(&target, user_id, subcommand).await;
        }
        if text.trim() == "/atim" {
            let _ = self
                .im_adapter
                .send_message(&target, "Available subcommands: `/atim help`")
                .await;
            return Ok(());
        }

        // ── replyAtOnly filter: skip non-@mention messages in group chats ──
        if is_group && !is_mention {
            let thread_id_val = target.thread_id.map(|t| t.0).unwrap_or(0);
            let chat_id_val = target.chat_id.0;
            let should_skip = rt
                .chat_bindings
                .iter()
                .find(|b| b.user_id == user_id && b.thread_id == thread_id_val)
                .or_else(|| {
                    rt.chat_bindings
                        .iter()
                        .find(|b| b.user_id == user_id && b.chat_id == chat_id_val)
                })
                .is_some_and(|b| b.reply_at_only);
            if should_skip {
                tracing::debug!(
                    "[handle_text_message] replyAtOnly=true, skipping non-mention message from user {user_id} in group"
                );
                return Ok(());
            }
        }

        // Acknowledge receipt before any slow work (binding lookup, agent
        // relaunch, forwarding): the user sees the message was picked up.
        // Await it so the later DONE swap always finds the receipt.
        if let Some(mid) = message_id.as_deref()
            && let Err(e) = self.im_adapter.add_reaction(&target, mid, "Get").await
        {
            tracing::debug!("Failed to add receipt reaction: {e}");
        }

        // Helper: find chat_binding by (user_id, thread_id).
        // Falls back to (user_id, chat_id) when thread_id doesn't match
        // (e.g. Feishu replies to cards use a different thread_id).
        let thread_id_val = target.thread_id.map(|t| t.0).unwrap_or(0);
        let chat_id_val = target.chat_id.0;
        let find_cb = || -> Option<(ChatBinding, Option<&WindowBinding>)> {
            let cb = rt
                .find_chat_binding(user_id, thread_id_val, chat_id_val, is_group)?
                .clone();
            // The window binding hangs off the session, not the member: a
            // group member reusing the chat's binding has no binding row of
            // their own.
            let wb = rt
                .window_bindings
                .values()
                .find(|wb| !wb.session_id.is_empty() && wb.session_id == cb.session_id)
                .or_else(|| rt.resolve_window_binding(user_id, cb.thread_id));
            Some((cb, wb))
        };

        // Check for screenshot command
        if text.trim() == "/ss" || text.trim() == "/screenshot" || text.trim() == "!ss" {
            if let Some((_binding, wb)) = find_cb() {
                let wid_str = wb.map(|w| &w.window_id).map(|s| s.as_str()).unwrap_or("");
                if wid_str.is_empty() {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "No active session to capture.")
                        .await;
                    return Ok(());
                }
                let window_id = atim_core::message::WindowId(wid_str.to_string());
                if self.tmux_mgr.window_exists(&window_id).await {
                    // Rendering and uploading a terminal PNG takes long enough
                    // to stall other inbound messages, and it touches no
                    // runtime state — so run it off the main loop.
                    tokio::spawn(send_screenshot(
                        self.tmux_mgr.clone(),
                        self.im_adapter.clone(),
                        target.clone(),
                        window_id,
                    ));
                } else {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "Window no longer exists.")
                        .await;
                }
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session to capture.")
                    .await;
            }
            return Ok(());
        }

        // ── /send <path> — send a local file back to this chat ──
        if let Some(arg) = text.trim().strip_prefix("/send ") {
            let arg = arg.trim().to_string();
            return self.handle_send_command(&target, &arg).await;
        }
        if text.trim() == "/send" {
            let _ = self
                .im_adapter
                .send_message(&target, "用法：`/send <绝对路径>`（也支持 `~/` 开头）")
                .await;
            return Ok(());
        }

        // Check for /usage command — uses the same dismiss-then-capture flow
        // as other Claude Code built-in slash commands.
        if text.trim() == "/usage" {
            if let Some((_binding, wb)) = find_cb() {
                let wid_str = wb.map(|w| &w.window_id).map(|s| s.as_str()).unwrap_or("");
                if wid_str.is_empty() {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "No active session.")
                        .await;
                    return Ok(());
                }
                let wid = WindowId(wid_str.to_string());
                if !self.tmux_mgr.window_exists(&wid).await {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "Session window no longer exists.")
                        .await;
                    return Ok(());
                }
                let _ = self.im_adapter.send_chat_action(&target).await;
                self.send_slash_and_capture(&target, &wid, "/usage").await;
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session.")
                    .await;
            }
            return Ok(());
        }

        // Claude Code built-in slash commands — capture output and return to chat
        let trimmed = text.trim();
        if matches!(
            trimmed,
            "/status" | "/doctor" | "/help" | "/compact" | "/clear"
        ) {
            if let Some((_binding, wb)) = find_cb() {
                let wid_str = wb.map(|w| &w.window_id).map(|s| s.as_str()).unwrap_or("");
                if wid_str.is_empty() {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "No active session.")
                        .await;
                    return Ok(());
                }
                let wid = WindowId(wid_str.to_string());
                if !self.tmux_mgr.window_exists(&wid).await {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "Session window no longer exists.")
                        .await;
                    return Ok(());
                }

                let _ = self.im_adapter.send_chat_action(&target).await;

                if matches!(trimmed, "/compact" | "/clear") {
                    // /clear resets the conversation and creates a new session UUID.
                    // We need to clear old bindings, send /clear, then discover the
                    // new UUID via /status and update bindings — like /rebind does.
                    let thread_id_val = target.thread_id.map(|t| t.0).unwrap_or(0);
                    let wid_str_owned = wb.map(|w| w.window_id.clone()).unwrap_or_default();

                    // Phase 1: clear stale session bindings (before /clear creates new session)
                    if trimmed == "/clear"
                        && !wid_str_owned.is_empty()
                        && let Some((_binding, wb)) = find_cb()
                        && !wb.map(|w| w.session_id.is_empty()).unwrap_or(true)
                    {
                        let old_sid = wb.map(|w| w.session_id.clone()).unwrap_or_default();
                        let _rt_guard = self.state_mgr.lock_runtime().await;
                        let mut rt = self.state_mgr.load_runtime().await?;
                        if let Some(wb2) = rt.window_bindings.get_mut(&wid_str_owned) {
                            wb2.session_id.clear();
                        }
                        for cb in rt.chat_bindings.iter_mut() {
                            if cb.session_id == old_sid {
                                cb.session_id.clear();
                            }
                        }
                        self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;
                        if let Ok(mut map) = self.state_mgr.load_session_map().await {
                            map.remove(&wid_str_owned);
                            if let Err(e) = self.state_mgr.save_session_map(&map).await {
                                tracing::warn!("[clear] Failed to save session_map: {e}");
                            }
                        }
                        if let Err(e) = self.state_mgr.remove_offset(&old_sid).await {
                            tracing::warn!("[clear] Failed to remove offset: {e}");
                        }
                        self.byte_offsets.lock().await.remove(&old_sid);
                    }

                    // Phase 2: send /clear
                    self.tmux_mgr.send_line(&wid, trimmed).await?;

                    // Phase 3: wait for new session to initialize, then discover UUID
                    let new_sid: Option<String> =
                        if trimmed == "/clear" && !wid_str_owned.is_empty() {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            self.discover_session_via_status(&wid_str_owned).await
                        } else {
                            None
                        };

                    // Phase 4: update bindings with new UUID
                    if let Some(ref sid) = new_sid {
                        let _rt_guard = self.state_mgr.lock_runtime().await;
                        let mut rt = self.state_mgr.load_runtime().await?;
                        if let Some(wb2) = rt.window_bindings.get_mut(&wid_str_owned) {
                            wb2.session_id = sid.clone();
                        }
                        for cb in rt.chat_bindings.iter_mut() {
                            if cb.user_id == user_id && cb.thread_id == thread_id_val {
                                cb.session_id = sid.clone();
                            }
                        }
                        self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;
                        if let Ok(mut map) = self.state_mgr.load_session_map().await {
                            map.insert(wid_str_owned.clone(), sid.clone());
                            if let Err(e) = self.state_mgr.save_session_map(&map).await {
                                tracing::warn!("[clear/rebind] Failed to save session_map: {e}");
                            }
                        }
                    }

                    let msg = if let Some(ref sid) = new_sid {
                        format!("Sent `{trimmed}` to agent (new session: {sid}).")
                    } else {
                        format!("Sent `{trimmed}` to agent.")
                    };
                    let _ = self.im_adapter.send_message(&target, &msg).await;
                } else {
                    // Commands that open a modal — capture output and dismiss
                    self.send_slash_and_capture(&target, &wid, trimmed).await;
                }
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session.")
                    .await;
            }
            return Ok(());
        }

        // Handle /switch <agent> — switch the active agent at runtime
        if text.trim() == "/switch" || text.trim().starts_with("/switch ") {
            let agent_name: Option<String> = text
                .trim()
                .strip_prefix("/switch ")
                .map(|s| s.trim().to_lowercase());
            let agent_name = match agent_name {
                Some(ref n) if !n.is_empty() => n.clone(),
                _ => {
                    let available: Vec<&str> = self
                        .config
                        .agent_registry
                        .iter()
                        .map(|a| a.name())
                        .collect();
                    let _ = self
                        .im_adapter
                        .send_message(
                            &target,
                            &format!("Available agents: {}", available.join(", ")),
                        )
                        .await;
                    return Ok(());
                }
            };

            let agent = match self.config.agent_registry.get(&agent_name) {
                Some(a) => a.clone(),
                None => {
                    let available: Vec<&str> = self
                        .config
                        .agent_registry
                        .iter()
                        .map(|a| a.name())
                        .collect();
                    let _ = self
                        .im_adapter
                        .send_message(
                            &target,
                            &format!(
                                "Unknown agent '{agent_name}'. Available: {}",
                                available.join(", ")
                            ),
                        )
                        .await;
                    return Ok(());
                }
            };

            if let Some((_binding, wb_opt)) = find_cb() {
                let wid_str = wb_opt
                    .map(|w| &w.window_id)
                    .map(|s| s.as_str())
                    .unwrap_or("");
                if wid_str.is_empty() {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "No active session to switch.")
                        .await;
                    return Ok(());
                }
                let window_id = WindowId(wid_str.to_string());
                if !self.tmux_mgr.window_exists(&window_id).await {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "Window no longer exists.")
                        .await;
                    return Ok(());
                }

                // Graceful shutdown of current agent
                self.tmux_mgr.send_key(&window_id, "C-c").await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                // Wait for agent to stop (shell prompt appears)
                let mut stopped = false;
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if let Ok(info) = self.tmux_mgr.find_window(&window_id).await
                        && is_shell_process(&info.current_command)
                    {
                        stopped = true;
                        break;
                    }
                }
                if !stopped {
                    tracing::warn!(
                        "/switch: agent in window {} did not stop within 5s, proceeding anyway",
                        window_id.0
                    );
                }

                // Launch new agent
                let launch_cmd = agent_launch_cmd(&agent);
                self.tmux_mgr.send_line(&window_id, &launch_cmd).await?;

                // Wait for agent to start
                let mut started = false;
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if let Ok(info) = self.tmux_mgr.find_window(&window_id).await
                        && !is_shell_process(&info.current_command)
                    {
                        started = true;
                        break;
                    }
                }
                if !started {
                    tracing::warn!(
                        "/switch: new agent in window {} did not start within 5s",
                        window_id.0
                    );
                }

                // The new agent may be sitting on the workspace trust dialog;
                // the user's next message would otherwise answer it.
                let _ = self
                    .tmux_mgr
                    .wait_for_agent_ready(&window_id, Duration::from_secs(4))
                    .await;
                if !self.confirm_agent_launch(&window_id).await {
                    let pane = self
                        .tmux_mgr
                        .capture_pane(&window_id)
                        .await
                        .unwrap_or_default();
                    let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane);
                    let err_msg = format!(
                        "❌ Agent exited after trust dialog:\n```\n{}```",
                        clean.trim()
                    );
                    let _ = self.im_adapter.send_message(&target, &err_msg).await;
                    return Ok(());
                }

                // Update window binding via V2
                let _rt_guard = self.state_mgr.lock_runtime().await;
                let mut rt = self.state_mgr.load_runtime().await?;
                if let Some(wb) = rt.window_bindings.get_mut(wid_str) {
                    wb.agent_type = agent.name().to_string();
                    wb.session_id = String::new();
                }
                self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;
                // Also clear session_id from session_map so SessionMapChanged won't re-fill
                if let Ok(mut map) = self.state_mgr.load_session_map().await
                    && map.remove(wid_str).is_some()
                    && let Err(e) = self.state_mgr.save_session_map(&map).await
                {
                    tracing::warn!("[switch] Failed to save session_map: {e}");
                }

                let _ = self
                    .im_adapter
                    .send_message(&target, &format!("Switched to **{}**.", agent.name()))
                    .await;
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session to switch.")
                    .await;
            }
            return Ok(());
        }

        // Check for /esc (send Escape key to dismiss modals/help screens)
        if text.trim() == "/esc" || text.trim() == "/dismiss" {
            if let Some((_binding, wb_opt)) = find_cb() {
                let wid_str = wb_opt
                    .map(|w| &w.window_id)
                    .map(|s| s.as_str())
                    .unwrap_or("");
                if wid_str.is_empty() {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "No active session.")
                        .await;
                    return Ok(());
                }
                let window_id = atim_core::message::WindowId(wid_str.to_string());
                if !self.tmux_mgr.window_exists(&window_id).await {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "Window no longer exists.")
                        .await;
                    return Ok(());
                }
                let _ = self.im_adapter.send_chat_action(&target).await;
                self.tmux_mgr.send_key(&window_id, "Escape").await?;
                let _ = self
                    .im_adapter
                    .send_message(&target, "Sent Escape key.")
                    .await;
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session.")
                    .await;
            }
            return Ok(());
        }

        // Check for /enter (send Enter key to confirm modals/selections)
        if text.trim() == "/enter" {
            if let Some((_binding, wb_opt)) = find_cb() {
                let wid_str = wb_opt
                    .map(|w| &w.window_id)
                    .map(|s| s.as_str())
                    .unwrap_or("");
                if wid_str.is_empty() {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "No active session.")
                        .await;
                    return Ok(());
                }
                let window_id = atim_core::message::WindowId(wid_str.to_string());
                if !self.tmux_mgr.window_exists(&window_id).await {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "Window no longer exists.")
                        .await;
                    return Ok(());
                }
                let _ = self.im_adapter.send_chat_action(&target).await;
                self.tmux_mgr.send_key(&window_id, "Enter").await?;
                let _ = self
                    .im_adapter
                    .send_message(&target, "Sent Enter key.")
                    .await;
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session.")
                    .await;
            }
            return Ok(());
        }

        // Handle /unbind — send /quit to agent, kill tmux window, remove bindings
        if text.trim() == "/unbind" {
            if let Some((binding, wb)) = find_cb() {
                let sid = if wb.map(|w| w.session_id.as_str()).unwrap_or("").is_empty() {
                    // If window binding has no session_id, try the chat binding
                    if binding.session_id.is_empty() {
                        None
                    } else {
                        Some(binding.session_id.clone())
                    }
                } else {
                    Some(
                        wb.expect("wb is Some in this branch (checked by outer if)")
                            .session_id
                            .clone(),
                    )
                };

                let wid_str = wb.map(|w| &w.window_id).map(|s| s.as_str()).unwrap_or("");

                // 1. Send /quit to the agent (best-effort)
                if !wid_str.is_empty() {
                    let window_id = atim_core::message::WindowId(wid_str.to_string());
                    if self.tmux_mgr.window_exists(&window_id).await {
                        self.tmux_mgr.send_line(&window_id, "/quit").await.ok();
                        // Brief wait for Claude to exit gracefully
                        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                        // 2. Kill the tmux window
                        self.tmux_mgr.kill_window(&window_id).await.ok();
                    }
                }

                // 3. Load mutable runtime and remove bindings
                let _rt_guard = self.state_mgr.lock_runtime().await;
                let mut rt = self.state_mgr.load_runtime().await?;

                // Remove chat binding by (user_id, thread_id)
                rt.chat_bindings
                    .retain(|cb| !(cb.user_id == user_id && cb.thread_id == thread_id_val));
                // Remove window binding
                if !wid_str.is_empty() {
                    rt.window_bindings.remove(wid_str);
                }

                // Remove session from sessions map
                if let Some(ref session_id) = sid {
                    rt.sessions.remove(session_id);
                    // 4. Remove monitor offset
                    if let Err(e) = self.state_mgr.remove_offset(session_id).await {
                        tracing::warn!("[unbind] Failed to remove offset: {e}");
                    }
                }

                self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;

                let _ = self
                    .im_adapter
                    .send_message(
                        &target,
                        "✅ Session unbound. You can now start a new session.",
                    )
                    .await;
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session to unbind.")
                    .await;
            }
            return Ok(());
        }

        // Handle /reload — quit the agent process, then resume the session
        // in the same window (keeps binding intact).
        if text.trim() == "/reload" {
            if let Some((binding, wb)) = find_cb() {
                let wid_str = wb.map(|w| &w.window_id).map(|s| s.as_str()).unwrap_or("");
                let session_id = wb
                    .map(|w| w.session_id.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        if binding.session_id.is_empty() {
                            None
                        } else {
                            Some(binding.session_id.clone())
                        }
                    });
                let agent_type = wb.map(|w| w.agent_type.clone()).unwrap_or_default();

                let mut window_id = match self
                    .resolve_bound_window(wid_str, &binding.display_name)
                    .await
                {
                    Some(w) => w,
                    None => {
                        let _ = self
                            .im_adapter
                            .send_message(&target, "No active session window found.")
                            .await;
                        return Ok(());
                    }
                };

                // 1. Send /quit to exit the agent gracefully
                self.tmux_mgr.send_line(&window_id, "/quit").await.ok();
                // Wait for the agent to exit and the pane to return to a shell
                let mut exited = false;
                for _ in 0..10 {
                    if let Ok(info) = self.tmux_mgr.find_window(&window_id).await
                        && is_shell_process(&info.current_command)
                    {
                        exited = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                if !exited {
                    // Force kill the window if agent didn't exit cleanly
                    self.tmux_mgr.kill_window(&window_id).await.ok();
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    // Re-create window in same cwd. The new window gets a new
                    // id; the relaunch below must target it, not the dead one.
                    let cwd = wb.map(|w| w.cwd.clone()).unwrap_or_default();
                    let sid = session_id.as_deref().unwrap_or("");
                    match self
                        .recreate_bound_window(&window_id, &binding.display_name, &cwd, sid)
                        .await
                    {
                        Some(new_id) => window_id = new_id,
                        None => {
                            let _ = self
                                .im_adapter
                                .send_message(&target, "❌ Could not recreate the window.")
                                .await;
                            return Ok(());
                        }
                    }
                }

                // 2. Relaunch agent (resume if we have a session_id)
                let agent = self
                    .config
                    .agent_registry
                    .get(&agent_type)
                    .cloned()
                    .unwrap_or_else(|| self.config.agent_registry.default().clone());

                let resume_or_launch = if let Some(ref sid) = session_id
                    && agent.supports_sessions()
                    && let Some(resume_cmd) = agent.resume_command(sid)
                {
                    // A pruned/missing conversation file makes the agent exit
                    // with "No conversation found"; launch a fresh session.
                    if self.session_is_resumable(&agent, sid).await {
                        resume_cmd
                    } else {
                        tracing::warn!(
                            "[reload] session {sid} has no conversation file; launching a fresh session"
                        );
                        agent_launch_cmd(&agent)
                    }
                } else {
                    agent_launch_cmd(&agent)
                };

                let result = self.tmux_mgr.send_line(&window_id, &resume_or_launch).await;
                match result {
                    Ok(()) => {
                        // Wait for agent process to start
                        let mut started = false;
                        for _ in 0..10 {
                            if let Ok(info) = self.tmux_mgr.find_window(&window_id).await
                                && !is_shell_process(&info.current_command)
                            {
                                started = true;
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        if started {
                            // The relaunch may be showing the workspace trust
                            // dialog; the user's next message would answer it.
                            let _ = self
                                .tmux_mgr
                                .wait_for_agent_ready(&window_id, Duration::from_secs(4))
                                .await;
                            if !self.confirm_agent_launch(&window_id).await {
                                let _ = self
                                    .im_adapter
                                    .send_message(&target, "❌ Agent exited after trust dialog.")
                                    .await;
                            } else {
                                let _ = self
                                    .im_adapter
                                    .send_message(
                                        &target,
                                        if session_id.is_some() {
                                            "✅ Session reloaded (resumed)."
                                        } else {
                                            "✅ Agent reloaded."
                                        },
                                    )
                                    .await;
                            }
                        } else {
                            let _ = self
                                .im_adapter
                                .send_message(&target, "⚠️ Agent did not start after reload.")
                                .await;
                        }
                    }
                    Err(e) => {
                        let _ = self
                            .im_adapter
                            .send_message(&target, &format!("❌ Reload failed: {e}"))
                            .await;
                    }
                }
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session.")
                    .await;
            }
            return Ok(());
        }

        // Handle /new — quit the current agent, then start a fresh agent
        // session in the same window (same cwd, same agent type, no resume).
        if text.trim() == "/new" {
            if let Some((binding, wb)) = find_cb() {
                let wid_str = wb.map(|w| &w.window_id).map(|s| s.as_str()).unwrap_or("");
                let mut window_id = match self
                    .resolve_bound_window(wid_str, &binding.display_name)
                    .await
                {
                    Some(w) => w,
                    None => {
                        let _ = self
                            .im_adapter
                            .send_message(&target, "No active session window found.")
                            .await;
                        return Ok(());
                    }
                };

                // 1. Send /quit to exit the agent gracefully
                self.tmux_mgr.send_line(&window_id, "/quit").await.ok();
                let mut exited = false;
                for _ in 0..10 {
                    if let Ok(info) = self.tmux_mgr.find_window(&window_id).await
                        && is_shell_process(&info.current_command)
                    {
                        exited = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                if !exited {
                    // Force kill + recreate window in same cwd
                    self.tmux_mgr.kill_window(&window_id).await.ok();
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let cwd = wb.map(|w| w.cwd.clone()).unwrap_or_default();
                    match self
                        .recreate_bound_window(
                            &window_id,
                            &binding.display_name,
                            &cwd,
                            &binding.session_id,
                        )
                        .await
                    {
                        Some(new_id) => window_id = new_id,
                        None => {
                            let _ = self
                                .im_adapter
                                .send_message(&target, "❌ Could not recreate the window.")
                                .await;
                            return Ok(());
                        }
                    }
                }

                // 2. Launch a FRESH agent (no resume — new session)
                let agent_type = wb.map(|w| w.agent_type.clone()).unwrap_or_default();
                let agent = self
                    .config
                    .agent_registry
                    .get(&agent_type)
                    .cloned()
                    .unwrap_or_else(|| self.config.agent_registry.default().clone());
                let launch_cmd = agent_launch_cmd(&agent);

                let result = self.tmux_mgr.send_line(&window_id, &launch_cmd).await;
                match result {
                    Ok(()) => {
                        // Wait for agent process to start
                        let mut started = false;
                        for _ in 0..10 {
                            if let Ok(info) = self.tmux_mgr.find_window(&window_id).await
                                && !is_shell_process(&info.current_command)
                            {
                                started = true;
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        if started {
                            // The fresh agent may be showing the workspace trust
                            // dialog; the user's next message would answer it.
                            let _ = self
                                .tmux_mgr
                                .wait_for_agent_ready(&window_id, Duration::from_secs(4))
                                .await;
                            if !self.confirm_agent_launch(&window_id).await {
                                let _ = self
                                    .im_adapter
                                    .send_message(&target, "❌ Agent exited after trust dialog.")
                                    .await;
                            } else {
                                // A fresh agent gets a new session UUID. Discover
                                // it and re-point this chat's binding — otherwise
                                // the monitor resolves the new session to no chat
                                // binding and every response is dropped until the
                                // user runs `/rebind` by hand.
                                let old_sid = binding.session_id.clone();
                                let new_sid = self
                                    .resolve_session_id(&window_id.0, Duration::from_secs(15))
                                    .await;
                                let msg = match new_sid {
                                    Some(sid) if !sid.is_empty() && sid != old_sid => {
                                        let tid = target.thread_id.map(|t| t.0).unwrap_or(0);
                                        self.rebind_session_to_window(
                                            &window_id.0,
                                            &sid,
                                            user_id,
                                            tid,
                                        )
                                        .await;
                                        format!("✅ New session started (session {sid}).")
                                    }
                                    Some(sid) if !sid.is_empty() => {
                                        format!("✅ New session started (session {sid}).")
                                    }
                                    _ => "⚠️ New session started, but its ID could not be discovered. Send /rebind.".to_string(),
                                };
                                let _ = self.im_adapter.send_message(&target, &msg).await;
                            }
                        } else {
                            let _ = self
                                .im_adapter
                                .send_message(&target, "⚠️ Agent did not start.")
                                .await;
                        }
                    }
                    Err(e) => {
                        let _ = self
                            .im_adapter
                            .send_message(&target, &format!("❌ Failed: {e}"))
                            .await;
                    }
                }
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session.")
                    .await;
            }
            return Ok(());
        }

        // Handle /rebind — detect running agent and session, then (re)bind exclusively
        if text.trim() == "/rebind" {
            if let Some((binding, wb_opt)) = find_cb() {
                // The stored window ID survives a chat rename. Verify that it
                // still belongs to our session before falling back to names.
                let provisional = if binding.session_id.is_empty() {
                    let mut matches = rt.window_bindings.values().filter(|wb| {
                        wb.session_id.is_empty() && wb.window_name == binding.display_name
                    });
                    let first = matches.next();
                    if matches.next().is_none() {
                        first
                    } else {
                        None
                    }
                } else {
                    None
                };
                let stored_window = if let Some(wb) = wb_opt.or(provisional) {
                    let wid = WindowId(wb.window_id.clone());
                    self.tmux_mgr
                        .find_window(&wid)
                        .await
                        .ok()
                        .filter(|info| info.window_id == wid)
                        .map(|_| wid.0)
                } else {
                    None
                };
                let window_by_name = if stored_window.is_none() {
                    self.find_window_by_name(&binding.display_name).await
                } else {
                    None
                };
                let wid_str = match stored_window.or(window_by_name) {
                    Some(wid) => wid,
                    None => {
                        // Try the IM chat_name as fallback — display_name may be stale
                        if let Some(ref cn) = target.chat_name {
                            match self.find_window_by_name(cn).await {
                                Some(wid) => {
                                    tracing::info!(
                                        "[rebind] Found window via chat_name '{}' (display_name '{}' did not match)",
                                        cn,
                                        binding.display_name,
                                    );
                                    wid
                                }
                                None => {
                                    let _ = self
                                        .im_adapter
                                        .send_message(&target, "No active session window found.")
                                        .await;
                                    return Ok(());
                                }
                            }
                        } else {
                            let _ = self
                                .im_adapter
                                .send_message(&target, "No active session window found.")
                                .await;
                            return Ok(());
                        }
                    }
                };
                let window_id_str = wid_str.to_string();

                let window_id = atim_core::message::WindowId(window_id_str.clone());
                let win_info = match self.tmux_mgr.find_window(&window_id).await {
                    Ok(info) => info,
                    Err(e) => {
                        let _ = self
                            .im_adapter
                            .send_message(&target, &format!("Window dead: {e}"))
                            .await;
                        return Ok(());
                    }
                };

                let mut changes: Vec<String> = Vec::new();

                // Load a fresh mutable runtime snapshot for all reads and mutations in this handler.
                // Using a single rt avoids lost-update bugs from multiple load/save pairs.
                let _rt_guard = self.state_mgr.lock_runtime().await;
                let mut rebind_rt = self.state_mgr.load_runtime().await?;

                // Detect running agent (owned Strings to avoid borrow issues during later mutations)
                let detected_agent = self.detect_running_agent(&win_info.current_command);
                let stored_agent_str = rebind_rt
                    .window_bindings
                    .get(&window_id_str)
                    .map(|wb| wb.agent_type.clone())
                    .unwrap_or_default();

                let agent_type: String = if let Some(da) = detected_agent {
                    if stored_agent_str.as_str() != da {
                        changes.push(format!(
                            "agent: {} → {}",
                            if stored_agent_str.is_empty() {
                                "?"
                            } else {
                                &stored_agent_str
                            },
                            da,
                        ));
                    }
                    da.to_string()
                } else {
                    if stored_agent_str.is_empty() {
                        "claude".to_string()
                    } else {
                        stored_agent_str.clone()
                    }
                };

                let agent = self
                    .config
                    .agent_registry
                    .get(&agent_type)
                    .cloned()
                    .unwrap_or_else(|| self.config.agent_registry.default().clone());

                // Session discovery via /status command — most reliable source.
                let mut discovered_sid: Option<String> = if agent.supports_sessions() {
                    // If a shell is running instead of the agent (e.g. Claude
                    // quit or crashed), sending /status would be interpreted as
                    // a file path lookup — skip session discovery.
                    if is_shell_process(&win_info.current_command) {
                        tracing::info!(
                            "[rebind] window {} running shell '{}', skipping /status session discovery",
                            window_id_str,
                            win_info.current_command,
                        );
                        None
                    } else {
                        // Capture current pane content first (for baseline).
                        // strip_ansi is required: capture_pane uses -e (preserve ANSI), so the raw
                        // output contains escape codes that break UUID regex matching.
                        let baseline_raw = self
                            .tmux_mgr
                            .capture_pane(&window_id)
                            .await
                            .ok()
                            .unwrap_or_default();
                        let baseline = strip_ansi(&baseline_raw);

                        // Send /status to the running agent.
                        self.tmux_mgr.send_line(&window_id, "/status").await.ok();
                        tokio::time::sleep(Duration::from_millis(2000)).await;

                        // Accept only a status line newly rendered by this command.
                        let captured_raw = self
                            .tmux_mgr
                            .capture_pane(&window_id)
                            .await
                            .ok()
                            .unwrap_or_default();
                        let captured = strip_ansi(&captured_raw);
                        let sid = session_id_from_status_capture(&baseline, &captured);

                        // Dismiss /status modal — send Escape, verify, retry once
                        self.tmux_mgr.send_key(&window_id, "Escape").await.ok();
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        {
                            let pane = self
                                .tmux_mgr
                                .capture_pane(&window_id)
                                .await
                                .unwrap_or_default();
                            let lower = strip_ansi(&pane).to_lowercase();
                            if lower.contains("session id") || lower.contains("/status") {
                                self.tmux_mgr.send_key(&window_id, "Escape").await.ok();
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                        }

                        sid
                    } // end of `else` (agent is running, proceed with /status)
                } else {
                    None
                };

                // OpenCode's /status carries no session id — its own SQLite
                // store is the source of truth. Fall back to the newest session
                // recorded for this directory when the capture yields nothing.
                if discovered_sid.is_none()
                    && let Ok(cwd) = self.tmux_mgr.pane_cwd(&window_id).await
                {
                    let known = std::collections::HashSet::new();
                    discovered_sid = agent
                        .discover_session(&cwd, &known, std::time::SystemTime::now())
                        .ok()
                        .flatten();
                    if let Some(ref sid) = discovered_sid {
                        tracing::info!(
                            "[rebind] window {} session id from DB: {sid}",
                            window_id_str
                        );
                    }
                }

                if agent.supports_sessions()
                    && agent.name() != "copilot"
                    && discovered_sid.is_none()
                    && binding.session_id.is_empty()
                {
                    let _ = self
                        .im_adapter
                        .send_message(
                            &target,
                            "Session ID is still unconfirmed. No message was forwarded.",
                        )
                        .await;
                    return Ok(());
                }

                // Capture stored_sid before any mutations (owned String)
                let stored_sid = rebind_rt
                    .window_bindings
                    .get(&window_id_str)
                    .map(|wb| wb.session_id.clone())
                    .unwrap_or_default();

                if !rebind_rt.window_bindings.contains_key(&window_id_str) {
                    rebind_rt.window_bindings.insert(
                        window_id_str.clone(),
                        WindowBinding {
                            window_id: window_id_str.clone(),
                            session_id: String::new(),
                            cwd: self.tmux_mgr.pane_cwd(&window_id).await.unwrap_or_default(),
                            agent_type: agent_type.clone(),
                            window_name: win_info.name.clone(),
                        },
                    );
                }

                // Exclusive session check: collect conflict info first (immutable), then mutate.
                if let Some(ref sid) = discovered_sid {
                    let conflicts: Vec<String> = rebind_rt
                        .window_bindings
                        .iter()
                        .filter(|(wid, wb)| wid.as_str() != window_id_str && wb.session_id == *sid)
                        .map(|(wid, _)| wid.clone())
                        .collect();

                    if !conflicts.is_empty() {
                        let chat_name = rebind_rt
                            .chat_bindings
                            .iter()
                            .find(|cb| cb.session_id == *sid)
                            .map(|cb| cb.display_name.clone())
                            .unwrap_or_else(|| "unknown".to_string());
                        let _ = self
                    .im_adapter
                        .send_message(
                        &target,
                        &format!(
                            "⚠️ Session {sid} was bound to {chat_name} (windows {}) — rebinding to this window.",
                            conflicts.join(", "),
                        ),
                    )
                    .await;
                        for conflict_wid in &conflicts {
                            if let Some(old_wb) = rebind_rt.window_bindings.get_mut(conflict_wid) {
                                old_wb.session_id.clear();
                            }
                        }
                        for cb in &mut rebind_rt.chat_bindings {
                            if cb.session_id == *sid
                                && !(cb.user_id == user_id && cb.thread_id == binding.thread_id)
                            {
                                cb.session_id.clear();
                            }
                        }
                    }
                }

                // A queued first message belongs to this chat and must only
                // reach the agent after its session ID has been confirmed.
                let pending_text = if discovered_sid.is_some() && binding.session_id.is_empty() {
                    self.pending_messages
                        .lock()
                        .await
                        .get(&(user_id, binding.thread_id))
                        .cloned()
                } else {
                    None
                };

                // Update window binding
                if let Some(wb) = rebind_rt.window_bindings.get_mut(&window_id_str) {
                    if wb.agent_type != agent_type {
                        wb.agent_type = agent_type.clone();
                    }
                    if let Some(ref sid) = discovered_sid
                        && wb.session_id != *sid
                    {
                        changes.push(format!(
                            "session: {} → {}",
                            if stored_sid.is_empty() {
                                "none"
                            } else {
                                &stored_sid
                            },
                            sid
                        ));
                        wb.session_id = sid.clone();
                    }
                    // Re-bind the current working directory from the live pane.
                    if let Ok(pane_path) = self.tmux_mgr.pane_cwd(&window_id).await
                        && !pane_path.is_empty()
                        && wb.cwd != pane_path
                    {
                        changes.push(format!(
                            "cwd: {} → {}",
                            if wb.cwd.is_empty() { "none" } else { &wb.cwd },
                            pane_path,
                        ));
                        wb.cwd = pane_path;
                    }
                }

                // Sync display_name and window_name when chat_name differs.
                if let Some(ref cn) = target.chat_name
                    && cn != &binding.display_name
                {
                    if let Some(cb) = rebind_rt
                        .chat_bindings
                        .iter_mut()
                        .find(|cb| cb.user_id == user_id && cb.thread_id == binding.thread_id)
                    {
                        changes.push(format!("display_name: {} → {}", cb.display_name, cn,));
                        cb.display_name = cn.clone();
                    }
                    if let Some(wb) = rebind_rt.window_bindings.get_mut(&window_id_str) {
                        wb.window_name = cn.clone();
                    }
                    let _ = self.tmux_mgr.rename_window(&window_id, cn).await;
                }

                // Sync the chat binding's session_id so find_cb() works.
                // Prefer the newly discovered session; fall back to the window binding's current value.
                let sync_sid = discovered_sid.clone().or_else(|| {
                    rebind_rt
                        .window_bindings
                        .get(&window_id_str)
                        .filter(|wb| !wb.session_id.is_empty())
                        .map(|wb| wb.session_id.clone())
                });
                if let Some(ref sid) = sync_sid
                    && let Some(cb) = rebind_rt
                        .chat_bindings
                        .iter_mut()
                        .find(|cb| cb.user_id == user_id && cb.thread_id == binding.thread_id)
                    && cb.session_id != *sid
                {
                    cb.session_id = sid.clone();
                }

                // Single save — all mutations above are on the same rebind_rt snapshot.
                self.state_mgr
                    .save_runtime_locked(_rt_guard, &rebind_rt)
                    .await?;

                // Sync session_map
                if let Some(ref sid) = discovered_sid {
                    if let Ok(mut map) = self.state_mgr.load_session_map().await
                        && map.get(&window_id_str).map(|s| s.as_str()) != Some(sid)
                    {
                        map.insert(window_id_str.clone(), sid.clone());
                        if let Err(e) = self.state_mgr.save_session_map(&map).await {
                            tracing::warn!("[rebind] Failed to save session_map: {e}");
                        }
                    }
                    // Keep an existing offset: rebind must not replay the
                    // session's earlier output into the newly bound chat.
                    //
                    // Also register the session in byte_offsets even without a
                    // JSONL file (OpenCode keeps sessions in its own SQLite
                    // store): the DB poller filters its query by these keys, so
                    // a session missing here is one whose output is never
                    // delivered.
                    if !self.byte_offsets.lock().await.contains_key(sid) {
                        self.byte_offsets.lock().await.insert(sid.clone(), 0);
                        // Persist it too: the monitor rebuilds byte_offsets from
                        // monitor_offsets on restart, and a session only in
                        // memory disappears from the DB poller's filter — its
                        // replies then stop being delivered after a restart.
                        self.state_mgr.upsert_offset(sid, 0).await?;
                    }
                    if let Some(path) = resolve_jsonl(sid).await
                        && let Ok(meta) = tokio::fs::metadata(path).await
                    {
                        let offset = meta.len();
                        self.byte_offsets.lock().await.insert(sid.clone(), offset);
                        self.state_mgr.upsert_offset(sid, offset).await?;
                    }
                }

                if changes.is_empty() {
                    let sid_info = if stored_sid.is_empty() {
                        "no session".to_string()
                    } else {
                        stored_sid.to_string()
                    };
                    let _ = self
                        .im_adapter
                        .send_message(
                            &target,
                            &format!(
                                "✅ Binding is current: agent={agent_type} session={sid_info}"
                            ),
                        )
                        .await;
                } else {
                    let _ = self
                        .im_adapter
                        .send_message(&target, &format!("🔄 Rebound: {}", changes.join(", ")))
                        .await;
                }
                if let Some(text) = pending_text {
                    let is_copilot = agent.name() == "copilot";
                    self.send_text_to_agent(&window_id, &text, is_copilot)
                        .await?;
                    self.pending_messages
                        .lock()
                        .await
                        .remove(&(user_id, binding.thread_id));
                }
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session.")
                    .await;
            }
            return Ok(());
        }

        // Handle /check — health check report card
        if text.trim() == "/check" {
            if let Some((binding, wb_opt)) = find_cb() {
                let mut items: Vec<CheckItem> = Vec::new();
                let wid_str = wb_opt
                    .map(|w| &w.window_id)
                    .map(|s| s.as_str())
                    .unwrap_or("");
                let window_id = WindowId(wid_str.to_string());

                // 1. Tmux window check
                let window_alive = self.tmux_mgr.find_window(&window_id).await;
                match &window_alive {
                    Ok(info) => items.push(CheckItem {
                        label: "Tmux Window".into(),
                        status: CheckStatus::Ok,
                        detail: format!("{} — `{}`", info.name, info.current_command),
                    }),
                    Err(e) => items.push(CheckItem {
                        label: "Tmux Window".into(),
                        status: CheckStatus::Fail,
                        detail: format!("{}: {e}", wid_str),
                    }),
                }

                // 2. Chat binding
                let chat_name = target.chat_name.as_deref().unwrap_or(&binding.display_name);
                items.push(CheckItem {
                    label: "Chat Binding".into(),
                    status: CheckStatus::Info,
                    detail: format!(
                        "chat={} display={} window={}",
                        chat_name, binding.display_name, wid_str,
                    ),
                });

                // 3. Session & agent
                let (agent_type, sid) = match wb_opt {
                    Some(wb) => (wb.agent_type.as_str(), wb.session_id.as_str()),
                    None => ("?", ""),
                };

                items.push(CheckItem {
                    label: "Agent".into(),
                    status: if agent_type != "?" {
                        CheckStatus::Ok
                    } else {
                        CheckStatus::Warn
                    },
                    detail: format!("{} session={}", agent_type, sid),
                });

                // 4. Session file status
                if !sid.is_empty() {
                    let jsonl_path = resolve_jsonl(sid).await;
                    match jsonl_path {
                        Some(path) if path.exists() => {
                            let meta = match std::fs::metadata(&path) {
                                Ok(m) => m,
                                Err(_) => {
                                    items.push(CheckItem {
                                        label: "Session File".into(),
                                        status: CheckStatus::Fail,
                                        detail: "cannot read metadata".into(),
                                    });
                                    return Ok(());
                                }
                            };
                            let file_size = meta.len();
                            let mtime = meta.modified().ok();
                            let offset = { self.byte_offsets.lock().await.get(sid).copied() };

                            let offset_str = offset
                                .map(|o| format!("{:.1}KB", o as f64 / 1024.0))
                                .unwrap_or_else(|| "none".into());
                            let behind = offset
                                .map(|o| {
                                    if file_size > o {
                                        format!(" ({}KB behind)", (file_size - o) as f64 / 1024.0)
                                    } else {
                                        String::new()
                                    }
                                })
                                .unwrap_or_default();

                            let time_str = mtime
                                .and_then(|t| {
                                    std::time::SystemTime::now()
                                        .duration_since(t)
                                        .ok()
                                        .map(|d| {
                                            let mins = d.as_secs() / 60;
                                            if mins < 1 {
                                                "just now".into()
                                            } else {
                                                format!("{mins}min ago")
                                            }
                                        })
                                })
                                .unwrap_or_else(|| "unknown".into());

                            items.push(CheckItem {
                                label: "Session File".into(),
                                status: CheckStatus::Ok,
                                detail: format!(
                                    "{} ({:.1}KB) offset={}{} last_activity={}",
                                    path.file_name()
                                        .map(|n| n.to_string_lossy())
                                        .unwrap_or_default(),
                                    file_size as f64 / 1024.0,
                                    offset_str,
                                    behind,
                                    time_str,
                                ),
                            });
                        }
                        _ => {
                            items.push(CheckItem {
                                label: "Session File".into(),
                                status: CheckStatus::Warn,
                                detail: "not found".into(),
                            });
                        }
                    }
                } else {
                    items.push(CheckItem {
                        label: "Session".into(),
                        status: CheckStatus::Warn,
                        detail: "no session bound".into(),
                    });
                }

                let _ = self
                    .im_adapter
                    .send_check_card(&target, "🔍 系统巡检", &items)
                    .await;
            } else {
                let _ = self
                    .im_adapter
                    .send_message(&target, "No active session.")
                    .await;
            }
            return Ok(());
        }

        // Check for ! command capture
        if let Some(cmd) = text.strip_prefix('!') {
            let cmd = cmd.trim();
            if !cmd.is_empty() && cmd != "ss" {
                if let Some((_binding, wb)) = find_cb() {
                    let wid_str = wb.map(|w| &w.window_id).map(|s| s.as_str()).unwrap_or("");
                    if wid_str.is_empty() {
                        let _ = self
                            .im_adapter
                            .send_message(&target, "No active session.")
                            .await;
                        return Ok(());
                    }
                    let window_id = atim_core::message::WindowId(wid_str.to_string());
                    if !self.tmux_mgr.window_exists(&window_id).await {
                        let _ = self
                            .im_adapter
                            .send_message(&target, "Window no longer exists.")
                            .await;
                        return Ok(());
                    }
                    let _ = self.im_adapter.send_chat_action(&target).await;

                    // Send the command (without ! prefix)
                    self.tmux_mgr.send_line(&window_id, cmd).await?;

                    // Spawn background capture loop
                    let tmux = self.tmux_mgr.clone();
                    let im = self.im_adapter.clone();
                    let wid = wid_str.to_string();
                    let tgt = target.clone();

                    tokio::spawn(async move {
                        if let Err(e) = run_capture_loop(tmux, im, wid, tgt).await {
                            tracing::error!("! command capture failed: {e}");
                        }
                    });
                } else {
                    let _ = self
                        .im_adapter
                        .send_message(&target, "No active session.")
                        .await;
                }
            }
            return Ok(());
        }

        // An active picker of any kind (directory browser, session picker,
        // window picker) owns plain text: use it for `z`/path navigation.
        // Falling through to the no-binding flow would overwrite the pending
        // chat message with the navigation text.
        //
        // The picker is scoped to the conversation it was opened in: a
        // pending new-session picker must not intercept messages the user
        // sends to the sessions bound to their other chats.
        let picker_key = browser_key(user_id, &target, thread_id_val);
        if let Some(browser_state) = self.browser.get_state(picker_key).await
            && !text.trim().is_empty()
        {
            let trimmed = text.trim();
            match zoxide_query(trimmed).await {
                Ok(Some(matched_path)) if matched_path.is_dir() => {
                    self.browser.navigate_to(picker_key, &matched_path).await;
                    let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
                    let _ = self
                        .send_browser_keyboard(&target, user_id, thread_id, None)
                        .await;
                    return Ok(());
                }
                Ok(Some(path)) => {
                    // zoxide matched but path isn't a directory
                    let _ = self
                        .im_adapter
                        .send_message(
                            &target,
                            &format!(
                                "zoxide matched '{}' but it is not a directory.",
                                path.display()
                            ),
                        )
                        .await;
                    return Ok(());
                }
                Ok(None) => {
                    // Try resolving as a filesystem path
                    let path = Path::new(trimmed);
                    if path.is_absolute() && path.is_dir() {
                        self.browser.navigate_to(picker_key, path).await;
                        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
                        let _ = self
                            .send_browser_keyboard(&target, user_id, thread_id, None)
                            .await;
                    } else if browser_state.mode == crate::browser::BrowserMode::Browsing {
                        let _ = self
                            .im_adapter
                            .send_message(
                                &target,
                                &format!(
                                    "No zoxide match for '{}'. Use the directory buttons to navigate, or try a different name.",
                                    trimmed,
                                ),
                            )
                            .await;
                    } else {
                        let _ = self
                            .im_adapter
                            .send_message(
                                &target,
                                &format!(
                                    "Use the card buttons to pick a session, or type a directory path to navigate (got '{}').",
                                    trimmed,
                                ),
                            )
                            .await;
                    }
                    return Ok(());
                }
                Err(e) => {
                    tracing::warn!("zoxide query failed: {e}");
                    let _ = self
                        .im_adapter
                        .send_message(
                            &target,
                            &format!(
                                "zoxide lookup failed: {e}. Use the directory buttons to navigate instead."
                            ),
                        )
                        .await;
                    return Ok(());
                }
            }
        }

        // Find binding for this user+thread
        if let Some((binding, wb_opt)) = find_cb() {
            // A pending OpenCode question takes precedence: this text is the
            // answer, not a new prompt for the TUI.
            if !binding.session_id.is_empty()
                && wb_opt.is_some_and(|wb| wb.agent_type == "opencode")
            {
                let permissions = opencode_forms::list_permissions().await;
                if let Some(request) = permissions
                    .iter()
                    .find(|p| p.session_id == binding.session_id)
                {
                    let Some(decision) = opencode_forms::permission_decision(text) else {
                        let _ = self
                            .im_adapter
                            .send_message(
                                &target,
                                "当前有权限请求待确认，请回复：1 允许一次 / 2 始终允许 / 3 拒绝",
                            )
                            .await;
                        return Ok(());
                    };
                    let label = match decision {
                        "once" => "允许一次",
                        "always" => "始终允许",
                        _ => "拒绝",
                    };
                    match opencode_forms::reply_permission(
                        &binding.session_id,
                        &request.id,
                        decision,
                    )
                    .await
                    {
                        Ok(()) => {
                            let _ = self
                                .im_adapter
                                .send_message(&target, &format!("✅ 权限已处理：{label}"))
                                .await;
                        }
                        Err(e) => {
                            let _ = self
                                .im_adapter
                                .send_message(&target, &format!("❌ 权限处理失败：{e}"))
                                .await;
                        }
                    }
                    return Ok(());
                }

                let forms = opencode_forms::list_forms(&binding.session_id).await;
                if let Some(form) = forms
                    .into_iter()
                    .find(|f| f.is_question() && f.fields.len() == 1)
                {
                    let field = &form.fields[0];
                    let value = opencode_forms::answer_value(field, text);
                    match opencode_forms::reply_form(
                        &binding.session_id,
                        &form.id,
                        &field.key,
                        &value,
                    )
                    .await
                    {
                        Ok(()) => {
                            let _ = self
                                .im_adapter
                                .send_message(&target, &format!("✅ 已提交：{value}"))
                                .await;
                        }
                        Err(e) => {
                            let _ = self
                                .im_adapter
                                .send_message(&target, &format!("❌ 提交答案失败：{e}"))
                                .await;
                        }
                    }
                    return Ok(());
                }
            }

            let mut unconfirmed_windows = rt
                .window_bindings
                .values()
                .filter(|wb| wb.session_id.is_empty() && wb.window_name == binding.display_name);
            let first = unconfirmed_windows.next();
            let is_copilot_bootstrap = unconfirmed_windows.next().is_none()
                && first.is_some_and(|wb| wb.agent_type == "copilot");
            if binding.session_id.is_empty() && !is_copilot_bootstrap {
                self.pending_messages
                    .lock()
                    .await
                    .entry((user_id, binding.thread_id))
                    .or_insert_with(|| text.to_string());
                let _ = self
                    .im_adapter
                    .send_message(
                        &target,
                        "Session ID is unconfirmed. Send `/rebind` to forward the pending message. Send any further messages again after rebinding.",
                    )
                    .await;
                return Ok(());
            }
            let mut window_id_str = wb_opt
                .map(|w| &w.window_id)
                .map(|s| s.as_str())
                .unwrap_or("")
                .to_string();

            // Never trust a stored window_id blindly — always resolve by
            // binding display_name (tmux window name).  This handles:
            // - tmux renumbering on restart (stale @id)
            // - window repurposed (exists but has a different name)
            // - no window_binding found (window_id_str is empty)
            // Clear any stale browser state — user is chatting with a bound agent.
            self.browser.end_session(picker_key).await;
            if let Some(real_wid) = self.find_window_by_name(&binding.display_name).await {
                tracing::info!(
                    "[handle_text_message] Resolved binding '{}' to live window {} (was {})",
                    binding.display_name,
                    real_wid,
                    if window_id_str.is_empty() {
                        "(none)"
                    } else {
                        &window_id_str
                    },
                );
                // Update V2 runtime so future lookups work without retrying name search
                if !binding.session_id.is_empty() {
                    let _rt_guard = self.state_mgr.lock_runtime().await;
                    let mut rt = self.state_mgr.load_runtime().await?;
                    // Remove stale window_binding if we had one
                    if !window_id_str.is_empty() {
                        rt.window_bindings.remove(&window_id_str);
                    }
                    // Insert or update window_binding for the live window.
                    // When there's no existing WindowBinding (e.g. after restart),
                    // resolve agent_type from the session info map.
                    let agent_type = wb_opt
                        .map(|w| w.agent_type.clone())
                        .or_else(|| {
                            rt.sessions
                                .get(&binding.session_id)
                                .map(|s| s.agent_type.clone())
                        })
                        .unwrap_or_default();
                    rt.window_bindings.insert(
                        real_wid.clone(),
                        WindowBinding {
                            window_id: real_wid.clone(),
                            session_id: binding.session_id.clone(),
                            cwd: wb_opt.map(|w| w.cwd.clone()).unwrap_or_default(),
                            agent_type,
                            window_name: binding.display_name.clone(),
                        },
                    );
                    self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;
                }
                window_id_str = real_wid;
            }

            let agent_type_str = wb_opt
                .map(|wb| {
                    format!(
                        "agent_type={} session_id={}",
                        wb.agent_type,
                        if wb.session_id.is_empty() {
                            "none"
                        } else {
                            &wb.session_id
                        }
                    )
                })
                .unwrap_or_else(|| "no_window_state".into());
            tracing::debug!(
                "[handle_text_message] user={user_id} group_chat_id={} chat_name={:?} window={} display_name={} {} text={text:?}",
                binding.group_chat_id.unwrap_or(binding.chat_id),
                target.chat_name,
                window_id_str,
                binding.display_name,
                agent_type_str,
            );
            // Forward to existing window
            let window_id = atim_core::message::WindowId(window_id_str.to_string());

            // Verify window is alive and agent is actually running
            match self.tmux_mgr.find_window(&window_id).await {
                Err(atim_core::error::Error::Tmux(ref msg))
                    if msg.contains("I/O error")
                        || msg.contains("Input/output")
                        || msg.contains("os error 5") =>
                {
                    // I/O error (e.g. /mnt/home unavailable) — don't show recovery,
                    // just report the error. The window is likely still alive.
                    tracing::warn!(
                        "[handle_text_message] Window {} I/O error: {msg}",
                        window_id_str,
                    );
                    let _ = self
                        .im_adapter
                        .send_message(
                            &target,
                            &format!(
                                "⚠️ 临时无法访问会话窗口（I/O error）。请稍后重试。\n{}",
                                msg
                            ),
                        )
                        .await;
                    return Ok(());
                }
                Err(e) => {
                    // Window died — prompt user to recover or create new session
                    tracing::warn!(
                        "[handle_text_message] Window {} died ({e}), prompting user {}",
                        window_id_str,
                        user_id
                    );
                    let tid = binding.thread_id;
                    let key = (user_id, tid);
                    {
                        let mut pending = self.pending_messages.lock().await;
                        pending.insert(key, text.to_string());
                    }
                    if let Some(ref mid) = message_id {
                        let sid = if binding.session_id.is_empty() {
                            wb_opt.map(|wb| wb.session_id.as_str()).unwrap_or("")
                        } else {
                            binding.session_id.as_str()
                        };
                        self.hold_reaction(sid, &target, mid).await;
                    }
                    let mut ctx_lock = self.callback_contexts.lock().await;
                    let recover_token = Self::make_callback_token(&mut ctx_lock, user_id, tid);
                    let cancel_token = Self::make_callback_token(&mut ctx_lock, user_id, tid);
                    drop(ctx_lock);
                    let card = lifecycle_prompt_card(
                        "Session no longer available. What would you like to do?".into(),
                        "🔄 Recover Session",
                        format!("cb:{recover_token}:recover"),
                        "🆕 New Session",
                        format!("cb:{recover_token}:new"),
                        format!("cb:{cancel_token}:lifecycle_cancel"),
                    );
                    let _ = self.im_adapter.send_card(&target, &card).await;
                    return Ok(());
                }
                Ok(info) if info.name != binding.display_name => {
                    // tmux renumbered or window repurposed — treat as dead window
                    tracing::warn!(
                        "[handle_text_message] Window {} name mismatch: expected='{}' actual='{}' (tmux renumbering?), prompting user {}",
                        window_id_str,
                        binding.display_name,
                        info.name,
                        user_id
                    );
                    let tid = binding.thread_id;
                    let key = (user_id, tid);
                    {
                        let mut pending = self.pending_messages.lock().await;
                        pending.insert(key, text.to_string());
                    }
                    if let Some(ref mid) = message_id {
                        let sid = if binding.session_id.is_empty() {
                            wb_opt.map(|wb| wb.session_id.as_str()).unwrap_or("")
                        } else {
                            binding.session_id.as_str()
                        };
                        self.hold_reaction(sid, &target, mid).await;
                    }
                    let mut ctx_lock = self.callback_contexts.lock().await;
                    let recover_token = Self::make_callback_token(&mut ctx_lock, user_id, tid);
                    let cancel_token = Self::make_callback_token(&mut ctx_lock, user_id, tid);
                    drop(ctx_lock);
                    let card = lifecycle_prompt_card(
                        "Session no longer available. What would you like to do?".into(),
                        "🔄 Recover Session",
                        format!("cb:{recover_token}:recover"),
                        "🆕 New Session",
                        format!("cb:{recover_token}:new"),
                        format!("cb:{cancel_token}:lifecycle_cancel"),
                    );
                    let _ = self.im_adapter.send_card(&target, &card).await;
                    return Ok(());
                }
                Ok(info) if is_shell_process(&info.current_command) => {
                    tracing::info!(
                        "[handle_text_message] window={} shell process '{}'",
                        window_id_str,
                        info.current_command,
                    );
                    // Re-launch the agent if it exited to shell, then send the text.
                    let agent_type_name =
                        wb_opt.map(|wb| wb.agent_type.as_str()).unwrap_or("claude");
                    let agent = self
                        .config
                        .agent_registry
                        .get(agent_type_name)
                        .cloned()
                        .unwrap_or_else(|| self.config.agent_registry.default().clone());
                    tracing::info!(
                        "[handle_text_message] re-launching {} for window {}",
                        agent.name(),
                        window_id_str,
                    );
                    let launch_cmd = agent_launch_cmd(&agent);
                    self.tmux_mgr.send_line(&window_id, &launch_cmd).await?;
                    // Poll until agent starts (up to 5s)
                    let mut started = false;
                    for _ in 0..10 {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        if let Ok(info2) = self.tmux_mgr.find_window(&window_id).await
                            && !is_shell_process(&info2.current_command)
                        {
                            started = true;
                            break;
                        }
                    }
                    if !started {
                        tracing::warn!(
                            "[handle_text_message] {} did not start within 5s for window {}, \
                             sending text anyway",
                            agent.name(),
                            window_id_str,
                        );
                    }
                    // Extra delay for TUI agents (Copilot/Codex) so bubbletea can set up
                    if !agent.supports_sessions() {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                    }
                    // For session-based agents (Claude Code), wait for the SessionStart hook
                    // to register the new session_id, then sync via V2 runtime.
                    if agent.supports_sessions() {
                        for _ in 0..10 {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            if let Ok(map) = self.state_mgr.load_session_map().await
                                && map.get(&window_id_str).map(|s| s.as_str())
                                    != wb_opt.map(|wb| wb.session_id.as_str())
                            {
                                if let Some(sid) = map.get(&window_id_str) {
                                    let _rt_guard = self.state_mgr.lock_runtime().await;
                                    let mut rt = self.state_mgr.load_runtime().await?;
                                    if let Some(wb) = rt.window_bindings.get_mut(&window_id_str) {
                                        wb.session_id = sid.clone();
                                        tracing::info!(
                                            "[handle_text_message] updated session_id for window {} after re-launch",
                                            window_id_str,
                                        );
                                    }
                                    self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;
                                }
                                break;
                            }
                        }
                    }
                    // The re-launched agent may be on the workspace trust
                    // dialog; forwarding the text now would answer it.
                    if !self.confirm_agent_launch(&window_id).await {
                        let pane = self
                            .tmux_mgr
                            .capture_pane(&window_id)
                            .await
                            .unwrap_or_default();
                        let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane);
                        let err_msg = format!(
                            "❌ Agent exited after trust dialog:\n```\n{}```",
                            clean.trim()
                        );
                        let _ = self.im_adapter.send_message(&target, &err_msg).await;
                        return Ok(());
                    }
                    let is_copilot = wb_opt.map(|wb| wb.agent_type == "copilot").unwrap_or(false);
                    self.send_text_to_agent(&window_id, text, is_copilot)
                        .await?;
                    if let Some(ref mid) = message_id {
                        let sid = if binding.session_id.is_empty() {
                            wb_opt.map(|wb| wb.session_id.as_str()).unwrap_or("")
                        } else {
                            binding.session_id.as_str()
                        };
                        // Keep the receipt reaction until the answer arrives.
                        self.hold_reaction(sid, &target, mid).await;
                    }
                    let sc_chat_id = binding.group_chat_id.unwrap_or(binding.chat_id);
                    self.status_consumed
                        .lock()
                        .await
                        .remove(&(sc_chat_id, binding.thread_id));
                    return Ok(());
                }
                Ok(info) => {
                    // Agent is running — check for mismatches before forwarding
                    tracing::info!(
                        "[handle_text_message] window={} process='{}' sending text len={}",
                        window_id_str,
                        info.current_command,
                        text.len(),
                    );

                    // 3.2 Chat name mismatch — IM chat_name differs from binding display_name
                    let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
                    if let Some(ref chat_name) = target.chat_name
                        && chat_name != &binding.display_name
                    {
                        tracing::info!(
                            "[handle_text_message] Chat name mismatch: display_name='{}' chat_name='{}', prompting user {}",
                            binding.display_name,
                            chat_name,
                            user_id,
                        );
                        let key = (user_id, thread_id);
                        {
                            let mut pending = self.pending_messages.lock().await;
                            pending.insert(key, text.to_string());
                        }
                        // Store the new name so the rename callback can use it
                        self.pending_rename_names
                            .lock()
                            .await
                            .insert(key, chat_name.clone());
                        let mut ctx_lock = self.callback_contexts.lock().await;
                        let rename_token =
                            Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                        let cancel_token =
                            Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                        drop(ctx_lock);
                        let card = lifecycle_prompt_card(
                            format!(
                                "Chat name has changed from '{}' to '{}'. What would you like to do?",
                                binding.display_name, chat_name,
                            ),
                            "📝 Rename",
                            format!("cb:{rename_token}:rename"),
                            "🆕 New Session",
                            format!("cb:{rename_token}:new"),
                            format!("cb:{cancel_token}:lifecycle_cancel"),
                        );
                        let _ = self.im_adapter.send_card(&target, &card).await;
                        return Ok(());
                    }

                    // 3.3 Agent type mismatch — running process differs from stored agent_type
                    let stored_agent_type = wb_opt.map(|wb| wb.agent_type.as_str());
                    if let Some(running_agent) = self.detect_running_agent(&info.current_command)
                        && let Some(stored_type) = stored_agent_type
                        && running_agent != stored_type
                    {
                        if stored_type.is_empty() {
                            // Empty agent_type means the window_binding was created
                            // by a previous bug or missing session data. Fix it silently
                            // instead of prompting the user.
                            tracing::info!(
                                "[handle_text_message] Fixing empty agent_type → '{running_agent}' for window {}",
                                window_id_str,
                            );
                            let _rt_guard = self.state_mgr.lock_runtime().await;
                            if let Ok(mut rt) = self.state_mgr.load_runtime().await
                                && let Some(wb) = rt.window_bindings.get_mut(&window_id_str)
                            {
                                wb.agent_type = running_agent.to_string();
                                if let Err(e) =
                                    self.state_mgr.save_runtime_locked(_rt_guard, &rt).await
                                {
                                    tracing::warn!(
                                        "[handle_text_message] Failed to save runtime after agent_type fix: {e}"
                                    );
                                }
                            }
                        } else {
                            tracing::info!(
                                "[handle_text_message] Agent type mismatch: stored='{stored_type}' running='{running_agent}', prompting user {}",
                                user_id,
                            );
                            let key = (user_id, thread_id);
                            {
                                let mut pending = self.pending_messages.lock().await;
                                pending.insert(key, text.to_string());
                            }
                            let mut ctx_lock = self.callback_contexts.lock().await;
                            let rebind_token =
                                Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                            let cancel_token =
                                Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                            drop(ctx_lock);
                            let card = lifecycle_prompt_card(
                                format!(
                                    "Agent type has changed from '{}' to '{}'. What would you like to do?",
                                    stored_type, running_agent,
                                ),
                                "🔄 Update Binding",
                                format!("cb:{rebind_token}:rebind"),
                                "🆕 New Session",
                                format!("cb:{rebind_token}:new"),
                                format!("cb:{cancel_token}:lifecycle_cancel"),
                            );
                            let _ = self.im_adapter.send_card(&target, &card).await;
                            return Ok(());
                        }
                    }

                    // Try to resolve empty session_id (e.g. copilot sessions)
                    if wb_opt.map(|wb| wb.agent_type.as_str()) == Some("copilot")
                        && wb_opt.map(|wb| wb.session_id.is_empty()).unwrap_or(false)
                        && let Some(agent) = self.config.agent_registry.get("copilot")
                        && let Ok(Some(sid)) = agent.discover_session_by_pid(&window_id.0)
                    {
                        let _rt_guard = self.state_mgr.lock_runtime().await;
                        let mut rt = self.state_mgr.load_runtime().await?;
                        if let Some(wb) = rt.window_bindings.get_mut(&window_id_str) {
                            wb.session_id = sid.clone();
                            tracing::info!(
                                "[handle_text_message] Resolved copilot session_id={sid} for window {}",
                                window_id_str,
                            );
                        }
                        self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;
                    }

                    let is_copilot = wb_opt.map(|wb| wb.agent_type == "copilot").unwrap_or(false);
                    let result = self.send_text_to_agent(&window_id, text, is_copilot).await;
                    match &result {
                        Ok(()) => {
                            tracing::info!(
                                "[handle_text_message] window={} send_line OK",
                                window_id_str,
                            );
                            if let Some(ref mid) = message_id {
                                let sid = if binding.session_id.is_empty() {
                                    wb_opt.map(|wb| wb.session_id.as_str()).unwrap_or("")
                                } else {
                                    binding.session_id.as_str()
                                };
                                // Keep the receipt reaction until the answer arrives.
                                self.hold_reaction(sid, &target, mid).await;
                            }
                        }
                        Err(e) => {
                            tracing::error!(
                                "[handle_text_message] window={} send_line failed: {e}",
                                window_id_str,
                            );
                            let _ = self
                                .im_adapter
                                .send_message(&target, &format!("❌ 发送失败: {e}"))
                                .await;
                        }
                    }
                    result?;
                    let sc_chat_id = binding.group_chat_id.unwrap_or(binding.chat_id);
                    self.status_consumed
                        .lock()
                        .await
                        .remove(&(sc_chat_id, binding.thread_id));
                    return Ok(());
                }
            }
        } else {
            tracing::debug!(
                "[Feishu] No binding for user {user_id}, showing picker (is_mention={is_mention}, is_group={is_group})"
            );

            // Send welcome message on first interaction in this chat
            {
                let mut sent = self.welcome_sent.lock().await;
                if sent.insert(target.chat_id.0) {
                    let welcome = concat!(
                        "👋 Thanks for adding me!\n\n",
                        "I'm **atim** — a bridge between IM and Claude Code agents.\n",
                        "Send `/atim help` to see available commands."
                    );
                    let _ = self.im_adapter.send_message(&target, welcome).await;
                }
            }

            // No binding — save pending text + chat name, then show agent picker
            let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
            let key = (user_id, thread_id);
            {
                let mut pending = self.pending_messages.lock().await;
                pending.insert(key, text.to_string());
            }
            // Preserve the chat/group name so the window gets a meaningful
            // name (e.g. "Copilot Chat") instead of the generic "atim-{user_id}".
            if let Some(ref cn) = target.chat_name {
                self.pending_chat_names.lock().await.insert(key, cn.clone());
            }

            // Check if a default agent is configured for this chat
            // Priority: per-chat setting > config.toml [agent] default_agent
            let default_agent = self
                .state_mgr
                .load_chat_setting(user_id, thread_id, "default_agent")
                .await
                .unwrap_or(None)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let cfg = self.config.default_agent.clone();
                    if cfg.is_empty() { None } else { Some(cfg) }
                });
            if let Some(agent_name) = default_agent
                && !agent_name.is_empty()
                && self.config.agent_registry.get(&agent_name).is_some()
            {
                tracing::info!(
                    "[handle_text_message] Using default agent '{agent_name}' for user {user_id}"
                );
                self.pending_agents.lock().await.insert(key, agent_name);
                self.show_setup_flow(&target, user_id, thread_id).await?;
                return Ok(());
            }

            self.send_agent_picker(&target, user_id, thread_id).await?;
        }

        Ok(())
    }

    /// Send a welcome message when the bot is added to a group chat.
    async fn handle_bot_added(&self, target: &MessageTarget) -> Result<()> {
        let mut sent = self.welcome_sent.lock().await;
        if sent.insert(target.chat_id.0) {
            let welcome = concat!(
                "👋 Thanks for adding me!\n\n",
                "I'm **atim** — a bridge between IM and Claude Code agents.\n",
                "Send `/atim help` to see available commands."
            );
            let _ = self.im_adapter.send_message(target, welcome).await;
        }
        Ok(())
    }

    /// Show the directory browser inline keyboard for session creation.
    async fn show_directory_browser(
        &self,
        target: &MessageTarget,
        user_id: i64,
        thread_id: i64,
    ) -> Result<()> {
        let start_path = self.config.start_path();

        self.browser
            .start_browsing(browser_key(user_id, target, thread_id), &start_path)
            .await;
        let _ = self
            .send_browser_keyboard(target, user_id, thread_id, None)
            .await;
        Ok(())
    }

    /// Show the agent picker card: one list row per agent, then Cancel.
    async fn send_agent_picker(
        &self,
        target: &MessageTarget,
        user_id: i64,
        thread_id: i64,
    ) -> Result<()> {
        let mut ctx_lock = self.callback_contexts.lock().await;
        let mut card = Card::builder()
            .header("🔀 Choose Agent", "blue")
            .markdown("请选择要使用的 agent：");

        for agent in self.config.agent_registry.iter() {
            let token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
            card = card.list_item(
                format!("🚀 {}", agent.name()),
                "✅ 选择",
                ButtonVariant::Primary,
                format!("cb:{token}:agent:{}", agent.name()),
            );
        }

        let cancel_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
        card = card.actions(vec![CardButton::danger(
            "❌ Cancel",
            format!("cb:{cancel_token}:cancel"),
        )]);

        drop(ctx_lock);

        let _ = self.im_adapter.send_card(target, &card.build()).await;
        Ok(())
    }

    /// After agent selection, show window picker or directory browser.
    async fn show_setup_flow(
        &self,
        target: &MessageTarget,
        user_id: i64,
        thread_id: i64,
    ) -> Result<()> {
        let rt = self.state_mgr.load_runtime().await?;
        let unbound = self.unbound_windows(&rt).await;
        if !unbound.is_empty() {
            self.show_window_picker(target, user_id, &unbound, thread_id)
                .await?;
        } else {
            // topic_name is NOT consumed here — the browser action handler
            // or callback handler will consume it when creating the binding.
            self.show_directory_browser(target, user_id, thread_id)
                .await?;
        }
        Ok(())
    }

    /// Compute unbound tmux windows (exist in tmux but not in any binding).
    async fn unbound_windows(&self, rt: &RuntimeState) -> Vec<browser::WindowEntry> {
        let bound_ids: HashSet<String> = rt
            .window_bindings
            .values()
            .map(|b| b.window_id.clone())
            .collect();

        match self.tmux_mgr.list_windows().await {
            Ok(windows) => windows
                .into_iter()
                .filter(|w| !bound_ids.contains(&w.window_id.0))
                .map(|w| {
                    let agent_type = rt
                        .window_bindings
                        .get(&w.window_id.0)
                        .map(|wb| wb.agent_type.as_str())
                        .unwrap_or("");
                    browser::WindowEntry {
                        window_id: w.window_id.0,
                        name: w.name,
                        current_command: w.current_command,
                        agent_type: agent_type.to_string(),
                    }
                })
                .collect(),
            Err(_) => vec![],
        }
    }

    /// Show the window picker inline keyboard.
    async fn show_window_picker(
        &self,
        target: &MessageTarget,
        user_id: i64,
        unbound: &[browser::WindowEntry],
        thread_id: i64,
    ) -> Result<()> {
        let start_path = self.config.start_path();
        let bkey = browser_key(user_id, target, thread_id);

        self.browser.start_browsing(bkey, &start_path).await;
        self.browser
            .show_window_picker(bkey, unbound.to_vec())
            .await;
        let _ = self
            .send_browser_keyboard(target, user_id, thread_id, None)
            .await;
        Ok(())
    }

    /// Send an AskUserQuestion as Feishu interactive card(s) with clickable option buttons.
    ///
    /// For single-question prompts, sends one card immediately.
    /// For multi-question prompts, sends the first card and stores the rest
    /// in `pending_ask_questions` for sequential delivery.
    async fn send_ask_user_card(
        &self,
        target: &MessageTarget,
        user_id: i64,
        raw_input: &str,
        fallback_text: &str,
    ) -> Result<MessageId> {
        let parsed: serde_json::Value = serde_json::from_str(raw_input)
            .map_err(|e| atim_core::error::Error::Config(format!("AskUserQuestion JSON: {e}")))?;

        let questions = match parsed["questions"].as_array() {
            Some(qs) if !qs.is_empty() => qs.clone(),
            _ => {
                return self.im_adapter.send_message(target, fallback_text).await;
            }
        };

        if questions.len() <= 1 {
            // Single question: send it and remember the question so a click
            // can update this very card in place.
            let q = questions[0].clone();
            let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
            let key = (user_id, thread_id);
            self.pending_ask_questions.lock().await.remove(&key);
            let card = Self::build_question_card(&q, 0, 1);
            let mid = self.im_adapter.send_card(target, &card).await?;
            self.pending_single_questions.lock().await.insert(key, q);
            return Ok(mid);
        }

        // Multi-question: send first, store the rest
        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
        let key = (user_id, thread_id);
        self.pending_single_questions.lock().await.remove(&key);

        let total = questions.len();
        let first_card = Self::build_question_card(&questions[0], 0, total);
        let mid = self.im_adapter.send_card(target, &first_card).await?;

        self.pending_ask_questions.lock().await.insert(
            key,
            PendingAskQuestions {
                current: questions[0].clone(),
                questions: questions[1..].to_vec(),
                answers: vec![],
                total,
                target: target.clone(),
            },
        );

        Ok(mid)
    }

    fn build_question_card(q: &serde_json::Value, qi: usize, total: usize) -> Card {
        let question = q["question"].as_str().unwrap_or("Choose:");
        let header = q["header"].as_str().unwrap_or("");

        let mut card_text = if !header.is_empty() {
            format!("**{}**: {}\n", header, question)
        } else if total > 1 {
            format!("**Q{}**: {}\n", qi + 1, question)
        } else {
            format!("**{}**\n", question)
        };

        let mut option_btns: Vec<CardButton> = Vec::new();
        if let Some(options) = q["options"].as_array() {
            for (i, opt) in options.iter().enumerate() {
                let label = opt["label"].as_str().unwrap_or("");
                if !header.is_empty() && label == header {
                    continue;
                }
                let desc = opt["description"].as_str().unwrap_or("");
                // Buttons are a single line wide and Feishu cuts anything
                // longer mid-word, so the option details live in the card
                // body; the button carries only the number and short label.
                card_text.push_str(&format!("\n**{}. {}**", i + 1, label));
                if !desc.is_empty() && desc != label {
                    card_text.push_str(&format!("\n{}", desc));
                }
                card_text.push('\n');
                option_btns.push(CardButton::default(
                    truncate_chars(&format!("{}. {}", i + 1, label), 30),
                    format!("ui:answer-{qi}-{i}"),
                ));
            }
        }

        // Options in equal-width pair rows (bisect); single leftover row for odd count.
        let mut card = Card::builder()
            .header("❓ Question", "blue")
            .markdown(card_text);
        for pair in option_btns.chunks(2) {
            card = card.actions_equal(pair.to_vec());
        }
        card.actions_equal(vec![CardButton::danger("✖ Cancel", "ui:esc")])
            .build()
    }

    /// Render an answered question card in place: show the picked option and
    /// drop the buttons so the same card cannot be clicked twice.
    fn build_answered_question_card(q: &serde_json::Value, oi: usize) -> Card {
        let question = q["question"].as_str().unwrap_or("Question");
        let label = q["options"]
            .as_array()
            .and_then(|opts| opts.get(oi))
            .and_then(|opt| opt["label"].as_str())
            .unwrap_or("?");
        Card::builder()
            .header("✅ Question", "green")
            .markdown(format!(
                "**{question}**\n\n已选择：**{}. {}**",
                oi + 1,
                label
            ))
            .build()
    }

    /// Build and send the current browser keyboard to the user.
    async fn send_browser_keyboard(
        &self,
        target: &MessageTarget,
        user_id: i64,
        thread_id: i64,
        msg_id: Option<MessageId>,
    ) -> Result<()> {
        let state = match self
            .browser
            .get_state(browser_key(user_id, target, thread_id))
            .await
        {
            Some(s) => s,
            None => {
                tracing::warn!("No browser state for user {user_id}");
                return Ok(());
            }
        };

        let mut ctx_lock = self.callback_contexts.lock().await;

        let card = match &state.mode {
            BrowserMode::Browsing => {
                let listing = browser::get_dir_listing(&state);
                let mut card = Card::builder()
                    .header("📁 选择目录", "blue")
                    .markdown(format!(
                        "📁 Select a project directory:\n{}",
                        listing.current_path.display()
                    ));

                // Entry rows — description + open button
                for (i, entry) in listing.entries.iter().enumerate() {
                    let token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                    card = card.list_item(
                        format!("📁 {}", entry.name),
                        "▶",
                        ButtonVariant::Default,
                        format!("cb:{token}:browse:dir:{i}"),
                    );
                }

                // Navigation row
                let mut nav: Vec<CardButton> = Vec::new();
                if listing.has_parent {
                    let up_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                    nav.push(CardButton::default(
                        "⬆ Up",
                        format!("cb:{up_token}:browse:up"),
                    ));
                }
                let sel_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                nav.push(CardButton::primary(
                    "✅ Select",
                    format!("cb:{sel_token}:browse:confirm"),
                ));
                if listing.total_pages > 1 {
                    let page_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                    nav.push(CardButton::default(
                        format!("◀ {}/{} ▶", listing.page + 1, listing.total_pages),
                        format!("cb:{page_token}:browse:page"),
                    ));
                }
                let cancel_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                nav.push(CardButton::danger(
                    "❌ Cancel",
                    format!("cb:{cancel_token}:browse:cancel"),
                ));
                card = card.actions(nav);

                // "Switch Agent" button to go back to agent picker
                let agent_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                card = card.actions(vec![CardButton::default(
                    "🤖 Switch Agent",
                    format!("cb:{agent_token}:browse:switch_agent"),
                )]);
                card.build()
            }
            BrowserMode::SessionPick { sessions: _ } => {
                let page = browser::get_session_picker_page(&state)
                    .expect("state.mode is SessionPick (checked by match arm)");
                let mut card = Card::builder()
                    .header("🔄 会话选择", "blue")
                    .markdown(format!("Session Picker\n{}", state.current_path.display()));

                for (i, session) in page.sessions.iter().enumerate() {
                    let relative = relative_time(&session.timestamp);
                    let summary = if session.summary.len() > 45 {
                        let end = session
                            .summary
                            .char_indices()
                            .nth(42)
                            .map(|(i, _)| i)
                            .unwrap_or(session.summary.len());
                        format!("{}…", &session.summary[..end])
                    } else if session.summary.is_empty() {
                        "(empty)".into()
                    } else {
                        session.summary.clone()
                    };
                    let token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                    card = card.list_item(
                        format!("🔄 {} | {}", relative, summary),
                        "▶",
                        ButtonVariant::Default,
                        format!("cb:{token}:browse:sel:{i}"),
                    );
                }

                // Navigation row
                let mut nav: Vec<CardButton> = Vec::new();
                let back_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                nav.push(CardButton::default(
                    "📁 Browse",
                    format!("cb:{back_token}:browse:back"),
                ));
                let new_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                nav.push(CardButton::default(
                    "🆕 New",
                    format!("cb:{new_token}:browse:new"),
                ));
                if page.total_pages > 1 {
                    let page_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                    nav.push(CardButton::default(
                        format!("◀ {}/{} ▶", page.page + 1, page.total_pages),
                        format!("cb:{page_token}:browse:page"),
                    ));
                }
                let cancel_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                nav.push(CardButton::danger(
                    "❌ Cancel",
                    format!("cb:{cancel_token}:browse:cancel"),
                ));
                card.actions(nav).build()
            }
            BrowserMode::WindowPick { windows: _ } => {
                let page = browser::get_window_picker_page(&state)
                    .expect("state.mode is WindowPick (checked by match arm)");
                let mut card = Card::builder()
                    .header("💬 窗口选择", "blue")
                    .markdown("💬 检测到一个未绑定的 tmux 窗口。选择要挂载的窗口，或创建新会话：");

                for (i, win) in page.windows.iter().enumerate() {
                    let agent = if win.agent_type.is_empty() {
                        &win.current_command
                    } else {
                        &win.agent_type
                    };
                    let label = format!("💬 {} [{}]", win.name, agent);
                    let token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                    card = card.list_item(
                        label,
                        "▶",
                        ButtonVariant::Default,
                        format!("cb:{token}:browse:win:{i}"),
                    );
                }

                // Navigation row
                let mut nav: Vec<CardButton> = Vec::new();
                let new_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                nav.push(CardButton::default(
                    "🆕 New Session",
                    format!("cb:{new_token}:browse:new_win"),
                ));
                if page.total_pages > 1 {
                    let page_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                    nav.push(CardButton::default(
                        format!("◀ {}/{} ▶", page.page + 1, page.total_pages),
                        format!("cb:{page_token}:browse:page"),
                    ));
                }
                let cancel_token = Self::make_callback_token(&mut ctx_lock, user_id, thread_id);
                nav.push(CardButton::danger(
                    "❌ Cancel",
                    format!("cb:{cancel_token}:browse:cancel"),
                ));
                card.actions(nav).build()
            }
        };

        drop(ctx_lock);

        if let Some(edit_id) = msg_id {
            // Edit existing card in-place
            let _ = self.im_adapter.edit_card(target, &edit_id, &card).await;
        } else {
            let _ = self.im_adapter.send_card(target, &card).await;
        }
        Ok(())
    }

    /// Handle a browser callback action.
    async fn handle_browser_action(
        &self,
        target: &MessageTarget,
        user_id: i64,
        thread_id: i64,
        msg_id: &MessageId,
        action: &str,
        text: &str,
    ) -> Result<()> {
        let bkey = browser_key(user_id, target, thread_id);
        let state = match self.browser.get_state(bkey).await {
            Some(s) => s,
            None => {
                tracing::warn!("Browser action {action} for user {user_id} but no active session");
                return Ok(());
            }
        };

        match action {
            "cancel" => {
                self.browser.end_session(bkey).await;
                let _ = self
                    .im_adapter
                    .edit_message(target, msg_id, "Cancelled.")
                    .await;
            }
            "up" => {
                self.browser.go_up(bkey).await;
                let _ = self
                    .send_browser_keyboard(target, user_id, thread_id, Some(msg_id.clone()))
                    .await;
            }
            "page" => {
                // Toggle to next page
                let new_page = state.page + 1;
                self.browser.set_page(bkey, new_page).await;
                let _ = self
                    .send_browser_keyboard(target, user_id, thread_id, Some(msg_id.clone()))
                    .await;
            }
            "confirm" => {
                // Update the cwd picker card in-place to show the selected dir
                let _ = self
                    .im_adapter
                    .edit_message(
                        target,
                        msg_id,
                        &format!("📁 Selected: {}", state.current_path.display()),
                    )
                    .await;

                // Scan the current directory for sessions of the agent that
                // will actually be launched (not always Claude Code). Peek at
                // the pending selection: consuming it here would make the
                // subsequent launch fall back to the configured default.
                let agent = self.peek_agent(user_id, thread_id).await;
                let sessions = browser::scan_agent_sessions(&agent, &state.current_path);
                if sessions.is_empty() {
                    // No existing sessions — create new directly
                    let key = (target.chat_id.0, thread_id);
                    let mut topic_name = self.topic_names.lock().await.remove(&key);
                    if topic_name.is_none() {
                        topic_name = self
                            .pending_chat_names
                            .lock()
                            .await
                            .remove(&(user_id, thread_id));
                    }
                    self.browser.end_session(bkey).await;
                    // Override cwd for the new window
                    let _ = self
                        .im_adapter
                        .edit_message(target, msg_id, "Creating new session...")
                        .await;
                    self.create_and_bind_in_dir(
                        target,
                        user_id,
                        text,
                        &state.current_path,
                        topic_name.as_deref(),
                    )
                    .await?;
                } else {
                    self.browser.show_session_picker(bkey, sessions).await;
                    let _ = self
                        .send_browser_keyboard(target, user_id, thread_id, None)
                        .await;
                }
            }
            "back" => {
                self.browser.show_browsing(bkey).await;
                let _ = self
                    .send_browser_keyboard(target, user_id, thread_id, Some(msg_id.clone()))
                    .await;
            }
            "new" => {
                // Create a new session in the selected directory
                let key = (target.chat_id.0, thread_id);
                let mut topic_name = self.topic_names.lock().await.remove(&key);
                if topic_name.is_none() {
                    topic_name = self
                        .pending_chat_names
                        .lock()
                        .await
                        .remove(&(user_id, thread_id));
                }
                self.browser.end_session(bkey).await;
                let _ = self
                    .im_adapter
                    .edit_message(target, msg_id, "Creating new session...")
                    .await;
                self.create_and_bind_in_dir(
                    target,
                    user_id,
                    text,
                    &state.current_path,
                    topic_name.as_deref(),
                )
                .await?;
            }
            d if d.starts_with("dir:") => {
                // Navigate to a directory by index
                let idx: usize = d[4..].parse().unwrap_or(0);
                let listing = browser::get_dir_listing(&state);
                if let Some(entry) = listing.entries.get(idx)
                    && entry.is_dir
                {
                    self.browser.navigate_to(bkey, &entry.path).await;
                    // Patch old card to text-only, send new card for fresh listing
                    let _ = self
                        .im_adapter
                        .edit_message(target, msg_id, &format!("📁 {}", entry.path.display()))
                        .await;
                    let _ = self
                        .send_browser_keyboard(target, user_id, thread_id, None)
                        .await;
                }
            }
            s if s.starts_with("sel:") => {
                // Select a session from the picker by index
                let idx: usize = s[4..].parse().unwrap_or(0);
                let state_now = self.browser.get_state(bkey).await;
                if let Some(BrowserMode::SessionPick { sessions }) =
                    state_now.as_ref().map(|s| &s.mode)
                    && let Some(session) = sessions.get(idx)
                {
                    let key = (target.chat_id.0, thread_id);
                    let mut topic_name = self.topic_names.lock().await.remove(&key);
                    if topic_name.is_none() {
                        topic_name = self
                            .pending_chat_names
                            .lock()
                            .await
                            .remove(&(user_id, thread_id));
                    }
                    self.browser.end_session(bkey).await;
                    let _ = self
                        .im_adapter
                        .edit_message(target, msg_id, "Resuming session...")
                        .await;
                    self.create_and_bind_with_resume(
                        target,
                        user_id,
                        text,
                        &state.current_path,
                        &session.id,
                        topic_name.as_deref(),
                    )
                    .await?;
                }
            }
            "new_win" => {
                // User chose "New Session" from window picker — go to directory browser
                self.browser.show_browsing(bkey).await;
                let _ = self
                    .send_browser_keyboard(target, user_id, thread_id, Some(msg_id.clone()))
                    .await;
            }
            w if w.starts_with("win:") => {
                // User selected an unbound tmux window to attach
                let idx: usize = w[4..].parse().unwrap_or(0);
                let state_now = self.browser.get_state(bkey).await;
                if let Some(BrowserMode::WindowPick { windows }) =
                    state_now.as_ref().map(|s| &s.mode)
                    && let Some(entry) = windows.get(idx)
                {
                    self.browser.end_session(bkey).await;
                    let _ = self
                        .im_adapter
                        .edit_message(target, msg_id, "Attaching to existing window...")
                        .await;
                    let key = (target.chat_id.0, thread_id);
                    let mut topic_name = self.topic_names.lock().await.remove(&key);
                    if topic_name.is_none() {
                        topic_name = self
                            .pending_chat_names
                            .lock()
                            .await
                            .remove(&(user_id, thread_id));
                    }
                    self.bind_window(
                        target,
                        user_id,
                        text,
                        &entry.window_id,
                        topic_name.as_deref(),
                    )
                    .await?;
                }
            }
            "switch_agent" => {
                // Clear browser session and go back to agent picker
                self.browser.end_session(bkey).await;
                let _ = self
                    .im_adapter
                    .edit_message(target, msg_id, "Switching agent...")
                    .await;
                self.send_agent_picker(target, user_id, thread_id).await?;
            }
            _ => {
                tracing::warn!("Unknown browser action: {action}");
            }
        }
        Ok(())
    }

    /// If the pane shows a "trust this folder" confirmation dialog (first
    /// run of Claude Code in a new directory), auto-confirm it.
    ///
    /// The dialog is a cursor list, not a prompt where Enter means yes: on
    /// Claude Code 2.1.x the cursor starts on "No, exit" and a bare Enter
    /// declines, killing the agent that was just started. So the cursor is
    /// moved onto the trusting option first — see [`trust_cursor_steps`], which
    /// reads the options rather than assuming a version's layout.
    ///
    /// Waits for the dialog to disappear before returning. Returns `true` if a
    /// trust dialog was detected and (attempted) dismissed.
    async fn auto_confirm_trust_dialog(&self, window_id: &WindowId) -> bool {
        let pane = self
            .tmux_mgr
            .capture_pane(window_id)
            .await
            .unwrap_or_default();
        let clean = strip_ansi(&pane);
        let lower = clean.to_lowercase();
        if !lower.contains("trust") && !lower.contains("safety") {
            return false;
        }

        let steps = match trust_cursor_steps(&clean) {
            Some(steps) => steps,
            None => {
                // Unreadable option list. Fall back to the current version's
                // shape — the trusting option is the second entry — and let the
                // caller's post-launch check report it if that was wrong.
                tracing::warn!(
                    "Trust dialog in window {} has an unreadable option list; assuming the \
                     trusting option is one step down",
                    window_id.0
                );
                1
            }
        };

        tracing::info!(
            "Detected trust folder dialog in window {}, moving cursor {steps:+} step(s) onto \
             the trusting option",
            window_id.0
        );

        // One keypress per step: the TUI needs a frame to move the cursor, and a
        // coalesced burst of them moves it once.
        let key = if steps < 0 { "Up" } else { "Down" };
        for _ in 0..steps.unsigned_abs() {
            self.tmux_mgr.send_key(window_id, key).await.ok();
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        self.tmux_mgr.send_key(window_id, "Enter").await.ok();
        // Wait for the dialog to disappear
        tokio::time::sleep(Duration::from_millis(1500)).await;
        // Verify the dialog is gone; retry once if still present
        let pane = self
            .tmux_mgr
            .capture_pane(window_id)
            .await
            .unwrap_or_default();
        let clean = strip_ansi(&pane).to_lowercase();
        if clean.contains("trust") || clean.contains("safety") {
            tracing::warn!("Trust dialog still present after confirming, retrying");
            self.tmux_mgr.send_key(window_id, "Enter").await.ok();
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let _ = self
            .tmux_mgr
            .wait_for_agent_ready(window_id, Duration::from_secs(4))
            .await;
        true
    }

    /// Whether this chat wants tool calls and results delivered.
    ///
    /// Tool chatter is opt-in (`send_tool_messages`, default off): the
    /// assistant's replies and questions are what the chat is for, and tool
    /// output is what floods it. A per-chat setting wins over the global
    /// default, so a busy project can be verbose while the rest stay quiet.
    async fn tool_messages_enabled(&self, binding: &ChatBinding) -> bool {
        match self
            .state_mgr
            .load_chat_setting(binding.user_id, binding.thread_id, "send_tool_messages")
            .await
        {
            Ok(Some(v)) => v.eq_ignore_ascii_case("true"),
            Ok(None) => self.config.send_tool_messages,
            Err(e) => {
                tracing::warn!("[pipe] load_chat_setting failed: {e}");
                self.config.send_tool_messages
            }
        }
    }

    /// Dismiss the workspace trust dialog on a freshly launched agent, and say
    /// whether the agent survived it.
    ///
    /// Every launch path needs this before it types anything into the window.
    /// A first run in any directory Claude has not seen before opens the
    /// dialog, and on current Claude Code its default answer is "No, exit" —
    /// so the first forwarded message's Enter confirms it and kills the agent
    /// the message was meant for.
    ///
    /// Call it once the agent's TUI has settled: the dialog is a still pane, so
    /// [`TerminalManager::wait_for_agent_ready`] reports it as "ready" and will
    /// not tell you the difference.
    async fn confirm_agent_launch(&self, window_id: &WindowId) -> bool {
        if !self.auto_confirm_trust_dialog(window_id).await {
            return true; // no dialog came up
        }
        if let Ok(info) = self.tmux_mgr.find_window(window_id).await
            && is_shell_process(&info.current_command)
        {
            tracing::warn!(
                "Agent in window {} exited on the workspace trust dialog",
                window_id.0
            );
            return false;
        }
        true
    }

    /// Actively discover the session_id by sending `/status` to the agent
    /// in the given window and parsing the Session ID from the response.
    ///
    /// This is more reliable than polling session_map.json (SessionStart hook),
    /// because it queries the running agent directly on demand.
    async fn discover_session_via_status(&self, window_id: &str) -> Option<String> {
        let wid = WindowId(window_id.to_string());

        // Verify the agent is actually running in the pane.
        // If a shell (zsh/bash) is active, /status would be interpreted as a
        // file path lookup ("zsh: 没有那个文件或目录: /status") and session
        // discovery returns garbage — silently skip.
        if let Ok(info) = self.tmux_mgr.find_window(&wid).await
            && is_shell_process(&info.current_command)
        {
            tracing::debug!(
                "discover_session_via_status({window_id}): pane running {}, skipping /status",
                info.current_command,
            );
            return None;
        }

        // Capture baseline pane content before sending /status.
        let baseline_raw = self
            .tmux_mgr
            .capture_pane(&wid)
            .await
            .ok()
            .unwrap_or_default();
        let baseline = strip_ansi(&baseline_raw);

        // Send /status to the agent
        self.tmux_mgr.send_line(&wid, "/status").await.ok();
        tokio::time::sleep(Duration::from_millis(2000)).await;

        // Accept only a status line newly rendered by this command.
        let captured_raw = self
            .tmux_mgr
            .capture_pane(&wid)
            .await
            .ok()
            .unwrap_or_default();
        let captured = strip_ansi(&captured_raw);
        let sid = session_id_from_status_capture(&baseline, &captured);

        // Dismiss /status modal — send Escape, then verify it closed.
        // Retry once if the modal is still visible (but don't send more
        // than 2 total — extra Escapes trigger Claude Code's "rewind" prompt).
        self.tmux_mgr.send_key(&wid, "Escape").await.ok();
        tokio::time::sleep(Duration::from_millis(500)).await;
        {
            let pane = self.tmux_mgr.capture_pane(&wid).await.unwrap_or_default();
            let lower = strip_ansi(&pane).to_lowercase();
            if lower.contains("session id") || lower.contains("/status") {
                self.tmux_mgr.send_key(&wid, "Escape").await.ok();
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        if sid.is_some() {
            tracing::info!("Found session {:?} for window {window_id} via /status", sid);
        } else {
            tracing::debug!("/status session discovery returned no match for window {window_id}");
        }

        sid
    }

    /// After starting an agent in a new window, wait for the session_id to be
    /// registered by actively polling all available discovery methods until
    /// timeout — /status for Claude, PID/lsof for Copilot/Codex, and
    /// session_map.json for the SessionStart hook.
    ///
    /// Unlike the old approach (fixed sleep then one-shot discovery), this
    /// continuously retries so the caller can send the user's message first
    /// and let the agent initialize on its own schedule.
    ///
    /// `cwd_hint` is the working directory of the pane — used for the
    /// project-slug fallback when lsof fails (Claude only).
    async fn resolve_session_id(&self, window_id: &str, timeout: Duration) -> Option<String> {
        // Determine the agent for this window to dispatch session discovery.
        let agent = self
            .state_mgr
            .load_runtime()
            .await
            .ok()
            .and_then(|rt| rt.window_bindings.get(window_id).cloned())
            .and_then(|wb| {
                if wb.agent_type == "claude" {
                    Some(self.config.agent_registry.default().clone())
                } else {
                    self.config.agent_registry.get(&wb.agent_type).cloned()
                }
            })
            .unwrap_or_else(|| self.config.agent_registry.default().clone());

        // Only Claude Code supports sessions — skip for others.
        if !agent.supports_sessions() {
            return None;
        }

        // OpenCode has no /status session id: its SQLite store is the source
        // of truth. Read the session the TUI is actually in, and register it
        // so the monitor delivers its output.
        if agent.name() == "opencode" {
            let wid = WindowId(window_id.to_string());
            if let Ok(cwd) = self.tmux_mgr.pane_cwd(&wid).await {
                let known = std::collections::HashSet::new();
                let deadline = std::time::Instant::now() + timeout;
                loop {
                    if let Ok(Some(sid)) =
                        agent.discover_session(&cwd, &known, std::time::SystemTime::now())
                    {
                        tracing::info!(
                            "[resolve_session_id] opencode session from DB for window {window_id}: {sid}"
                        );
                        self.byte_offsets
                            .lock()
                            .await
                            .entry(sid.clone())
                            .or_insert(0);
                        if let Err(e) = self.state_mgr.upsert_offset(&sid, 0).await {
                            tracing::warn!(
                                "[resolve_session_id] Failed to persist offset for {sid}: {e}"
                            );
                        }
                        return Some(sid);
                    }
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }

        // /status is the only reliable session discovery method.
        // PID/lsof and JSONL file scanning can return stale sessions;
        // session_map is populated by the SessionStart hook but may lag.
        // /status queries the running agent directly and always returns
        // the current session_id.
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }

            if let Some(sid) = self.discover_session_via_status(window_id).await {
                return Some(sid);
            }

            // discover_session_via_status already waited ~2s; brief pause
            // before retrying to avoid spamming the agent with /status.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        None
    }

    /// Get the agent selected for this context, or the default agent.
    /// Consumes the pending agent selection (one-time use).
    async fn resolve_agent(&self, user_id: i64, thread_id: i64) -> AgentHandle {
        let key = (user_id, thread_id);
        let name = self.pending_agents.lock().await.remove(&key);
        name.as_deref()
            .and_then(|n| self.config.agent_registry.get(n))
            .or_else(|| self.config.agent_registry.get(&self.config.default_agent))
            .unwrap_or_else(|| self.config.agent_registry.default())
            .clone()
    }

    /// The agent a launch would use, without consuming the one-time pending
    /// selection. Used where the agent is only inspected (e.g. the session
    /// picker) and the selection must survive for the actual launch.
    async fn peek_agent(&self, user_id: i64, thread_id: i64) -> AgentHandle {
        let key = (user_id, thread_id);
        let name = self.pending_agents.lock().await.get(&key).cloned();
        name.as_deref()
            .and_then(|n| self.config.agent_registry.get(n))
            .or_else(|| self.config.agent_registry.get(&self.config.default_agent))
            .unwrap_or_else(|| self.config.agent_registry.default())
            .clone()
    }

    /// Create a new tmux window and agent session in a specific directory.
    async fn create_and_bind_in_dir(
        &self,
        target: &MessageTarget,
        user_id: i64,
        _initial_text: &str,
        cwd: &Path,
        topic_name: Option<&str>,
    ) -> Result<()> {
        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
        let name = format!("atim-{user_id}");
        let window_name = match topic_name {
            Some(tn) => tn.to_string(),
            None => self
                .pending_chat_names
                .lock()
                .await
                .remove(&(user_id, thread_id))
                .unwrap_or(name),
        };
        let window_id = self
            .tmux_mgr
            .new_window(&window_name, &cwd.to_string_lossy())
            .await?;

        let agent = self
            .resolve_agent(user_id, target.thread_id.map(|t| t.0).unwrap_or(0))
            .await;
        let launch_cmd = agent_launch_cmd(&agent);
        self.tmux_mgr.send_line(&window_id, &launch_cmd).await?;

        // Wait for agent process to actually start (non-shell process appears)
        let mut agent_started = false;
        for _ in 0..10 {
            if let Ok(info) = self.tmux_mgr.find_window(&window_id).await
                && !is_shell_process(&info.current_command)
            {
                agent_started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        if !agent_started {
            let pane = self
                .tmux_mgr
                .capture_pane(&window_id)
                .await
                .unwrap_or_default();
            let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane);
            let err_msg = if clean.trim().is_empty() {
                "❌ Agent failed to start. Check agent command and configuration.".into()
            } else {
                format!("❌ Agent failed to start:\n```\n{}```", clean.trim())
            };
            let _ = self.im_adapter.send_message(target, &err_msg).await;
            return Ok(());
        }

        // Wait for the agent's TUI to finish rendering before forwarding
        // the first message, otherwise the text lands in the input box but
        // Enter gets consumed by an animation/transition rather than submitting.
        let _ = self
            .tmux_mgr
            .wait_for_agent_ready(&window_id, Duration::from_secs(4))
            .await;

        // A first run in a new directory opens the workspace trust dialog; it
        // has to be answered before anything is typed into the window.
        if !self.confirm_agent_launch(&window_id).await {
            let pane = self
                .tmux_mgr
                .capture_pane(&window_id)
                .await
                .unwrap_or_default();
            let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane);
            let err_msg = format!(
                "❌ Agent exited after trust dialog:\n```\n{}```",
                clean.trim()
            );
            let _ = self.im_adapter.send_message(target, &err_msg).await;
            return Ok(());
        }

        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
        let cwd_str = cwd.to_string_lossy().to_string();
        let wid = window_id.0.clone();

        // Persist via V2 API
        self.state_mgr
            .upsert_session(&SessionInfo {
                session_id: String::new(),
                cwd: cwd_str.clone(),
                agent_type: agent.name().to_string(),
            })
            .await?;
        self.state_mgr
            .upsert_window_binding(&WindowBinding {
                window_id: wid.clone(),
                session_id: String::new(),
                cwd: cwd_str.clone(),
                agent_type: agent.name().to_string(),
                window_name: window_name.to_string(),
            })
            .await?;
        self.state_mgr
            .upsert_chat_binding(&ChatBinding {
                user_id,
                thread_id,
                chat_id: target.chat_id.0,
                display_name: window_name.to_string(),
                group_chat_id: None,
                topic_name: topic_name.map(String::from),
                session_id: String::new(),
                reply_at_only: false,
            })
            .await?;

        // Resolve the session so the monitor can track responses. Claude Code
        // reports it through `/status`, so that query runs before the user's
        // message is forwarded — otherwise the open status modal consumes the
        // message's Enter. OpenCode only creates a session when the first
        // prompt arrives (and its status popup carries no session id), so for
        // it the prompt goes first and the session is read from its store.
        let deferred = !agent.session_exists_before_first_prompt() && !_initial_text.is_empty();
        let mut initial_sent = false;
        let resolved_sid = if !deferred {
            self.resolve_session_id(&wid, Duration::from_secs(15)).await
        } else {
            let known: std::collections::HashSet<String> = agent
                .scan_sessions(cwd)
                .unwrap_or_default()
                .into_iter()
                .map(|s| s.id)
                .collect();
            tracing::info!(
                "[create] deferred session setup: agent={} window={wid} text_len={} known_sessions={}",
                agent.name(),
                _initial_text.len(),
                known.len(),
            );
            // The TUI can still be initializing and drop keystrokes typed
            // before it starts reading them.
            self.wait_for_input_ready(&window_id, &agent, Duration::from_secs(15))
                .await;
            self.send_text_to_agent(&window_id, _initial_text, false)
                .await?;
            tracing::info!(
                "[create] first prompt sent to {} window {wid}",
                agent.name()
            );
            self.pending_messages
                .lock()
                .await
                .remove(&(user_id, thread_id));
            initial_sent = true;
            let mut sid = self
                .resolve_session_id_from_store(
                    &wid,
                    &cwd_str,
                    &agent,
                    &known,
                    Duration::from_secs(8),
                )
                .await;
            if sid.is_none() {
                // No session means the burst never reached the prompt (the
                // first one is sometimes swallowed even after the ready
                // marker), so sending it again cannot duplicate a prompt.
                tracing::warn!(
                    "[create] {} recorded no session after the first prompt; re-sending once",
                    agent.name()
                );
                self.send_text_to_agent(&window_id, _initial_text, false)
                    .await?;
                sid = self
                    .resolve_session_id_from_store(
                        &wid,
                        &cwd_str,
                        &agent,
                        &known,
                        Duration::from_secs(20),
                    )
                    .await;
            }
            sid
        };

        if let Some(sid) = resolved_sid {
            self.state_mgr
                .upsert_session(&SessionInfo {
                    session_id: sid.clone(),
                    cwd: cwd_str.clone(),
                    agent_type: agent.name().to_string(),
                })
                .await?;
            self.state_mgr
                .upsert_window_binding(&WindowBinding {
                    window_id: wid.clone(),
                    session_id: sid.clone(),
                    cwd: cwd_str.clone(),
                    agent_type: agent.name().to_string(),
                    window_name: window_name.to_string(),
                })
                .await?;
            // Also update the chat binding's session_id so find_cb() works
            self.state_mgr
                .upsert_chat_binding(&ChatBinding {
                    user_id,
                    thread_id,
                    chat_id: target.chat_id.0,
                    display_name: window_name.to_string(),
                    group_chat_id: None,
                    topic_name: topic_name.map(String::from),
                    session_id: sid.clone(),
                    reply_at_only: false,
                })
                .await?;

            // A session discovered from the agent's own store (OpenCode) has
            // no JSONL for the monitor to discover; it only polls sessions
            // already registered here, so register the offset explicitly.
            if deferred {
                let needs_offset = {
                    let mut offsets = self.byte_offsets.lock().await;
                    if offsets.contains_key(&sid) {
                        false
                    } else {
                        offsets.insert(sid.clone(), 0);
                        true
                    }
                };
                if needs_offset {
                    self.state_mgr.upsert_offset(&sid, 0).await?;
                }
            }
            if let Ok(mut map) = self.state_mgr.load_session_map().await
                && map.get(&wid).map(String::as_str) != Some(sid.as_str())
            {
                map.insert(wid.clone(), sid.clone());
                if let Err(e) = self.state_mgr.save_session_map(&map).await {
                    tracing::warn!("[create] Failed to save session_map: {e}");
                }
            }
        } else if agent.supports_sessions() && agent.name() != "copilot" {
            if !initial_sent && !_initial_text.is_empty() {
                self.pending_messages
                    .lock()
                    .await
                    .insert((user_id, thread_id), _initial_text.to_string());
            }
            let _ = self
                .im_adapter
                .send_message(
                    target,
                    "Agent started, but its session ID could not be found. Send `/rebind` before chatting.",
                )
                .await;
            return Ok(());
        }

        let _ = self
            .im_adapter
            .send_message(
                target,
                if initial_sent {
                    "✅ Session ready!"
                } else {
                    "✅ Session ready! Send your message to start chatting."
                },
            )
            .await;

        // Forward the user's pending message to the agent.
        // Some agents (Copilot) need the message to create a session; agents
        // resolved after their first prompt have already received it.
        if !initial_sent && !_initial_text.is_empty() {
            let is_copilot = agent.name() == "copilot";
            self.send_text_to_agent(&window_id, _initial_text, is_copilot)
                .await?;
            self.pending_messages
                .lock()
                .await
                .remove(&(user_id, thread_id));
        }

        Ok(())
    }

    /// Wait for an agent that creates its session on the first prompt
    /// (OpenCode) to record it, then return the session id.
    ///
    /// `known` holds the sessions that already existed in the directory before
    /// the prompt was sent, so an older session in the same directory is never
    /// mistaken for the one just created.
    async fn resolve_session_id_from_store(
        &self,
        window_id: &str,
        cwd: &str,
        agent: &AgentHandle,
        known: &std::collections::HashSet<String>,
        timeout: Duration,
    ) -> Option<String> {
        tracing::info!(
            "Waiting for {} to record a session for window {window_id} (cwd={cwd}, known={})",
            agent.name(),
            known.len(),
        );
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if let Ok(Some(sid)) = agent.discover_session(cwd, known, std::time::SystemTime::now())
            {
                tracing::info!(
                    "Discovered session {sid} for window {window_id} in the agent store"
                );
                return Some(sid);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        tracing::warn!("No session appeared in the agent store for window {window_id}");
        None
    }

    /// Create a new tmux window and resume an existing Claude session.
    async fn create_and_bind_with_resume(
        &self,
        target: &MessageTarget,
        user_id: i64,
        _initial_text: &str,
        cwd: &Path,
        session_id: &str,
        topic_name: Option<&str>,
    ) -> Result<()> {
        let name = format!("atim-{user_id}");
        let window_name = topic_name.unwrap_or(&name);
        let window_id = self
            .tmux_mgr
            .new_window(window_name, &cwd.to_string_lossy())
            .await?;

        // Launch agent with resume command
        let agent = self
            .resolve_agent(user_id, target.thread_id.map(|t| t.0).unwrap_or(0))
            .await;
        let resume_cmd = match agent.resume_command(session_id) {
            Some(cmd) => cmd,
            None => {
                tracing::error!("Agent '{}' does not support session resume", agent.name());
                let _ = self
                    .im_adapter
                    .send_message(target, "This agent does not support resuming sessions.")
                    .await;
                return Ok(());
            }
        };
        self.tmux_mgr.send_line(&window_id, &resume_cmd).await?;

        // Resuming into an untrusted directory shows the trust dialog just like
        // a fresh launch, and the pending message would answer it.
        let _ = self
            .tmux_mgr
            .wait_for_agent_ready(&window_id, Duration::from_secs(4))
            .await;
        if !self.confirm_agent_launch(&window_id).await {
            let pane = self
                .tmux_mgr
                .capture_pane(&window_id)
                .await
                .unwrap_or_default();
            let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane);
            let err_msg = format!(
                "❌ Agent exited after trust dialog:\n```\n{}```",
                clean.trim()
            );
            let _ = self.im_adapter.send_message(target, &err_msg).await;
            return Ok(());
        }

        // Notify user the session is ready instead of sending the first line to Claude
        let _ = self
            .im_adapter
            .send_message(
                target,
                "✅ Session ready! Send your message to start chatting.",
            )
            .await;

        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
        let cwd_str = cwd.to_string_lossy().to_string();
        let wid = window_id.0.clone();

        // Persist via V2 API
        self.state_mgr
            .upsert_session(&SessionInfo {
                session_id: session_id.to_string(),
                cwd: cwd_str.clone(),
                agent_type: agent.name().to_string(),
            })
            .await?;
        self.state_mgr
            .upsert_window_binding(&WindowBinding {
                window_id: wid.clone(),
                session_id: session_id.to_string(),
                cwd: cwd_str.clone(),
                agent_type: agent.name().to_string(),
                window_name: window_name.to_string(),
            })
            .await?;
        self.state_mgr
            .upsert_chat_binding(&ChatBinding {
                user_id,
                thread_id,
                chat_id: target.chat_id.0,
                display_name: window_name.to_string(),
                group_chat_id: None,
                topic_name: topic_name.map(String::from),
                session_id: session_id.to_string(),
                reply_at_only: false,
            })
            .await?;

        // Forward the user's pending message to the resumed session
        if !_initial_text.is_empty() {
            let is_copilot = agent.name() == "copilot";
            self.send_text_to_agent(&window_id, _initial_text, is_copilot)
                .await?;
        }

        Ok(())
    }

    /// Bind an existing tmux window to a user/thread and notify the user.
    ///
    /// If the window is running a shell (agent not started), sends the agent
    /// command and waits for it to launch before notifying the user.
    async fn bind_window(
        &self,
        target: &MessageTarget,
        user_id: i64,
        _text: &str,
        window_id: &str,
        topic_name: Option<&str>,
    ) -> Result<()> {
        let wid = WindowId(window_id.to_string());
        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
        let agent = self.resolve_agent(user_id, thread_id).await;
        let window_name = match topic_name {
            Some(name) => name.to_string(),
            None => format!("atim-{user_id}"),
        };

        // Rename to reflect the new binding
        let _ = self.tmux_mgr.rename_window(&wid, &window_name).await;

        // If the pane is running a shell (agent hasn't started), launch it now
        if let Ok(info) = self.tmux_mgr.find_window(&wid).await
            && is_shell_process(&info.current_command)
        {
            let launch_cmd = agent_launch_cmd(&agent);
            self.tmux_mgr.send_line(&wid, &launch_cmd).await?;
            // Wait for agent process to start
            let mut agent_started = false;
            for _ in 0..10 {
                if let Ok(info) = self.tmux_mgr.find_window(&wid).await
                    && !is_shell_process(&info.current_command)
                {
                    agent_started = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }

            if !agent_started {
                let pane = self.tmux_mgr.capture_pane(&wid).await.unwrap_or_default();
                let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane);
                let err_msg = if clean.trim().is_empty() {
                    "❌ Agent failed to start. Check agent command and configuration.".into()
                } else {
                    format!("❌ Agent failed to start:\n```\n{}```", clean.trim())
                };
                let _ = self.im_adapter.send_message(target, &err_msg).await;
                return Ok(());
            }
        }

        // A first run in a new directory opens the workspace trust dialog; it
        // has to be answered before anything is typed into the window.
        if !self.confirm_agent_launch(&wid).await {
            let pane = self.tmux_mgr.capture_pane(&wid).await.unwrap_or_default();
            let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane);
            let err_msg = format!(
                "❌ Agent exited after trust dialog:\n```\n{}```",
                clean.trim()
            );
            let _ = self.im_adapter.send_message(target, &err_msg).await;
            return Ok(());
        }

        // Notify user the session is ready
        let _ = self
            .im_adapter
            .send_message(
                target,
                "✅ Session ready! Send your message to start chatting.",
            )
            .await;

        // Persist via V2 API
        let cwd = self.tmux_mgr.pane_cwd(&wid).await.unwrap_or_default();

        self.state_mgr
            .upsert_window_binding(&WindowBinding {
                window_id: window_id.to_string(),
                session_id: String::new(),
                cwd: cwd.clone(),
                agent_type: agent.name().to_string(),
                window_name: window_name.clone(),
            })
            .await?;
        self.state_mgr
            .upsert_chat_binding(&ChatBinding {
                user_id,
                thread_id,
                chat_id: target.chat_id.0,
                display_name: window_name.to_string(),
                group_chat_id: None,
                topic_name: topic_name.map(String::from),
                session_id: String::new(),
                reply_at_only: false,
            })
            .await?;

        // Resolve session_id FIRST via /status so the monitor can track
        // responses. Sending /status before the user's message avoids
        // the modal being open when the message's Enter is sent.
        if let Some(sid) = self
            .resolve_session_id(window_id, Duration::from_secs(15))
            .await
        {
            self.state_mgr
                .upsert_window_binding(&WindowBinding {
                    window_id: window_id.to_string(),
                    session_id: sid.clone(),
                    cwd: cwd.clone(),
                    agent_type: agent.name().to_string(),
                    window_name: window_name.clone(),
                })
                .await?;
            self.state_mgr
                .upsert_chat_binding(&ChatBinding {
                    user_id,
                    thread_id,
                    chat_id: target.chat_id.0,
                    display_name: window_name.to_string(),
                    group_chat_id: None,
                    topic_name: topic_name.map(String::from),
                    session_id: sid,
                    reply_at_only: false,
                })
                .await?;
        } else if agent.supports_sessions() && agent.name() != "copilot" {
            if !_text.is_empty() {
                self.pending_messages
                    .lock()
                    .await
                    .insert((user_id, thread_id), _text.to_string());
            }
            let _ = self
                .im_adapter
                .send_message(
                    target,
                    "Session ID could not be found. Send `/rebind` before chatting.",
                )
                .await;
            return Ok(());
        }

        // Forward the user's pending message to the agent.
        // Some agents need the message to create a session file.
        if !_text.is_empty() {
            let is_copilot = agent.name() == "copilot";
            self.send_text_to_agent(&wid, _text, is_copilot).await?;
            self.pending_messages
                .lock()
                .await
                .remove(&(user_id, thread_id));
        }

        Ok(())
    }

    #[allow(dead_code)]
    async fn create_and_bind(
        &self,
        target: &MessageTarget,
        user_id: i64,
        _initial_text: &str,
        topic_name: Option<&str>,
    ) -> Result<()> {
        let window_name = match topic_name {
            Some(name) => name.to_string(),
            None => format!("atim-{user_id}"),
        };
        let cwd = self.config.start_path().to_string_lossy().to_string();

        let window_id = self.tmux_mgr.new_window(&window_name, &cwd).await?;

        // Start the agent
        let agent = self
            .resolve_agent(user_id, target.thread_id.map(|t| t.0).unwrap_or(0))
            .await;
        let launch_cmd = agent_launch_cmd(&agent);
        self.tmux_mgr.send_line(&window_id, &launch_cmd).await?;

        // Wait for agent process to actually start (non-shell process appears)
        let mut agent_started = false;
        for _ in 0..10 {
            if let Ok(info) = self.tmux_mgr.find_window(&window_id).await
                && !is_shell_process(&info.current_command)
            {
                agent_started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        if !agent_started {
            let pane = self
                .tmux_mgr
                .capture_pane(&window_id)
                .await
                .unwrap_or_default();
            let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane);
            let err_msg = if clean.trim().is_empty() {
                "❌ Agent failed to start. Check agent command and configuration.".into()
            } else {
                format!("❌ Agent failed to start:\n```\n{}```", clean.trim())
            };
            let _ = self.im_adapter.send_message(target, &err_msg).await;
            return Ok(());
        }

        // Wait for the agent's TUI to finish rendering before forwarding
        // the first message, otherwise the text lands in the input box but
        // Enter gets consumed by an animation/transition rather than submitting.
        let _ = self
            .tmux_mgr
            .wait_for_agent_ready(&window_id, Duration::from_secs(4))
            .await;

        // Answer the workspace trust dialog before the queued message reaches
        // the window — its Enter would confirm the dialog's default, "No, exit".
        if !self.confirm_agent_launch(&window_id).await {
            let pane = self
                .tmux_mgr
                .capture_pane(&window_id)
                .await
                .unwrap_or_default();
            let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane);
            let err_msg = format!(
                "❌ Agent exited after trust dialog:\n```\n{}```",
                clean.trim()
            );
            let _ = self.im_adapter.send_message(target, &err_msg).await;
            return Ok(());
        }

        // Notify user the session is ready
        let _ = self
            .im_adapter
            .send_message(
                target,
                "✅ Session ready! Send your message to start chatting.",
            )
            .await;

        // Persist via V2 API
        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
        let wid = window_id.0.clone();

        self.state_mgr
            .upsert_window_binding(&WindowBinding {
                window_id: wid.clone(),
                session_id: String::new(),
                cwd: cwd.clone(),
                agent_type: agent.name().to_string(),
                window_name: window_name.to_string(),
            })
            .await?;
        self.state_mgr
            .upsert_chat_binding(&ChatBinding {
                user_id,
                thread_id,
                chat_id: target.chat_id.0,
                display_name: window_name.to_string(),
                group_chat_id: None,
                topic_name: topic_name.map(String::from),
                session_id: String::new(),
                reply_at_only: false,
            })
            .await?;

        // Try to resolve session_id so the monitor can track responses.
        if let Some(sid) = self.resolve_session_id(&wid, Duration::from_secs(15)).await {
            self.state_mgr
                .upsert_window_binding(&WindowBinding {
                    window_id: wid.clone(),
                    session_id: sid.clone(),
                    cwd: cwd.clone(),
                    agent_type: agent.name().to_string(),
                    window_name: window_name.to_string(),
                })
                .await?;
            // Also update the chat binding's session_id so find_cb() works
            self.state_mgr
                .upsert_chat_binding(&ChatBinding {
                    user_id,
                    thread_id,
                    chat_id: target.chat_id.0,
                    display_name: window_name.to_string(),
                    group_chat_id: None,
                    topic_name: topic_name.map(String::from),
                    session_id: sid,
                    reply_at_only: false,
                })
                .await?;
        }

        Ok(())
    }

    async fn handle_callback(
        &self,
        target: MessageTarget,
        user_id: i64,
        data: &str,
        msg_id: MessageId,
        callback_query_id: Option<&str>,
    ) -> Result<()> {
        tracing::debug!("Callback from user {user_id}: {data}");

        // Handle multi-question answer callbacks (ui:answer-{qi}-{oi})
        if let Some(rest) = data.strip_prefix("ui:answer-") {
            let parts: Vec<&str> = rest.splitn(2, '-').collect();
            if parts.len() >= 2 {
                let qi: usize = parts[0].parse().unwrap_or(0);
                let oi: usize = parts[1].parse().unwrap_or(0);
                let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
                let key = (user_id, thread_id);

                tracing::info!(
                    "[ui:answer] user={user_id} qi={qi} oi={oi} thread={thread_id} data={data}"
                );

                // Resolve window_id for terminal input
                let window_id = {
                    let rt = self.state_mgr.load_runtime().await.ok();
                    rt.and_then(|rt| {
                        rt.chat_bindings
                            .iter()
                            .find(|b| {
                                b.user_id == user_id
                                    && (b.thread_id == thread_id || b.chat_id == target.chat_id.0)
                            })
                            .filter(|cb| !cb.session_id.is_empty())
                            .and_then(|cb| {
                                rt.window_bindings
                                    .values()
                                    .find(|wb| wb.session_id == cb.session_id)
                            })
                            .map(|wb| WindowId(wb.window_id.clone()))
                    })
                };

                // Multi-question flow takes precedence. A single-question card
                // has no multi state; it is answered and updated in place.
                let pending = {
                    let mut map = self.pending_ask_questions.lock().await;
                    map.remove(&key)
                };
                let single = if pending.is_none() {
                    let mut map = self.pending_single_questions.lock().await;
                    map.remove(&key)
                } else {
                    None
                };

                match (pending, single) {
                    (Some(mut pending), _) => {
                        // The visible card belongs to `current`; a click on a
                        // stale card (older cards stay visible when recall is
                        // disabled) must not be recorded or forwarded.
                        let expected_qi = pending.answers.len();
                        if qi != expected_qi {
                            tracing::warn!(
                                "[ui:answer] stale card qi={qi} (expected {expected_qi}); ignoring"
                            );
                            self.pending_ask_questions.lock().await.insert(key, pending);
                        } else {
                            // Drive the TUI with the same key sequence as a
                            // single-question card: move the cursor onto the
                            // option, then Enter. Typing the option number into
                            // the dialog dismisses it instead.
                            if let Some(ref wid) = window_id {
                                let select_data = format!("ui:select:{oi}");
                                tracing::info!(
                                    "[ui:answer] selecting option {} in window {}",
                                    oi + 1,
                                    wid.0
                                );
                                let _ =
                                    handle_ui_callback(&self.tmux_mgr, &wid.0, &select_data).await;
                            } else {
                                tracing::warn!("[ui:answer] no window_id found for user={user_id}");
                            }

                            let q_text = pending.current["question"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            let label = pending.current["options"]
                                .as_array()
                                .and_then(|opts| opts.get(oi))
                                .and_then(|opt| opt["label"].as_str())
                                .unwrap_or("?")
                                .to_string();
                            pending.answers.push((q_text, label));

                            if pending.questions.is_empty() {
                                // All questions answered — send summary with buttons
                                let mut summary = String::from("**Answers:**\n");
                                for (q, a) in &pending.answers {
                                    summary.push_str(&format!("- {}: **{}**\n", q, a));
                                }
                                let card = Card::builder()
                                    .header("📝 Answers", "green")
                                    .markdown(summary)
                                    .actions_equal(vec![
                                        CardButton::primary("✅ Submit", "ui:enter"),
                                        CardButton::danger("✖ Cancel", "ui:esc"),
                                    ])
                                    .build();
                                let _ = self.im_adapter.delete_message(&target, &msg_id).await;
                                let _ = self.im_adapter.send_card(&target, &card).await;
                            } else {
                                // More questions: send the next card.
                                let next_q = pending.questions.remove(0);
                                let qi_current = pending.answers.len();
                                let card =
                                    Self::build_question_card(&next_q, qi_current, pending.total);
                                let _ = self.im_adapter.delete_message(&target, &msg_id).await;
                                let _new_mid = self.im_adapter.send_card(&target, &card).await?;
                                pending.current = next_q;
                                self.pending_ask_questions.lock().await.insert(key, pending);
                            }
                        }
                    }
                    (None, Some(question)) => {
                        // Single question: drive the TUI once, then mark the
                        // card answered in place so its buttons disappear.
                        if let Some(ref wid) = window_id {
                            let select_data = format!("ui:select:{oi}");
                            tracing::info!(
                                "[ui:answer] selecting option {} in window {} (single question)",
                                oi + 1,
                                wid.0
                            );
                            let _ = handle_ui_callback(&self.tmux_mgr, &wid.0, &select_data).await;
                        } else {
                            tracing::warn!("[ui:answer] no window_id found for user={user_id}");
                        }

                        let card = Self::build_answered_question_card(&question, oi);
                        if let Err(e) = self.im_adapter.edit_card(&target, &msg_id, &card).await {
                            tracing::warn!("[ui:answer] in-place card update failed: {e}");
                        }
                    }
                    (None, None) => {
                        // State already consumed (double click, or atim
                        // restarted mid-question). Do not re-send keys blindly.
                        tracing::warn!(
                            "[ui:answer] no pending question for key={key:?}; ignoring click"
                        );
                    }
                }
            }
            if let Some(qid) = callback_query_id {
                let _ = self.im_adapter.answer_callback(qid, "").await;
            }
            return Ok(());
        }

        // Handle UI navigation callbacks (no token validation needed)
        if data.starts_with("ui:") {
            let rt = self.state_mgr.load_runtime().await?;
            let chat_id = target.chat_id.0;
            let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
            // Cancelling a question drops its pending state so later clicks on
            // the still-visible card are ignored instead of recorded.
            if data == "ui:esc" {
                self.pending_single_questions
                    .lock()
                    .await
                    .remove(&(user_id, thread_id));
                self.pending_ask_questions
                    .lock()
                    .await
                    .remove(&(user_id, thread_id));
            }
            // Try exact (user_id, thread_id) match first, then fall back to
            // (user_id, chat_id) for group chats where card actions don't
            // include a thread_id.
            let cb = rt.chat_bindings.iter().find(|b| {
                b.user_id == user_id && (b.thread_id == thread_id || b.chat_id == chat_id)
            });
            let window_id = cb
                .filter(|cb| !cb.session_id.is_empty())
                .and_then(|cb| {
                    rt.window_bindings
                        .values()
                        .find(|wb| wb.session_id == cb.session_id)
                })
                .map(|wb| &wb.window_id);
            if let Some(wid) = window_id {
                let _ = handle_ui_callback(&self.tmux_mgr, wid, data).await;
                if let Some(qid) = callback_query_id {
                    let _ = self.im_adapter.answer_callback(qid, "").await;
                }
            }
            return Ok(());
        }

        // Parse callback data: cb:<token>:<action>[:<arg>]
        let parsed = data.strip_prefix("cb:").and_then(|s| {
            let mut parts = s.splitn(3, ':');
            let token = parts.next()?;
            let action = parts.next()?;
            let arg = parts.next();
            Some((token, action, arg))
        });

        let (token, action, arg) = match parsed {
            Some(p) => p,
            None => {
                tracing::warn!("Callback missing cb: prefix: {data}");
                return Ok(());
            }
        };

        // Browse callbacks: skip token validation — route directly using the current
        // browser state and pending message. Browse is inherently multi-step (directory
        // navigation, session picker, etc.) so single-use tokens break the flow. The
        // browser already maintains per-user state for safety.
        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
        if action == "browse" {
            // Feishu group card actions always carry thread_id=0. To look up
            // the correct pending message and thread context, peek at the
            // callback token context (without consuming — browse is multi-step).
            let browse_thread_id = if thread_id == 0 {
                self.callback_contexts
                    .lock()
                    .await
                    .get(token)
                    .filter(|(uid, _, _)| *uid == user_id)
                    .map(|(_, tid, _)| *tid)
                    .unwrap_or(0)
            } else {
                thread_id
            };

            let key = (user_id, browse_thread_id);
            let pending = self.pending_messages.lock().await.get(&key).cloned();
            let text = match pending {
                Some(t) => t,
                None => {
                    tracing::warn!("No pending message for browse callback (key={key:?})");
                    if let Some(qid) = callback_query_id {
                        let _ = self.im_adapter.answer_callback(qid, "").await;
                    }
                    return Ok(());
                }
            };
            let browse_action = arg.unwrap_or("");
            // Use fixed target so downstream (create_and_bind_in_dir etc.)
            // receives the correct thread_id instead of 0.
            let fixed_target = MessageTarget {
                chat_id: target.chat_id,
                thread_id: Some(ThreadId(browse_thread_id)),
                chat_name: target.chat_name.clone(),
            };
            self.handle_browser_action(
                &fixed_target,
                user_id,
                browse_thread_id,
                &msg_id,
                browse_action,
                &text,
            )
            .await?;
            return Ok(());
        }

        // Non-browse callbacks: validate callback context
        tracing::debug!(
            "Validating callback token: action={action} contexts_count={}",
            self.callback_contexts.lock().await.len(),
        );
        let mut ctx_lock = self.callback_contexts.lock().await;
        let ctx = Self::validate_callback_token(&mut ctx_lock, token);
        drop(ctx_lock);

        let ctx = match ctx {
            Some(c) => c,
            None => {
                tracing::warn!(
                    "Stale or invalid callback token: {data} contexts_count_before={}",
                    self.callback_contexts.lock().await.len()
                );
                if let Some(qid) = callback_query_id {
                    let _ = self
                        .im_adapter
                        .answer_callback(qid, "This selection has expired. Please start over.")
                        .await;
                }
                return Ok(());
            }
        };

        // Verify the context matches — the callback was created for this user+thread.
        // Special case: if the received thread_id is 0 (Feishu card actions from groups
        // don't include chat_type, so thread_id defaults to 0), accept if the user has
        // a chat binding matching the token's expected thread_id.
        if ctx.0 != user_id {
            tracing::warn!(
                "Callback context mismatch: expected ({},{}) got ({},{})",
                ctx.0,
                ctx.1,
                user_id,
                thread_id,
            );
            if let Some(qid) = callback_query_id {
                let _ = self
                    .im_adapter
                    .answer_callback(qid, "This selection is from a different chat.")
                    .await;
            }
            return Ok(());
        }
        let effective_thread_id = if ctx.1 != thread_id && thread_id == 0 && ctx.1 != 0 {
            // Card action from a group — Feishu can't provide thread context.
            // Accept if the user has a binding OR a pending message for the
            // token's thread_id (new session flow before binding exists).
            let rt = self.state_mgr.load_runtime().await?;
            let has_binding = rt
                .chat_bindings
                .iter()
                .any(|b| b.user_id == user_id && b.thread_id == ctx.1);
            let has_pending = self
                .pending_messages
                .lock()
                .await
                .contains_key(&(user_id, ctx.1));
            if has_binding || has_pending {
                ctx.1
            } else {
                tracing::warn!(
                    "Callback context mismatch (no group binding or pending msg): expected ({},{}) got ({},{})",
                    ctx.0,
                    ctx.1,
                    user_id,
                    thread_id,
                );
                if let Some(qid) = callback_query_id {
                    let _ = self
                        .im_adapter
                        .answer_callback(qid, "This selection is from a different chat.")
                        .await;
                }
                return Ok(());
            }
        } else if ctx.1 != thread_id {
            tracing::warn!(
                "Callback context mismatch: expected ({},{}) got ({},{})",
                ctx.0,
                ctx.1,
                user_id,
                thread_id,
            );
            if let Some(qid) = callback_query_id {
                let _ = self
                    .im_adapter
                    .answer_callback(qid, "This selection is from a different chat.")
                    .await;
            }
            return Ok(());
        } else {
            thread_id
        };

        let key = (user_id, effective_thread_id);
        // Shadow with effective_thread_id for the rest of the handler, so
        // group card actions (with thread_id=0 in the callback event) use
        // the correct thread context.
        let thread_id = effective_thread_id;

        let pending = self.pending_messages.lock().await.remove(&key);
        let text = match pending {
            Some(t) => t,
            None => {
                tracing::warn!("No pending message for callback (key={key:?})");
                return Ok(());
            }
        };

        let topic_name = self
            .topic_names
            .lock()
            .await
            .remove(&(target.chat_id.0, thread_id));

        match action {
            "new" => {
                // Re-insert pending message so the setup workflow can consume it.
                self.pending_messages.lock().await.insert(key, text);
                // Restore topic_name (e.g. forum thread title) so it's available
                // when create_and_bind_in_dir is eventually called.
                if let Some(ref tn) = topic_name {
                    self.topic_names
                        .lock()
                        .await
                        .insert((target.chat_id.0, thread_id), tn.clone());
                }
                let _ = self
                    .im_adapter
                    .edit_message(&target, &msg_id, "Starting new session setup...")
                    .await;
                // Check if a default agent is configured
                let default_agent = self
                    .state_mgr
                    .load_chat_setting(user_id, thread_id, "default_agent")
                    .await
                    .unwrap_or(None)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let cfg = self.config.default_agent.clone();
                        if cfg.is_empty() { None } else { Some(cfg) }
                    });
                if let Some(agent_name) = default_agent
                    && self.config.agent_registry.get(&agent_name).is_some()
                {
                    self.pending_agents.lock().await.insert(key, agent_name);
                    self.show_setup_flow(&target, user_id, thread_id).await?;
                } else {
                    self.send_agent_picker(&target, user_id, thread_id).await?;
                }
            }
            "bind" => {
                let window_id = arg.unwrap_or("");
                let wid = WindowId(window_id.to_string());
                if !self.tmux_mgr.window_exists(&wid).await {
                    let _ = self
                        .im_adapter
                        .edit_message(&target, &msg_id, "Session no longer available.")
                        .await;
                    return Ok(());
                }
                self.bind_window(&target, user_id, &text, window_id, topic_name.as_deref())
                    .await?;
                let _ = self
                    .im_adapter
                    .edit_message(&target, &msg_id, "Session bound.")
                    .await;
            }
            "browse" => {
                // Directory browser action — sub-actions: dir:<path>, up, cancel, confirm, sel:<sid>, back, page
                let browse_action = arg.unwrap_or("");
                self.handle_browser_action(
                    &target,
                    user_id,
                    thread_id,
                    &msg_id,
                    browse_action,
                    &text,
                )
                .await?;
            }
            "cancel" => {
                let _ = self
                    .im_adapter
                    .edit_message(&target, &msg_id, "Cancelled.")
                    .await;
            }
            "agent" => {
                let agent_name = arg.unwrap_or("").to_string();
                tracing::debug!(
                    "Agent callback: user={user_id} chat={} thread={thread_id} agent={agent_name} pending_count={}",
                    target.chat_id.0,
                    self.pending_messages.lock().await.len(),
                );
                if !agent_name.is_empty() {
                    self.pending_agents
                        .lock()
                        .await
                        .insert(key, agent_name.clone());
                    // Save as default agent for this chat
                    let _ = self
                        .state_mgr
                        .save_chat_setting(user_id, thread_id, "default_agent", &agent_name)
                        .await;
                }
                // Re-insert pending message for the subsequent setup flow
                self.pending_messages.lock().await.insert(key, text);
                let _ = self
                    .im_adapter
                    .edit_message(&target, &msg_id, &format!("🤖 Agent: {}", agent_name))
                    .await;
                self.show_setup_flow(&target, user_id, thread_id).await?;
            }
            "recover" => {
                self.handle_recover_session(&target, user_id, thread_id, &text, &msg_id)
                    .await?;
            }
            "rename" => {
                let new_name = self
                    .pending_rename_names
                    .lock()
                    .await
                    .remove(&key)
                    .unwrap_or_default();
                if new_name.is_empty() {
                    let _ = self
                        .im_adapter
                        .edit_message(&target, &msg_id, "Rename name not found.")
                        .await;
                    return Ok(());
                }
                self.handle_rename_window(&new_name, user_id, thread_id)
                    .await?;
                let rt = self.state_mgr.load_runtime().await.ok();
                if let Some((cb, wid)) = rt
                    .as_ref()
                    .and_then(|rt| rt.chat_binding_with_window(user_id, thread_id))
                {
                    let wid = WindowId(wid.to_string());
                    let _ = self.tmux_mgr.send_line(&wid, &text).await;
                    let sc_chat_id = cb.group_chat_id.unwrap_or(cb.chat_id);
                    self.status_consumed
                        .lock()
                        .await
                        .remove(&(sc_chat_id, cb.thread_id));
                }
                let _ = self
                    .im_adapter
                    .edit_message(&target, &msg_id, "Session renamed. Message forwarded.")
                    .await;
            }
            "rebind" => {
                let rt = self.state_mgr.load_runtime().await.ok();
                let info = rt
                    .as_ref()
                    .and_then(|rt| rt.chat_binding_with_window(user_id, thread_id));
                if let Some((binding, wid_str)) = info {
                    let wid = WindowId(wid_str.to_string());
                    let running_agent = match self.tmux_mgr.find_window(&wid).await {
                        Ok(info) => self.detect_running_agent(&info.current_command),
                        Err(_) => None,
                    };
                    if let Some(agent_name) = running_agent {
                        self.handle_rebind_agent(&target, user_id, thread_id, agent_name)
                            .await?;
                        let is_copilot = agent_name == "copilot";
                        if is_copilot {
                            let _ = self.tmux_mgr.send_line_chars(&wid, &text, 10).await;
                        } else {
                            let _ = self.tmux_mgr.send_line(&wid, &text).await;
                        }
                        let sc_chat_id = binding.group_chat_id.unwrap_or(binding.chat_id);
                        self.status_consumed
                            .lock()
                            .await
                            .remove(&(sc_chat_id, binding.thread_id));
                        let _ = self
                            .im_adapter
                            .edit_message(
                                &target,
                                &msg_id,
                                &format!("Binding updated to {agent_name}. Message forwarded."),
                            )
                            .await;
                    } else {
                        let _ = self
                            .im_adapter
                            .edit_message(&target, &msg_id, "Could not detect running agent type.")
                            .await;
                    }
                } else {
                    let _ = self
                        .im_adapter
                        .edit_message(&target, &msg_id, "Session not found.")
                        .await;
                }
            }
            "lifecycle_cancel" => {
                let _ = self
                    .im_adapter
                    .edit_message(&target, &msg_id, "Cancelled.")
                    .await;
            }
            _ => {
                tracing::warn!("Unknown callback action: {action}");
            }
        }

        Ok(())
    }

    async fn handle_topic_closed(&self, target: &MessageTarget) -> Result<()> {
        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
        let chat_id = target.chat_id.0;

        tracing::info!("Topic closed: chat={chat_id} thread={thread_id}");

        // Clean up topic name
        self.topic_names.lock().await.remove(&(chat_id, thread_id));

        // Clean up pending messages for this thread — remove ALL entries for this thread
        // regardless of user, since the topic is closed for everyone.
        let mut pending = self.pending_messages.lock().await;
        pending.retain(|k, _| k.1 != thread_id);
        drop(pending);

        // Find and kill the associated tmux window, then remove binding
        let _rt_guard = self.state_mgr.lock_runtime().await;
        let mut rt = self.state_mgr.load_runtime().await?;
        // Collect window_ids matching this (chat_id, thread_id) across all users
        let window_ids: Vec<String> = rt
            .chat_bindings
            .iter()
            .filter(|b| b.chat_id == chat_id && b.thread_id == thread_id)
            .filter_map(|cb| {
                rt.resolve_window_id(cb.user_id, cb.thread_id)
                    .map(|w| w.to_string())
            })
            .collect();
        for wid_str in &window_ids {
            let wid = WindowId(wid_str.clone());
            tracing::info!("Killing tmux window {} for closed topic", wid.0);
            if let Err(e) = self.tmux_mgr.kill_window(&wid).await {
                tracing::debug!("Error killing window {} (may already be gone): {e}", wid.0);
            }
        }
        rt.chat_bindings
            .retain(|b| b.chat_id != chat_id || b.thread_id != thread_id);
        // Also clean up window_bindings that no longer have a chat_binding
        let active_sessions: std::collections::HashSet<String> = rt
            .chat_bindings
            .iter()
            .map(|b| b.session_id.clone())
            .filter(|s| !s.is_empty())
            .collect();
        rt.window_bindings
            .retain(|_, wb| active_sessions.contains(&wb.session_id));
        self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;
        Ok(())
    }

    async fn handle_topic_edited(&self, target: &MessageTarget, new_name: &str) -> Result<()> {
        let thread_id = target.thread_id.map(|t| t.0).unwrap_or(0);
        tracing::info!(
            "Topic renamed: chat={} thread={thread_id} -> \"{new_name}\"",
            target.chat_id.0
        );

        // Update topic name in memory
        let mut names = self.topic_names.lock().await;
        names.insert((target.chat_id.0, thread_id), new_name.to_string());
        drop(names);

        // Update in persisted binding and rename tmux window
        let _rt_guard = self.state_mgr.lock_runtime().await;
        let mut rt = self.state_mgr.load_runtime().await?;

        // Collect session_ids before mutating to avoid borrow conflict
        let session_ids: Vec<String> = rt
            .chat_bindings
            .iter()
            .filter(|b| b.chat_id == target.chat_id.0 && b.thread_id == thread_id)
            .map(|b| b.session_id.clone())
            .collect();

        for binding in rt
            .chat_bindings
            .iter_mut()
            .filter(|b| b.chat_id == target.chat_id.0 && b.thread_id == thread_id)
        {
            binding.topic_name = Some(new_name.to_string());
        }

        for sid in &session_ids {
            if !sid.is_empty()
                && let Some(wb) = rt.window_bindings.values().find(|wb| wb.session_id == *sid)
            {
                let wid = WindowId(wb.window_id.clone());
                if let Err(e) = self.tmux_mgr.rename_window(&wid, new_name).await {
                    tracing::warn!("Failed to rename tmux window {}: {e}", wid.0);
                }
            }
        }
        self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;
        Ok(())
    }

    /// Periodically probe whether forum topics still exist.
    ///
    /// Uses `send_chat_action` as a lightweight probe. If the topic was
    /// deleted, Telegram returns an error and we treat it as a topic close.
    ///
    /// Pure I/O — one round trip per forum topic — so it runs on the housekeeping
    /// task. Findings are reported back and applied on the main loop, where
    /// they cannot interleave with the handlers' own load-modify-save cycles.
    async fn probe_topic_deletions(&self) -> Vec<DeletedTopic> {
        let rt = match self.state_mgr.load_runtime().await {
            Ok(rt) => rt,
            Err(e) => {
                tracing::warn!("probe_topic_deletions: load_runtime failed: {e}");
                return Vec::new();
            }
        };
        let mut deleted: Vec<DeletedTopic> = Vec::new();

        for binding in &rt.chat_bindings {
            if binding.thread_id == 0 {
                continue; // not a forum topic
            }
            let chat_id = binding.group_chat_id.unwrap_or(binding.chat_id);
            let target = MessageTarget {
                chat_id: ChatId(chat_id),
                thread_id: Some(ThreadId(binding.thread_id)),
                chat_name: None,
            };
            if let Err(e) = self.im_adapter.send_chat_action(&target).await {
                let err_str = e.to_string();
                // Detect topic-deleted errors from Telegram
                if err_str.contains("topic")
                    || err_str.contains("chat not found")
                    || err_str.contains("Forbidden")
                {
                    tracing::warn!(
                        "Topic probe failed for chat={} thread={}: {e} — cleaning up",
                        chat_id,
                        binding.thread_id,
                    );
                    deleted.push(DeletedTopic {
                        chat_id: binding.chat_id,
                        thread_id: binding.thread_id,
                        session_id: binding.session_id.clone(),
                    });
                }
            }
        }

        deleted
    }

    /// Apply a finding from the housekeeping task. Runs on the main event loop.
    async fn apply_housekeeping(&self, job: Housekeeping) -> Result<()> {
        match job {
            Housekeeping::TopicsDeleted(deleted) => self.cleanup_deleted_topics(&deleted).await,
        }
    }

    /// Drop bindings for forum topics that no longer exist.
    ///
    /// This rewrites the whole runtime state, so it deliberately runs on the
    /// main loop: the IM handlers do their own load-modify-save cycles and would
    /// otherwise silently lose whichever of the two saved last.
    async fn cleanup_deleted_topics(&self, deleted: &[DeletedTopic]) -> Result<()> {
        let _rt_guard = self.state_mgr.lock_runtime().await;
        let mut rt = self.state_mgr.load_runtime().await?;
        for topic in deleted {
            let (chat_id, thread_id, session_id) =
                (topic.chat_id, topic.thread_id, &topic.session_id);
            // Kill the window if we can find it
            if !session_id.is_empty() {
                let dead_windows: Vec<String> = rt
                    .window_bindings
                    .values()
                    .filter(|wb| &wb.session_id == session_id)
                    .map(|wb| wb.window_id.clone())
                    .collect();
                for wid_str in &dead_windows {
                    let wid = WindowId(wid_str.clone());
                    if let Err(e) = self.tmux_mgr.kill_window(&wid).await {
                        tracing::debug!("Error killing stale window {}: {e}", wid.0);
                    }
                }
            }
            rt.chat_bindings
                .retain(|b| !(b.chat_id == chat_id && b.thread_id == thread_id));
            tracing::info!("Cleaned up deleted topic: chat={chat_id} thread={thread_id}");
        }
        // Clean up orphaned window_bindings
        let active_sessions: std::collections::HashSet<String> = rt
            .chat_bindings
            .iter()
            .map(|b| b.session_id.clone())
            .filter(|s| !s.is_empty())
            .collect();
        rt.window_bindings
            .retain(|_, wb| active_sessions.contains(&wb.session_id));
        self.state_mgr.save_runtime_locked(_rt_guard, &rt).await?;

        Ok(())
    }

    /// Periodically check each bound window for interactive Claude Code UIs.
    ///
    /// When a new interactive UI is detected, sends an inline keyboard
    /// so the user can respond without typing.
    ///
    /// For non-Claude agents (Copilot CLI, Codex CLI), captures terminal
    /// output and forwards new lines back to the IM since they don't
    /// write JSONL session logs.
    async fn probe_interactive_uis(&self) -> Result<()> {
        let rt = self.state_mgr.load_runtime().await?;

        // Clean up UI/pane state for windows that no longer exist, preventing
        // unbounded growth across window kills/rebinds. Lock is short-lived.
        let live_windows: HashSet<String> = rt
            .window_bindings
            .values()
            .map(|wb| wb.window_id.clone())
            .collect();
        self.last_ui_states
            .lock()
            .await
            .retain(|wid, _| live_windows.contains(wid));

        // Clean up tool_use message tracking for bindings that are gone
        // (e.g. session unbound) and for calls whose result never arrived
        // (e.g. an agent interrupted mid-call), preventing unbounded growth.
        let live_chats: HashSet<(i64, i64)> = rt
            .chat_bindings
            .iter()
            .map(|cb| (cb.group_chat_id.unwrap_or(cb.chat_id), cb.thread_id))
            .collect();
        {
            let mut tracked = self.tool_use_msg_ids.lock().await;
            tracked.retain(|(chat_id, tid, _), m| {
                live_chats.contains(&(*chat_id, *tid)) && m.forwarded.elapsed() < TOOL_USE_MSG_TTL
            });
            // Still over the ceiling after ageing out? Drop the oldest calls —
            // the worst case is a tool result that edits nothing, not a leak.
            while tracked.len() > TOOL_USE_MSG_CAP {
                let Some(oldest) = tracked
                    .iter()
                    .min_by_key(|(_, m)| m.forwarded)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                tracked.remove(&oldest);
            }
        }

        // Deduplicate by window_id: when multiple chat bindings share the same
        // session, only probe the last binding per window to avoid sending
        // interactive UI (e.g. permission requests) to all groups.
        let mut seen_windows = HashSet::new();
        let mut bindings: Vec<_> = rt
            .resolved_bindings()
            .into_iter()
            .rev()
            .filter(|(_cb, wb)| seen_windows.insert(wb.window_id.clone()))
            .collect();
        bindings.reverse();

        // Also include windows with empty session_id (e.g. Codex) that have
        // a matching chat_binding by display_name.
        for wb in rt.window_bindings.values() {
            if seen_windows.contains(&wb.window_id) {
                continue;
            }
            if wb.session_id.is_empty() {
                // Find chat_binding by matching display_name == window_name
                if let Some(cb) = rt
                    .chat_bindings
                    .iter()
                    .find(|cb| cb.display_name == wb.window_name && cb.session_id.is_empty())
                {
                    tracing::debug!(
                        "[probe] Found unbound window {} ({}) with matching chat binding",
                        wb.window_id,
                        wb.window_name
                    );
                    seen_windows.insert(wb.window_id.clone());
                    bindings.push((cb, wb));
                }
            }
        }

        // Ask tmux once which windows still exist rather than capturing each
        // binding in turn. Bindings outlive their windows — a window closed
        // outside atim, a session that went away — and every stale one costs a
        // tmux invocation that can only fail.
        //
        // `list_all_windows` rather than `list_windows`: a bound window is not
        // necessarily in the atim session (find_window_by_name moves foreign
        // windows in, and a binding can predate that).
        let live: HashSet<String> = match self.tmux_mgr.list_all_windows().await {
            Ok(windows) => windows.into_iter().map(|(w, _)| w.window_id.0).collect(),
            Err(e) => {
                tracing::debug!("[probe] Could not list windows, skipping this cycle: {e}");
                return Ok(());
            }
        };
        let bound = bindings.len();
        bindings.retain(|(_, wb)| live.contains(&wb.window_id));
        if let Some(stale) = bound.checked_sub(bindings.len()).filter(|n| *n > 0) {
            tracing::debug!("[probe] Skipped {stale} binding(s) whose window tmux no longer has");
        }

        // OpenCode keeps AskUserQuestion prompts in its HTTP service rather
        // than the pane or SQLite store. Poll them first so a pending question
        // reaches the chat even when the TUI is idle.
        self.poll_opencode_forms(&bindings).await;

        tracing::debug!("[probe] Probing {} windows", bindings.len());

        for (cb, wb) in bindings.into_iter().rev() {
            let wid = WindowId(wb.window_id.clone());
            let pane_text = match self.tmux_mgr.capture_pane(&wid).await {
                Ok(t) => t,
                // Closed between the listing above and here.
                Err(_) => continue,
            };

            // Strip ANSI
            let clean = atim_parser::terminal::TerminalParser::strip_ansi(&pane_text);

            // Agent type comes directly from the window binding
            let agent_type = wb.agent_type.as_str();
            let agent = self
                .config
                .agent_registry
                .get(agent_type)
                .unwrap_or_else(|| self.config.agent_registry.default());

            // Use the agent's own parser for interactive UI detection
            let parser = agent.parser();
            let ui = parser.detect_interactive(&clean);

            // Compute content hash
            let content_hash = ui
                .as_ref()
                .map(|u| format!("{:?}:{}", u.kind, u.content.len()))
                .unwrap_or_default();

            // Check whether UI hash changed — short lock around the read/update.
            let hash_changed = {
                let mut ui_states = self.last_ui_states.lock().await;
                let prev = ui_states.get(&wb.window_id);
                if prev == Some(&content_hash) {
                    false
                } else {
                    ui_states.insert(wb.window_id.clone(), content_hash);
                    true
                }
            };

            if !hash_changed {
                continue;
            }

            // New or changed UI — send keyboard
            if let Some(interactive) = ui {
                // Skip AskUserQuestion for agents that use JSONL (e.g. Claude Code)
                // — the JSONL monitor already sends an interactive card via send_ask_user_card.
                // Pane-based detection is only needed for non-JSONL agents (Copilot, Codex).
                if interactive.kind == atim_core::message::UiKind::AskUserQuestion
                    && agent.output_source() == atim_core::agent::OutputSource::JsonlFiles
                {
                    continue;
                }
                // Send all interactive UI cards including AskUserQuestion
                // (options are extracted and shown as clickable buttons)
                {
                    let target = MessageTarget {
                        chat_id: ChatId(cb.group_chat_id.unwrap_or(cb.chat_id)),
                        thread_id: Some(ThreadId(cb.thread_id)),
                        chat_name: None,
                    };
                    let card = ui_to_card(&interactive);
                    let _ = self.im_adapter.send_card(&target, &card).await;
                }
            }
        }

        Ok(())
    }

    /// Send pending OpenCode question forms to their bound chats.
    async fn poll_opencode_forms(&self, bindings: &[(&ChatBinding, &WindowBinding)]) {
        for (cb, wb) in bindings {
            if wb.agent_type != "opencode" || wb.session_id.is_empty() {
                continue;
            }
            let forms = opencode_forms::list_forms(&wb.session_id).await;
            for form in forms {
                // Only the question tool is answerable with a short text
                // reply; multi-field forms stay in the terminal.
                if !form.is_question() || form.fields.len() != 1 {
                    continue;
                }
                if self.opencode_forms_seen.lock().await.contains(&form.id) {
                    continue;
                }
                let target = MessageTarget {
                    chat_id: ChatId(cb.group_chat_id.unwrap_or(cb.chat_id)),
                    thread_id: Some(ThreadId(cb.thread_id)),
                    chat_name: None,
                };
                match self
                    .im_adapter
                    .send_message(&target, &opencode_forms::format_form(&form))
                    .await
                {
                    Ok(_) => {
                        let mut seen = self.opencode_forms_seen.lock().await;
                        if seen.len() > 500 {
                            seen.clear();
                        }
                        seen.insert(form.id.clone());
                    }
                    Err(e) => tracing::warn!("[opencode-forms] send failed: {e}"),
                }
            }
        }

        // Permission prompts are a separate OpenCode API. Forward the ones
        // belonging to bound OpenCode sessions too.
        let permissions = opencode_forms::list_permissions().await;
        if permissions.is_empty() {
            return;
        }
        for (cb, wb) in bindings {
            if wb.agent_type != "opencode" || wb.session_id.is_empty() {
                continue;
            }
            for request in permissions.iter().filter(|p| p.session_id == wb.session_id) {
                let key = format!("perm:{}", request.id);
                if self.opencode_forms_seen.lock().await.contains(&key) {
                    continue;
                }
                let target = MessageTarget {
                    chat_id: ChatId(cb.group_chat_id.unwrap_or(cb.chat_id)),
                    thread_id: Some(ThreadId(cb.thread_id)),
                    chat_name: None,
                };
                match self
                    .im_adapter
                    .send_message(&target, &opencode_forms::format_permission(request))
                    .await
                {
                    Ok(_) => {
                        self.opencode_forms_seen.lock().await.insert(key);
                    }
                    Err(e) => tracing::warn!("[opencode-permission] send failed: {e}"),
                }
            }
        }
    }

    /// Forward new terminal output for a non-Claude agent window.
    ///
    /// TUI-based agents (Copilot CLI, Codex CLI) redraw the screen in-place
    /// rather than appending lines, so line-count-based diffing doesn't work.
    /// Instead, compares the full pane content hash and forwards any
    /// newly-appeared lines that aren't TUI chrome (borders, prompts, etc.).
    /// Detect the actual agent type from a running process name.
    fn detect_running_agent(&self, command: &str) -> Option<&'static str> {
        self.config
            .agent_registry
            .iter()
            .find(|a| command.contains(a.name()))
            .map(|a| a.name())
    }
}

///
/// Establishes a baseline pane capture, then polls every 1.5s for new output.
/// Sends/edits a message in the chat with the accumulated output.
/// Stops when a shell prompt is detected or 30s timeout.
async fn run_capture_loop(
    tmux: TerminalMgr,
    im: Arc<dyn ImAdapter>,
    window_id: String,
    target: MessageTarget,
) -> Result<()> {
    let wid = WindowId(window_id);

    // Establish baseline (content before the command)
    let baseline = match tmux.capture_pane(&wid).await {
        Ok(c) => strip_ansi(&c),
        Err(_) => return Ok(()),
    };
    let baseline_lines: Vec<&str> = baseline.lines().collect();
    let baseline_count = baseline_lines.len();

    let mut msg_id: Option<MessageId> = None;
    let start = std::time::Instant::now();
    let max_duration = Duration::from_secs(30);
    let poll_interval = Duration::from_millis(1500);

    loop {
        tokio::time::sleep(poll_interval).await;

        if start.elapsed() > max_duration {
            let timeout_msg = "⏱️ Command timed out (30s)";
            if let Some(mid) = &msg_id {
                let _ = im.edit_message(&target, mid, timeout_msg).await;
            } else {
                let _ = im.send_message(&target, timeout_msg).await;
            }
            break;
        }

        let content = match tmux.capture_pane(&wid).await {
            Ok(c) => strip_ansi(&c),
            Err(_) => break,
        };

        let lines: Vec<&str> = content.lines().collect();
        if lines.len() <= baseline_count {
            continue;
        }

        let new_output: Vec<&str> = lines.iter().copied().skip(baseline_count).collect();
        let joined = new_output.join("\n").trim().to_string();
        if joined.is_empty() {
            continue;
        }

        // Truncate if too long
        let display = if joined.len() > MAX_MSG_LEN {
            let truncated: String = joined.chars().take(MAX_MSG_LEN).collect();
            format!(
                "```\n{}…\n```\n_(truncated, {}s elapsed)_",
                truncated,
                start.elapsed().as_secs()
            )
        } else {
            format!(
                "```\n{}\n```\n_({}s elapsed)_",
                joined,
                start.elapsed().as_secs()
            )
        };

        if let Some(mid) = &msg_id {
            let _ = im.edit_message(&target, mid, &display).await;
        } else {
            if let Ok(mid) = im.send_message(&target, &display).await {
                msg_id = Some(mid);
            }
        }

        // Check if command finished
        if is_shell_prompt(&joined) {
            let final_msg = format!("✅ Done:\n```\n{}\n```", joined);
            if let Some(mid) = &msg_id {
                let _ = im.edit_message(&target, mid, &final_msg).await;
            }
            break;
        }
    }

    Ok(())
}

/// Check if a process name is a shell (agent has likely exited).
/// Convert an ISO 8601 timestamp to a human-readable relative time.
///
/// Returns strings like "13s", "2m", "4h", "2d", "1w", "4w".
fn relative_time(ts: &str) -> String {
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) else {
        // Try without timezone
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%dT%H:%M:%S") {
            let dt = naive.and_utc();
            let now = chrono::Utc::now();
            let delta = now.signed_duration_since(dt);
            return format_delta(delta);
        }
        return "(unknown)".into();
    };
    let now = chrono::Utc::now();
    let delta = now.signed_duration_since(dt);
    format_delta(delta)
}

fn format_delta(delta: chrono::TimeDelta) -> String {
    let secs = delta.num_seconds();
    if secs < 60 {
        format!("{}s", secs.max(0))
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else if secs < 604800 {
        format!("{}d", secs / 86400)
    } else {
        format!("{}w", secs / 604800)
    }
}

/// Combine tool_use summary text with a tool_result suffix.
///
/// - Bash: replace "Bash:" with "✅ Bash (N):" preserving the rest of the line.
/// - Other tools: replace emoji prefix with ✅, append suffix.
fn format_tool_result(
    original_tool_use: &str,
    result_suffix: &str,
    tool_name: Option<&str>,
) -> String {
    let is_bash = matches!(tool_name, Some("Bash" | "BashTool" | "BashRuntime"));

    if is_bash {
        // Replace the 💻 emoji with ✅ to mark completion.
        let replaced = original_tool_use
            .replacen("💻 Bash:", "✅ Bash:", 1)
            .replacen("💻 Bash: ", "✅ Bash: ", 1);

        if result_suffix.is_empty() {
            return replaced;
        }

        // P0 fix changed Codex result_suffix to a multi-line output block.
        // Short single-line suffixes (Claude: "exit 1", "(N lines)") go
        // inline after the command; multi-line blocks are appended as a
        // separate section to avoid nesting code blocks inside parentheses.
        if result_suffix.contains('\n') {
            return format!("{replaced}\n{result_suffix}");
        }
        return format!("{replaced} ({result_suffix})");
    }

    // Non-Bash: replace tool emoji prefix with ✅
    let result = original_tool_use
        .replacen("💻 ", "✅ ", 1)
        .replacen("📖 ", "✅ ", 1)
        .replacen("✏️ ", "✅ ", 1)
        .replacen("📝 ", "✅ ", 1)
        .replacen("🔍 ", "✅ ", 1);
    let result = if result == original_tool_use && !result.starts_with("✅ ") {
        format!("✅ {result}")
    } else {
        result
    };

    if result_suffix.is_empty() {
        result
    } else if result_suffix.contains('\n') {
        // Multi-line result: append below the tool-use message.
        format!("{result}\n{result_suffix}")
    } else if let Some(line_end) = result.find('\n') {
        let (first_line, rest) = result.split_at(line_end);
        format!("{first_line} ({result_suffix}){rest}")
    } else {
        format!("{result} ({result_suffix})")
    }
}

fn is_shell_process(process: &str) -> bool {
    matches!(
        process,
        "zsh" | "bash" | "sh" | "fish" | "dash" | "ksh" | "powershell" | "pwsh" | "cmd" // Windows shells
    )
}

/// Build a markdown card showing Edit tool diff content.
fn build_edit_diff_card(raw_input: &str, fallback: &str) -> String {
    let parsed: serde_json::Value = match serde_json::from_str(raw_input) {
        Ok(v) => v,
        Err(_) => return fallback.to_string(),
    };
    let file_path = parsed["file_path"].as_str().unwrap_or("?");
    let old = parsed["old_string"].as_str().unwrap_or("");
    let new = parsed["new_string"].as_str().unwrap_or("");
    let replace_all = parsed["replace_all"].as_bool().unwrap_or(false);

    let mut out = format!("✏️ Edit: {file_path}");
    if replace_all {
        out.push_str(" (replace_all)");
    }

    // Truncate long strings for display
    let old_display = if old.len() > 800 {
        format!(
            "{}…",
            &old[..old
                .char_indices()
                .nth(797)
                .map(|(i, _)| i)
                .unwrap_or(old.len())]
        )
    } else {
        old.to_string()
    };
    let new_display = if new.len() > 800 {
        format!(
            "{}…",
            &new[..new
                .char_indices()
                .nth(797)
                .map(|(i, _)| i)
                .unwrap_or(new.len())]
        )
    } else {
        new.to_string()
    };

    out.push_str(&format!(
        "\n```diff\n- {}\n+ {}\n```",
        old_display.replace('\n', "\n- "),
        new_display.replace('\n', "\n+ ")
    ));
    out
}

/// Build the launch command string for an agent (command + extra args).
fn agent_launch_cmd(agent: &atim_core::agent::AgentHandle) -> String {
    let cmd = agent.new_session_command();
    let args = agent.extra_args();
    if args.is_empty() {
        cmd
    } else {
        format!("{} {}", cmd, args.join(" "))
    }
}

/// Detect whether the tail of command output contains a shell/agent prompt.
fn is_shell_prompt(output: &str) -> bool {
    for line in output.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Common shell prompt characters
        if trimmed == "$"
            || trimmed == "❯"
            || trimmed == "%"
            || trimmed == "#"
            || trimmed == ">"
            || trimmed == ">>>"
        {
            return true;
        }
        // Lines ending with $, ❯ but with short length (likely prompt)
        if trimmed.len() <= 5
            && (trimmed.ends_with('$')
                || trimmed.ends_with('❯')
                || trimmed.ends_with('#')
                || trimmed.ends_with('%'))
        {
            return true;
        }
        break; // Only check the last non-empty line
    }
    false
}

/// Strip ANSI escape sequences from a string.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_escape = false;
    for c in s.chars() {
        if in_escape {
            if c.is_ascii_alphabetic() {
                in_escape = false;
            }
            continue;
        }
        if c == '\x1b' {
            in_escape = true;
            continue;
        }
        out.push(c);
    }
    out
}

/// Extract meaningful text from a Claude Code modal capture.
///
/// Strips box-drawing characters, control characters, and lines that are
/// purely decorative (separators, blank lines with only box-drawing glyphs).
fn extract_modal_text(s: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in s.lines() {
        let trimmed = line.trim();

        // Skip lines that contain only box-drawing + whitespace
        if trimmed
            .chars()
            .all(|c| c.is_whitespace() || BOX_DRAWING.contains(&c))
        {
            continue;
        }

        // Skip the "Press q to close" / "q to close" instruction line
        if trimmed.to_lowercase().contains("q to close")
            || trimmed.to_lowercase().contains("press ")
        {
            continue;
        }

        // Strip remaining box-drawing glyphs from content lines
        let cleaned: String = trimmed
            .chars()
            .filter(|c| !BOX_DRAWING.contains(c) && !c.is_control())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        if !cleaned.is_empty() {
            lines.push(cleaned);
        }
    }
    lines.join("\n")
}

/// Extract key-value pairs from a Claude Code modal capture.
fn extract_kv_rows(s: &str, exclude_keys: &[&str]) -> Vec<(String, String)> {
    let clean = strip_ansi(s);
    let mut rows = Vec::new();

    for line in clean.lines() {
        let trimmed = line.trim();

        if trimmed.is_empty()
            || trimmed
                .chars()
                .all(|c| c.is_whitespace() || BOX_DRAWING.contains(&c))
        {
            continue;
        }

        let cleaned: String = trimmed
            .chars()
            .filter(|c| !BOX_DRAWING.contains(c) && !c.is_control())
            .collect();
        let cleaned = cleaned.trim();

        if cleaned
            .split_whitespace()
            .all(|w| matches!(w, "Settings" | "Status" | "Config" | "Usage" | "Stats"))
            || cleaned.eq_ignore_ascii_case("status")
            || cleaned.eq_ignore_ascii_case("usage")
        {
            continue;
        }

        if cleaned.to_lowercase().contains("q to close")
            || cleaned.to_lowercase().contains("press ")
            || cleaned.to_lowercase().contains("esc to")
            || cleaned.to_lowercase().contains("esc ")
        {
            continue;
        }

        if let Some((key, val)) = cleaned.split_once(':') {
            let k = key.trim();
            let v = val.trim();
            if !k.is_empty() && !exclude_keys.contains(&k) {
                rows.push((k.to_string(), v.to_string()));
            }
        }
    }

    rows
}

const BOX_DRAWING: &[char] = &[
    '─', '━', '│', '┃', '┄', '┅', '┆', '┇', '┈', '┉', '┊', '┋', '┌', '┍', '┎', '┏', '┐', '┑', '┒',
    '┓', '└', '┕', '┖', '┗', '┘', '┙', '┚', '┛', '├', '┝', '┞', '┟', '┠', '┡', '┢', '┣', '┤', '┥',
    '┦', '┧', '┨', '┩', '┪', '┫', '┬', '┭', '┮', '┯', '┰', '┱', '┲', '┳', '┴', '┵', '┶', '┷', '┸',
    '┹', '┺', '┻', '┼', '┽', '┾', '┿', '╀', '╁', '╂', '╃', '╄', '╅', '╆', '╇', '╈', '╉', '╊', '╋',
    '╌', '╍', '╎', '╏', '═', '║', '╒', '╓', '╔', '╕', '╖', '╗', '╘', '╙', '╚', '╛', '╜', '╝', '╞',
    '╟', '╠', '╡', '╢', '╣', '╤', '╥', '╦', '╧', '╨', '╩', '╪', '╫', '╬', '╭', '╮', '╯', '╰', '╱',
    '╲', '╳', '╴', '╵', '╶', '╷', '╸', '╹', '╺', '╻', '╼', '╽', '╾', '╿',
];

/// Transcribe an OGG voice message using OpenAI's gpt-4o-transcribe model.
/// What the fold planner decided about one batch of session output.
#[derive(Default)]
struct BatchFolds {
    /// `tool_use_id`s to skip — a folded call's result goes with it.
    skip: HashSet<String>,
    /// Groups this batch touched, for counter refreshes afterwards.
    touched: Vec<FoldKey>,
    /// Fold key per complete call, so an anchor can be bound to its message.
    keys: HashMap<String, FoldKey>,
}

/// Decide which tool calls of `group` are repeats of one already on the chat.
///
/// Folding is decided up front because the repeats must never reach the IM at
/// all — once sent they cannot be taken back. Only complete call+result pairs
/// fold: a call whose result has not arrived yet cannot be compared on both
/// halves, and a call whose output changed is news rather than a repeat.
///
/// Pure apart from the folder bookkeeping, so the pairing and skip rules can be
/// tested without standing up a server or an IM.
fn plan_folds(group: &[&NewMessage], folder: &mut ChatterFolder, chat: (i64, i64)) -> BatchFolds {
    use atim_core::message::ContentType;

    // First non-empty result per call id — a result with no text carries
    // nothing to compare, and images come through on their own entry.
    let mut result_at: HashMap<&str, usize> = HashMap::new();
    for (i, m) in group.iter().enumerate() {
        if m.content_type == ContentType::ToolResult
            && !m.text.is_empty()
            && let Some(tuid) = m.tool_use_id.as_deref()
        {
            result_at.entry(tuid).or_insert(i);
        }
    }

    // Group the complete pairs, in batch order so "the first" is the earliest.
    let mut keys: HashMap<String, FoldKey> = HashMap::new();
    let mut by_key: HashMap<FoldKey, Vec<String>> = HashMap::new();
    for m in group {
        if m.content_type != ContentType::ToolUse || !foldable(m.tool_name.as_deref()) {
            continue;
        }
        let Some(tuid) = m.tool_use_id.as_deref() else {
            continue;
        };
        let Some(&ri) = result_at.get(tuid) else {
            continue;
        };
        let key = FoldKey::new(chat, m.tool_name.as_deref(), &m.text, &group[ri].text);
        keys.insert(tuid.to_string(), key.clone());
        by_key.entry(key).or_default().push(tuid.to_string());
    }

    // Show the first of each run of identical calls, fold the rest.
    let mut skip = HashSet::new();
    let mut touched = Vec::new();
    for (key, use_ids) in &by_key {
        touched.push(key.clone());
        let show_first = matches!(folder.observe(key, use_ids.len()), FoldPlan::ShowFirst);
        for tuid in use_ids.iter().skip(if show_first { 1 } else { 0 }) {
            skip.insert(tuid.clone());
        }
    }

    BatchFolds {
        skip,
        touched,
        keys,
    }
}

/// Inbound lanes, one per chat: `(sender, last used)`.
type InboundLanes = Arc<Mutex<HashMap<i64, (mpsc::UnboundedSender<ImEvent>, std::time::Instant)>>>;

/// How long an idle lane is kept before its worker is allowed to finish.
const LANE_IDLE: std::time::Duration = std::time::Duration::from_secs(600);

/// Steps to move the cursor onto the option that trusts the folder.
///
/// Positive means Down, negative Up, `0` that it is already selected. `None`
/// when the options cannot be read out of the pane.
///
/// Claude Code's layout is not stable across versions. 2.1.x lists "No, exit"
/// first and parks the cursor on it, so a bare Enter *declines* and kills the
/// agent that was just started. Older builds listed the trusting option first,
/// where a bare Enter was right. Reading the options instead of assuming a
/// version covers both — and survives the next reshuffle.
fn trust_cursor_steps(pane: &str) -> Option<i32> {
    let lines: Vec<&str> = pane.lines().collect();

    // The hint line under the options is the most stable anchor this dialog
    // has; everything else above it is prose that may change.
    let footer = lines.iter().position(|l| l.contains("Enter to confirm"))?;

    // The options are the last run of non-empty lines above it. Blank lines
    // between the options and the footer are padding, not the end of the block.
    let mut options: Vec<&str> = Vec::new();
    for line in lines[..footer].iter().rev() {
        if line.trim().is_empty() {
            if options.is_empty() {
                continue;
            }
            break;
        }
        options.push(line);
    }
    // Collected bottom-up; the cursor arithmetic below needs top-down.
    options.reverse();
    if options.len() < 2 {
        return None;
    }

    let cursor = options.iter().position(|l| l.contains('❯'))?;
    let trusting = options.iter().position(|l| is_affirmative_option(l))?;

    Some(i32::try_from(trusting).ok()? - i32::try_from(cursor).ok()?)
}

/// Whether an option line is the one that trusts the folder.
///
/// The block above the options may be collected along with them (there is no
/// blank line separating the prose from the list), and that prose can contain
/// the word "yes" too. So require the line to *start* with it, once the cursor
/// marker and any list numbering are out of the way.
fn is_affirmative_option(line: &str) -> bool {
    let s = line.trim_start_matches(['❯', ' ', '\t']);
    let s = s
        .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ')')
        .trim_start();
    s.to_lowercase().starts_with("yes")
}

/// Bucket a chat for the tool-output governor.
///
/// Both ends derive it from the same `MessageTarget` — the session output side
/// builds one from the chat binding, the inbound side has one from the IM — so
/// the user speaking up ends the run that is holding their output back.
fn storm_key(target: &MessageTarget) -> (i64, i64) {
    (target.chat_id.0, target.thread_id.map(|t| t.0).unwrap_or(0))
}

/// Hand `event` to its chat's lane, starting one on first use.
///
/// A chat gets exactly one worker draining its events in arrival order, so
/// ordering within a conversation is preserved while different conversations
/// proceed independently. Evicting an idle lane drops its sender, which lets
/// the worker finish.
///
/// The handler is passed in rather than reaching for `Server` so the lane
/// behaviour — one worker per chat, FIFO within it, eviction — can be tested on
/// its own.
async fn dispatch_inbound<H, F>(lanes: &InboundLanes, event: ImEvent, handle: H)
where
    H: Fn(ImEvent) -> F + Clone + Send + Sync + 'static,
    F: std::future::Future<Output = Result<()>> + Send + 'static,
{
    let chat = event.target.chat_id.0;
    let now = std::time::Instant::now();
    let tx = {
        let mut map = lanes.lock().await;
        map.retain(|_, (_, seen)| now.duration_since(*seen) < LANE_IDLE);
        if let Some((tx, seen)) = map.get_mut(&chat) {
            *seen = now;
            tx.clone()
        } else {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let handle = handle.clone();
            tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    if let Err(e) = handle(ev).await {
                        tracing::error!("handle_im_event error: {e}");
                    }
                }
                // Ends when the lane is evicted and its sender dropped.
            });
            map.insert(chat, (tx.clone(), now));
            tx
        }
    };
    if tx.send(event).is_err() {
        tracing::warn!("[pipe] inbound lane for chat {chat} is gone; dropping event");
    }
}

/// Transcribe a voice note and report it back to the chat.
///
/// Runs off the main event loop: the OpenAI call takes seconds, and holding the
/// loop open for it would stall every other inbound message. Nothing here
/// touches the runtime state, so it is safe alongside the event loop. Takes
/// cloned handles rather than `Arc<Server>` so the caller can spawn it from a
/// `&self` method.
async fn run_voice_transcription(
    im: Arc<dyn ImAdapter>,
    target: MessageTarget,
    api_key: String,
    base_url: String,
    audio_data: Vec<u8>,
) {
    let status_msg = im
        .send_message(&target, "🎤 Transcribing voice message...")
        .await;

    let body = match transcribe_voice(&api_key, &base_url, &audio_data).await {
        Ok(text) if text.is_empty() => "🎤 Transcription returned empty text.".to_string(),
        Ok(text) => format!("🎤 *Transcribed:*\n{text}"),
        Err(e) => {
            tracing::error!("Voice transcription failed: {e}");
            format!("🎤 Transcription failed: {e}")
        }
    };

    if let Ok(mid) = status_msg {
        let _ = im.edit_message(&target, &mid, &body).await;
    }
}

/// Capture a terminal window and send it to the chat as a photo.
///
/// Runs off the main event loop for the same reason as
/// [`run_voice_transcription`]: rendering and uploading a terminal PNG is slow,
/// and it touches no runtime state.
/// Expand a leading `~` in a `/send` argument.
fn expand_send_path(raw: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if raw == "~" {
        return home.unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

async fn send_screenshot(
    tmux: TerminalMgr,
    im: Arc<dyn ImAdapter>,
    target: MessageTarget,
    window_id: WindowId,
) {
    let _ = im.send_chat_action(&target).await;
    match tmux.screenshot(&window_id).await {
        Ok(png_data) => {
            tracing::info!("Screenshot generated: {} bytes", png_data.len());
            if let Err(e) = im.send_photo(&target, "terminal.png", &png_data).await {
                tracing::error!("Failed to send screenshot: {e}");
            }
        }
        Err(e) => {
            let msg = format!("Screenshot failed: {e}");
            let _ = im.send_message(&target, &msg).await;
        }
    }
}

async fn transcribe_voice(api_key: &str, base_url: &str, audio_data: &[u8]) -> Result<String> {
    let url = format!("{}/audio/transcriptions", base_url.trim_end_matches('/'));

    let part = reqwest::multipart::Part::bytes(audio_data.to_vec())
        .file_name("voice.ogg")
        .mime_str("audio/ogg")
        .map_err(|e| atim_core::error::Error::Config(format!("mime error: {e}")))?;

    let form = reqwest::multipart::Form::new()
        .text("model", "gpt-4o-transcribe")
        .part("file", part);

    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .multipart(form)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| {
            atim_core::error::Error::Telegram(format!("transcription request failed: {e}"))
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(atim_core::error::Error::Telegram(format!(
            "transcription API error (HTTP {status}): {body}"
        )));
    }

    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| atim_core::error::Error::Telegram(format!("transcription JSON parse: {e}")))?;

    Ok(json["text"].as_str().unwrap_or("").to_string())
}

/// Truncate a label to `max` characters (not bytes), adding an ellipsis.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Map an interactive UI kind to a display-friendly name.
fn ui_display_name(kind: UiKind) -> &'static str {
    match kind {
        UiKind::AskUserQuestion => "Ask user",
        UiKind::ExitPlanMode => "Plan review",
        UiKind::PermissionPrompt => "Permission request",
        UiKind::BashApproval => "Bash approval",
        UiKind::RestoreCheckpoint => "Restore checkpoint",
        UiKind::Settings => "Settings",
        UiKind::Unknown => "Interactive prompt",
    }
}

/// Truncate UI content for the message preview.
fn truncate_ui_content(content: &str, max_len: usize) -> String {
    let stripped = strip_ansi(content);
    if stripped.len() <= max_len {
        stripped
    } else {
        let end = stripped.floor_char_boundary(max_len);
        format!("{}...", &stripped[..end])
    }
}

/// Extract option lines from AskUserQuestion content.
///
/// Options typically appear as:
///   ❯ 1. Option A
///     2. Option B
///     3. Option C
/// or:
///   ☐ Option A
///   ☐ Option B
fn extract_options(content: &str) -> Vec<String> {
    let mut options = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        // Match numbered options: "❯ 1. Foo", "  2. Bar", "☐ Foo"
        if let Some(rest) = trimmed.strip_prefix('❯').map(|s| s.trim())
            && let Some(opt) = rest.strip_prefix(|c: char| c.is_ascii_digit())
            && let Some(opt) = opt.strip_prefix('.').or_else(|| opt.strip_prefix(')'))
        {
            options.push(opt.trim().to_string());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(|c: char| c.is_ascii_digit())
            && let Some(opt) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))
        {
            let opt = opt.trim();
            if !opt.is_empty() && !opt.starts_with('·') {
                options.push(opt.to_string());
                continue;
            }
        }
        // Match checkbox options: "☐ Foo", "✔ Foo"
        if trimmed.starts_with('☐') || trimmed.starts_with('✔') || trimmed.starts_with('☒') {
            options.push(trimmed[4..].trim().to_string());
            continue;
        }
    }
    options
}

/// Build a session-lifecycle prompt card: a primary action + "New Session"
/// equal-width pair, then a full-width danger Cancel button.
fn lifecycle_prompt_card(
    text: String,
    main_label: &str,
    main_cb: String,
    new_label: &str,
    new_cb: String,
    cancel_cb: String,
) -> Card {
    Card::builder()
        .header("⚠️ Session", "orange")
        .markdown(text)
        .actions_equal(vec![
            CardButton::primary(main_label, main_cb),
            CardButton::primary(new_label, new_cb),
        ])
        .actions_equal(vec![CardButton::danger("❌ Cancel", cancel_cb)])
        .build()
}

/// Truncate a long option label to ~45 chars, ending on a UTF-8 char boundary.
fn truncate_btn_label(opt: &str) -> String {
    if opt.len() <= 45 {
        return opt.to_string();
    }
    format!(
        "{}…",
        &opt[..opt
            .char_indices()
            .nth(42)
            .map(|(j, _)| j)
            .unwrap_or(opt.len())]
    )
}

/// Build a card for an interactive UI detected in the agent's terminal.
fn ui_to_card(ui: &InteractiveUi) -> Card {
    let mut card = Card::builder()
        .header(format!("🧭 {}", ui_display_name(ui.kind)), "blue")
        .markdown(truncate_ui_content(&ui.content, 200));

    match ui.kind {
        UiKind::AskUserQuestion => {
            let options = extract_options(&ui.content);
            if options.is_empty() {
                // Fallback: generic Up/Down + Select/Cancel equals pairs
                card = card
                    .actions_equal(vec![
                        CardButton::default("⬆ Up", "ui:up"),
                        CardButton::default("⬇ Down", "ui:down"),
                    ])
                    .actions_equal(vec![
                        CardButton::primary("✔ Select", "ui:enter"),
                        CardButton::danger("✖ Cancel", "ui:esc"),
                    ]);
            } else {
                // Each option as an equal-width button pair — ui:select:<index>
                // is translated by the handler to Down×N + Enter.
                let option_btns: Vec<CardButton> = options
                    .into_iter()
                    .enumerate()
                    .map(|(i, opt)| {
                        CardButton::default(truncate_btn_label(&opt), format!("ui:select:{i}"))
                    })
                    .collect();
                for pair in option_btns.chunks(2) {
                    card = card.actions_equal(pair.to_vec());
                }
                card = card.actions(vec![CardButton::danger("✖ Cancel", "ui:esc")]);
            }
        }
        UiKind::ExitPlanMode => {
            card = card
                .actions_equal(vec![
                    CardButton::default("⬆ Up", "ui:up"),
                    CardButton::default("⬇ Down", "ui:down"),
                ])
                .actions_equal(vec![
                    CardButton::primary("✔ Select", "ui:enter"),
                    CardButton::danger("✖ Cancel", "ui:esc"),
                ]);
        }
        UiKind::PermissionPrompt | UiKind::BashApproval => {
            card = card
                .actions_equal(vec![
                    CardButton::primary("✔ Yes", "ui:yes"),
                    CardButton::danger("✖ No", "ui:no"),
                ])
                .actions(vec![CardButton::danger("✖ Cancel", "ui:esc")]);
        }
        UiKind::RestoreCheckpoint => {
            card = card
                .actions_equal(vec![
                    CardButton::default("⬆ Up", "ui:up"),
                    CardButton::default("⬇ Down", "ui:down"),
                ])
                .actions_equal(vec![
                    CardButton::primary("✔ Restore", "ui:enter"),
                    CardButton::danger("✖ Skip", "ui:esc"),
                ]);
        }
        UiKind::Settings => {
            card = card
                .actions_equal(vec![
                    CardButton::default("⬆ Up", "ui:up"),
                    CardButton::default("⬇ Down", "ui:down"),
                ])
                .actions_equal(vec![
                    CardButton::primary("✔ Select", "ui:enter"),
                    CardButton::danger("Esc", "ui:esc"),
                ]);
        }
        UiKind::Unknown => {
            card = card.actions(vec![CardButton::danger("Esc", "ui:esc")]);
        }
    }

    card.build()
}

/// Handle a UI navigation callback by sending the corresponding key to the session.
async fn handle_ui_callback(
    tmux: &TerminalMgr,
    window_id: &str,
    callback_data: &str,
) -> Result<()> {
    let wid = WindowId(window_id.to_string());
    match callback_data {
        "ui:up" => tmux.send_key(&wid, "Up").await?,
        "ui:down" => tmux.send_key(&wid, "Down").await?,
        "ui:enter" => tmux.send_key(&wid, "Enter").await?,
        "ui:esc" => tmux.send_key(&wid, "Escape").await?,
        "ui:yes" => {
            tmux.send_key(&wid, "Enter").await?; // Enter to select Yes
        }
        "ui:no" => {
            tmux.send_key(&wid, "Tab").await?; // Tab to No, then Enter
            tmux.send_key(&wid, "Enter").await?;
        }
        s if s.starts_with("ui:select:") => {
            // Navigate to option index then press Enter
            let idx: usize = s[10..].parse().unwrap_or(0);
            // First option is already selected (❯), so press Down for each index > 0
            for _ in 0..idx {
                tmux.send_key(&wid, "Down").await?;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            tmux.send_key(&wid, "Enter").await?;
        }
        _ => {}
    }
    Ok(())
}

/// Key of the conversation that owns a pending picker (directory browser,
/// session picker, window picker).
///
/// Pickers capture plain text, so the state must never be shared between
/// chats: a picker opened in one chat would otherwise swallow messages meant
/// for the sessions bound to the user's other chats.
fn browser_key(user_id: i64, target: &MessageTarget, thread_id: i64) -> BrowserKey {
    BrowserKey::new(user_id, target.chat_id.0, thread_id)
}

/// Query zoxide for the best matching directory.
///
/// Runs `z query <text>` and returns the first matching path, or `None`
/// if zoxide isn't installed or finds no match.
async fn zoxide_query(text: &str) -> anyhow::Result<Option<PathBuf>> {
    let output = tokio::process::Command::new("zoxide")
        .arg("query")
        .arg(text)
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("zoxide query failed: {e}"))?;

    if output.status.success() {
        let path_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !path_str.is_empty() {
            return Ok(Some(PathBuf::from(path_str)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use atim_core::card::{ActionLayout, CardElement};
    use std::collections::HashMap;

    #[test]
    fn test_session_matches_window_dir() {
        assert_eq!(cwd_slug("/home/dev/code/tsdb"), "-home-dev-code-tsdb");
        assert_eq!(cwd_slug("/home/dev/code/tsdb/"), "-home-dev-code-tsdb");

        // The window's own project directory matches.
        assert!(session_matches_window_dir(
            "-home-dev-code-tsdb",
            "/home/dev/code/tsdb",
            None
        ));
        // An SDK worker from another checkout does not.
        assert!(!session_matches_window_dir(
            "-home-dev-opt-apse-releases-656263f",
            "/home/dev/code/tsdb",
            None
        ));
        // A window that moved to a new checkout accepts the pane's directory.
        assert!(session_matches_window_dir(
            "-home-x-newdir",
            "/home/x/old",
            Some("/home/x/newdir")
        ));
        // An empty pane path is ignored.
        assert!(!session_matches_window_dir(
            "-home-x-other",
            "/home/x/old",
            Some("")
        ));
    }

    #[test]
    fn test_expand_send_path_expands_home_only_at_the_front() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if let Some(home) = home {
            assert_eq!(expand_send_path("~/notes.md"), home.join("notes.md"));
            assert_eq!(expand_send_path("~"), home);
        }
        // A `~` inside the path is a literal character, not a home marker.
        assert_eq!(
            expand_send_path("/tmp/~backup/x"),
            PathBuf::from("/tmp/~backup/x")
        );
        assert_eq!(
            expand_send_path("relative.png"),
            PathBuf::from("relative.png")
        );
    }

    #[test]
    fn test_question_card_puts_option_details_in_the_body() {
        let q = serde_json::json!({
            "question": "即将运行本次改动相关的单元测试，是否应用？",
            "header": "测试执行",
            "options": [
                {
                    "label": "应用",
                    "description": "立即执行 (Recommended)\n运行三个相关 spec，验证 OAuth 无 state 兜底逻辑。"
                },
                {
                    "label": "跳过",
                    "description": "本次不执行\n不运行测试，直接进行构建验证。"
                }
            ]
        });
        let card = Server::build_question_card(&q, 0, 1);

        let markdown = card
            .elements
            .iter()
            .find_map(|e| match e {
                CardElement::Markdown(text) => Some(text.clone()),
                _ => None,
            })
            .expect("markdown body");
        assert!(markdown.contains("1. 应用"));
        assert!(markdown.contains("立即执行 (Recommended)"));
        assert!(markdown.contains("运行三个相关 spec"));
        assert!(markdown.contains("2. 跳过"));
        assert!(markdown.contains("不运行测试"));

        let buttons: Vec<&str> = card
            .elements
            .iter()
            .flat_map(|e| match e {
                CardElement::Actions { buttons, .. } => {
                    buttons.iter().map(|b| b.text.as_str()).collect::<Vec<_>>()
                }
                _ => Vec::new(),
            })
            .collect();
        assert!(buttons.contains(&"1. 应用"));
        assert!(buttons.contains(&"2. 跳过"));
        // The description must not leak back into the button text.
        assert!(!buttons.iter().any(|b| b.contains('…')));
    }

    #[test]
    fn test_answered_question_card_shows_the_selection_without_buttons() {
        let q = serde_json::json!({
            "question": "是否应用？",
            "options": [
                {"label": "应用", "description": "立即执行"},
                {"label": "跳过", "description": "不执行"}
            ]
        });
        let card = Server::build_answered_question_card(&q, 1);

        assert_eq!(
            card.header.as_ref().map(|h| h.title.as_str()),
            Some("✅ Question")
        );
        let markdown = card
            .elements
            .iter()
            .find_map(|e| match e {
                CardElement::Markdown(text) => Some(text.clone()),
                _ => None,
            })
            .expect("markdown body");
        assert!(markdown.contains("是否应用？"));
        assert!(markdown.contains("已选择：**2. 跳过**"));
        // The buttons must be gone after the in-place update.
        assert!(
            !card
                .elements
                .iter()
                .any(|e| matches!(e, CardElement::Actions { .. }))
        );
    }

    #[test]
    fn test_status_session_id_formats() {
        let id = "01a12a4f-fafd-7903-abbf-7ee6d5d3bcbc";
        for status in [
            format!("Session:             {id}"),
            format!("Session ID: {id}"),
        ] {
            assert_eq!(
                SESSION_ID_RE
                    .captures(&status)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str()),
                Some(id)
            );
        }
    }

    #[test]
    fn test_status_session_id_must_be_newly_rendered() {
        let stale = "01a12dd4-7386-7292-a848-ba866b96e126";
        let current = "01a1198d-6e38-7331-b663-1f2f84ec94ff";
        let before = format!("old output\nSession: {stale}\n› Ask Codex to do anything\n");

        assert_eq!(session_id_from_status_capture(&before, &before), None);
        assert_eq!(
            session_id_from_status_capture(&before, &format!("{before}Session: {stale}\n")),
            Some(stale.to_string())
        );
        assert_eq!(
            session_id_from_status_capture(
                &before,
                &format!("{before}/status\nSession: {current}\n")
            ),
            Some(current.to_string())
        );
        assert_eq!(
            session_id_from_status_capture(&before, &format!("Session ID: {current}\nStatus\n")),
            Some(current.to_string())
        );
        assert_eq!(
            session_id_from_status_capture(
                &before,
                &format!("old output\nSession: {stale}\n│ Session: {current} │\n")
            ),
            Some(current.to_string())
        );
        assert_eq!(
            session_id_from_status_capture(
                &before,
                &format!("old output\nSession: {stale}\n/status\n")
            ),
            None
        );
    }

    #[test]
    fn test_make_and_validate_callback_token() {
        let mut contexts = HashMap::new();
        let token = Server::make_callback_token(&mut contexts, 100, -456);
        assert_eq!(contexts.len(), 1);

        let ctx = Server::validate_callback_token(&mut contexts, &token);
        assert_eq!(ctx, Some((100, -456)));
        assert!(contexts.is_empty());
    }

    #[test]
    fn test_callback_token_rejects_stale() {
        let mut contexts = HashMap::new();
        let token = Server::make_callback_token(&mut contexts, 100, -456);
        assert_eq!(contexts.len(), 1);

        // Valid once
        let ctx = Server::validate_callback_token(&mut contexts, &token);
        assert!(ctx.is_some());

        // Stale — already consumed
        let ctx = Server::validate_callback_token(&mut contexts, &token);
        assert!(ctx.is_none());
    }

    #[test]
    fn test_callback_token_rejects_unknown() {
        let mut contexts = HashMap::new();
        let ctx = Server::validate_callback_token(&mut contexts, "deadbeef");
        assert!(ctx.is_none());
    }

    #[test]
    fn test_make_callback_token_different_contexts() {
        let mut contexts = HashMap::new();
        let t1 = Server::make_callback_token(&mut contexts, 100, -456);
        let t2 = Server::make_callback_token(&mut contexts, 200, -456);
        assert_ne!(t1, t2);
        assert_eq!(contexts.len(), 2);
    }

    #[test]
    fn test_callback_token_embedded_format() {
        let mut contexts = HashMap::new();
        let token = Server::make_callback_token(&mut contexts, 100, -456);

        // Simulate building the callback_data string
        let callback_data = format!("cb:{token}:bind:@0");
        assert!(callback_data.starts_with("cb:"));
        assert!(callback_data.ends_with(":bind:@0"));

        // Extract token back
        let extracted = callback_data
            .strip_prefix("cb:")
            .and_then(|s| s.split(':').next())
            .unwrap();
        let ctx = Server::validate_callback_token(&mut contexts, extracted);
        assert_eq!(ctx, Some((100, -456)));
    }

    #[test]
    fn test_strip_ansi_basic() {
        assert_eq!(strip_ansi("hello"), "hello");
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_ansi("\x1b[1mbold\x1b[22m"), "bold");
    }

    #[test]
    fn test_extract_modal_text_usage() {
        let input = "╭──────────────────────╮\n│ Usage                │\n├──────────────────────┤\n│ Input tokens    1234 │\n│ Output tokens   5678 │\n│ Total tokens   6912  │\n│ Cost           $0.12 │\n├──────────────────────┤\n│ Press q to close     │\n╰──────────────────────╯\n";
        let result = extract_modal_text(input);
        assert!(result.contains("Usage"));
        assert!(result.contains("Input tokens 1234"));
        assert!(result.contains("Cost"));
        assert!(!result.to_lowercase().contains("q to close"));
        assert!(!result.contains("╭"));
    }

    #[test]
    fn test_extract_modal_text_with_ansi() {
        let input = "\x1b[32m╭──────────────────────╮\n\x1b[0m│ \x1b[1mStatus\x1b[0m                │\n├──────────────────────┤\n│ Mode: Normal         │\n│ Messages: 42         │\n╰──────────────────────╯\n";
        // strip_ansi first, then extract
        let cleaned = strip_ansi(input);
        let result = extract_modal_text(&cleaned);
        assert!(result.contains("Status"));
        assert!(result.contains("Mode: Normal"));
        assert!(result.contains("Messages: 42"));
    }

    #[test]
    fn test_extract_modal_text_empty() {
        assert_eq!(extract_modal_text(""), "");
        assert_eq!(extract_modal_text("╭─╮\n│ │\n╰─╯"), "");
    }

    #[test]
    fn test_extract_kv_rows_basic() {
        let input = "Settings Status Config Usage Stats\nStatus\nVersion: 2.1.152\nSession name: add-nerd-font-support\nModel: deepseek-chat\nEsc to cancel";
        let rows = extract_kv_rows(input, &["Auth token", "Setting sources", "API key"]);
        assert!(rows.iter().any(|(k, _)| k == "Version"));
        assert!(rows.iter().any(|(_, v)| v == "2.1.152"));
        assert!(rows.iter().any(|(k, _)| k == "Model"));
        assert!(!rows.iter().any(|(k, _)| k == "Auth token"));
    }

    #[test]
    fn test_extract_kv_rows_filters_diagnostics() {
        let input = "Status\nVersion: 2.1.152\nSession name: test\n⚠ installMethod is native\nbut claude not found";
        let rows = extract_kv_rows(input, &["Auth token", "Setting sources", "API key"]);
        assert!(rows.iter().any(|(k, _)| k == "Version"));
        assert_eq!(rows.len(), 2); // only Version and Session name
    }

    #[test]
    fn test_extract_kv_rows_usage() {
        let input = "Usage\nInput tokens: 1234\nOutput tokens: 5678\nTotal tokens: 6912\nCost: $0.12\nPress q to close";
        let rows = extract_kv_rows(input, &[]);
        assert!(rows.iter().any(|(k, _)| k == "Input tokens"));
        assert!(rows.iter().any(|(_, v)| v == "1234"));
        assert!(rows.iter().any(|(k, _)| k == "Cost"));
        assert_eq!(rows.len(), 4);
    }

    #[test]
    fn test_extract_kv_rows_empty() {
        assert_eq!(extract_kv_rows("", &[]).len(), 0);
    }

    #[test]
    fn test_ui_display_name_all_kinds() {
        assert_eq!(ui_display_name(UiKind::AskUserQuestion), "Ask user");
        assert_eq!(
            ui_display_name(UiKind::PermissionPrompt),
            "Permission request"
        );
        assert_eq!(ui_display_name(UiKind::BashApproval), "Bash approval");
        assert_eq!(ui_display_name(UiKind::ExitPlanMode), "Plan review");
        assert_eq!(
            ui_display_name(UiKind::RestoreCheckpoint),
            "Restore checkpoint"
        );
        assert_eq!(ui_display_name(UiKind::Settings), "Settings");
        assert_eq!(ui_display_name(UiKind::Unknown), "Interactive prompt");
    }

    #[test]
    fn test_ui_to_card_permission() {
        let ui = InteractiveUi {
            kind: UiKind::PermissionPrompt,
            content: "Do you want to proceed?".to_string(),
        };
        let card = ui_to_card(&ui);
        let CardElement::Actions { buttons, layout } = &card.elements[1] else {
            panic!("expected Actions element");
        };
        assert_eq!(*layout, ActionLayout::EqualColumns);
        assert_eq!(buttons[0].text, "✔ Yes");
        assert_eq!(buttons[0].variant, ButtonVariant::Primary);
        assert_eq!(buttons[0].value, "ui:yes");
        assert_eq!(buttons[1].text, "✖ No");
        assert_eq!(buttons[1].variant, ButtonVariant::Danger);
    }

    #[test]
    fn test_ui_to_card_ask_question() {
        let ui = InteractiveUi {
            kind: UiKind::AskUserQuestion,
            content: "Choose an option:".to_string(),
        };
        let card = ui_to_card(&ui);
        let CardElement::Actions { buttons, layout } = &card.elements[1] else {
            panic!("expected Actions element");
        };
        assert_eq!(*layout, ActionLayout::EqualColumns);
        assert_eq!(buttons[0].text, "⬆ Up");
        assert_eq!(buttons[1].text, "⬇ Down");
    }

    #[test]
    fn test_ui_to_card_unknown() {
        let ui = InteractiveUi {
            kind: UiKind::Unknown,
            content: "something".to_string(),
        };
        let card = ui_to_card(&ui);
        let CardElement::Actions { buttons, layout } = &card.elements[1] else {
            panic!("expected Actions element");
        };
        assert_eq!(*layout, ActionLayout::Row);
        assert_eq!(buttons[0].text, "Esc");
    }

    #[test]
    fn test_truncate_ui_content_short() {
        let result = truncate_ui_content("short text", 100);
        assert_eq!(result, "short text");
    }

    #[test]
    fn test_truncate_ui_content_long() {
        let long = "a".repeat(500);
        let result = truncate_ui_content(&long, 200);
        assert_eq!(result.len(), 203); // 200 + "..."
        assert!(result.ends_with("..."));
    }

    #[test]
    fn test_truncate_ui_strips_ansi() {
        let input = "\x1B[32mHello\x1B[0m World";
        let result = truncate_ui_content(input, 100);
        assert_eq!(result, "Hello World");
    }

    // ─── Core path integration tests ───────────────────────────
    //
    // These tests exercise the key routing/binding paths without tmux or
    // IM backends. They construct RuntimeState directly and verify that
    // the correct window/chat_binding is resolved.

    fn make_test_runtime() -> RuntimeState {
        let mut rt = RuntimeState::default();
        rt.window_bindings.insert(
            "@1".into(),
            WindowBinding {
                window_id: "@1".into(),
                session_id: "ses_test".into(),
                cwd: "/home/user/project".into(),
                agent_type: "claude".into(),
                window_name: "test-window".into(),
            },
        );
        rt.window_bindings.insert(
            "@2".into(),
            WindowBinding {
                window_id: "@2".into(),
                session_id: "ses_other".into(),
                cwd: "/home/user/other".into(),
                agent_type: "claude".into(),
                window_name: "other-window".into(),
            },
        );
        rt.chat_bindings = vec![
            ChatBinding {
                user_id: 100,
                thread_id: 200,
                chat_id: 200,
                display_name: "test-window".into(),
                group_chat_id: None,
                topic_name: None,
                session_id: "ses_test".into(),
                reply_at_only: false,
            },
            ChatBinding {
                user_id: 100,
                thread_id: 300,
                chat_id: 300,
                display_name: "other-window".into(),
                group_chat_id: None,
                topic_name: None,
                session_id: "ses_other".into(),
                reply_at_only: false,
            },
        ];
        rt.sessions.insert(
            "ses_test".into(),
            SessionInfo {
                session_id: "ses_test".into(),
                cwd: "/home/user/project".into(),
                agent_type: "claude".into(),
            },
        );
        rt.sessions.insert(
            "ses_other".into(),
            SessionInfo {
                session_id: "ses_other".into(),
                cwd: "/home/user/other".into(),
                agent_type: "claude".into(),
            },
        );
        rt
    }

    #[test]
    fn test_session_id_regex_matches_claude_and_codex_status() {
        let sid = "01a13829-6833-7862-b162-81f4c7255141";
        for status in [
            format!("Session ID: {sid}"),
            format!("  Session:             {sid}\n"),
        ] {
            assert_eq!(
                SESSION_ID_RE
                    .captures(&status)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str()),
                Some(sid)
            );
        }
        assert!(
            SESSION_ID_RE
                .captures("Previous Session: 01a13829-6833-7862-b162-81f4c7255141")
                .is_none()
        );
        let history = format!("Session: 01a12f0a-0d32-7473-be37-20566102025b\nSession: {sid}");
        assert_eq!(
            SESSION_ID_RE
                .captures_iter(&history)
                .last()
                .and_then(|c| c.get(1))
                .map(|m| m.as_str()),
            Some(sid)
        );
    }

    #[test]
    fn test_resolve_window_binding_by_user_thread() {
        let rt = make_test_runtime();
        let wb = rt.resolve_window_binding(100, 200).unwrap();
        assert_eq!(wb.window_id, "@1");
        assert_eq!(wb.cwd, "/home/user/project");
    }

    #[test]
    fn test_resolve_window_binding_nonexistent_user() {
        let rt = make_test_runtime();
        assert!(rt.resolve_window_binding(999, 200).is_none());
    }

    #[test]
    fn test_resolve_window_binding_empty_session_id() {
        let mut rt = make_test_runtime();
        rt.chat_bindings.push(ChatBinding {
            user_id: 200,
            thread_id: 400,
            chat_id: 400,
            display_name: "unbound".into(),
            group_chat_id: None,
            topic_name: None,
            session_id: String::new(),
            reply_at_only: false,
        });
        assert!(rt.resolve_window_binding(200, 400).is_none());
    }

    #[test]
    fn test_resolve_window_binding_multiple_chats_same_window() {
        let mut rt = make_test_runtime();
        rt.chat_bindings.push(ChatBinding {
            user_id: 100,
            thread_id: 201,
            chat_id: 201,
            display_name: "test-window-2".into(),
            group_chat_id: None,
            topic_name: None,
            session_id: "ses_test".into(),
            reply_at_only: false,
        });
        // Both chat bindings should resolve to the same window
        let wb1 = rt.resolve_window_binding(100, 200).unwrap();
        let wb2 = rt.resolve_window_binding(100, 201).unwrap();
        assert_eq!(wb1.window_id, wb2.window_id);
    }

    #[test]
    fn test_session_map_changed_updates_stale_chat_binding() {
        let mut rt = make_test_runtime();
        // Simulate a stale chat_binding with an old session_id
        // (same display_name as the window, but old session UUID)
        rt.chat_bindings.push(ChatBinding {
            user_id: 300,
            thread_id: 500,
            chat_id: 500,
            display_name: "fresh-window".into(),
            group_chat_id: None,
            topic_name: None,
            session_id: "ses_old".into(),
            reply_at_only: false,
        });
        rt.window_bindings.insert(
            "@3".into(),
            WindowBinding {
                window_id: "@3".into(),
                session_id: "ses_new".into(),
                cwd: "/home/user/fresh".into(),
                agent_type: "claude".into(),
                window_name: "fresh-window".into(),
            },
        );

        // Simulate SessionMapChanged logic: update chat_binding when
        // window_binding has new session_id and display_name matches
        let (window_id, session_id) = ("@3", "ses_new");
        if let Some(wb) = rt.window_bindings.get(window_id) {
            let window_name = wb.window_name.clone();
            if let Some(cb) = rt.chat_bindings.iter_mut().find(|cb| {
                cb.display_name == window_name
                    && (cb.session_id.is_empty() || cb.session_id != session_id)
            }) {
                cb.session_id = session_id.to_string();
            }
        }

        let cb = rt
            .chat_bindings
            .iter()
            .find(|cb| cb.user_id == 300 && cb.thread_id == 500)
            .unwrap();
        assert_eq!(
            cb.session_id, "ses_new",
            "stale session_id should be updated"
        );
    }

    #[test]
    fn test_session_map_changed_skips_matching_session() {
        let mut rt = make_test_runtime();

        // Should NOT update because session_id already matches
        let (window_id, session_id) = ("@1", "ses_test");
        if let Some(wb) = rt.window_bindings.get(window_id) {
            let window_name = wb.window_name.clone();
            if let Some(cb) = rt.chat_bindings.iter_mut().find(|cb| {
                cb.display_name == window_name
                    && (cb.session_id.is_empty() || cb.session_id != session_id)
            }) {
                cb.session_id = "should_not_change".into();
            }
        }

        let cb = rt
            .chat_bindings
            .iter()
            .find(|cb| cb.user_id == 100 && cb.thread_id == 200)
            .unwrap();
        assert_eq!(cb.session_id, "ses_test");
    }

    #[test]
    fn test_find_cb_by_user_and_thread() {
        let rt = make_test_runtime();
        // find_cb searches chat_bindings by (user_id, thread_id)
        let cb = rt
            .chat_bindings
            .iter()
            .find(|b| b.user_id == 100 && b.thread_id == 200);
        assert!(cb.is_some());
        assert_eq!(cb.unwrap().display_name, "test-window");
    }

    #[test]
    fn test_window_binding_updated_after_resolve() {
        let mut rt = make_test_runtime();

        // Simulate handle_text_message: find real window by display_name,
        // then update window_binding
        let display_name = "test-window".to_string();
        let real_wid = "@5".to_string();
        let binding = rt
            .chat_bindings
            .iter()
            .find(|b| b.display_name == display_name)
            .cloned()
            .unwrap();

        // Remove stale, insert new
        rt.window_bindings.remove("@1");
        rt.window_bindings.insert(
            real_wid.clone(),
            WindowBinding {
                window_id: real_wid.clone(),
                session_id: binding.session_id.clone(),
                cwd: "/new/cwd".into(),
                agent_type: "claude".into(),
                window_name: binding.display_name.clone(),
            },
        );

        let wb = rt.resolve_window_binding(100, 200).unwrap();
        assert_eq!(wb.window_id, "@5");
        assert_eq!(wb.cwd, "/new/cwd");
    }

    #[test]
    fn test_recover_cwd_fallback_to_jsonl_stale_home() {
        let mut rt = make_test_runtime();
        // Simulate a dead window where cwd equals HOME (stale)
        let home = home::home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        rt.window_bindings.insert(
            "@dead".into(),
            WindowBinding {
                window_id: "@dead".into(),
                session_id: "ses_test".into(),
                cwd: home.clone(),
                agent_type: "claude".into(),
                window_name: "test-window".into(),
            },
        );

        let session_id = "ses_test".to_string();
        let cwd = home.clone();

        // The stale check: if cwd == HOME, use the session store's cwd
        let resolved = if !session_id.is_empty() && (cwd.is_empty() || cwd == home) {
            rt.sessions
                .get(&session_id)
                .map(|si| si.cwd.clone())
                .unwrap_or_else(|| home.clone())
        } else {
            cwd
        };

        assert_eq!(resolved, "/home/user/project");
    }

    #[test]
    fn test_clear_removes_session_id_from_bindings() {
        let mut rt = make_test_runtime();
        let wid = "@1".to_string();

        // Simulate /clear Phase 1: clear session bindings
        let old_sid = {
            let wb = rt.window_bindings.get(&wid).unwrap();
            wb.session_id.clone()
        };
        assert_eq!(old_sid, "ses_test");

        // Clear window_binding session_id
        if let Some(wb) = rt.window_bindings.get_mut(&wid) {
            wb.session_id.clear();
        }
        // Clear all chat_bindings referencing this session_id
        for cb in rt.chat_bindings.iter_mut() {
            if cb.session_id == old_sid {
                cb.session_id.clear();
            }
        }

        assert!(rt.window_bindings.get(&wid).unwrap().session_id.is_empty());
        assert!(
            rt.chat_bindings
                .iter()
                .all(|cb| cb.session_id != "ses_test")
        );
    }

    #[test]
    fn test_rebind_updates_window_binding_session() {
        let mut rt = make_test_runtime();

        // Simulate /rebind: discover new session, update window binding
        let wid = "@1".to_string();
        let new_sid = "ses_new_uuid".to_string();

        if let Some(wb) = rt.window_bindings.get_mut(&wid) {
            wb.session_id = new_sid.clone();
        }

        assert_eq!(
            rt.window_bindings.get(&wid).unwrap().session_id,
            "ses_new_uuid"
        );
    }

    #[test]
    fn test_rebind_updates_chat_binding_session() {
        let mut rt = make_test_runtime();

        // Simulate /rebind: update chat_binding's session_id to match
        let new_sid = "ses_new_uuid".to_string();
        if let Some(cb) = rt
            .chat_bindings
            .iter_mut()
            .find(|cb| cb.user_id == 100 && cb.thread_id == 200)
        {
            cb.session_id = new_sid.clone();
        }

        assert_eq!(
            rt.chat_bindings
                .iter()
                .find(|cb| cb.user_id == 100 && cb.thread_id == 200)
                .unwrap()
                .session_id,
            "ses_new_uuid"
        );
    }

    #[test]
    fn test_rebind_with_display_name_fallback() {
        let mut rt = make_test_runtime();

        // Simulate rebind with a stale display_name that doesn't match
        // any tmux window. The fallback to chat_name should be used.
        let display_name = "atim-12345".to_string(); // stale
        let chat_name = "real-window".to_string(); // actual tmux window name

        // Window exists by chat_name, not display_name
        rt.window_bindings.insert(
            "@10".into(),
            WindowBinding {
                window_id: "@10".into(),
                session_id: "ses_real".into(),
                cwd: "/real/cwd".into(),
                agent_type: "claude".into(),
                window_name: chat_name,
            },
        );

        // Fallback logic: if display_name doesn't find window, try chat_name
        let found_by_display = rt
            .window_bindings
            .values()
            .find(|wb| wb.window_name == display_name);
        assert!(
            found_by_display.is_none(),
            "stale display_name should not match"
        );

        let found_by_chat_name = rt
            .window_bindings
            .values()
            .find(|wb| wb.window_name == "real-window");
        assert!(
            found_by_chat_name.is_some(),
            "chat_name fallback should find window"
        );
    }

    #[test]
    fn test_resolved_bindings_iterates_joined() {
        let rt = make_test_runtime();
        let pairs: Vec<_> = rt.resolved_bindings();
        assert_eq!(pairs.len(), 2);
        for (cb, wb) in &pairs {
            assert_eq!(cb.session_id, wb.session_id);
        }
    }

    #[test]
    fn test_chat_binding_with_window() {
        let rt = make_test_runtime();
        let result = rt.chat_binding_with_window(100, 200);
        assert!(result.is_some());
        let (cb, wid) = result.unwrap();
        assert_eq!(cb.display_name, "test-window");
        assert_eq!(wid, "@1");
    }

    #[test]
    fn test_chat_binding_with_window_unbound() {
        let rt = make_test_runtime();
        let result = rt.chat_binding_with_window(999, 999);
        assert!(result.is_none());
    }

    #[test]
    fn test_session_map_changed_stale_to_new() {
        let mut rt = make_test_runtime();
        // Chat binding has old session, window binding has new session
        rt.window_bindings.insert(
            "@10".into(),
            WindowBinding {
                window_id: "@10".into(),
                session_id: "ses_new".into(),
                cwd: "/path".into(),
                agent_type: "claude".into(),
                window_name: "migrated-window".into(),
            },
        );
        rt.chat_bindings.push(ChatBinding {
            user_id: 400,
            thread_id: 600,
            chat_id: 600,
            display_name: "migrated-window".into(),
            group_chat_id: None,
            topic_name: None,
            session_id: "ses_old".into(),
            reply_at_only: false,
        });

        // Apply SessionMapChanged logic
        let window_id = "@10";
        let session_id = "ses_new";
        if let Some(wb) = rt.window_bindings.get(window_id) {
            let window_name = wb.window_name.clone();
            if let Some(cb) = rt.chat_bindings.iter_mut().find(|cb| {
                cb.display_name == window_name
                    && (cb.session_id.is_empty() || cb.session_id != *session_id)
            }) {
                cb.session_id = session_id.to_string();
            }
        }

        let cb = rt
            .chat_bindings
            .iter()
            .find(|cb| cb.user_id == 400)
            .unwrap();
        assert_eq!(cb.session_id, "ses_new", "stale session should be replaced");
    }

    #[test]
    fn test_clear_offset_scoped_to_old_session() {
        // /clear should only remove offsets for the old session, not all
        let old_sid = "ses_test".to_string();
        let other_sid = "ses_other".to_string();
        let mut offsets = HashMap::from([(old_sid.clone(), 100u64), (other_sid.clone(), 200u64)]);

        offsets.remove(&old_sid);
        assert!(!offsets.contains_key(&old_sid));
        assert!(offsets.contains_key(&other_sid));
    }

    // ── format_tool_result tests ──

    #[test]
    fn test_format_bash_with_code_block_and_suffix() {
        // Short single-line suffix: appended inline after the command block.
        let original = "💻 Bash:\n```bash\nls -la /tmp\n```";
        let result = format_tool_result(original, "16 lines", Some("Bash"));
        assert_eq!(result, "✅ Bash:\n```bash\nls -la /tmp\n``` (16 lines)");
    }

    #[test]
    fn test_format_bash_with_multi_line_suffix() {
        // P0 fix: Codex result_suffix is now a full output block.
        // Multi-line suffix must NOT be nested in parentheses.
        let original = "💻 Bash:\n```bash\nls -la /tmp\n```";
        let suffix = "```\ntotal 48\nfile1\nfile2\n```\n✅ exit 0";
        let result = format_tool_result(original, suffix, Some("Bash"));
        assert_eq!(
            result,
            "✅ Bash:\n```bash\nls -la /tmp\n```\n```\ntotal 48\nfile1\nfile2\n```\n✅ exit 0"
        );
    }

    #[test]
    fn test_format_bash_with_code_block_no_suffix() {
        let original = "💻 Bash:\n```bash\nls -la\n```";
        let result = format_tool_result(original, "", Some("Bash"));
        assert_eq!(result, "✅ Bash:\n```bash\nls -la\n```");
    }

    #[test]
    fn test_format_bash_simple_inline() {
        let original = "💻 Bash: ls -la /tmp";
        let result = format_tool_result(original, "16 lines", Some("Bash"));
        assert_eq!(result, "✅ Bash: ls -la /tmp (16 lines)");
    }

    #[test]
    fn test_format_write_tool() {
        let original = "📝 Write: /path/to/file";
        let result = format_tool_result(original, "1 lines", Some("Write"));
        assert_eq!(result, "✅ Write: /path/to/file (1 lines)");
    }

    #[test]
    fn test_format_read_tool() {
        let original = "📖 Read: /path/to/file";
        let result = format_tool_result(original, "3 lines", Some("Read"));
        assert_eq!(result, "✅ Read: /path/to/file (3 lines)");
    }

    #[test]
    fn test_format_edit_tool() {
        let original = "✏️ Edit: /path/to/file";
        let result = format_tool_result(original, "+2 −1", Some("Edit"));
        assert_eq!(result, "✅ Edit: /path/to/file (+2 −1)");
    }

    #[test]
    fn test_format_no_suffix() {
        let original = "🔧 Tool: something";
        let result = format_tool_result(original, "", Some("OtherTool"));
        assert_eq!(result, "✅ 🔧 Tool: something");
    }

    #[test]
    fn test_format_bash_exit_failure() {
        let original = "💻 Bash:\n```bash\ncargo test\n```";
        let result = format_tool_result(original, "exit 1", Some("Bash"));
        assert_eq!(result, "✅ Bash:\n```bash\ncargo test\n``` (exit 1)");
    }

    // ── plan_folds: the fold wiring, without a server or an IM ──

    use atim_core::message::ContentType;
    use atim_core::message::SessionId;

    fn entry(content_type: ContentType, tool_use_id: &str, text: &str, tool: &str) -> NewMessage {
        NewMessage {
            session_id: SessionId("sid".to_string()),
            text: text.to_string(),
            is_complete: true,
            content_type,
            tool_use_id: (!tool_use_id.is_empty()).then(|| tool_use_id.to_string()),
            role: "assistant".to_string(),
            tool_name: (!tool.is_empty()).then(|| tool.to_string()),
            image_data: None,
            raw_input: None,
        }
    }

    /// One complete Bash call: the call and its result.
    fn pair(id: &str, cmd: &str, out: &str) -> [NewMessage; 2] {
        [
            entry(
                ContentType::ToolUse,
                id,
                &format!("💻 Bash:\n```bash\n{cmd}\n```"),
                "Bash",
            ),
            entry(ContentType::ToolResult, id, out, "Bash"),
        ]
    }

    #[test]
    fn test_a_run_of_identical_calls_skips_all_but_the_first() {
        let mut folder = ChatterFolder::new();
        let batch: Vec<NewMessage> = (0..3)
            .flat_map(|i| pair(&format!("u{i}"), "git status", "clean"))
            .collect();
        let refs: Vec<&NewMessage> = batch.iter().collect();

        let plan = plan_folds(&refs, &mut folder, (1, 2));
        assert_eq!(plan.skip.len(), 2, "two of the three identical calls fold");
        assert!(
            !plan.skip.contains("u0"),
            "the earliest call is the one shown"
        );
    }

    #[test]
    fn test_a_folded_result_is_skipped_with_its_call() {
        // A result with no call in front of it would post output the reader
        // cannot place, so both halves fold together.
        let mut folder = ChatterFolder::new();
        let batch: Vec<NewMessage> = (0..2)
            .flat_map(|i| pair(&format!("u{i}"), "git status", "clean"))
            .collect();
        let refs: Vec<&NewMessage> = batch.iter().collect();

        let plan = plan_folds(&refs, &mut folder, (1, 2));
        assert!(plan.skip.contains("u1"));
    }

    #[test]
    fn test_a_call_whose_result_is_missing_is_never_folded() {
        // Nothing to compare both halves on — the normal send+edit path takes it.
        let mut folder = ChatterFolder::new();
        let batch: Vec<NewMessage> = (0..3)
            .map(|i| {
                entry(
                    ContentType::ToolUse,
                    &format!("u{i}"),
                    "💻 Bash:\n```bash\ngit status\n```",
                    "Bash",
                )
            })
            .collect();
        let refs: Vec<&NewMessage> = batch.iter().collect();

        let plan = plan_folds(&refs, &mut folder, (1, 2));
        assert!(plan.skip.is_empty());
        assert!(plan.keys.is_empty());
    }

    #[test]
    fn test_changed_output_starts_a_new_group() {
        // Same command, different output: that is news, not a repeat.
        let mut folder = ChatterFolder::new();
        let batch: Vec<NewMessage> = [
            pair("u0", "git status", "clean"),
            pair("u1", "git status", "3 changed"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let refs: Vec<&NewMessage> = batch.iter().collect();

        let plan = plan_folds(&refs, &mut folder, (1, 2));
        assert!(plan.skip.is_empty());
        assert_eq!(plan.touched.len(), 2);
    }

    #[test]
    fn test_edits_are_never_folded() {
        // The user reviews changes one by one; collapsing them would hide work.
        let mut folder = ChatterFolder::new();
        let batch: Vec<NewMessage> = (0..3)
            .flat_map(|i| {
                [
                    entry(
                        ContentType::ToolUse,
                        &format!("u{i}"),
                        "✏️ Edit: /a.rs",
                        "Edit",
                    ),
                    entry(ContentType::ToolResult, &format!("u{i}"), "updated", "Edit"),
                ]
            })
            .collect();
        let refs: Vec<&NewMessage> = batch.iter().collect();

        let plan = plan_folds(&refs, &mut folder, (1, 2));
        assert!(plan.skip.is_empty());
    }

    #[test]
    fn test_the_same_call_in_another_chat_is_not_a_repeat() {
        let mut folder = ChatterFolder::new();
        let batch: Vec<NewMessage> = pair("u0", "git status", "clean").to_vec();
        let refs: Vec<&NewMessage> = batch.iter().collect();

        let ours = plan_folds(&refs, &mut folder, (1, 2));
        let theirs = plan_folds(&refs, &mut folder, (9, 9));
        assert!(ours.skip.is_empty());
        assert!(theirs.skip.is_empty(), "each chat shows its own copy");
    }

    #[test]
    fn test_touched_lists_the_groups_this_batch_represents() {
        // The refresh pass walks these to rewrite counters — missing one here
        // leaves its counter stale for good.
        let mut folder = ChatterFolder::new();
        let batch: Vec<NewMessage> = [
            pair("u0", "git status", "clean"),
            pair("u1", "git status", "clean"),
            pair("u2", "git log", "one"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let refs: Vec<&NewMessage> = batch.iter().collect();

        let plan = plan_folds(&refs, &mut folder, (1, 2));
        assert_eq!(plan.touched.len(), 2);
        assert_eq!(plan.keys.len(), 3, "every complete call keeps its key");
    }

    #[test]
    fn test_an_empty_result_does_not_make_a_pair() {
        // An image-only result carries no text to compare and comes through on
        // its own entry — it must not fold its call away.
        let mut folder = ChatterFolder::new();
        let batch = [
            entry(
                ContentType::ToolUse,
                "u0",
                "💻 Bash:\n```bash\nls\n```",
                "Bash",
            ),
            entry(ContentType::ToolResult, "u0", "", "Bash"),
            entry(
                ContentType::ToolUse,
                "u1",
                "💻 Bash:\n```bash\nls\n```",
                "Bash",
            ),
            entry(ContentType::ToolResult, "u1", "", "Bash"),
        ];
        let refs: Vec<&NewMessage> = batch.iter().collect();

        let plan = plan_folds(&refs, &mut folder, (1, 2));
        assert!(plan.skip.is_empty());
    }

    // ── the whole-runtime lock invariant ──

    /// Regression guard for the read-modify-write locking.
    ///
    /// Handlers run concurrently (one lane per chat), so a save that skips the
    /// lock silently drops another handler's updates. The pairing is spread over
    /// 19 call sites in two files and the compiler cannot check it — a new
    /// `load_runtime` ... `save_runtime` pair added without the lock compiles
    /// fine. This is the only thing that catches that.
    #[test]
    fn test_every_runtime_save_is_taken_under_the_lock() {
        for rel in ["src/server/mod.rs", "src/server/recovery.rs"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
            let src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{rel}: {e}"));
            for (i, line) in src.lines().enumerate() {
                if line.contains(".save_runtime(") && !line.contains("save_runtime_locked(") {
                    panic!(
                        "{rel}:{} writes the whole runtime state without the lock:\n    {}",
                        i + 1,
                        line.trim()
                    );
                }
            }
        }
    }

    // ── inbound lanes ──

    use atim_core::message::{ImEventKind, UserId};

    type BoxFut = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;

    fn inbound(chat: i64, text: &str) -> ImEvent {
        ImEvent {
            user_id: UserId(1),
            target: MessageTarget {
                chat_id: ChatId(chat),
                thread_id: None,
                chat_name: None,
            },
            kind: ImEventKind::Text {
                text: text.to_string(),
                is_mention: false,
                is_group: false,
                message_id: None,
            },
        }
    }

    fn lanes() -> InboundLanes {
        Arc::new(Mutex::new(HashMap::new()))
    }

    /// Handler that reports the chat it saw, after `yield_now` so any
    /// accidental second worker would be free to reorder.
    fn recorder(tx: mpsc::UnboundedSender<i64>) -> impl Fn(ImEvent) -> BoxFut + Clone {
        move |ev: ImEvent| {
            let tx = tx.clone();
            Box::pin(async move {
                tokio::task::yield_now().await;
                let _ = tx.send(ev.target.chat_id.0);
                Ok(())
            }) as BoxFut
        }
    }

    #[tokio::test]
    async fn test_events_within_a_chat_stay_in_order() {
        let table = lanes();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = recorder(tx);

        const N: i64 = 25;
        for i in 0..N {
            dispatch_inbound(&table, inbound(1, &i.to_string()), handle.clone()).await;
        }

        let mut seen = Vec::new();
        for _ in 0..N {
            seen.push(rx.recv().await.expect("every event is handled"));
        }
        assert_eq!(seen, vec![1; N as usize], "one chat, one worker, in order");
        assert_eq!(table.lock().await.len(), 1, "a chat gets exactly one lane");
    }

    #[tokio::test]
    async fn test_a_blocked_chat_does_not_hold_up_another() {
        // The whole point of the lanes: chat 1 stuck behind something slow must
        // not delay chat 2's messages.
        let table = lanes();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Notify::new());

        let handle = {
            let gate = Arc::clone(&gate);
            move |ev: ImEvent| {
                let tx = tx.clone();
                let gate = Arc::clone(&gate);
                Box::pin(async move {
                    let chat = ev.target.chat_id.0;
                    if chat == 1 {
                        gate.notified().await; // chat 1 is waiting on something slow
                    }
                    let _ = tx.send(chat);
                    Ok(())
                }) as BoxFut
            }
        };

        dispatch_inbound(&table, inbound(1, "slow"), handle.clone()).await;
        dispatch_inbound(&table, inbound(2, "fast"), handle.clone()).await;

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("chat 2 must not queue behind chat 1");
        assert_eq!(first, Some(2));

        gate.notify_one();
        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("chat 1 finishes once its work does");
        assert_eq!(second, Some(1));
    }

    #[tokio::test]
    async fn test_a_second_chat_gets_a_lane_of_its_own() {
        let table = lanes();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = recorder(tx);

        dispatch_inbound(&table, inbound(1, "a"), handle.clone()).await;
        dispatch_inbound(&table, inbound(2, "b"), handle.clone()).await;
        for _ in 0..2 {
            rx.recv().await.expect("both chats are handled");
        }
        assert_eq!(table.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn test_an_idle_lane_is_evicted_on_the_next_dispatch() {
        // Otherwise a lane outlives its chat for as long as the process runs.
        let table = lanes();
        let (stale_tx, _keep) = mpsc::unbounded_channel();
        let aged = std::time::Instant::now()
            .checked_sub(LANE_IDLE + Duration::from_secs(1))
            .expect("the clock runs back that far");
        table.lock().await.insert(7, (stale_tx, aged));

        let (tx, mut rx) = mpsc::unbounded_channel();
        dispatch_inbound(&table, inbound(7, "after the gap"), recorder(tx)).await;

        assert_eq!(
            rx.recv().await,
            Some(7),
            "a fresh lane must take over from the evicted one"
        );
        let map = table.lock().await;
        assert_eq!(map.len(), 1);
        assert!(
            map.get(&7).expect("lane for chat 7").1 > aged,
            "the stale entry was replaced, not reused"
        );
    }

    // ── trust dialog cursor ──

    /// Captured verbatim from Claude Code 2.1.284 (`tmux capture-pane` in a
    /// fresh directory). The cursor starts on "No, exit", so the old
    /// send-Enter-and-hope behaviour declined and killed the agent.
    const NEW_TRUST_PANE: &str = "\
 Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source project, or\n\
 work from your team). If not, take a moment to review what's in this folder first.\n\
 Claude Code'll be able to read, edit, and execute files here.\n\
 Security guide\n\
 ❯ No, exit\n\
   Yes, I trust this folder\n\
\n\
 Enter to confirm · Esc to cancel\n";

    /// The shape older builds used: the trusting option listed first, where a
    /// bare Enter was already correct.
    const OLD_TRUST_PANE: &str = "\
 Do you trust the files in this folder?\n\
\n\
 ❯ 1. Yes, I trust this folder\n\
   2. No, exit\n\
\n\
 Enter to confirm · Esc to cancel\n";

    #[test]
    fn test_the_current_layout_needs_one_step_down() {
        assert_eq!(trust_cursor_steps(NEW_TRUST_PANE), Some(1));
    }

    #[test]
    fn test_the_older_layout_needs_no_step() {
        assert_eq!(trust_cursor_steps(OLD_TRUST_PANE), Some(0));
    }

    #[test]
    fn test_a_cursor_below_the_trusting_option_steps_up() {
        // Third layout, just in case: trusting option first, cursor second.
        let pane = " Quick safety check\n ❯ No, exit\n\n Enter to confirm · Esc to cancel\n";
        let pane = pane.replace("❯ No, exit", "   Yes, I trust this folder\n ❯ No, exit");
        assert_eq!(trust_cursor_steps(&pane), Some(-1));
    }

    #[test]
    fn test_prose_above_the_options_is_not_mistaken_for_an_option() {
        // The prompt itself says "trust", and on a narrow terminal it wraps.
        // Only the block below it may be read as options.
        assert_eq!(trust_cursor_steps(NEW_TRUST_PANE), Some(1));
        let noisy = " Is this a project you created or one you trust? If you are unsure, yes, review it first.\n ❯ No, exit\n   Yes, I trust this folder\n\n Enter to confirm · Esc to cancel\n";
        assert_eq!(trust_cursor_steps(noisy), Some(1));
    }

    #[test]
    fn test_an_unreadable_dialog_is_reported_rather_than_guessed() {
        // No hint line to anchor on.
        assert_eq!(
            trust_cursor_steps(" ❯ No, exit\n   Yes, I trust this folder\n"),
            None
        );
    }

    #[test]
    fn test_a_dialog_without_a_cursor_is_unreadable() {
        assert_eq!(
            trust_cursor_steps(" No, exit\n Yes, I trust this folder\n\n Enter to confirm\n"),
            None
        );
    }

    #[test]
    fn test_a_dialog_without_a_choice_is_unreadable() {
        assert_eq!(
            trust_cursor_steps(" ❯ Yes, I trust this folder\n\n Enter to confirm\n"),
            None
        );
    }

    #[test]
    fn test_an_option_list_with_no_yes_is_unreadable() {
        assert_eq!(
            trust_cursor_steps(" ❯ No, exit\n   Maybe later\n\n Enter to confirm\n"),
            None
        );
    }

    // ── every agent launch must confirm the trust dialog ──

    /// Name of the top-level function a source line introduces.
    fn top_level_fn(line: &str) -> Option<String> {
        let t = line.trim_start();
        if line.len() - t.len() > 4 {
            return None;
        }
        let t = t
            .strip_prefix("pub(super) ")
            .or_else(|| t.strip_prefix("pub "))
            .unwrap_or(t);
        let t = t.strip_prefix("async ").unwrap_or(t);
        t.strip_prefix("fn ")
            .and_then(|r| r.split(['(', '<']).next())
            .filter(|n| !n.is_empty())
            .map(String::from)
    }

    /// Regression guard for the workspace trust dialog.
    ///
    /// Every path that launches an agent must confirm the dialog before the
    /// window sees any keystroke — otherwise the next message answers it with
    /// "No, exit" and kills the agent. The check is on all eight launch sites
    /// here and in `recovery.rs`; this is what makes sure a ninth cannot be
    /// added without it. It is how the `/recover` gap that let a session die
    /// on the dialog (the Anke incident) was found.
    #[test]
    fn test_every_agent_launch_path_confirms_the_trust_dialog() {
        for rel in ["src/server/mod.rs", "src/server/recovery.rs"] {
            let src =
                std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
                    .unwrap_or_else(|e| panic!("{rel}: {e}"));

            let mut current = String::new();
            let mut bodies: HashMap<String, String> = HashMap::new();
            for line in src.lines() {
                if let Some(name) = top_level_fn(line) {
                    current = name;
                    bodies.entry(current.clone()).or_default();
                }
                if let Some(body) = bodies.get_mut(&current) {
                    body.push_str(line);
                    body.push('\n');
                }
            }

            for (name, body) in &bodies {
                if matches!(
                    name.as_str(),
                    "confirm_agent_launch" | "auto_confirm_trust_dialog" | "agent_launch_cmd"
                ) {
                    continue;
                }
                let launches =
                    body.contains("agent_launch_cmd(") || body.contains("resume_command(");
                let confirms = body.contains("confirm_agent_launch(");
                assert!(
                    !(launches && !confirms),
                    "{rel}: fn `{name}` launches an agent but never confirms the workspace \\
                     trust dialog"
                );
            }
        }
    }
}
