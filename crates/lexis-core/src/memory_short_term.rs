//! Short-term (rolling) conversation memory.
//!
//! Port of `src/memory/shortTerm.ts`. A bounded buffer of recent bot
//! exchanges, persisted to `short_term_memory.json` (ADR-004: same on-disk
//! format). Tracks a consolidation counter and a watermark id so long-term
//! consolidation only reviews new entries.

use serde::Deserialize;
use serde_json::Value;

use crate::config::BotConfig;
use crate::js::js_json_number;
use crate::logger::Logger;
use crate::paths;

/// Port of `ShortTermMemoryEntry` (`src/memory/shortTerm.ts:6`). Serialized by
/// hand in `save()` for byte-exact JS number rendering (see there).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortTermMemoryEntry {
    /// Monotonic id, survives eviction — used as the consolidation watermark.
    pub id: f64,
    pub username: String,
    pub user_message: String,
    pub bot_response: String,
}

/// On-disk entry shape. `id` is optional: entries written by older versions
/// have no id, and the loader assigns them sequential ids (`e.id ?? i + 1`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEntry {
    #[serde(default)]
    id: Option<f64>,
    username: String,
    user_message: String,
    bot_response: String,
}

/// On-disk shape (`src/memory/shortTerm.ts:14`). Every field is read through
/// JS `??` in the original, so a missing or `null` field falls back.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShortTermMemoryData {
    #[serde(default)]
    entries: Option<Vec<RawEntry>>,
    #[serde(default)]
    consolidation_counter: Option<f64>,
    #[serde(default)]
    last_consolidated_id: Option<f64>,
}

/// Port of `ShortTermMemory` (`src/memory/shortTerm.ts:22`).
pub struct ShortTermMemory {
    entries: Vec<ShortTermMemoryEntry>,
    consolidation_counter: f64,
    last_consolidated_id: f64,
    next_id: f64,
    max_size: f64,
    logger: Logger,
}

impl ShortTermMemory {
    /// JS `constructor(config)`: sets `maxSize` and loads from disk.
    pub fn new(config: &BotConfig, logger: &Logger) -> Self {
        let mut mem = Self {
            entries: Vec::new(),
            consolidation_counter: 0.0,
            last_consolidated_id: 0.0,
            next_id: 1.0,
            max_size: config.short_term_memory_size,
            logger: logger.clone(),
        };
        mem.load();
        mem
    }

    /// JS `load()` (`src/memory/shortTerm.ts:34`).
    fn load(&mut self) {
        let file_path = paths::short_term_memory_path();
        if !file_path.exists() {
            return;
        }
        let content = match std::fs::read_to_string(&file_path) {
            Ok(c) => c,
            Err(error) => {
                self.logger
                    .error(&format!("Failed to load short-term memory: {error}"));
                self.reset_state();
                return;
            }
        };
        match serde_json::from_str::<ShortTermMemoryData>(&content) {
            Ok(data) => {
                let raw_entries = data.entries.unwrap_or_default();
                // Migration: entries from older versions have no id — assign
                // them sequential ids in order (`e.id ?? i + 1`).
                self.entries = raw_entries
                    .into_iter()
                    .enumerate()
                    .map(|(i, e)| ShortTermMemoryEntry {
                        id: e.id.unwrap_or((i + 1) as f64),
                        username: e.username,
                        user_message: e.user_message,
                        bot_response: e.bot_response,
                    })
                    .collect();
                self.consolidation_counter = data.consolidation_counter.unwrap_or(0.0);
                self.last_consolidated_id = data.last_consolidated_id.unwrap_or(0.0);
                self.next_id = if self.entries.is_empty() {
                    1.0
                } else {
                    self.entries.iter().map(|e| e.id).fold(0.0, f64::max) + 1.0
                };
                self.logger.info(&format!(
                    "Loaded {} short-term memory entries, counter: {}, watermark: {}",
                    self.entries.len(),
                    self.consolidation_counter,
                    self.last_consolidated_id
                ));
            }
            Err(error) => {
                self.logger
                    .error(&format!("Failed to load short-term memory: {error}"));
                self.reset_state();
            }
        }
    }

    fn reset_state(&mut self) {
        self.entries.clear();
        self.consolidation_counter = 0.0;
        self.last_consolidated_id = 0.0;
        self.next_id = 1.0;
    }

    /// JS `save()` (`src/memory/shortTerm.ts:62`).
    ///
    /// The JSON is built by hand (key order `entries`, `consolidationCounter`,
    /// `lastConsolidatedId`; entry key order `id`, `username`, `userMessage`,
    /// `botResponse`) with JS number rendering so the bytes match
    /// `JSON.stringify(data, null, 2)` exactly.
    fn save(&self) {
        let entries: Vec<Value> = self
            .entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "id": js_json_number(e.id),
                    "username": e.username,
                    "userMessage": e.user_message,
                    "botResponse": e.bot_response,
                })
            })
            .collect();
        let data = serde_json::json!({
            "entries": entries,
            "consolidationCounter": js_json_number(self.consolidation_counter),
            "lastConsolidatedId": js_json_number(self.last_consolidated_id),
        });
        match serde_json::to_string_pretty(&data) {
            Ok(json) => {
                if let Err(error) = std::fs::write(paths::short_term_memory_path(), json) {
                    self.logger
                        .error(&format!("Failed to save short-term memory: {error}"));
                }
            }
            Err(error) => {
                self.logger
                    .error(&format!("Failed to save short-term memory: {error}"));
            }
        }
    }

    /// JS `addEntry` (`src/memory/shortTerm.ts:75`).
    pub fn add_entry(&mut self, username: &str, user_message: &str, bot_response: &str) {
        // JS `id: this.nextId++` (post-increment).
        let entry = ShortTermMemoryEntry {
            id: self.next_id,
            username: username.to_string(),
            user_message: user_message.to_string(),
            bot_response: bot_response.to_string(),
        };
        self.next_id += 1.0;
        self.entries.push(entry);

        // Evict oldest entries if over limit.
        while (self.entries.len() as f64) > self.max_size {
            self.entries.remove(0);
        }

        self.consolidation_counter += 1.0;
        self.save();
    }

    pub fn increment_counter(&mut self) {
        self.consolidation_counter += 1.0;
        self.save();
    }

    pub fn reset_counter(&mut self) {
        self.consolidation_counter = 0.0;
        self.save();
    }

    pub fn should_consolidate(&self, interval: f64) -> bool {
        self.consolidation_counter >= interval
    }

    /// JS `getEntries()`: a copy (`[...this.entries]`).
    pub fn get_entries(&self) -> Vec<ShortTermMemoryEntry> {
        self.entries.clone()
    }

    /// JS `getRecentEntries(count)`: `this.entries.slice(-count)`.
    ///
    /// JS `slice` semantics: the start is `ToIntegerOrInfinity(-count)`
    /// (truncation toward zero), then `k = max(len + n, 0)` when `n < 0`,
    /// else `k = min(n, len)`. Note `slice(-0)` is `slice(0)`: the whole
    /// array.
    pub fn get_recent_entries(&self, count: f64) -> Vec<ShortTermMemoryEntry> {
        let len = self.entries.len() as i64;
        // Truncation toward zero, like ToIntegerOrInfinity (NaN -> 0).
        let n = (-count) as i64;
        let k = if n < 0 {
            len.saturating_add(n).max(0) as usize
        } else {
            n.min(len) as usize
        };
        self.entries[k..].to_vec()
    }

    /// Entries added after the given watermark id (oldest first).
    pub fn get_entries_since(&self, since_id: f64) -> Vec<ShortTermMemoryEntry> {
        self.entries
            .iter()
            .filter(|e| e.id > since_id)
            .cloned()
            .collect()
    }

    /// Id of the most recent entry, or 0 if there are none.
    pub fn get_last_entry_id(&self) -> f64 {
        self.entries.last().map(|e| e.id).unwrap_or(0.0)
    }

    pub fn get_last_consolidated_id(&self) -> f64 {
        self.last_consolidated_id
    }

    /// Advance the consolidation watermark to the given entry id.
    pub fn mark_consolidated(&mut self, id: f64) {
        if id > self.last_consolidated_id {
            self.last_consolidated_id = id;
            self.save();
        }
    }

    pub fn get_consolidation_counter(&self) -> f64 {
        self.consolidation_counter
    }

    /// JS `formatForLLM()` (`src/memory/shortTerm.ts:142`).
    pub fn format_for_llm(&self) -> String {
        if self.entries.is_empty() {
            return String::new();
        }
        let mut lines: Vec<String> = vec!["Recent conversations:".to_string()];
        for entry in &self.entries {
            lines.push(format!("{}: {}", entry.username, entry.user_message));
            lines.push(format!("Lexis: {}", entry.bot_response));
            lines.push(String::new());
        }
        lines.join("\n")
    }

    pub fn flush(&self) {
        self.save();
    }

    /// Clear the rolling memory and persist the empty state.
    ///
    /// The short-term memory belongs to a single session: on graceful
    /// shutdown lexis empties it, so the next start begins clean instead of
    /// waking up with the previous session's conversation. Counters and the
    /// consolidation watermark reset with it (entry ids restart at 1).
    pub fn clear(&mut self) {
        self.reset_state();
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: f64, user: &str, msg: &str, resp: &str) -> ShortTermMemoryEntry {
        ShortTermMemoryEntry {
            id,
            username: user.into(),
            user_message: msg.into(),
            bot_response: resp.into(),
        }
    }

    fn mem(entries: Vec<ShortTermMemoryEntry>) -> ShortTermMemory {
        ShortTermMemory {
            entries,
            consolidation_counter: 0.0,
            last_consolidated_id: 0.0,
            next_id: 1.0,
            max_size: 20.0,
            logger: Logger::new(),
        }
    }

    #[test]
    fn format_for_llm_layout() {
        let m = mem(vec![entry(1.0, "alice", "hi", "hello")]);
        assert_eq!(
            m.format_for_llm(),
            "Recent conversations:\nalice: hi\nLexis: hello\n"
        );
    }

    #[test]
    fn format_for_llm_empty() {
        let m = mem(vec![]);
        assert_eq!(m.format_for_llm(), "");
    }

    #[test]
    fn get_recent_entries_takes_last_n() {
        let m = mem((1..=5).map(|i| entry(i as f64, "u", "m", "r")).collect());
        let recent = m.get_recent_entries(2.0);
        assert_eq!(
            recent.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![4.0, 5.0]
        );
    }

    #[test]
    fn get_recent_entries_zero_returns_all_like_js_slice_minus_zero() {
        // JS `[1,2,3].slice(-0)` === `slice(0)` === the whole array.
        let m = mem((1..=3).map(|i| entry(i as f64, "u", "m", "r")).collect());
        assert_eq!(m.get_recent_entries(0.0).len(), 3);
    }

    #[test]
    fn entries_since_watermark() {
        let mut m = mem((1..=5).map(|i| entry(i as f64, "u", "m", "r")).collect());
        m.last_consolidated_id = 2.0;
        let since = m.get_entries_since(2.0);
        assert_eq!(
            since.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![3.0, 4.0, 5.0]
        );
    }

    #[test]
    fn clear_empties_memory_and_persists_empty_file() {
        // LEXIS_HOME points at a throwaway dir (same pattern as the
        // command.rs tests), so the save() below never touches the real
        // state dir.
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            let dir = std::env::temp_dir().join("lexis-rust-test-home");
            let _ = std::fs::create_dir_all(&dir);
            std::env::set_var("LEXIS_HOME", dir);
        });
        let mut m = mem(vec![]);
        m.add_entry("u1", "m1", "r1");
        m.add_entry("u2", "m2", "r2");
        assert_eq!(m.get_entries().len(), 2);

        m.clear();

        assert!(m.get_entries().is_empty());
        assert_eq!(m.get_consolidation_counter(), 0.0);
        assert_eq!(m.get_last_consolidated_id(), 0.0);
        assert_eq!(m.get_last_entry_id(), 0.0);

        // The empty state is on disk too: a fresh load finds nothing.
        let on_disk = std::fs::read_to_string(paths::short_term_memory_path()).unwrap();
        let data: serde_json::Value = serde_json::from_str(&on_disk).unwrap();
        assert_eq!(data["entries"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn disk_format_round_trip_with_missing_id() {
        // Older-version file: entries without ids, missing counter fields.
        let json = r#"{
            "entries": [
                {"username": "a", "userMessage": "m1", "botResponse": "r1"},
                {"id": 7, "username": "b", "userMessage": "m2", "botResponse": "r2"}
            ]
        }"#;
        let data: ShortTermMemoryData = serde_json::from_str(json).unwrap();
        let entries: Vec<ShortTermMemoryEntry> = data
            .entries
            .unwrap()
            .into_iter()
            .enumerate()
            .map(|(i, e)| ShortTermMemoryEntry {
                id: e.id.unwrap_or((i + 1) as f64),
                username: e.username,
                user_message: e.user_message,
                bot_response: e.bot_response,
            })
            .collect();
        assert_eq!(entries[0].id, 1.0, "missing id migrates to index+1");
        assert_eq!(entries[1].id, 7.0, "present id is kept");
        assert_eq!(data.consolidation_counter, None);
    }
}
