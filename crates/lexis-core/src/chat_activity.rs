//! In-memory rolling buffer of recent raw chat messages.
//!
//! Port of `src/autonomy/chatActivity.ts` (`ChatActivityBuffer`).
//!
//! Short-term memory only stores (user message -> bot response) pairs, i.e.
//! messages the bot actually answered. Everything else — the bulk of the
//! chat — would be invisible to the autonomy check-in. This buffer keeps the
//! live conversation visible so the bot can react to what is being said
//! *right now* instead of recycling old topics.
//!
//! Deliberately not persisted: it only makes sense for the live moment.
//!
//! `entries.lock().unwrap()` is safe: poisoning would require a panic
//! inside a critical section, and those sections only push/pop/copy plain
//! data.

use std::sync::Mutex;

use crate::rate_limiter::now_ms;

/// Port of `ChatActivityEntry` (`src/autonomy/chatActivity.ts:12`).
#[derive(Debug, Clone)]
pub struct ChatActivityEntry {
    pub username: String,
    pub message: String,
    /// Epoch milliseconds.
    pub ts: f64,
}

/// Port of `ChatActivityBuffer` (`src/autonomy/chatActivity.ts:18`).
pub struct ChatActivityBuffer {
    entries: Mutex<Vec<ChatActivityEntry>>,
    max_entries: f64,
    window_ms: f64,
}

impl Default for ChatActivityBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatActivityBuffer {
    /// JS constructor defaults: `maxEntries = 100`, `windowMs = 10 * 60 * 1000`.
    /// The app always uses the defaults (`new ChatActivityBuffer()`).
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            max_entries: 100.0,
            window_ms: 10.0 * 60.0 * 1000.0,
        }
    }

    /// JS `add` (`src/autonomy/chatActivity.ts:28`). Two separate
    /// `Date.now()` calls, like the original.
    pub fn add(&self, username: &str, message: &str) {
        let ts = now_ms();
        let cutoff = now_ms() - self.window_ms;
        let mut entries = self.entries.lock().unwrap();
        entries.push(ChatActivityEntry {
            username: username.to_string(),
            message: message.to_string(),
            ts,
        });
        // The JS `while (this.entries.length > this.maxEntries ||
        // this.entries[0].ts < cutoff)` would throw on an empty buffer
        // (unreachable: maxEntries is 100); the port guards the index.
        while (entries.len() as f64) > self.max_entries
            || entries.first().is_some_and(|e| e.ts < cutoff)
        {
            entries.remove(0);
        }
    }

    /// JS `recent()` (`src/autonomy/chatActivity.ts:37`): a copy, oldest
    /// first.
    pub fn recent(&self) -> Vec<ChatActivityEntry> {
        self.entries.lock().unwrap().clone()
    }

    /// JS `formatRecent()` (`src/autonomy/chatActivity.ts:42`): human-readable
    /// block for LLM context.
    pub fn format_recent(&self) -> String {
        let entries = self.entries.lock().unwrap();
        entries
            .iter()
            .map(|e| format!("{}: {}", e.username, e.message))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_recent_layout() {
        let buf = ChatActivityBuffer::new();
        buf.add("alice", "hello");
        buf.add("bob", "hi there");
        assert_eq!(buf.format_recent(), "alice: hello\nbob: hi there");
    }

    #[test]
    fn format_recent_empty() {
        let buf = ChatActivityBuffer::new();
        assert_eq!(buf.format_recent(), "");
    }

    #[test]
    fn recent_returns_copy() {
        let buf = ChatActivityBuffer::new();
        buf.add("alice", "hello");
        assert_eq!(buf.recent().len(), 1);
        assert_eq!(buf.recent()[0].username, "alice");
    }
}
