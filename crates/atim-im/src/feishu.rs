//! Feishu (Lark) IM adapter.
//!
//! Architecture:
//!   - WebSocket-based (Feishu pushes events via WSS persistent connection)
//!   - openlark crate for WS connection + token management
//!   - Interactive cards for inline keyboard UI
//!   - String IDs (open_id, chat_id) hashed to i64 for Atim's core types

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::RwLock;
use tokio::sync::mpsc;

use atim_core::card::{ActionLayout, Card, CardButton, CardElement};
use atim_core::error::{Error, Result};
use atim_core::im::ImAdapter;
use atim_core::message::{
    ChatId, CheckItem, ImEvent, ImEventKind, MessageId, MessageTarget, ThreadId, UserId,
};

use open_lark::Config;
use open_lark::ws_client::{EventDispatcherHandler, LarkWsClient, WsClientError};

const FEISHU_BASE_URL: &str = "https://open.feishu.cn";

// ── FeishuAdapter ──

pub struct FeishuAdapter {
    app_id: String,
    app_secret: String,
    client: reqwest::Client,
    token_cache: Arc<RwLock<TokenCache>>,
    /// Stable hash → original Feishu string ID (for outbound API calls).
    id_map: Arc<RwLock<IdMap>>,
    /// Persistence file for id_map (survives restarts).
    id_map_file: PathBuf,
    /// atim state directory (`~/.atim`), where inbound images are saved.
    atim_dir: PathBuf,
    event_tx: Arc<RwLock<Option<mpsc::UnboundedSender<ImEvent>>>>,
    /// Bot's own open_id, used to detect @-mentions in group chats.
    bot_open_id: Arc<RwLock<Option<String>>>,
    /// Bot's display name, also used for @-mention detection.
    bot_name: Arc<RwLock<Option<String>>>,
    /// Cached group chat names: Feishu chat_id → display name.
    chat_names: Arc<RwLock<HashMap<String, String>>>,
}

/// Cached tenant access token with auto-refresh via AuthService.
struct TokenCache {
    token: String,
    expires_at: Instant,
    app_id: String,
    app_secret: String,
}

/// Bi-directional mapping between Atim i64 IDs and Feishu string IDs.
struct IdMap {
    user_ids: HashMap<i64, String>,   // hash → open_id
    chat_ids: HashMap<i64, String>,   // hash → chat_id
    thread_ids: HashMap<i64, String>, // hash → root_id (for topic-based groups)
}

impl FeishuAdapter {
    pub fn new(app_id: String, app_secret: String, atim_dir: PathBuf) -> Self {
        let id_map_file = atim_dir.join("feishu_id_map.json");
        let adapter = Self {
            app_id: app_id.clone(),
            app_secret: app_secret.clone(),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .expect("valid reqwest client"),
            token_cache: Arc::new(RwLock::new(TokenCache {
                token: String::new(),
                expires_at: Instant::now(),
                app_id,
                app_secret,
            })),
            id_map: Arc::new(RwLock::new(IdMap {
                user_ids: HashMap::new(),
                chat_ids: HashMap::new(),
                thread_ids: HashMap::new(),
            })),
            id_map_file,
            atim_dir,
            event_tx: Arc::new(RwLock::new(None)),
            bot_open_id: Arc::new(RwLock::new(None)),
            bot_name: Arc::new(RwLock::new(None)),
            chat_names: Arc::new(RwLock::new(HashMap::new())),
        };
        // Load persisted id_map so previously-registered chat_ids resolve on restart
        adapter.load_id_map_sync();
        adapter
    }

    // ── Token management (via openlark AuthService) ──

    /// Get a valid tenant_access_token, refreshing if needed.
    ///
    /// Fast path uses a read lock so concurrent requests aren't serialized on
    /// the write lock. Only when the token is missing/expired do we take the
    /// write lock (and re-check, so only one refresh happens under contention).
    async fn get_token(&self) -> Result<String> {
        // Fast path: valid token → concurrent reads, no blocking.
        {
            let cache = self.token_cache.read().await;
            if !cache.token.is_empty() && Instant::now() < cache.expires_at {
                return Ok(cache.token.clone());
            }
        }
        // Slow path: refresh under the write lock. Re-check so a concurrent
        // refresh that already succeeded is not repeated.
        let mut cache = self.token_cache.write().await;
        if cache.token.is_empty() || Instant::now() >= cache.expires_at {
            cache.refresh().await?;
        }
        Ok(cache.token.clone())
    }

    // ── API helpers (keep reqwest for REST calls) ──

    /// Send an authenticated POST request to the Feishu API.
    async fn api_post(&self, path: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
        let token = self.get_token().await?;
        let url = format!("{FEISHU_BASE_URL}/open-apis{path}");
        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .json(body)
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("HTTP error: {e}")))?;

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("JSON decode: {e}")))?;

        if json["code"].as_i64().unwrap_or(-1) != 0 {
            let msg = json["msg"].as_str().unwrap_or("unknown");
            return Err(Error::Feishu(format!("API error: {msg}")));
        }
        Ok(json["data"].clone())
    }

    /// Send an authenticated GET request to the Feishu API.
    async fn api_get(&self, path: &str) -> Result<serde_json::Value> {
        let json = self.api_get_raw(path).await?;
        Ok(json["data"].clone())
    }

    /// GET that returns the whole response body.
    ///
    /// A few endpoints — `/bot/v3/info` among them — put their payload at the
    /// top level instead of under `data`, so callers that need those fields
    /// must see the unwrapped response.
    async fn api_get_raw(&self, path: &str) -> Result<serde_json::Value> {
        let token = self.get_token().await?;
        let url = format!("{FEISHU_BASE_URL}/open-apis{path}");
        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("HTTP error: {e}")))?;

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("JSON decode: {e}")))?;

        if json["code"].as_i64().unwrap_or(-1) != 0 {
            let msg = json["msg"].as_str().unwrap_or("unknown");
            return Err(Error::Feishu(format!("API error: {msg}")));
        }
        Ok(json)
    }

    /// Send an authenticated DELETE request (message recall).
    /// Only used when `ATIM_FEISHU_ENABLE_DELETE` is set — otherwise recall is skipped.
    async fn api_delete(&self, path: &str) -> Result<serde_json::Value> {
        let token = self.get_token().await?;
        let url = format!("{FEISHU_BASE_URL}/open-apis{path}");
        let resp = self
            .client
            .delete(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("HTTP error: {e}")))?;

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("JSON decode: {e}")))?;

        let code = json["code"].as_i64().unwrap_or(-1);
        if code != 0 {
            let msg = json["msg"].as_str().unwrap_or("unknown");
            // 1000001 = message too old to recall, 99991663 = token expired
            if code != 1000001 && code != 99991663 {
                return Err(Error::Feishu(format!("API error: {msg}")));
            }
            tracing::warn!("Feishu message recall failed (code {code}): {msg} — continuing");
        }
        Ok(json["data"].clone())
    }

    /// Check whether message deletion/recall is enabled via env var.
    fn delete_enabled() -> bool {
        std::env::var("ATIM_FEISHU_ENABLE_DELETE").is_ok()
    }

    /// Upload image data and return the image_key.
    async fn upload_image(&self, data: &[u8], filename: &str) -> Result<String> {
        let token = self.get_token().await?;
        let url = "https://open.feishu.cn/open-apis/im/v1/images";
        let mime = mime_guess::from_path(filename).first_or_octet_stream();

        let form = reqwest::multipart::Form::new()
            .part(
                "image",
                reqwest::multipart::Part::bytes(data.to_vec())
                    .file_name(filename.to_string())
                    .mime_str(mime.as_ref())
                    .map_err(|e| Error::Feishu(format!("mime error: {e}")))?,
            )
            .text("image_type", "message");

        let resp = self
            .client
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("upload error: {e}")))?;

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("JSON decode: {e}")))?;

        if json["code"].as_i64().unwrap_or(-1) != 0 {
            let msg = json["msg"].as_str().unwrap_or("unknown");
            return Err(Error::Feishu(format!("image upload error: {msg}")));
        }
        Ok(json["data"]["image_key"].as_str().unwrap_or("").to_string())
    }

    /// Upload file data and return the file_key.
    async fn upload_file(&self, data: &[u8], filename: &str) -> Result<String> {
        let token = self.get_token().await?;
        let url = format!("{FEISHU_BASE_URL}/open-apis/im/v1/files");
        let mime = mime_guess::from_path(filename).first_or_octet_stream();

        let form = reqwest::multipart::Form::new()
            .part(
                "file",
                reqwest::multipart::Part::bytes(data.to_vec())
                    .file_name(filename.to_string())
                    .mime_str(mime.as_ref())
                    .map_err(|e| Error::Feishu(format!("mime error: {e}")))?,
            )
            .text("file_type", feishu_file_type(filename))
            .text("file_name", filename.to_string());

        let resp = self
            .client
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("file upload error: {e}")))?;

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("JSON decode: {e}")))?;

        if json["code"].as_i64().unwrap_or(-1) != 0 {
            let msg = json["msg"].as_str().unwrap_or("unknown");
            return Err(Error::Feishu(format!("file upload error: {msg}")));
        }
        Ok(json["data"]["file_key"].as_str().unwrap_or("").to_string())
    }

    // ── ID mapping ──

    /// Deterministically hash a Feishu string ID to i64.
    ///
    /// Uses FNV-1a so the output is stable across process restarts.
    /// `DefaultHasher` (SipHash with random seed) would produce different
    /// values on every process start, breaking persisted state.
    fn hash_id(id: &str) -> i64 {
        let mut hash: u64 = 0xcbf29ce484222325; // FNV offset basis
        for byte in id.bytes() {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x100000001b3); // FNV prime
        }
        // Clear sign bit so the result is always non-negative
        (hash & i64::MAX as u64) as i64
    }

    /// Register a Feishu open_id and return its stable i64 UserId.
    async fn register_user(&self, open_id: &str) -> UserId {
        let uid = Self::hash_id(open_id);
        let changed = {
            let mut map = self.id_map.write().await;
            match map.user_ids.entry(uid) {
                Entry::Occupied(_) => false,
                Entry::Vacant(v) => {
                    v.insert(open_id.to_string());
                    true
                }
            }
        };
        if changed {
            self.save_id_map().await;
        }
        UserId(uid)
    }

    /// Register a Feishu chat_id and return its stable i64 ChatId.
    async fn register_chat(&self, chat_id: &str) -> ChatId {
        let cid = Self::hash_id(chat_id);
        let changed = {
            let mut map = self.id_map.write().await;
            match map.chat_ids.entry(cid) {
                Entry::Occupied(_) => false,
                Entry::Vacant(v) => {
                    v.insert(chat_id.to_string());
                    true
                }
            }
        };
        if changed {
            self.save_id_map().await;
        }
        ChatId(cid)
    }

    /// Register a Feishu topic root_id and return its stable i64 thread_id.
    async fn register_thread(&self, root_id: &str) -> ThreadId {
        let tid = Self::hash_id(root_id);
        let changed = {
            let mut map = self.id_map.write().await;
            match map.thread_ids.entry(tid) {
                Entry::Occupied(_) => false,
                Entry::Vacant(v) => {
                    v.insert(root_id.to_string());
                    true
                }
            }
        };
        if changed {
            self.save_id_map().await;
        }
        ThreadId(tid)
    }

    /// Register a Feishu group chat as a thread-like entity, producing a
    /// thread_id that is distinct from the chat_id.
    async fn register_chat_thread(&self, chat_id: &str) -> ThreadId {
        let threaded_id = format!("\0thread\0{chat_id}");
        let tid = Self::hash_id(&threaded_id);
        let changed = {
            let mut map = self.id_map.write().await;
            match map.thread_ids.entry(tid) {
                Entry::Occupied(_) => false,
                Entry::Vacant(v) => {
                    v.insert(chat_id.to_string());
                    true
                }
            }
        };
        if changed {
            self.save_id_map().await;
        }
        ThreadId(tid)
    }

    /// Look up the original Feishu root_id for a ThreadId.
    async fn get_thread_root_id(&self, tid: &ThreadId) -> Option<String> {
        let map = self.id_map.read().await;
        map.thread_ids.get(&tid.0).cloned()
    }

    /// Look up the original Feishu chat_id for a ChatId.
    async fn resolve_chat(&self, cid: &ChatId) -> Option<String> {
        let map = self.id_map.read().await;
        map.chat_ids.get(&cid.0).cloned()
    }

    /// Fetch the group chat name from Feishu API, caching the result.
    ///
    /// Returns `None` if the API call fails or the name is empty.
    async fn fetch_chat_name(&self, chat_id: &str) -> Option<String> {
        // Check cache first
        {
            let cache = self.chat_names.read().await;
            if let Some(name) = cache.get(chat_id) {
                return Some(name.clone());
            }
        }

        // Fetch from API
        let path = format!("/im/v1/chats/{chat_id}");
        match self.api_get(&path).await {
            Ok(data) => {
                let name = data["name"].as_str().unwrap_or("").to_string();
                if !name.is_empty() {
                    let mut cache = self.chat_names.write().await;
                    cache.insert(chat_id.to_string(), name.clone());
                    Some(name)
                } else {
                    None
                }
            }
            Err(e) => {
                tracing::warn!("Failed to fetch chat name for {chat_id}: {e}");
                None
            }
        }
    }

    /// Add thread_id to a request body if the target has one.
    async fn add_thread_id(&self, body: &mut serde_json::Value, target: &MessageTarget) {
        if let Some(ref thread_id) = target.thread_id
            && let Some(root_id) = self.get_thread_root_id(thread_id).await
        {
            body["thread_id"] = serde_json::json!(root_id);
        }
    }

    /// Persist the current id_map to disk.
    async fn save_id_map(&self) {
        // Serialize under a short read lock, then write asynchronously outside
        // the lock so a slow/flaky disk doesn't block concurrent lookups.
        let json = {
            let map = self.id_map.read().await;
            let data = serde_json::json!({
                "user_ids": map.user_ids,
                "chat_ids": map.chat_ids,
                "thread_ids": map.thread_ids,
            });
            serde_json::to_string_pretty(&data).unwrap_or_default()
        };
        if let Some(parent) = self.id_map_file.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let _ = tokio::fs::write(&self.id_map_file, json).await;
    }

    /// Load id_map from disk synchronously (called once at construction).
    fn load_id_map_sync(&self) {
        let data = match std::fs::read_to_string(&self.id_map_file) {
            Ok(d) => d,
            Err(_) => return,
        };
        let parsed: serde_json::Value = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(_) => return,
        };
        let mut map = match self.id_map.try_write().ok() {
            Some(m) => m,
            None => return,
        };
        if let Some(users) = parsed["user_ids"].as_object() {
            for (k, v) in users {
                if let (Some(k), Some(v)) = (k.parse::<i64>().ok(), v.as_str()) {
                    map.user_ids.entry(k).or_insert_with(|| v.to_string());
                }
            }
        }
        if let Some(chats) = parsed["chat_ids"].as_object() {
            for (k, v) in chats {
                if let (Some(k), Some(v)) = (k.parse::<i64>().ok(), v.as_str()) {
                    map.chat_ids.entry(k).or_insert_with(|| v.to_string());
                }
            }
        }
        if let Some(threads) = parsed["thread_ids"].as_object() {
            for (k, v) in threads {
                if let (Some(k), Some(v)) = (k.parse::<i64>().ok(), v.as_str()) {
                    map.thread_ids.entry(k).or_insert_with(|| v.to_string());
                }
            }
        }
    }

    /// Fetch bot info (app name, open_id) from Feishu API.
    async fn get_bot_info(&self) -> Result<serde_json::Value> {
        // `/bot/v3/info` answers at the top level (no `data` wrapper); keep
        // the raw body so `extract_bot_identity` can see either shape.
        self.api_get_raw("/bot/v3/info").await
    }

    /// Process a raw WS event payload (schema 2.0).
    async fn handle_raw_payload(&self, payload: &[u8]) -> Result<()> {
        let value: serde_json::Value = serde_json::from_slice(payload)
            .map_err(|e| Error::Feishu(format!("payload JSON: {e}")))?;

        let event_type = value["header"]["event_type"].as_str().unwrap_or("");
        if event_type == "card.action.trigger" {
            tracing::debug!(
                "Card payload top keys: {:?}",
                value.as_object().map(|o| o.keys().collect::<Vec<_>>())
            );
            tracing::debug!(
                "Card payload event: {}",
                &value["event"]
                    .to_string()
                    .chars()
                    .take(500)
                    .collect::<String>()
            );
        }
        match event_type {
            "im.message.receive_v1" => handle_message_event(self, &value).await,
            "card.action.trigger" => handle_card_action(self, &value).await,
            "im.chat.member.bot.added_v1" => handle_bot_added_event(self, &value).await,
            _ => {
                tracing::debug!("Unhandled Feishu event type: {event_type}");
                Ok(())
            }
        }
    }
}

// ── Token refresh via direct API call ──

impl TokenCache {
    async fn refresh(&mut self) -> Result<()> {
        let url = format!(
            "{}/open-apis/auth/v3/app_access_token/internal",
            FEISHU_BASE_URL
        );
        let body = serde_json::json!({
            "app_id": self.app_id,
            "app_secret": self.app_secret,
        });

        let resp = reqwest::Client::new()
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("token request failed: {e}")))?;

        let value: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("token response parse: {e}")))?;

        let code = value["code"].as_i64().unwrap_or(-1);
        if code != 0 {
            let msg = value["msg"].as_str().unwrap_or("unknown");
            return Err(Error::Feishu(format!(
                "token API error: code={code} msg={msg}"
            )));
        }

        // Feishu returns app_access_token at top level (not nested under "data")
        let token = value["app_access_token"]
            .as_str()
            .ok_or_else(|| Error::Feishu("token response missing app_access_token".into()))?
            .to_string();
        let expire = value["expire"].as_i64().unwrap_or(7200) as u64;

        self.token = token;
        self.expires_at = Instant::now() + Duration::from_secs(expire.saturating_sub(300));

        tracing::info!("Feishu token refreshed, expires in {expire}s");
        Ok(())
    }
}

// ── ImAdapter implementation ──

/// Map a filename to one of Feishu's supported file_type values.
///
/// Feishu only accepts `opus`, `mp4`, `pdf`, `doc`, `xls`, `ppt` and `stream`;
/// everything it cannot classify is uploaded as a generic stream.
fn feishu_file_type(filename: &str) -> &'static str {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "opus" | "ogg" => "opus",
        "mp4" => "mp4",
        "pdf" => "pdf",
        "doc" | "docx" => "doc",
        "xls" | "xlsx" | "csv" => "xls",
        "ppt" | "pptx" => "ppt",
        _ => "stream",
    }
}

#[async_trait]
impl ImAdapter for FeishuAdapter {
    #[allow(deprecated)]
    async fn run(&self, tx: mpsc::UnboundedSender<ImEvent>) -> Result<()> {
        // Store the event sender so WS event handlers can emit events
        {
            let mut stored = self.event_tx.write().await;
            *stored = Some(tx);
        }

        tracing::info!("Feishu adapter starting (openlark WebSocket)");

        // Fetch bot's own info for @-mention detection
        match self.get_bot_info().await {
            Ok(info) => {
                tracing::debug!("Feishu bot info response: {info}");
                let (open_id, name) = extract_bot_identity(&info);
                match open_id {
                    Some(open_id) => {
                        *self.bot_open_id.write().await = Some(open_id.clone());
                        tracing::info!("Feishu bot open_id: {open_id}");
                    }
                    None => tracing::warn!("Feishu bot info response missing open_id"),
                }
                match name {
                    Some(name) => {
                        *self.bot_name.write().await = Some(name.clone());
                        tracing::info!("Feishu bot name: {name}");
                    }
                    None => tracing::warn!("Feishu bot info response missing app_name"),
                }
            }
            Err(e) => {
                tracing::error!("Failed to fetch Feishu bot info: {e}");
            }
        }

        // Reconnection loop: keep the adapter alive across disconnects
        let mut backoff = 1u64;
        loop {
            let (payload_tx, payload_rx) = mpsc::unbounded_channel::<Vec<u8>>();

            let event_handler = EventDispatcherHandler::builder()
                .payload_sender(payload_tx)
                .build();

            // Spawn payload processing in background task
            let this = self.clone();
            tokio::spawn(async move {
                Self::payload_loop(this, payload_rx).await;
            });

            // Build openlark config for WS connection
            let cfg = Config::builder()
                .app_id(&self.app_id)
                .app_secret(&self.app_secret)
                .base_url(FEISHU_BASE_URL)
                .req_timeout(Duration::from_secs(30))
                .build();

            tracing::info!("Connecting to Feishu WS via openlark");
            let result = LarkWsClient::open(Arc::new(cfg), event_handler).await;

            match result {
                Ok(()) | Err(WsClientError::ConnectionClosed { .. }) => {
                    // openlark >=0.20 reports even graceful/peer closes as
                    // `Err(ConnectionClosed)`. Both mean the WS session ended
                    // cleanly — reset backoff instead of treating it as an error.
                    backoff = 1;
                    tracing::info!("Feishu WS disconnected, reconnecting");
                }
                Err(e) => {
                    tracing::error!("Feishu WS error: {e}, reconnecting in {backoff}s");
                    backoff = backoff.saturating_mul(2).min(60);
                }
            }

            // If the event channel is closed, the server is shutting down
            if self
                .event_tx
                .read()
                .await
                .as_ref()
                .map(|tx| tx.is_closed())
                .unwrap_or(true)
            {
                tracing::info!("Feishu adapter shutting down");
                return Ok(());
            }

            tokio::time::sleep(Duration::from_secs(backoff)).await;
        }
    }

    async fn send_message(&self, target: &MessageTarget, text: &str) -> Result<MessageId> {
        let chat_id = self
            .resolve_chat(&target.chat_id)
            .await
            .ok_or_else(|| Error::Feishu("unknown chat_id".into()))?;

        // Send as interactive card (v2 schema for better markdown rendering).
        let card = serde_json::json!({
            "schema": "2.0",
            "config": { "wide_screen_mode": true },
            "body": {
                "elements": [
                    { "tag": "markdown", "content": text },
                ],
            },
        });

        let mut body = serde_json::json!({
            "receive_id": chat_id,
            "msg_type": "interactive",
            "content": serde_json::to_string(&card)
                .map_err(|e| Error::Feishu(format!("card serialization: {e}")))?,
        });

        self.add_thread_id(&mut body, target).await;

        let data = self
            .api_post("/im/v1/messages?receive_id_type=chat_id", &body)
            .await?;
        let msg_id = data["message_id"].as_str().unwrap_or("").to_string();
        Ok(MessageId(msg_id))
    }

    async fn send_check_card(
        &self,
        target: &MessageTarget,
        title: &str,
        items: &[CheckItem],
    ) -> Result<MessageId> {
        let chat_id = self
            .resolve_chat(&target.chat_id)
            .await
            .ok_or_else(|| Error::Feishu("unknown chat_id".into()))?;

        let mut elements: Vec<serde_json::Value> = Vec::new();

        for item in items {
            let emoji = item.status.emoji();
            elements.push(serde_json::json!({
                "tag": "div",
                "text": {
                    "tag": "lark_md",
                    "content": format!("**{} {}**\n{}", emoji, item.label, item.detail),
                },
            }));
            elements.push(serde_json::json!({"tag": "hr"}));
        }

        // Remove trailing divider
        elements.pop();

        let card = serde_json::json!({
            "schema": "2.0",
            "config": { "wide_screen_mode": true },
            "header": {
                "title": { "tag": "plain_text", "content": title },
                "template": "blue",
            },
            "body": { "elements": elements },
        });

        let mut body = serde_json::json!({
            "receive_id": chat_id,
            "msg_type": "interactive",
            "content": serde_json::to_string(&card)
                .map_err(|e| Error::Feishu(format!("card serialization: {e}")))?,
        });

        self.add_thread_id(&mut body, target).await;

        let data = self
            .api_post("/im/v1/messages?receive_id_type=chat_id", &body)
            .await?;
        let msg_id = data["message_id"].as_str().unwrap_or("").to_string();
        Ok(MessageId(msg_id))
    }

    async fn edit_message(
        &self,
        target: &MessageTarget,
        msg_id: &MessageId,
        text: &str,
    ) -> Result<()> {
        let chat_id = self
            .resolve_chat(&target.chat_id)
            .await
            .ok_or_else(|| Error::Feishu("unknown chat_id".into()))?;

        let card = serde_json::json!({
            "schema": "2.0",
            "config": { "wide_screen_mode": true },
            "body": {
                "elements": [
                    { "tag": "markdown", "content": text },
                ],
            },
        });
        let card_str = serde_json::to_string(&card)
            .map_err(|e| Error::Feishu(format!("card serialization: {e}")))?;

        // Try PATCH in-place first (works on card messages we sent earlier).
        // Only sends `content` per Feishu PATCH API spec.
        let token = self.get_token().await?;
        let url = format!("{FEISHU_BASE_URL}/open-apis/im/v1/messages/{}", msg_id.0);
        let patch_body = serde_json::json!({ "content": &card_str });
        let resp = self
            .client
            .patch(&url)
            .header("Authorization", format!("Bearer {token}"))
            .json(&patch_body)
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("HTTP error: {e}")))?;

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("JSON decode: {e}")))?;

        if json["code"].as_i64().unwrap_or(-1) == 0 {
            return Ok(());
        }

        // PATCH failed — try delete+resend as fallback, but only if delete is enabled
        let msg = json["msg"].as_str().unwrap_or("unknown");
        tracing::warn!("edit PATCH failed ({msg}), trying delete+resend");
        if Self::delete_enabled() {
            self.api_delete(&format!("/im/v1/messages/{}", msg_id.0))
                .await
                .ok();
            let mut post_body = serde_json::json!({
                "receive_id": chat_id,
                "msg_type": "interactive",
                "content": &card_str,
            });
            self.add_thread_id(&mut post_body, target).await;
            self.api_post("/im/v1/messages?receive_id_type=chat_id", &post_body)
                .await?;
            Ok(())
        } else {
            Err(Error::Feishu(format!("edit PATCH failed ({msg})")))
        }
    }

    async fn send_photo(
        &self,
        target: &MessageTarget,
        filename: &str,
        data: &[u8],
    ) -> Result<MessageId> {
        let chat_id = self
            .resolve_chat(&target.chat_id)
            .await
            .ok_or_else(|| Error::Feishu("unknown chat_id".into()))?;

        let image_key = self.upload_image(data, filename).await?;
        if image_key.is_empty() {
            return Err(Error::Feishu("image upload returned empty key".into()));
        }

        let content = serde_json::json!({"image_key": image_key});
        let mut body = serde_json::json!({
            "receive_id": chat_id,
            "msg_type": "image",
            "content": content.to_string(),
        });
        self.add_thread_id(&mut body, target).await;

        let data = self
            .api_post("/im/v1/messages?receive_id_type=chat_id", &body)
            .await?;
        let msg_id = data["message_id"].as_str().unwrap_or("").to_string();
        Ok(MessageId(msg_id))
    }

    async fn send_file(
        &self,
        target: &MessageTarget,
        filename: &str,
        data: &[u8],
    ) -> Result<MessageId> {
        let chat_id = self
            .resolve_chat(&target.chat_id)
            .await
            .ok_or_else(|| Error::Feishu("unknown chat_id".into()))?;

        let file_key = self.upload_file(data, filename).await?;
        if file_key.is_empty() {
            return Err(Error::Feishu("file upload returned empty key".into()));
        }

        let content = serde_json::json!({"file_key": file_key});
        let mut body = serde_json::json!({
            "receive_id": chat_id,
            "msg_type": "file",
            "content": content.to_string(),
        });
        self.add_thread_id(&mut body, target).await;

        let data = self
            .api_post("/im/v1/messages?receive_id_type=chat_id", &body)
            .await?;
        let msg_id = data["message_id"].as_str().unwrap_or("").to_string();
        Ok(MessageId(msg_id))
    }

    async fn send_card(&self, target: &MessageTarget, card: &Card) -> Result<MessageId> {
        let chat_id = self
            .resolve_chat(&target.chat_id)
            .await
            .ok_or_else(|| Error::Feishu("unknown chat_id".into()))?;

        tracing::debug!(
            "send_card to chat_id={chat_id} target_chat={:?} target_thread={:?}",
            target.chat_id.0,
            target.thread_id,
        );

        let card = render_fs_card(card);

        let mut body = serde_json::json!({
            "receive_id": chat_id,
            "msg_type": "interactive",
            "content": serde_json::to_string(&card)
                .map_err(|e| Error::Feishu(format!("card serialization: {e}")))?,
        });
        self.add_thread_id(&mut body, target).await;

        let data = self
            .api_post("/im/v1/messages?receive_id_type=chat_id", &body)
            .await?;
        let msg_id = data["message_id"].as_str().unwrap_or("").to_string();
        Ok(MessageId(msg_id))
    }

    async fn delete_message(&self, _target: &MessageTarget, msg_id: &MessageId) -> Result<()> {
        if Self::delete_enabled() {
            match self
                .api_delete(&format!("/im/v1/messages/{}", msg_id.0))
                .await
            {
                Ok(_) => tracing::debug!("Feishu message {} recalled", msg_id.0),
                Err(e) => tracing::warn!("Feishu message recall failed: {e}"),
            }
        } else {
            tracing::debug!(
                "Feishu delete_message skipped (ATIM_FEISHU_ENABLE_DELETE not set, msg_id={})",
                msg_id.0
            );
        }
        Ok(())
    }

    async fn edit_card(
        &self,
        target: &MessageTarget,
        msg_id: &MessageId,
        card: &Card,
    ) -> Result<()> {
        let _chat_id = self
            .resolve_chat(&target.chat_id)
            .await
            .ok_or_else(|| Error::Feishu("unknown chat_id".into()))?;

        let rendered = render_fs_card(card);
        let body = serde_json::json!({
            "content": serde_json::to_string(&rendered)
                .map_err(|e| Error::Feishu(format!("card serialization: {e}")))?,
        });

        let token = self.get_token().await?;
        let url = format!("{FEISHU_BASE_URL}/open-apis/im/v1/messages/{}", msg_id.0);
        let resp = self
            .client
            .patch(&url)
            .header("Authorization", format!("Bearer {token}"))
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("HTTP error: {e}")))?;

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("JSON decode: {e}")))?;

        if json["code"].as_i64().unwrap_or(-1) != 0 {
            let msg = json["msg"].as_str().unwrap_or("unknown");
            tracing::warn!("Feishu edit_card PATCH failed ({msg}), falling back to new message");
            let _ = self.send_card(target, card).await?;
        } else {
            tracing::debug!("Feishu edit_card PATCH ok for msg_id={}", msg_id.0);
        }
        Ok(())
    }

    async fn answer_callback(&self, _callback_query_id: &str, _text: &str) -> Result<()> {
        // Feishu card actions don't have a direct "answer" mechanism.
        Ok(())
    }

    async fn add_reaction(
        &self,
        _target: &MessageTarget,
        message_id: &str,
        emoji: &str,
    ) -> Result<()> {
        let body = serde_json::json!({
            "reaction_type": { "emoji_type": emoji }
        });
        self.api_post(&format!("/im/v1/messages/{message_id}/reactions"), &body)
            .await?;
        Ok(())
    }

    async fn remove_reaction(
        &self,
        _target: &MessageTarget,
        message_id: &str,
        emoji: &str,
    ) -> Result<()> {
        let token = self.get_token().await?;
        let url = format!("{FEISHU_BASE_URL}/open-apis/im/v1/messages/{message_id}/reactions");
        let resp = self
            .client
            .get(&url)
            .query(&[("reaction_type", emoji), ("page_size", "50")])
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("reaction list error: {e}")))?;
        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("JSON decode: {e}")))?;
        if json["code"].as_i64().unwrap_or(-1) != 0 {
            let msg = json["msg"].as_str().unwrap_or("unknown");
            return Err(Error::Feishu(format!("reaction list error: {msg}")));
        }

        let empty = Vec::new();
        for item in json["data"]["items"].as_array().unwrap_or(&empty) {
            let reaction_id = item["reaction_id"].as_str().unwrap_or("");
            let operator_id = item["operator"]["operator_id"].as_str().unwrap_or("");
            // Only remove what this app added — never another member's.
            if reaction_id.is_empty() || operator_id != self.app_id {
                continue;
            }
            if let Err(e) = self
                .api_delete(&format!(
                    "/im/v1/messages/{message_id}/reactions/{reaction_id}"
                ))
                .await
            {
                tracing::warn!("Feishu reaction {reaction_id} removal failed: {e}");
            }
        }
        Ok(())
    }

    async fn send_chat_action(&self, target: &MessageTarget) -> Result<()> {
        let chat_id = self
            .resolve_chat(&target.chat_id)
            .await
            .ok_or_else(|| Error::Feishu("unknown chat_id".into()))?;

        let token = self.get_token().await?;
        let url = format!(
            "{FEISHU_BASE_URL}/open-apis/im/v1/messages?container_id_type=chat&container_id={chat_id}&page_size=1"
        );
        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("chat probe error: {e}")))?;

        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Feishu(format!("JSON decode: {e}")))?;

        let code = json["code"].as_i64().unwrap_or(-1);
        if code != 0 {
            let msg = json["msg"].as_str().unwrap_or("unknown");
            return Err(Error::Feishu(format!("chat probe error ({code}): {msg}")));
        }
        Ok(())
    }

    async fn send_kv_table(
        &self,
        target: &MessageTarget,
        title: &str,
        rows: &[(String, String)],
    ) -> Result<MessageId> {
        let chat_id = self
            .resolve_chat(&target.chat_id)
            .await
            .ok_or_else(|| Error::Feishu("unknown chat_id".into()))?;

        let mut elements: Vec<serde_json::Value> = vec![serde_json::json!({
            "tag": "markdown",
            "content": format!("**{}**", title),
        })];

        for (key, val) in rows {
            elements.push(serde_json::json!({
                "tag": "div",
                "text": {
                    "tag": "lark_md",
                    "content": format!("**{}**  {}", key, val),
                }
            }));
        }

        let card = serde_json::json!({
            "schema": "2.0",
            "config": { "wide_screen_mode": true },
            "body": { "elements": elements },
        });

        let mut body = serde_json::json!({
            "receive_id": chat_id,
            "msg_type": "interactive",
            "content": serde_json::to_string(&card)
                .map_err(|e| Error::Feishu(format!("card serialization: {e}")))?,
        });

        self.add_thread_id(&mut body, target).await;

        let data = self
            .api_post("/im/v1/messages?receive_id_type=chat_id", &body)
            .await?;
        let msg_id = data["message_id"].as_str().unwrap_or("").to_string();
        Ok(MessageId(msg_id))
    }
}

// ── Payload processing loop ──

impl FeishuAdapter {
    /// Background task: drain raw WS payloads and dispatch to event handlers.
    async fn payload_loop(
        adapter: FeishuAdapter,
        mut payload_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    ) {
        while let Some(payload) = payload_rx.recv().await {
            if let Err(e) = adapter.handle_raw_payload(&payload).await {
                tracing::error!("Feishu payload handler: {e}");
            }
        }
    }
}

// ── Message resource download ──

impl FeishuAdapter {
    /// Download a resource (image or file) attached to a message.
    ///
    /// Message resources are only reachable through the message-resource API:
    /// the standalone `GET im/v1/images/{image_key}` (no `/download` suffix —
    /// that path doesn't exist) serves app-uploaded images only and rejects
    /// message-image keys with code 234001.
    async fn download_message_resource(
        &self,
        message_id: &str,
        file_key: &str,
        resource_type: &str,
    ) -> Result<Vec<u8>> {
        let token = self.get_token().await?;
        let url = format!(
            "{FEISHU_BASE_URL}/open-apis/im/v1/messages/{message_id}/resources/{file_key}?type={resource_type}"
        );
        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| Error::Feishu(format!("resource download error: {e}")))?;

        if !resp.status().is_success() {
            return Err(Error::Feishu(format!(
                "resource download failed: HTTP {}",
                resp.status()
            )));
        }

        let bytes = resp
            .bytes()
            .await
            .map_err(|e| Error::Feishu(format!("resource read error: {e}")))?;
        Ok(bytes.to_vec())
    }
}

impl Clone for FeishuAdapter {
    fn clone(&self) -> Self {
        Self {
            app_id: self.app_id.clone(),
            app_secret: self.app_secret.clone(),
            client: self.client.clone(),
            token_cache: self.token_cache.clone(),
            id_map: self.id_map.clone(),
            id_map_file: self.id_map_file.clone(),
            atim_dir: self.atim_dir.clone(),
            event_tx: self.event_tx.clone(),
            bot_open_id: self.bot_open_id.clone(),
            bot_name: self.bot_name.clone(),
            chat_names: self.chat_names.clone(),
        }
    }
}

// ── Event handlers ──

/// Pull the bot's open_id and display name out of a `/bot/v3/info` response.
///
/// The endpoint answers `{"code":0,"msg":"ok","bot":{...}}` today; older
/// shapes put the same fields under `data` or at the top level, and the
/// open_id used to be called `app_open_id`. Accept all of them. When no
/// identity can be found, callers must treat the bot as unknown rather than
/// guessing.
fn extract_bot_identity(info: &serde_json::Value) -> (Option<String>, Option<String>) {
    let candidates = [&info["bot"], &info["data"], info];
    let obj = candidates
        .into_iter()
        .find(|obj| {
            obj["open_id"].is_string()
                || obj["app_open_id"].is_string()
                || obj["app_name"].is_string()
        })
        .unwrap_or(info);
    let open_id = obj["open_id"]
        .as_str()
        .or_else(|| obj["app_open_id"].as_str())
        .map(str::to_string);
    let name = obj["app_name"].as_str().map(str::to_string);
    (open_id, name)
}

/// Whether a group message's @-mentions include this bot.
///
/// Matching by open_id is authoritative. The display name is only consulted
/// while the open_id is still unknown (startup, or a failed bot-info call),
/// and the permissive "any mention counts" fallback only applies when the
/// bot's identity is entirely unknown — otherwise @-mentioning another
/// member would wake the bot.
fn mentions_bot(
    mentions: &[serde_json::Value],
    bot_id: Option<&str>,
    bot_name: Option<&str>,
) -> bool {
    let matched = mentions.iter().any(|mention| match bot_id {
        Some(id) => mention["id"]["open_id"].as_str() == Some(id),
        None => {
            bot_name.is_some_and(|name| mention["name"].as_str().is_some_and(|n| n.contains(name)))
        }
    });
    if matched {
        return true;
    }
    bot_id.is_none() && bot_name.is_none() && !mentions.is_empty()
}

async fn handle_message_event(adapter: &FeishuAdapter, payload: &serde_json::Value) -> Result<()> {
    let event = &payload["event"];
    let sender = &event["sender"];
    let message = &event["message"];

    let open_id = sender["sender_id"]["open_id"]
        .as_str()
        .ok_or_else(|| Error::Feishu("missing open_id".into()))?;
    let chat_id = message["chat_id"]
        .as_str()
        .ok_or_else(|| Error::Feishu("missing chat_id".into()))?;
    let msg_type = message["message_type"]
        .as_str()
        .or_else(|| message["msg_type"].as_str())
        .unwrap_or("");
    let message_id_str = message["message_id"].as_str().unwrap_or("");
    let chat_type = message["chat_type"].as_str().unwrap_or("p2p");
    let root_id = message["root_id"].as_str(); // thread root (if any)

    tracing::debug!("Feishu message: type={msg_type} chat={chat_type} from={open_id}");

    let user_id = adapter.register_user(open_id).await;
    let chat_id_atim = adapter.register_chat(chat_id).await;

    // For topic/thread messages, use root_id as thread_id (consistent per-topic routing).
    // For non-topic chats (both p2p and group), use a thread_id derived from chat_id.
    // This keeps text messages consistent with card actions, which derive
    // thread_id from chat_id when no thread/root_id is present (Feishu card
    // events don't include chat_type, so we can't distinguish p2p from group).
    let thread_id = if let Some(root_id) = root_id {
        Some(adapter.register_thread(root_id).await)
    } else {
        Some(adapter.register_chat_thread(chat_id).await)
    };

    let chat_name = if chat_type == "group" {
        adapter.fetch_chat_name(chat_id).await
    } else {
        None
    };
    let target = MessageTarget {
        chat_id: chat_id_atim,
        thread_id,
        chat_name: chat_name.clone(),
    };

    // For group chats, fetch the chat name and emit TopicCreated so the
    // server can use it as the window/topic name (e.g. "atim" instead of
    // "atim-<user_id>").
    // For p2p (direct) chats, use the bot's own name so the window is
    // labeled after the bot (e.g. "Atim") rather than "atim-<user_id>".
    let topic_name = if chat_type == "group" {
        chat_name.clone()
    } else {
        adapter.bot_name.read().await.clone()
    };
    if let Some(ref cn) = topic_name {
        let topic_target = MessageTarget {
            chat_id: chat_id_atim,
            thread_id,
            chat_name: Some(cn.clone()),
        };
        if let Some(tx) = adapter.event_tx.read().await.as_ref() {
            let _ = tx.send(ImEvent {
                user_id,
                target: topic_target,
                kind: ImEventKind::TopicCreated { name: cn.clone() },
            });
        }
    }

    let content_str = message["content"].as_str().unwrap_or("{}");
    tracing::debug!(
        "Feishu received: root_id={:?} chat_type={chat_type} msg_type={msg_type} chat_id={chat_id} from={open_id} raw_content={}",
        root_id.unwrap_or("(none)"),
        content_str,
    );

    let parsed_content: serde_json::Value = serde_json::from_str(content_str).unwrap_or_default();

    // Assigned by every match arm that does not return early.
    let mut text: String;
    let mut has_mention = false;

    // Check for @-mention of the bot in group chats (shared by text/post types)
    if chat_type == "group"
        && let Some(mentions) = message["mentions"].as_array()
    {
        let bot_id = adapter.bot_open_id.read().await;
        let bot_name = adapter.bot_name.read().await;
        has_mention = mentions_bot(mentions, bot_id.as_deref(), bot_name.as_deref());
        if !has_mention && !mentions.is_empty() {
            tracing::debug!("Mentions present but none is the bot — normal group message");
        }
    }

    let kind = match msg_type {
        "text" => {
            let raw = parsed_content["text"].as_str().unwrap_or("").to_string();
            text = raw.clone();
            // Strip mention placeholder from text
            if let Some(mentions) = message["mentions"].as_array() {
                for mention in mentions {
                    if let Some(key) = mention["key"].as_str() {
                        text = text.replace(key, "").trim().to_string();
                    }
                }
            }
            ImEventKind::Text {
                text: text.clone(),
                is_mention: has_mention,
                is_group: chat_type == "group",
                message_id: Some(message_id_str.to_string()),
            }
        }
        "post" => {
            // Rich text: extract from post content.
            // Feishu post content has multiple possible formats:
            //   Format 1 (locale-wrapped):
            //     {"post": {"zh_cn": {"title": "...", "content": [[...]]}}}
            //   Format 2 (direct, no locale wrapper):
            //     {"title": "", "content": [[...]]}
            //
            // Different Feishu clients send different formats, so we try
            // both.
            let post_obj = &parsed_content["post"];
            let locale = if post_obj["zh_cn"].is_object() {
                "zh_cn"
            } else if post_obj["en_us"].is_object() {
                "en_us"
            } else if post_obj["ja_jp"].is_object() {
                "ja_jp"
            } else {
                ""
            };

            let post_content: Option<&serde_json::Value> = if !locale.is_empty() {
                Some(&post_obj[locale])
            } else if parsed_content["content"].is_array() {
                // Format 2: direct content without locale wrapper
                Some(&parsed_content)
            } else {
                None
            };
            let (post_text, image_keys) =
                post_content.map(extract_post_content).unwrap_or_default();

            // Text-only post: keep the existing path (an `img` without an
            // image_key still leaves its placeholder as a hint).
            if image_keys.iter().all(|k| k.is_empty()) {
                text = post_text;
                ImEventKind::Text {
                    text: text.clone(),
                    is_mention: has_mention,
                    is_group: chat_type == "group",
                    message_id: Some(message_id_str.to_string()),
                }
            } else {
                // Rich-text images are message resources, not standalone image
                // keys. Downloading each one is a multi-second HTTP call, so do
                // it off the sequential payload loop and emit a single Text
                // event with every placeholder replaced by its local path.
                let adapter = adapter.clone();
                let Some(tx) = adapter.event_tx.read().await.clone() else {
                    tracing::warn!("Feishu post images dropped: event channel not ready");
                    return Ok(());
                };
                let is_group = chat_type == "group";
                let message_id = message_id_str.to_string();
                tokio::spawn(async move {
                    let mut paths: Vec<Option<PathBuf>> = Vec::with_capacity(image_keys.len());
                    for key in &image_keys {
                        if key.is_empty() {
                            paths.push(None);
                            continue;
                        }
                        let data = match adapter
                            .download_message_resource(&message_id, key, "image")
                            .await
                        {
                            Ok(d) if !d.is_empty() => d,
                            Ok(_) => {
                                tracing::warn!("Feishu post image {key} downloaded empty");
                                paths.push(None);
                                continue;
                            }
                            Err(e) => {
                                tracing::warn!("Feishu post image {key} download failed: {e}");
                                paths.push(None);
                                continue;
                            }
                        };
                        match atim_core::images::save_inbound_image(
                            &adapter.atim_dir,
                            &data,
                            "image/png",
                        )
                        .await
                        {
                            Ok(p) => paths.push(Some(p)),
                            Err(e) => {
                                tracing::warn!("Feishu post image {key} save failed: {e}");
                                paths.push(None);
                            }
                        }
                    }

                    let out = render_post_with_paths(&post_text, &paths);

                    let _ = tx.send(ImEvent {
                        user_id,
                        target,
                        kind: ImEventKind::Text {
                            text: out,
                            is_mention: has_mention,
                            is_group,
                            message_id: Some(message_id),
                        },
                    });
                });
                return Ok(());
            }
        }
        "image" => {
            let image_key = parsed_content["image_key"]
                .as_str()
                .unwrap_or("")
                .to_string();
            // The download is a multi-second HTTP call and the payload loop is
            // sequential, so running it inline would stall every text message
            // queued behind it. Emit the Photo event from the spawned task
            // instead of falling through to the shared emit below.
            let adapter = adapter.clone();
            let Some(tx) = adapter.event_tx.read().await.clone() else {
                tracing::warn!("Feishu image {image_key} dropped: event channel not ready");
                return Ok(());
            };
            let is_group = chat_type == "group";
            let message_id = message_id_str.to_string();
            tokio::spawn(async move {
                // Don't swallow download errors — an empty vec on failure keeps
                // the server-side flow uniform (it replies "图片数据为空"), but
                // the cause must land in the log.
                let data = match adapter
                    .download_message_resource(&message_id, &image_key, "image")
                    .await
                {
                    Ok(d) if !d.is_empty() => d,
                    Ok(_) => {
                        tracing::warn!("Feishu image {image_key} downloaded empty");
                        Vec::new()
                    }
                    Err(e) => {
                        tracing::warn!("Feishu image {image_key} download failed: {e}");
                        Vec::new()
                    }
                };
                let _ = tx.send(ImEvent {
                    user_id,
                    target,
                    kind: ImEventKind::Photo {
                        caption: None,
                        data,
                        mime_type: "image/png".into(),
                        is_mention: false,
                        is_group,
                        message_id: Some(message_id),
                    },
                });
            });
            return Ok(());
        }
        "file" => {
            let file_key = parsed_content["file_key"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let file_name = parsed_content["file_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("file")
                .to_string();
            if file_key.is_empty() {
                tracing::warn!("Feishu file message without file_key, skipping");
                return Ok(());
            }
            // Same reasoning as images: the download is a multi-second HTTP
            // call on a sequential payload loop, so emit from a spawned task.
            let adapter = adapter.clone();
            let Some(tx) = adapter.event_tx.read().await.clone() else {
                tracing::warn!("Feishu file {file_name} dropped: event channel not ready");
                return Ok(());
            };
            let is_group = chat_type == "group";
            let message_id = message_id_str.to_string();
            tokio::spawn(async move {
                let data = match adapter
                    .download_message_resource(&message_id, &file_key, "file")
                    .await
                {
                    Ok(d) if !d.is_empty() => d,
                    Ok(_) => {
                        tracing::warn!("Feishu file {file_name} downloaded empty");
                        Vec::new()
                    }
                    Err(e) => {
                        tracing::warn!("Feishu file {file_name} download failed: {e}");
                        Vec::new()
                    }
                };
                let _ = tx.send(ImEvent {
                    user_id,
                    target,
                    kind: ImEventKind::File {
                        file_name,
                        data,
                        is_mention: has_mention,
                        is_group,
                        message_id: Some(message_id),
                    },
                });
            });
            return Ok(());
        }
        "merge_forward" => {
            // The event only carries the fixed "Merged and Forwarded Message"
            // placeholder; the sub-messages (and their images/files) live
            // behind the message-detail API. Fetching and downloading them is
            // a multi-second task, so emit from a spawned task like the other
            // media branches.
            let adapter = adapter.clone();
            let Some(tx) = adapter.event_tx.read().await.clone() else {
                tracing::warn!(
                    "Feishu merge_forward {message_id_str} dropped: event channel not ready"
                );
                return Ok(());
            };
            let is_group = chat_type == "group";
            let message_id = message_id_str.to_string();
            tokio::spawn(async move {
                let text = merged_forward_text(&adapter, &message_id).await;
                let _ = tx.send(ImEvent {
                    user_id,
                    target,
                    kind: ImEventKind::Text {
                        text,
                        is_mention: has_mention,
                        is_group,
                        message_id: Some(message_id),
                    },
                });
            });
            return Ok(());
        }
        _ => {
            tracing::debug!("Skipping unknown msg_type: {msg_type}");
            return Ok(()); // skip audio, sticker, etc.
        }
    };

    tracing::debug!(
        "Feishu emit: user_id={user_id:?} msg_type={msg_type} chat_type={chat_type} has_mention={has_mention} text_len={} text_preview={:?}",
        text.len(),
        &text.chars().take(100).collect::<String>(),
    );
    if let Some(tx) = adapter.event_tx.read().await.as_ref() {
        let _ = tx.send(ImEvent {
            user_id,
            target,
            kind,
        });
    }

    Ok(())
}

async fn handle_card_action(adapter: &FeishuAdapter, payload: &serde_json::Value) -> Result<()> {
    let event = &payload["event"];
    let action_value = &event["action"]["value"];

    // WS mode: fields are nested under operator/context, not at event top level.
    // Webhook mode: fields are at event top level.
    let operator = &event["operator"];
    let context = &event["context"];

    let open_id = operator["open_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| event["open_id"].as_str())
        .unwrap_or("");

    let chat_id = context["open_chat_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| event["chat_id"].as_str())
        .unwrap_or(open_id); // fallback to open_id for p2p

    let message_id = context["open_message_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| event["message_id"].as_str())
        .unwrap_or("");

    // Determine chat_type from explicit field (Feishu card actions don't send
    // chat_type, so this will default to p2p unless Feishu adds the field).
    // Do NOT use the chat_id prefix ("oc_" / "on_") since Feishu uses "oc_" for
    // both p2p and group chats — that would misclassify p2p as group.
    let explicit_chat_type = event["chat_type"].as_str().unwrap_or("p2p");
    let is_group = explicit_chat_type == "group";
    let chat_type = if is_group { "group" } else { "p2p" };

    tracing::warn!(
        "Card action event: open_id={open_id} chat_id={chat_id} chat_type={chat_type} msg_id={message_id}",
    );

    // Feishu card action values are JSON objects — extract the "action" field
    let data = match action_value["action"].as_str() {
        Some(a) => a.to_string(),
        None => action_value["data"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| serde_json::to_string(action_value).unwrap_or_default()),
    };
    tracing::debug!("Card action: data={data} chat_type={chat_type}");

    let user_id = adapter.register_user(open_id).await;

    // Check for thread_id in the card action context (Feishu may include it
    // for messages sent to topic threads), or root_id in the event envelope.
    let root_id = event["root_id"].as_str().filter(|s| !s.is_empty());
    let ctx_thread_id = context["thread_id"].as_str().filter(|s| !s.is_empty());

    tracing::warn!(
        "Card action thread resolution: root_id={:?} ctx_thread_id={:?} is_group={is_group} chat_id={chat_id} raw_event={}",
        root_id,
        ctx_thread_id,
        serde_json::to_string(event).unwrap_or_default(),
    );

    let thread_id = if let Some(tid) = ctx_thread_id.or(root_id) {
        Some(adapter.register_thread(tid).await)
    } else {
        // Always derive a thread_id from chat_id for card actions.
        // Feishu doesn't include chat_type in card events, so we can't
        // distinguish p2p from group. Using the chat-derived thread_id
        // keeps card actions consistent with text messages, which now
        // also use register_chat_thread for non-topic chats (both p2p
        // and group).
        Some(adapter.register_chat_thread(chat_id).await)
    };

    let target = MessageTarget {
        chat_id: adapter.register_chat(chat_id).await,
        thread_id,
        chat_name: None,
    };

    let action_token = event["action"]["token"]
        .as_str()
        .or_else(|| event["action_token"].as_str())
        .map(String::from);

    if let Some(tx) = adapter.event_tx.read().await.as_ref() {
        let _ = tx.send(ImEvent {
            user_id,
            target,
            kind: ImEventKind::CallbackQuery {
                data,
                msg_id: MessageId(message_id.to_string()),
                callback_query_id: action_token,
            },
        });
    }

    Ok(())
}

async fn handle_bot_added_event(
    adapter: &FeishuAdapter,
    payload: &serde_json::Value,
) -> Result<()> {
    let chat_id_str = payload["event"]["chat_id"].as_str().unwrap_or("");
    if chat_id_str.is_empty() {
        return Ok(());
    }
    let chat_id = ChatId(FeishuAdapter::hash_id(chat_id_str));
    let chat_name = payload["event"]["chat_name"]
        .as_str()
        .map(|s| s.to_string());
    if let Some(tx) = adapter.event_tx.read().await.as_ref() {
        let _ = tx.send(ImEvent {
            user_id: UserId(0),
            target: MessageTarget {
                chat_id,
                thread_id: None,
                chat_name,
            },
            kind: ImEventKind::BotAdded { chat_name: None },
        });
    }
    Ok(())
}

// ── Card renderer ──

/// Build a Feishu interactive card (v1 schema) from a [`Card`].
///
/// Mirrors cc-connect's `renderCardMap`: header → templated title bar,
/// Markdown → `markdown`, Divider → `hr`, Actions → `action` container or
/// equal-width `column_set` (bisect for exactly two buttons), ListItem →
/// description+button row, Note → footnote, Select → `select_static`.
fn render_fs_card(card: &Card) -> serde_json::Value {
    let mut card_out = serde_json::json!({
        "config": { "wide_screen_mode": true },
    });

    if let Some(header) = &card.header {
        let color = if header.color.is_empty() {
            "blue"
        } else {
            &header.color
        };
        card_out["header"] = serde_json::json!({
            "title": { "tag": "plain_text", "content": header.title },
            "template": color,
        });
    }

    let mut elements: Vec<serde_json::Value> = Vec::new();
    for element in &card.elements {
        match element {
            CardElement::Markdown(content) => elements.push(serde_json::json!({
                "tag": "markdown",
                "content": content,
            })),
            CardElement::Divider => elements.push(serde_json::json!({"tag": "hr"})),
            CardElement::Actions { buttons, layout } => {
                if buttons.is_empty() {
                    continue;
                }
                if *layout == ActionLayout::EqualColumns {
                    let mut columns: Vec<serde_json::Value> = Vec::new();
                    for btn in buttons {
                        let mut action = fs_button(btn);
                        action["width"] = serde_json::json!("fill");
                        columns.push(serde_json::json!({
                            "tag": "column",
                            "width": "weighted",
                            "weight": 1,
                            "vertical_align": "center",
                            "horizontal_align": "center",
                            "elements": [action],
                        }));
                    }
                    let mut column_set = serde_json::json!({
                        "tag": "column_set",
                        "columns": columns,
                    });
                    if buttons.len() == 2 {
                        column_set["flex_mode"] = serde_json::json!("bisect");
                    }
                    elements.push(column_set);
                } else {
                    let actions: Vec<serde_json::Value> = buttons.iter().map(fs_button).collect();
                    elements.push(serde_json::json!({
                        "tag": "action",
                        "actions": actions,
                    }));
                }
            }
            CardElement::ListItem {
                text,
                btn_text,
                btn_variant,
                btn_value,
            } => {
                elements.push(serde_json::json!({
                    "tag": "column_set",
                    "flex_mode": "none",
                    "columns": [
                        {
                            "tag": "column",
                            "width": "weighted",
                            "weight": 5,
                            "vertical_align": "center",
                            "elements": [{ "tag": "markdown", "content": text }],
                        },
                        {
                            "tag": "column",
                            "width": "auto",
                            "vertical_align": "center",
                            "elements": [fs_button(&CardButton {
                                text: btn_text.clone(),
                                variant: *btn_variant,
                                value: btn_value.clone(),
                            })],
                        },
                    ],
                }));
            }
            CardElement::Note(text) => elements.push(serde_json::json!({
                "tag": "note",
                "elements": [{ "tag": "plain_text", "content": text }],
            })),
            CardElement::Select {
                placeholder,
                options,
                init_value,
            } => {
                let opts: Vec<serde_json::Value> = options
                    .iter()
                    .map(|(t, v)| {
                        serde_json::json!({
                            "text": { "tag": "plain_text", "content": t },
                            "value": v,
                        })
                    })
                    .collect();
                let mut select = serde_json::json!({
                    "tag": "select_static",
                    "placeholder": { "tag": "plain_text", "content": placeholder },
                    "options": opts,
                });
                if let Some(iv) = init_value {
                    select["initial_option"] = serde_json::json!(iv);
                }
                elements.push(serde_json::json!({
                    "tag": "action",
                    "actions": [select],
                }));
            }
        }
    }

    if elements.is_empty() {
        elements.push(serde_json::json!({"tag": "markdown", "content": " "}));
    }
    card_out["elements"] = serde_json::Value::Array(elements);
    card_out
}

/// Render a single Feishu button element.
fn fs_button(btn: &CardButton) -> serde_json::Value {
    serde_json::json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": btn.text },
        "type": btn.variant.feishu_type(),
        "value": { "action": btn.value },
    })
}

/// Extract plain text from a Feishu `post` rich-text block.
/// Extract the text of a rich-text (post) message along with the image keys
/// it embeds, in order.
///
/// Every `img` element contributes exactly one ` [image] ` placeholder to the
/// text and one entry to the key list (empty when the element carries no
/// `image_key`), so callers can substitute the placeholders positionally.
fn extract_post_content(content: &serde_json::Value) -> (String, Vec<String>) {
    let mut result = String::new();
    let mut image_keys = Vec::new();

    if let Some(title) = content["title"].as_str()
        && !title.is_empty()
    {
        result.push_str(title);
        result.push('\n');
    }

    if let Some(paragraphs) = content["content"].as_array() {
        for (i, para) in paragraphs.iter().enumerate() {
            if i > 0 {
                result.push('\n');
            }
            if let Some(elements) = para.as_array() {
                for el in elements {
                    let tag = el["tag"].as_str().unwrap_or("");
                    match tag {
                        "text" => {
                            if let Some(t) = el["text"].as_str() {
                                result.push_str(t);
                            }
                        }
                        "a" => {
                            if let Some(t) = el["text"].as_str() {
                                result.push_str(t);
                            }
                            if let Some(href) = el["href"].as_str() {
                                result.push_str(&format!(" ({href})"));
                            }
                        }
                        "at" => {
                            if let Some(name) = el["user_name"].as_str() {
                                result.push('@');
                                result.push_str(name);
                            } else if let Some(open_id) = el["user_id"].as_str() {
                                result.push_str(&format!("@user:{open_id}"));
                            }
                        }
                        "md" => {
                            if let Some(t) = el["text"].as_str() {
                                result.push_str(t);
                            }
                        }
                        "img" => {
                            image_keys.push(el["image_key"].as_str().unwrap_or("").to_string());
                            result.push_str(" [image] ");
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    (result, image_keys)
}

/// Replace each ` [image] ` placeholder with its resolved local path, in
/// order. A placeholder whose image failed to download stays as-is.
fn render_post_with_paths(post_text: &str, paths: &[Option<PathBuf>]) -> String {
    let parts: Vec<&str> = post_text.split(" [image] ").collect();
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        out.push_str(part);
        if i + 1 < parts.len() {
            match paths.get(i).and_then(|p| p.as_ref()) {
                Some(path) => {
                    out.push_str(" [image] ");
                    out.push_str(&path.display().to_string());
                    out.push(' ');
                }
                None => out.push_str(" [image] "),
            }
        }
    }
    out
}

/// Describe one merged-forward sub-message as plain text for the agent.
///
/// Images and files are downloaded from the sub-message and saved under the
/// atim dir, so the agent receives a path it can read — the same handoff the
/// standalone attachment branches use.
async fn merged_forward_item_text(
    adapter: &FeishuAdapter,
    merge_message_id: &str,
    item: &serde_json::Value,
) -> Option<String> {
    let msg_type = item["msg_type"].as_str().unwrap_or("");
    let content_str = item["body"]["content"].as_str().unwrap_or("{}");
    let parsed: serde_json::Value = serde_json::from_str(content_str).unwrap_or_default();

    match msg_type {
        "text" => parsed["text"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        "image" => {
            let key = parsed["image_key"].as_str().unwrap_or("");
            if key.is_empty() {
                return None;
            }
            // The resource API answers 234003 ("File not in msg") for a
            // sub-message id; the merged message is the addressable handle
            // for its sub-messages' resources.
            match adapter
                .download_message_resource(merge_message_id, key, "image")
                .await
            {
                Ok(data) if !data.is_empty() => {
                    match atim_core::images::save_inbound_image(&adapter.atim_dir, &data, "").await
                    {
                        Ok(path) => Some(format!("[image] {}", path.display())),
                        Err(e) => {
                            tracing::warn!("Merged-forward image {key} save failed: {e}");
                            None
                        }
                    }
                }
                Ok(_) => {
                    tracing::warn!("Merged-forward image {key} downloaded empty");
                    None
                }
                Err(e) => {
                    tracing::warn!("Merged-forward image {key} download failed: {e}");
                    None
                }
            }
        }
        "file" => {
            let key = parsed["file_key"].as_str().unwrap_or("");
            let name = parsed["file_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("file");
            if key.is_empty() {
                return None;
            }
            match adapter
                .download_message_resource(merge_message_id, key, "file")
                .await
            {
                Ok(data) if !data.is_empty() => {
                    match atim_core::files::save_inbound_file(&adapter.atim_dir, name, &data).await
                    {
                        Ok(path) => Some(format!(
                            "[file] {} ({}, {} KB)",
                            path.display(),
                            name,
                            data.len() / 1024
                        )),
                        Err(e) => {
                            tracing::warn!("Merged-forward file {key} save failed: {e}");
                            None
                        }
                    }
                }
                Ok(_) => {
                    tracing::warn!("Merged-forward file {key} downloaded empty");
                    None
                }
                Err(e) => {
                    tracing::warn!("Merged-forward file {key} download failed: {e}");
                    None
                }
            }
        }
        "post" => {
            // Rich text inside the record: same extraction as a standalone
            // post, with the images pulled from the sub-message.
            let post_obj = &parsed["post"];
            let locale = if post_obj["zh_cn"].is_object() {
                "zh_cn"
            } else if post_obj["en_us"].is_object() {
                "en_us"
            } else {
                ""
            };
            let post_content: Option<&serde_json::Value> = if !locale.is_empty() {
                Some(&post_obj[locale])
            } else if parsed["content"].is_array() {
                Some(&parsed)
            } else {
                None
            };
            let (text, keys) = post_content.map(extract_post_content).unwrap_or_default();
            let mut paths: Vec<Option<PathBuf>> = Vec::with_capacity(keys.len());
            for key in &keys {
                if key.is_empty() {
                    paths.push(None);
                    continue;
                }
                match adapter
                    .download_message_resource(merge_message_id, key, "image")
                    .await
                {
                    Ok(d) if !d.is_empty() => {
                        paths.push(
                            atim_core::images::save_inbound_image(&adapter.atim_dir, &d, "")
                                .await
                                .ok(),
                        );
                    }
                    _ => paths.push(None),
                }
            }
            let text = render_post_with_paths(&text, &paths);
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            }
        }
        "merge_forward" => None, // nested records are not expanded
        other => Some(format!("[{other} message]")),
    }
}

/// Render a merged-forward record as one prompt: every sub-message in order,
/// with attachments referenced by their saved paths.
async fn merged_forward_text(adapter: &FeishuAdapter, message_id: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    match adapter
        .api_get(&format!("/im/v1/messages/{message_id}"))
        .await
    {
        Ok(data) => {
            for item in data["items"].as_array().into_iter().flatten() {
                if item["msg_type"].as_str() == Some("merge_forward") {
                    continue;
                }
                if let Some(text) = merged_forward_item_text(adapter, message_id, item).await {
                    if !text.trim().is_empty() {
                        lines.push(text);
                    }
                }
            }
        }
        Err(e) => tracing::warn!("Merged-forward {message_id} fetch failed: {e}"),
    }
    if lines.is_empty() {
        return format!("[merged forward message {message_id}] (no readable content)");
    }
    format!("[merged forward message]\n{}", lines.join("\n"))
}

#[cfg(test)]
fn extract_post_content_text(content: &serde_json::Value) -> String {
    extract_post_content(content).0
}

// ── Tests ──

#[cfg(test)]
mod tests {
    use super::*;
    use atim_core::card::ButtonVariant;

    #[test]
    fn test_hash_id_deterministic() {
        let id = "ou_abc123";
        let h1 = FeishuAdapter::hash_id(id);
        let h2 = FeishuAdapter::hash_id(id);
        assert_eq!(h1, h2);
    }

    #[test]
    fn test_hash_id_unique_per_input() {
        let h1 = FeishuAdapter::hash_id("ou_a");
        let h2 = FeishuAdapter::hash_id("ou_b");
        assert_ne!(h1, h2);
    }

    #[test]
    fn test_render_fs_card_header_and_divider() {
        let card = Card::builder()
            .header("Choose Agent", "blue")
            .markdown("Pick an agent")
            .divider()
            .note("Click to proceed")
            .build();
        let rendered = render_fs_card(&card);
        assert_eq!(rendered["header"]["title"]["content"], "Choose Agent");
        assert_eq!(rendered["header"]["template"], "blue");
        let elements = rendered["elements"].as_array().unwrap();
        assert_eq!(elements[0]["tag"], "markdown");
        assert_eq!(elements[1]["tag"], "hr");
        assert_eq!(elements[2]["tag"], "note");
    }

    #[test]
    fn test_render_fs_card_equal_columns_bisect() {
        let card = Card::builder()
            .actions_equal(vec![
                CardButton::primary("✅ Submit", "ui:enter"),
                CardButton::danger("✖ Cancel", "ui:esc"),
            ])
            .build();
        let rendered = render_fs_card(&card);
        let elements = rendered["elements"].as_array().unwrap();
        // two equal-width buttons → column_set with bisect flex_mode
        assert_eq!(elements[0]["tag"], "column_set");
        assert_eq!(elements[0]["flex_mode"], "bisect");
        let columns = elements[0]["columns"].as_array().unwrap();
        assert_eq!(columns.len(), 2);
        let first_btn = &columns[0]["elements"][0];
        assert_eq!(first_btn["type"], "primary");
        assert_eq!(first_btn["width"], "fill");
        assert_eq!(first_btn["value"]["action"], "ui:enter");
        let second_btn = &columns[1]["elements"][0];
        assert_eq!(second_btn["type"], "danger");
    }

    #[test]
    fn test_render_fs_card_list_item_and_row() {
        let card = Card::builder()
            .list_item(
                "🚀 claude",
                "✅ Use",
                ButtonVariant::Primary,
                "cb:0:agent:claude",
            )
            .actions(vec![CardButton::default("More", "cb:0:more")])
            .build();
        let rendered = render_fs_card(&card);
        let elements = rendered["elements"].as_array().unwrap();
        // list item → column_set with text + trailing button
        let item_columns = elements[0]["columns"].as_array().unwrap();
        assert_eq!(elements[0]["tag"], "column_set");
        assert_eq!(item_columns[0]["elements"][0]["content"], "🚀 claude");
        assert_eq!(item_columns[1]["elements"][0]["type"], "primary");
        assert_eq!(
            item_columns[1]["elements"][0]["value"]["action"],
            "cb:0:agent:claude"
        );
        // plain row → action container
        assert_eq!(elements[1]["tag"], "action");
        let row_btns = elements[1]["actions"].as_array().unwrap();
        assert_eq!(row_btns[0]["type"], "default");
    }

    #[test]
    fn test_render_fs_card_defaults_header_blue() {
        let card = Card::builder().header("Untitled", "carmine").build();
        let rendered = render_fs_card(&card);
        assert_eq!(rendered["header"]["template"], "carmine");
    }

    #[test]
    fn test_extract_post_content_text_simple() {
        let content = serde_json::json!({
            "title": "Note",
            "content": [[
                { "tag": "text", "text": "Hello, world!" }
            ]]
        });
        let result = extract_post_content_text(&content);
        assert!(result.contains("Hello, world!"));
        assert!(result.contains("Note"));
    }

    #[test]
    fn test_extract_post_content_text_with_link() {
        let content = serde_json::json!({
            "title": "",
            "content": [[
                { "tag": "text", "text": "Check out " },
                { "tag": "a", "text": "this link", "href": "https://example.com" }
            ]]
        });
        let result = extract_post_content_text(&content);
        assert!(result.contains("Check out"));
        assert!(result.contains("this link"));
        assert!(result.contains("example.com"));
    }

    #[test]
    fn test_extract_post_content_text_with_mention() {
        let content = serde_json::json!({
            "title": "",
            "content": [[
                { "tag": "text", "text": "Hey " },
                { "tag": "at", "user_name": "Alice", "user_id": "ou_xxx" }
            ]]
        });
        let result = extract_post_content_text(&content);
        assert!(result.contains("Hey"));
        assert!(result.contains("Alice"));
    }

    #[test]
    fn test_extract_post_content_text_multi_paragraph() {
        let content = serde_json::json!({
            "title": "",
            "content": [
                [{ "tag": "text", "text": "First paragraph" }],
                [{ "tag": "text", "text": "Second paragraph" }],
            ]
        });
        let result = extract_post_content_text(&content);
        assert!(result.contains("First paragraph"));
        assert!(result.contains("Second paragraph"));
        let lines: Vec<&str> = result.lines().collect();
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn test_extract_post_content_text_empty() {
        let content = serde_json::json!({});
        let result = extract_post_content_text(&content);
        assert_eq!(result, "");
    }

    #[test]
    fn test_extract_post_content_text_markdown_tag() {
        let content = serde_json::json!({
            "title": "",
            "content": [[
                { "tag": "md", "text": "**bold** and `code`" }
            ]]
        });
        let result = extract_post_content_text(&content);
        assert!(result.contains("bold"));
        assert!(result.contains("code"));
    }

    #[test]
    fn test_extract_post_content_text_image_placeholder() {
        let content = serde_json::json!({
            "title": "",
            "content": [[
                { "tag": "text", "text": "See this: " },
                { "tag": "img", "image_key": "img_xxx" }
            ]]
        });
        let result = extract_post_content_text(&content);
        assert!(result.contains("See this"));
        assert!(result.contains("[image]"));
    }

    #[test]
    fn test_extract_post_content_collects_image_keys_in_order() {
        let content = serde_json::json!({
            "title": "T",
            "content": [
                [
                    { "tag": "text", "text": "before" },
                    { "tag": "img", "image_key": "img_1" },
                    { "tag": "text", "text": "after" }
                ],
                [
                    { "tag": "img", "image_key": "img_2" },
                    { "tag": "img" }
                ]
            ]
        });
        let (text, keys) = extract_post_content(&content);
        // One placeholder per img element, with or without an image_key.
        assert_eq!(text.matches(" [image] ").count(), 3);
        assert_eq!(
            keys,
            vec!["img_1".to_string(), "img_2".to_string(), String::new()]
        );
    }

    #[tokio::test]
    async fn test_merged_forward_item_text_handles_plain_content() {
        let dir = std::env::temp_dir().join(format!("atim-merge-test-{}", std::process::id()));
        let adapter = FeishuAdapter::new("app".into(), "secret".into(), dir);

        let text = serde_json::json!({
            "msg_type": "text",
            "message_id": "om_sub",
            "body": {"content": "{\"text\":\"  hello  \"}"}
        });
        assert_eq!(
            merged_forward_item_text(&adapter, "om_merge", &text)
                .await
                .as_deref(),
            Some("hello")
        );

        let empty = serde_json::json!({
            "msg_type": "text",
            "message_id": "om_sub",
            "body": {"content": "{\"text\":\"   \"}"}
        });
        assert_eq!(
            merged_forward_item_text(&adapter, "om_merge", &empty).await,
            None
        );

        // Types we cannot render still leave a trace in the prompt.
        let sticker = serde_json::json!({
            "msg_type": "sticker",
            "message_id": "om_sub",
            "body": {"content": "{}"}
        });
        assert_eq!(
            merged_forward_item_text(&adapter, "om_merge", &sticker)
                .await
                .as_deref(),
            Some("[sticker message]")
        );

        // Nested records are not expanded.
        let nested = serde_json::json!({
            "msg_type": "merge_forward",
            "message_id": "om_sub",
            "body": {"content": "{}"}
        });
        assert_eq!(
            merged_forward_item_text(&adapter, "om_merge", &nested).await,
            None
        );
    }

    #[test]
    fn test_extract_bot_identity_accepts_every_response_shape() {
        // `/bot/v3/info` as it actually answers today.
        let nested = serde_json::json!({
            "code": 0, "msg": "ok",
            "bot": {
                "activate_status": 2,
                "app_name": "AtimBot",
                "open_id": "ou_bot",
                "ip_white_list": []
            }
        });
        assert_eq!(
            extract_bot_identity(&nested),
            (Some("ou_bot".into()), Some("AtimBot".into()))
        );

        // Wrapped in data, and the older app_open_id key.
        let wrapped = serde_json::json!({
            "code": 0, "msg": "ok",
            "data": {"app_name": "AtimBot", "app_open_id": "ou_bot"}
        });
        assert_eq!(
            extract_bot_identity(&wrapped),
            (Some("ou_bot".into()), Some("AtimBot".into()))
        );

        // Top-level fields, in case the endpoint drops the wrapper.
        let top = serde_json::json!({
            "code": 0, "msg": "ok",
            "activate_status": 2,
            "app_name": "AtimBot",
            "open_id": "ou_bot"
        });
        assert_eq!(
            extract_bot_identity(&top),
            (Some("ou_bot".into()), Some("AtimBot".into()))
        );

        // No usable identity: matching must stay conservative.
        let empty = serde_json::json!({"code": 0, "msg": "ok"});
        assert_eq!(extract_bot_identity(&empty), (None, None));
    }

    #[test]
    fn test_mentions_bot_matches_only_the_bot() {
        let other = serde_json::json!([{
            "key": "@_user_1",
            "id": {"open_id": "ou_human"},
            "name": "张元湃"
        }]);
        let bot = serde_json::json!([{
            "key": "@_user_1",
            "id": {"open_id": "ou_bot"},
            "name": "AtimBot"
        }]);
        let other = other.as_array().unwrap();
        let bot = bot.as_array().unwrap();

        // The regression: @-mentioning another member is not a bot mention.
        assert!(!mentions_bot(other, Some("ou_bot"), Some("AtimBot")));
        assert!(mentions_bot(bot, Some("ou_bot"), Some("AtimBot")));

        // Before the bot's identity is fetched, fall back to the name.
        assert!(mentions_bot(bot, None, Some("AtimBot")));
        assert!(!mentions_bot(other, None, Some("AtimBot")));

        // With no identity at all, keep the permissive startup behaviour.
        assert!(mentions_bot(other, None, None));
        assert!(!mentions_bot(&[], Some("ou_bot"), Some("AtimBot")));
    }

    #[test]
    fn test_feishu_file_type_maps_extensions() {
        assert_eq!(feishu_file_type("report.pdf"), "pdf");
        assert_eq!(feishu_file_type("SPEC.DOCX"), "doc");
        assert_eq!(feishu_file_type("data.xlsx"), "xls");
        assert_eq!(feishu_file_type("deck.pptx"), "ppt");
        assert_eq!(feishu_file_type("voice.ogg"), "opus");
        assert_eq!(feishu_file_type("clip.mp4"), "mp4");
        // Anything Feishu cannot classify goes up as a generic stream.
        assert_eq!(feishu_file_type("icon-style-guide.zip"), "stream");
        assert_eq!(feishu_file_type("noext"), "stream");
    }

    #[test]
    fn test_render_post_with_paths_substitutes_in_order() {
        let text = "a [image] b [image] c [image] d";
        let paths = vec![
            Some(std::path::PathBuf::from("/tmp/one.jpg")),
            None, // download failed — placeholder must survive
            Some(std::path::PathBuf::from("/tmp/three.png")),
        ];
        let out = render_post_with_paths(text, &paths);
        assert_eq!(
            out,
            "a [image] /tmp/one.jpg b [image] c [image] /tmp/three.png d"
        );
    }
}
