use serde::{Deserialize, Serialize};

use crate::message::SessionId;

// ── V2 types — session-driven design ──

/// A known session identified by its stable session_id (UUID).
/// session_id is the real identity — window_id (@id) is ephemeral.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: String,
    pub agent_type: String,
}

/// Current tmux window to session mapping. Transient — rebuilt on restart.
/// window_id is just a transient property, never a persistent identity.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowBinding {
    pub window_id: String,
    pub session_id: String,
    pub cwd: String,
    pub agent_type: String,
    pub window_name: String,
}

/// A stable chat-to-session binding. References session_id directly,
/// not window_id — so message routing doesn't depend on ephemeral @id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatBinding {
    pub user_id: i64,
    pub thread_id: i64,
    pub chat_id: i64,
    pub display_name: String,
    pub group_chat_id: Option<i64>,
    pub topic_name: Option<String>,
    pub session_id: String,
    /// When true, only respond to @-mentions in group chats (default: false).
    #[serde(default)]
    pub reply_at_only: bool,
}

/// Server runtime state — all in-memory mappings derived from the DB.
#[derive(Debug, Clone, Default)]
pub struct RuntimeState {
    /// Known sessions keyed by session_id.
    pub sessions: std::collections::HashMap<String, SessionInfo>,
    /// Active tmux window bindings keyed by window_id.
    pub window_bindings: std::collections::HashMap<String, WindowBinding>,
    /// Stable chat bindings (ordered, most recent last).
    pub chat_bindings: Vec<ChatBinding>,
}

impl RuntimeState {
    /// Resolve WindowBinding for the given (user_id, thread_id) via ChatBinding → session_id.
    pub fn resolve_window_binding(&self, user_id: i64, thread_id: i64) -> Option<&WindowBinding> {
        let cb = self
            .chat_bindings
            .iter()
            .find(|b| b.user_id == user_id && b.thread_id == thread_id)?;
        if cb.session_id.is_empty() {
            return None;
        }
        self.window_bindings
            .values()
            .find(|wb| wb.session_id == cb.session_id)
    }

    /// Resolve window_id string for the given (user_id, thread_id).
    pub fn resolve_window_id(&self, user_id: i64, thread_id: i64) -> Option<&str> {
        self.resolve_window_binding(user_id, thread_id)
            .map(|wb| wb.window_id.as_str())
    }

    /// Iterate all (ChatBinding, WindowBinding) pairs joined by session_id.
    /// Skips bindings with empty session_id or no matching window.
    pub fn resolved_bindings(&self) -> Vec<(&ChatBinding, &WindowBinding)> {
        self.chat_bindings
            .iter()
            .filter_map(|cb| {
                if cb.session_id.is_empty() {
                    None
                } else {
                    self.window_bindings
                        .values()
                        .find(|wb| wb.session_id == cb.session_id)
                        .map(|wb| (cb, wb))
                }
            })
            .collect()
    }

    /// Find a ChatBinding matching (user_id, thread_id), then look up its window_id.
    /// Returns (ChatBinding, window_id) or None.
    pub fn chat_binding_with_window(
        &self,
        user_id: i64,
        thread_id: i64,
    ) -> Option<(&ChatBinding, &str)> {
        let cb = self
            .chat_bindings
            .iter()
            .find(|b| b.user_id == user_id && b.thread_id == thread_id)?;
        let wid = self.resolve_window_id(user_id, thread_id)?;
        Some((cb, wid))
    }

    /// Find the chat binding that should handle an inbound message.
    ///
    /// The member's own binding wins (p2p chats, and the group member who
    /// created the session). Group chats are shared: any member @-ing the bot
    /// talks to the group's session, so when the sender has no binding of
    /// their own, fall back to a binding for the same chat regardless of who
    /// created it — preferring one whose session still has a live window
    /// binding.
    pub fn find_chat_binding(
        &self,
        user_id: i64,
        thread_id: i64,
        chat_id: i64,
        is_group: bool,
    ) -> Option<&ChatBinding> {
        if let Some(cb) = self
            .chat_bindings
            .iter()
            .find(|b| b.user_id == user_id && b.thread_id == thread_id)
        {
            return Some(cb);
        }
        if let Some(cb) = self
            .chat_bindings
            .iter()
            .find(|b| b.user_id == user_id && b.chat_id == chat_id)
        {
            return Some(cb);
        }
        if !is_group {
            return None;
        }
        let candidates: Vec<&ChatBinding> = self
            .chat_bindings
            .iter()
            .filter(|b| b.chat_id == chat_id)
            .collect();
        let picked = candidates
            .iter()
            .find(|b| {
                !b.session_id.is_empty()
                    && self
                        .window_bindings
                        .values()
                        .any(|wb| wb.session_id == b.session_id)
            })
            .or_else(|| candidates.last())
            .copied()?;
        tracing::info!(
            "[binding] group fallback for user {user_id}: using '{}' (session {})",
            picked.display_name,
            picked.session_id
        );
        Some(picked)
    }
}

// ── Monitor / agent types (unchanged) ──

/// Information about a Claude/Copilot/Codex session.
#[derive(Debug, Clone)]
pub struct AgentSession {
    pub session_id: SessionId,
    pub summary: String,
    pub message_count: usize,
    pub file_path: String,
    pub agent_kind: super::message::AgentKind,
}

/// Tracked session for the monitor (byte offset tracking).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedSession {
    pub session_id: String,
    pub file_path: String,
    pub last_byte_offset: u64,
}

/// State for user window offset tracking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserWindowOffset {
    pub user_id: i64,
    pub window_id: String,
    pub offset: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cb(user: i64, chat: i64, thread: i64, session: &str, name: &str) -> ChatBinding {
        ChatBinding {
            user_id: user,
            thread_id: thread,
            chat_id: chat,
            display_name: name.into(),
            group_chat_id: None,
            topic_name: None,
            session_id: session.into(),
            reply_at_only: false,
        }
    }

    fn wb(window: &str, session: &str) -> WindowBinding {
        WindowBinding {
            window_id: window.into(),
            session_id: session.into(),
            cwd: String::new(),
            agent_type: "claude".into(),
            window_name: String::new(),
        }
    }

    #[test]
    fn test_group_member_falls_back_to_the_chat_binding() {
        let mut rt = RuntimeState::default();
        rt.chat_bindings.push(cb(1, 100, 100, "ses-1", "ops"));
        rt.window_bindings.insert("@0".into(), wb("@0", "ses-1"));

        let found = rt.find_chat_binding(2, 100, 100, true).expect("fallback");
        assert_eq!(found.user_id, 1);
        assert_eq!(found.session_id, "ses-1");
    }

    #[test]
    fn test_p2p_other_user_gets_no_binding() {
        let mut rt = RuntimeState::default();
        rt.chat_bindings.push(cb(1, 100, 100, "ses-1", "dm"));
        rt.window_bindings.insert("@0".into(), wb("@0", "ses-1"));

        assert!(rt.find_chat_binding(2, 100, 100, false).is_none());
    }

    #[test]
    fn test_own_binding_wins_over_the_group_fallback() {
        let mut rt = RuntimeState::default();
        rt.chat_bindings.push(cb(1, 100, 100, "ses-1", "owner"));
        rt.window_bindings.insert("@0".into(), wb("@0", "ses-1"));
        rt.chat_bindings.push(cb(2, 100, 100, "ses-2", "member"));
        rt.window_bindings.insert("@1".into(), wb("@1", "ses-2"));

        let found = rt.find_chat_binding(2, 100, 100, true).expect("own");
        assert_eq!(found.session_id, "ses-2");
    }

    #[test]
    fn test_group_fallback_prefers_a_live_window() {
        let mut rt = RuntimeState::default();
        rt.chat_bindings.push(cb(1, 100, 100, "", "stale"));
        rt.chat_bindings.push(cb(2, 100, 100, "ses-2", "live"));
        rt.window_bindings.insert("@0".into(), wb("@0", "ses-2"));

        let found = rt.find_chat_binding(3, 100, 100, true).expect("live");
        assert_eq!(found.session_id, "ses-2");
    }
}
