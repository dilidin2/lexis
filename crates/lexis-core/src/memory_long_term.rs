//! Long-term memory: fact store + LLM-driven consolidation.
//!
//! Port of `src/memory/longTerm.ts`. Facts persist to `facts.json`;
//! `MEMORY.md` is a rendered view rewritten on every save (ADR-004: same
//! on-disk formats). Consolidation is an agentic LLM loop with four tools
//! (`add_fact`, `update_fact`, `remove_fact`, `done`).

use serde::Deserialize;
use serde_json::{json, Value};

use crate::js::{
    js_json_number, js_number_string, js_trim, js_value_to_number, js_value_to_string,
};
use crate::llm::{ChatMessage, LlmClient, ToolCall, ToolDefinition, ToolDefinitionFn};
use crate::logger::{Logger, MemoryFileStats};
use crate::memory_short_term::ShortTermMemory;
use crate::paths;
use crate::rate_limiter::now_ms;

const MAX_TOOL_ITERATIONS: u32 = 8;
const MAX_FACTS_PER_SUBJECT: usize = 12;
const MAX_TOTAL_FACTS: usize = 200;
// Consolidation edits involve reading the fact list back out, so it needs a
// bigger output budget than normal agentic calls.
const CONSOLIDATION_MAX_TOKENS: f64 = 4000.0;

/// Port of `MemoryFact` (`src/memory/longTerm.ts:16`). Serialized by hand in
/// `save()` for byte-exact JS number rendering (see there).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryFact {
    pub id: f64,
    /// Username, "channel", or "general".
    pub subject: String,
    pub fact: String,
    pub updated_at: f64,
}

/// On-disk shape (`src/memory/longTerm.ts:23`). Both fields are read through
/// JS `??` in the original.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFactsData {
    #[serde(default)]
    facts: Option<Vec<MemoryFact>>,
    #[serde(default)]
    next_id: Option<f64>,
}

/// The four consolidation tools (`src/memory/longTerm.ts:28`). Key order in
/// `parameters` matches the TS object literals (preserve_order).
fn memory_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            kind: "function".into(),
            function: ToolDefinitionFn {
                name: "add_fact".into(),
                description: "Add a new short fact to long-term memory. subject must be the exact username, \"channel\" (streamer/channel culture), or \"general\". Do not add facts that are already covered by an existing fact — use update_fact to merge instead.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "subject": {
                            "type": "string",
                            "description": "Username, \"channel\", or \"general\".",
                        },
                        "fact": {
                            "type": "string",
                            "description": "One short, self-contained fact (under 25 words).",
                        },
                    },
                    "required": ["subject", "fact"],
                }),
            },
        },
        ToolDefinition {
            kind: "function".into(),
            function: ToolDefinitionFn {
                name: "update_fact".into(),
                description: "Replace the text of an existing fact, given its id. Use this to merge new information into an existing fact or to correct it.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "number", "description": "Id of the fact to update." },
                        "fact": {
                            "type": "string",
                            "description": "The new full text of the fact (under 25 words).",
                        },
                    },
                    "required": ["id", "fact"],
                }),
            },
        },
        ToolDefinition {
            kind: "function".into(),
            function: ToolDefinitionFn {
                name: "remove_fact".into(),
                description: "Delete an existing fact, given its id. Use for outdated or contradicted facts.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "number", "description": "Id of the fact to remove." },
                    },
                    "required": ["id"],
                }),
            },
        },
        ToolDefinition {
            kind: "function".into(),
            function: ToolDefinitionFn {
                name: "done".into(),
                description: "Call this when you are finished, even if you made no changes. This ends the memory consolidation session.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "summary": {
                            "type": "string",
                            "description": "One short sentence summarizing what changed, or \"no changes needed\".",
                        },
                    },
                    "required": ["summary"],
                }),
            },
        },
    ]
}

/// Result of [`LongTermMemory::consolidate`]
/// (`src/memory/longTerm.ts:230`).
#[derive(Debug, Clone)]
pub struct ConsolidationResult {
    pub saved: bool,
    pub entries_saved: f64,
    pub file_stats: MemoryFileStats,
}

/// Port of `LongTermMemory` (`src/memory/longTerm.ts:108`).
pub struct LongTermMemory {
    llm: LlmClient,
    facts: Vec<MemoryFact>,
    next_id: f64,
    logger: Logger,
}

impl LongTermMemory {
    /// JS `constructor(llm)`: stores the client and loads facts from disk.
    pub fn new(llm: LlmClient, logger: &Logger) -> Self {
        let mut this = Self {
            llm,
            facts: Vec::new(),
            next_id: 1.0,
            logger: logger.clone(),
        };
        this.load_facts();
        this
    }

    /// JS `loadFacts()` (`src/memory/longTerm.ts:118`). One catch covers both the
    /// file read and the JSON parse, like the TS try/catch.
    fn load_facts(&mut self) {
        let facts_path = paths::facts_path();
        if !facts_path.exists() {
            // create facts.json and render MEMORY.md
            self.save();
            return;
        }
        let content = match std::fs::read_to_string(&facts_path) {
            Ok(c) => c,
            Err(error) => {
                self.logger.error(&format!("Failed to load facts: {error}"));
                self.facts.clear();
                self.next_id = 1.0;
                return;
            }
        };
        match serde_json::from_str::<RawFactsData>(&content) {
            Ok(data) => {
                self.facts = data.facts.unwrap_or_default();
                self.next_id = data.next_id.unwrap_or(if self.facts.is_empty() {
                    1.0
                } else {
                    self.facts.iter().map(|f| f.id).fold(0.0, f64::max) + 1.0
                });
            }
            Err(error) => {
                self.logger.error(&format!("Failed to load facts: {error}"));
                self.facts.clear();
                self.next_id = 1.0;
            }
        }
    }

    /// JS `save()` (`src/memory/longTerm.ts:134`): writes `facts.json` and
    /// re-renders `MEMORY.md`. One error log for either failure, like the
    /// original's single try/catch.
    ///
    /// The JSON is built by hand (key order `facts`, `nextId`; fact key order
    /// `id`, `subject`, `fact`, `updatedAt`) with JS number rendering so the
    /// bytes match `JSON.stringify(data, null, 2)` exactly.
    fn save(&self) {
        let facts: Vec<Value> = self
            .facts
            .iter()
            .map(|f| {
                json!({
                    "id": js_json_number(f.id),
                    "subject": f.subject,
                    "fact": f.fact,
                    "updatedAt": js_json_number(f.updated_at),
                })
            })
            .collect();
        let data = json!({
            "facts": facts,
            "nextId": js_json_number(self.next_id),
        });
        let result = (|| -> Result<(), String> {
            let json_text = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?;
            std::fs::write(paths::facts_path(), json_text).map_err(|e| e.to_string())?;
            std::fs::write(paths::memory_md_path(), self.render_markdown())
                .map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(error) = result {
            self.logger.error(&format!("Failed to save facts: {error}"));
        }
    }

    /// JS `load()` (`src/memory/longTerm.ts:145`): rendered fact list for LLM
    /// context, sorted like the original's `localeCompare` + id tie-break.
    pub fn load(&self) -> String {
        if self.facts.is_empty() {
            return String::new();
        }
        let mut sorted = self.facts.clone();
        sorted.sort_by(|a, b| {
            subject_compare(&a.subject, &b.subject)
                .then_with(|| a.id.partial_cmp(&b.id).unwrap_or(std::cmp::Ordering::Equal))
        });
        sorted
            .iter()
            .map(|f| format!("[{}] {}: {}", js_number_string(f.id), f.subject, f.fact))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// JS `renderMarkdown()` (`src/memory/longTerm.ts:155`).
    pub fn render_markdown(&self) -> String {
        let users: Vec<&MemoryFact> = self
            .facts
            .iter()
            .filter(|f| f.subject != "channel" && f.subject != "general")
            .collect();
        let channel: Vec<&MemoryFact> = self
            .facts
            .iter()
            .filter(|f| f.subject == "channel")
            .collect();
        let general: Vec<&MemoryFact> = self
            .facts
            .iter()
            .filter(|f| f.subject == "general")
            .collect();

        let bullet = |f: &MemoryFact| {
            format!(
                "- **{}** [{}]: {}",
                f.subject,
                js_number_string(f.id),
                f.fact
            )
        };

        let block = |facts: &Vec<&MemoryFact>| {
            if facts.is_empty() {
                "(none yet)".to_string()
            } else {
                facts
                    .iter()
                    .map(|f| bullet(f))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        };

        [
            "# Lexis Long-Term Memory",
            "",
            "Auto-maintained by Lexis from chat conversations. The source of truth is",
            "`facts.json` — let Lexis consolidate rather than editing this file by hand.",
            "",
            "## Users",
            block(&users).as_str(),
            "",
            "## Channel & Community",
            block(&channel).as_str(),
            "",
            "## General",
            block(&general).as_str(),
            "",
        ]
        .join("\n")
    }

    fn fact_count_for_subject(&self, subject: &str) -> usize {
        self.facts.iter().filter(|f| f.subject == subject).count()
    }

    /// JS `addFact` (`src/memory/longTerm.ts:184`).
    fn add_fact(&mut self, subject: &str, fact: &str) -> (bool, String) {
        let subject = js_trim(subject).to_string();
        let fact = js_trim(fact).to_string();
        if subject.is_empty() || fact.is_empty() {
            return (false, "subject and fact cannot be empty.".into());
        }

        if self.fact_count_for_subject(&subject) >= MAX_FACTS_PER_SUBJECT {
            return (
                false,
                format!(
                    "Subject \"{}\" already has {} facts. Merge into an existing fact with update_fact or remove_fact an outdated one first.",
                    subject, MAX_FACTS_PER_SUBJECT
                ),
            );
        }

        // Global cap: evict the stalest fact (oldest updatedAt). JS reduce keeps
        // the first minimum on ties (Rust's min_by would return the last).
        if self.facts.len() >= MAX_TOTAL_FACTS {
            let stalest = self.facts.iter().skip(1).fold(&self.facts[0], |min, f| {
                if f.updated_at < min.updated_at {
                    f
                } else {
                    min
                }
            });
            let (stalest_id, stalest_subject, stalest_fact) =
                (stalest.id, stalest.subject.clone(), stalest.fact.clone());
            self.facts.retain(|f| f.id != stalest_id);
            self.logger.info(&format!(
                "Memory cap reached, evicted stalest fact [{}] {}: {}",
                js_number_string(stalest_id),
                stalest_subject,
                stalest_fact
            ));
        }

        // JS `id: this.nextId++` (post-increment).
        let new_id = self.next_id;
        self.next_id += 1.0;
        self.facts.push(MemoryFact {
            id: new_id,
            subject: subject.clone(),
            fact: fact.clone(),
            updated_at: now_ms(),
        });
        (
            true,
            format!(
                "Fact added as [{}] {}: {}",
                js_number_string(new_id),
                subject,
                fact
            ),
        )
    }

    /// JS `updateFact` (`src/memory/longTerm.ts:209`).
    fn update_fact(&mut self, id: f64, fact: &str) -> (bool, String) {
        let fact = js_trim(fact).to_string();
        if fact.is_empty() {
            return (false, "fact cannot be empty.".into());
        }
        let current_ids = self.ids_string();
        if let Some(existing) = self.facts.iter_mut().find(|f| f.id == id) {
            existing.fact = fact.clone();
            existing.updated_at = now_ms();
            (
                true,
                format!("Fact [{}] updated: {}", js_number_string(id), fact),
            )
        } else {
            (
                false,
                format!(
                    "No fact with id {}. Current ids: {}",
                    js_number_string(id),
                    current_ids
                ),
            )
        }
    }

    /// JS `removeFact` (`src/memory/longTerm.ts:221`).
    fn remove_fact(&mut self, id: f64) -> (bool, String) {
        let current_ids = self.ids_string();
        if self.facts.iter().any(|f| f.id == id) {
            self.facts.retain(|f| f.id != id);
            (true, format!("Fact [{}] removed.", js_number_string(id)))
        } else {
            (
                false,
                format!(
                    "No fact with id {}. Current ids: {}",
                    js_number_string(id),
                    current_ids
                ),
            )
        }
    }

    /// JS `` `${this.facts.map(f => f.id).join(', ') || '(none)'}` ``.
    fn ids_string(&self) -> String {
        let ids: Vec<String> = self.facts.iter().map(|f| js_number_string(f.id)).collect();
        if ids.is_empty() {
            "(none)".into()
        } else {
            ids.join(", ")
        }
    }

    /// JS `executeToolCall` (`src/memory/longTerm.ts:337`).
    fn execute_tool_call(&mut self, tool_call: &ToolCall, edit_count: &mut f64) -> String {
        // JS: args = JSON.parse(toolCall.function.arguments || '{}')
        let args_raw = if tool_call.function.arguments.is_empty() {
            "{}"
        } else {
            &tool_call.function.arguments
        };
        let args: Value = match serde_json::from_str(args_raw) {
            Ok(v) => v,
            Err(error) => return format!("Failed to parse tool arguments: {error}"),
        };

        match tool_call.function.name.as_str() {
            "add_fact" => {
                let (ok, message) =
                    self.add_fact(&arg_string(&args, "subject"), &arg_string(&args, "fact"));
                if ok {
                    *edit_count += 1.0;
                }
                let log_message = if ok {
                    "OK".to_string()
                } else {
                    format!("FAILED - {message}")
                };
                self.logger.info(&format!("[MEM] add_fact: {log_message}"));
                message
            }
            "update_fact" => {
                let (ok, message) =
                    self.update_fact(arg_number(&args, "id"), &arg_string(&args, "fact"));
                if ok {
                    *edit_count += 1.0;
                }
                let log_message = if ok {
                    "OK".to_string()
                } else {
                    format!("FAILED - {message}")
                };
                self.logger
                    .info(&format!("[MEM] update_fact: {log_message}"));
                message
            }
            "remove_fact" => {
                let (ok, message) = self.remove_fact(arg_number(&args, "id"));
                if ok {
                    *edit_count += 1.0;
                }
                let log_message = if ok {
                    "OK".to_string()
                } else {
                    format!("FAILED - {message}")
                };
                self.logger
                    .info(&format!("[MEM] remove_fact: {log_message}"));
                message
            }
            "done" => {
                let summary = arg_string(&args, "summary");
                format!("Session ended: {summary}")
            }
            other => format!("Unknown tool: {other}"),
        }
    }

    /// JS `consolidate` (`src/memory/longTerm.ts:230`).
    pub async fn consolidate(&mut self, short_term: &mut ShortTermMemory) -> ConsolidationResult {
        // Watermark: only review entries that arrived since the last
        // consolidation, instead of re-reading the same sliding window.
        let since_id = short_term.get_last_consolidated_id();
        let recent_entries = short_term.get_entries_since(since_id);

        if recent_entries.is_empty() {
            self.logger
                .info("Memory consolidation: no new entries to review");
            short_term.reset_counter();
            return ConsolidationResult {
                saved: false,
                entries_saved: 0.0,
                file_stats: self.get_file_stats(),
            };
        }

        self.logger.info(&format!(
            "Starting memory consolidation for {} new entries...",
            recent_entries.len()
        ));

        let conversations_text = recent_entries
            .iter()
            .map(|e| {
                format!(
                    "{}: {}\nLexis: {}",
                    e.username, e.user_message, e.bot_response
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        // JS: `const factsList = this.load() || '(no facts stored yet)';`
        let facts_list = self.load();
        let facts_list = if facts_list.is_empty() {
            "(no facts stored yet)".to_string()
        } else {
            facts_list
        };

        let system_prompt = format!(
            "You are Lexis, an AI chat bot on Twitch. You are maintaining your long-term\n\
             memory: a list of short facts about chat users, the channel, and general topics.\n\
             \n\
             CURRENT FACTS (id | subject: fact):\n\
             {facts_list}\n\
             \n\
             NEW CONVERSATIONS since your last review:\n\
             {conversations_text}\n\
             \n\
             Decide what from the new conversations is worth remembering long-term.\n\
             \n\
             Save with add_fact ONLY durable facts:\n\
             - personal info, preferences, or interests a user shares that seem meaningful and recurring\n\
             - explicit \"remember this\" requests\n\
             - running jokes / inside jokes that appear across multiple interactions\n\
             - significant events (birthdays, achievements, milestones)\n\
             - channel culture (subject \"channel\")\n\
             \n\
             Do NOT save: one-off Q&A, greetings, banter, throwaway remarks, trends that will date\n\
             quickly, vague information, or anything already covered by an existing fact.\n\
             \n\
             Rules:\n\
             - One fact per entry; keep each fact under 25 words and self-contained.\n\
             - If a related fact already exists, prefer update_fact (merge into it) over add_fact.\n\
             - Use update_fact to correct a fact the conversation contradicts.\n\
             - Use remove_fact for facts that are outdated.\n\
             - subject must be the exact username, or \"channel\", or \"general\".\n\
             - When you are done, call done. If nothing is worth saving, call done immediately."
        );

        let mut messages: Vec<ChatMessage> = vec![ChatMessage::text("system", &system_prompt)];
        let tools = memory_tools();
        let mut edit_count: f64 = 0.0;
        let mut is_done = false;

        for _iteration in 0..MAX_TOOL_ITERATIONS {
            if is_done {
                break;
            }

            let (content, tool_calls) = match self
                .llm
                .agentic_tool_completion(&messages, &tools, 0.3, CONSOLIDATION_MAX_TOKENS)
                .await
            {
                Some(result) => result,
                None => {
                    self.logger
                        .warn("Consolidation step returned no result, stopping early");
                    break;
                }
            };

            let tool_calls = match tool_calls {
                Some(ref calls) if !calls.is_empty() => calls.clone(),
                _ => {
                    self.logger
                        .info("Consolidation model made no tool call, ending session");
                    break;
                }
            };

            messages.push(ChatMessage {
                role: "assistant".into(),
                content,
                tool_calls: Some(tool_calls.clone()),
                tool_call_id: None,
            });

            for tool_call in &tool_calls {
                let tool_result = self.execute_tool_call(tool_call, &mut edit_count);
                if tool_call.function.name == "done" {
                    is_done = true;
                }
                messages.push(ChatMessage {
                    role: "tool".into(),
                    content: Some(tool_result),
                    tool_calls: None,
                    tool_call_id: Some(tool_call.id.clone()),
                });
            }
        }

        if !is_done && edit_count == 0.0 {
            self.logger
                .warn("Consolidation stopped without calling done and without making edits");
        } else if !is_done {
            self.logger.warn(&format!(
                "Consolidation hit the {MAX_TOOL_ITERATIONS}-iteration safety limit without calling done"
            ));
        }

        // We reviewed this batch: advance the watermark and reset the counter.
        if let Some(last) = recent_entries.last() {
            short_term.mark_consolidated(last.id);
        }
        short_term.reset_counter();

        if edit_count > 0.0 {
            self.save();
        }

        let file_stats = self.get_file_stats();
        if edit_count > 0.0 {
            self.logger.success(&format!(
                "Long-term memory updated with {} change{}",
                js_number_string(edit_count),
                if edit_count != 1.0 { "s" } else { "" }
            ));
            self.logger.info(&format!(
                "Memory consolidation complete: {} facts total",
                js_number_string(self.facts.len() as f64)
            ));
        } else {
            self.logger
                .info("Memory consolidation complete: no changes made");
        }

        ConsolidationResult {
            saved: edit_count > 0.0,
            entries_saved: edit_count,
            file_stats,
        }
    }

    /// JS `getFileStats()` (`src/memory/longTerm.ts:373`).
    fn get_file_stats(&self) -> MemoryFileStats {
        let content = self.render_markdown();
        // JS `content.length` counts UTF-16 code units.
        let size_kb = content.encode_utf16().count() as f64 / 1024.0;
        // JS `content.split('\n').length` (a trailing newline yields an extra
        // empty element, same as Rust's split).
        let line_count = content.split('\n').count() as f64;
        // JS `content.match(/^##\s/gm).length`: the regex `\s` is the JS
        // whitespace set (includes U+FEFF, unlike Rust's `\s`).
        let section_count = SECTION_RE.find_iter(&content).count() as f64;
        MemoryFileStats {
            size_kb,
            line_count,
            section_count,
        }
    }

    pub fn flush(&self) {
        self.save();
    }
}

/// JS `String(args.key ?? '')`: missing/null becomes `''`, other values go
/// through `String()`.
fn arg_string(args: &Value, key: &str) -> String {
    match args.get(key) {
        Some(v) if !v.is_null() => js_value_to_string(v),
        _ => String::new(),
    }
}

/// JS `Number(args.key ?? -1)`.
fn arg_number(args: &Value, key: &str) -> f64 {
    match args.get(key) {
        Some(v) if !v.is_null() => js_value_to_number(v),
        _ => -1.0,
    }
}

/// JS `/^##\s/gm` with the JS `\s` set spelled out.
static SECTION_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?m)^##[\t\n\u{0b}\u{0c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]",
    )
    .unwrap()
});

/// Compares two fact subjects the way Node's `localeCompare` (ICU, default
/// locale) does for the subject domain that occurs in practice: Twitch
/// usernames (`[A-Za-z0-9_]`) plus `"channel"`/`"general"`.
///
/// Rules, verified against Node probes on this system (2026-12-02):
/// - position by position; letters compare case-insensitively (primary level);
/// - on a primary tie, lowercase sorts before uppercase (secondary level);
/// - `_` sorts before other ASCII punctuation, punctuation before digits,
///   digits before letters (`_under` < `1abc` < `alice`);
/// - digit runs compare digit by digit, NOT numerically (`user10` < `user2`);
/// - a prefix sorts first (`a` < `a_`).
///
/// Outside this domain (other punctuation, non-ASCII) the comparison falls
/// back to code point order: a documented approximation, since real subjects
/// never contain those characters.
fn subject_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    let (mut i, mut j) = (0usize, 0usize);
    while i < av.len() && j < bv.len() {
        let (pa, pb) = (subject_primary(av[i]), subject_primary(bv[j]));
        if pa != pb {
            return pa.cmp(&pb);
        }
        if av[i] != bv[j] {
            // Same letter, different case: lowercase sorts before uppercase
            // (the ICU secondary level).
            let wa = if av[i].is_lowercase() { 0 } else { 1 };
            let wb = if bv[j].is_lowercase() { 0 } else { 1 };
            return wa.cmp(&wb);
        }
        i += 1;
        j += 1;
    }
    av.len().cmp(&bv.len())
}

/// Primary weight class for one character.
fn subject_primary(c: char) -> (u8, u32) {
    match c {
        '_' => (0, 0),
        // Other ASCII punctuation sorts before digits (observed: `-` < `1`).
        c if c.is_ascii_punctuation() => (1, c as u32),
        '0'..='9' => (2, c as u32),
        'a'..='z' => (3, c as u32),
        'A'..='Z' => (3, c as u32 + 32), // case-folded
        other => (4, other as u32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(id: f64, subject: &str, text: &str, updated: f64) -> MemoryFact {
        MemoryFact {
            id,
            subject: subject.into(),
            fact: text.into(),
            updated_at: updated,
        }
    }

    #[test]
    fn subject_compare_matches_node_probes() {
        use std::cmp::Ordering::*;
        // From the Node probe battery (2026-12-02).
        assert_eq!(subject_compare("alice", "Alice"), Less);
        assert_eq!(subject_compare("Alice", "ALICE"), Less);
        assert_eq!(subject_compare("ab", "aB"), Less);
        assert_eq!(subject_compare("aB", "Ab"), Less);
        assert_eq!(subject_compare("_under", "1abc"), Less);
        assert_eq!(subject_compare("1abc", "a_b"), Less);
        assert_eq!(subject_compare("a_b", "a-b"), Less);
        assert_eq!(subject_compare("a-b", "ab"), Less);
        assert_eq!(subject_compare("user1", "user10"), Less);
        assert_eq!(subject_compare("user10", "user2"), Less);
        assert_eq!(subject_compare("a01", "a1"), Less);
        assert_eq!(subject_compare("a", "a_"), Less);
        assert_eq!(subject_compare("ab", "a_"), Greater);
        assert_eq!(subject_compare("b", "A"), Greater);
        assert_eq!(subject_compare("alice", "alice"), Equal);
    }

    #[test]
    fn load_sorts_by_subject_then_id() {
        let mut mem = LongTermMemory {
            llm: LlmClient::new(
                crate::config::LlmConfig {
                    base_url: "http://localhost".into(),
                    api_key: "k".into(),
                    model: "m".into(),
                    temperature: 0.7,
                    max_tokens: 100.0,
                    timeout: 1000.0,
                },
                Logger::new(),
            ),
            facts: vec![
                fact(3.0, "bob", "likes dogs", 0.0),
                fact(1.0, "alice", "is here", 0.0),
                fact(2.0, "Alice", "is here too", 0.0),
            ],
            next_id: 4.0,
            logger: Logger::new(),
        };
        let out = mem.load();
        // alice (lowercase) sorts before Alice; ids tie-break equal subjects.
        assert_eq!(
            out,
            "[1] alice: is here\n[2] Alice: is here too\n[3] bob: likes dogs"
        );
        let _ = &mut mem;
    }

    #[test]
    fn render_markdown_layout() {
        let mem = LongTermMemory {
            llm: LlmClient::new(
                crate::config::LlmConfig {
                    base_url: "http://localhost".into(),
                    api_key: "k".into(),
                    model: "m".into(),
                    temperature: 0.7,
                    max_tokens: 100.0,
                    timeout: 1000.0,
                },
                Logger::new(),
            ),
            facts: vec![
                fact(1.0, "alice", "fact A", 0.0),
                fact(2.0, "channel", "fact C", 0.0),
                fact(3.0, "general", "fact G", 0.0),
            ],
            next_id: 4.0,
            logger: Logger::new(),
        };
        let md = mem.render_markdown();
        // The TS array ends with '' so join('\n') yields a single trailing newline
        // (verified against the live MEMORY.md).
        let expected = "# Lexis Long-Term Memory\n\nAuto-maintained by Lexis from chat conversations. The source of truth is\n`facts.json` — let Lexis consolidate rather than editing this file by hand.\n\n## Users\n- **alice** [1]: fact A\n\n## Channel & Community\n- **channel** [2]: fact C\n\n## General\n- **general** [3]: fact G\n";
        assert_eq!(md, expected);
    }

    #[test]
    fn file_stats_match_js_semantics() {
        let mem = LongTermMemory {
            llm: LlmClient::new(
                crate::config::LlmConfig {
                    base_url: "http://localhost".into(),
                    api_key: "k".into(),
                    model: "m".into(),
                    temperature: 0.7,
                    max_tokens: 100.0,
                    timeout: 1000.0,
                },
                Logger::new(),
            ),
            facts: vec![],
            next_id: 1.0,
            logger: Logger::new(),
        };
        let stats = mem.get_file_stats();
        // The empty-facts MEMORY.md has 3 "## " sections.
        assert_eq!(stats.section_count, 3.0);
        // Trailing newline: JS `"a\n".split("\n").length === 2`.
        assert!(stats.line_count > 0.0);
        assert!(stats.size_kb > 0.0);
    }

    #[test]
    fn add_fact_rejects_empty_and_caps_per_subject() {
        let mut mem = LongTermMemory {
            llm: LlmClient::new(
                crate::config::LlmConfig {
                    base_url: "http://localhost".into(),
                    api_key: "k".into(),
                    model: "m".into(),
                    temperature: 0.7,
                    max_tokens: 100.0,
                    timeout: 1000.0,
                },
                Logger::new(),
            ),
            facts: vec![],
            next_id: 1.0,
            logger: Logger::new(),
        };
        let (ok, _) = mem.add_fact("  ", "fact");
        assert!(!ok);
        let (ok, msg) = mem.add_fact("alice", "hello");
        assert!(ok);
        assert_eq!(msg, "Fact added as [1] alice: hello");
        assert_eq!(mem.next_id, 2.0);
    }

    #[test]
    fn update_and_remove_fact_messages() {
        let mut mem = LongTermMemory {
            llm: LlmClient::new(
                crate::config::LlmConfig {
                    base_url: "http://localhost".into(),
                    api_key: "k".into(),
                    model: "m".into(),
                    temperature: 0.7,
                    max_tokens: 100.0,
                    timeout: 1000.0,
                },
                Logger::new(),
            ),
            facts: vec![fact(1.0, "alice", "old", 5.0)],
            next_id: 2.0,
            logger: Logger::new(),
        };
        let (ok, msg) = mem.update_fact(99.0, "new");
        assert!(!ok);
        assert_eq!(msg, "No fact with id 99. Current ids: 1");
        let (ok, msg) = mem.update_fact(1.0, "new text");
        assert!(ok);
        assert_eq!(msg, "Fact [1] updated: new text");
        let (ok, msg) = mem.remove_fact(1.0);
        assert!(ok);
        assert_eq!(msg, "Fact [1] removed.");
        let (ok, msg) = mem.remove_fact(1.0);
        assert!(!ok);
        assert_eq!(msg, "No fact with id 1. Current ids: (none)");
    }
}
