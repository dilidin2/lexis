//! Command handling: the `!lexis <text>` entry point.
//!
//! Port of `src/handlers/command.ts` (`CommandHandler`).
//!
//! Concurrency (ADR-012): the fast-path state (queue, cooldowns, limiter,
//! busy flags) lives behind a `std::sync::Mutex` that is only held for short
//! synchronous sections, never across an await. The long-running work
//! (LLM calls, sends, consolidation) runs in spawned tasks that lock the
//! shared components (`ShortTermMemory`, `LongTermMemory`, `HelixClient`)
//! one at a time, in a consistent order (long-term before short-term), so
//! there is no lock-order inversion.
//!
//! `state.lock().unwrap()` is safe: poisoning would require a panic inside
//! a critical section, and those sections contain no panicking code.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::Regex;

use crate::config::Config;
use crate::eventsub::ChatMessageEvent;
use crate::helix::HelixClient;
use crate::js::{js_number_string, js_trim};
use crate::llm::{ChatMessage, LlmClient};
use crate::logger::Logger;
use crate::memory_long_term::LongTermMemory;
use crate::memory_short_term::ShortTermMemory;
use crate::prompts::{build_full_system_prompt, load_system_prompt};
use crate::rate_limiter::{now_ms, RollingWindowRateLimiter};
use crate::response::clean_response_report;

const MAX_QUEUE_SIZE: usize = 50;

/// Port of `QueuedCommand` (`src/handlers/command.ts:12`). `timestamp` is
/// written but never read in the TS original either.
struct QueuedCommand {
    event: ChatMessageEvent,
    #[allow(dead_code)]
    timestamp: f64,
}

/// Fast-path state (see module docs on locking).
struct HandlerState {
    last_response_time: f64,
    user_cooldowns: HashMap<String, f64>,
    /// Whether we already replied "in cooldown for X seconds" for the user's
    /// current cooldown window (so spamming !bot doesn't re-send it).
    cooldown_announced: HashMap<String, bool>,
    global_limiter: RollingWindowRateLimiter,
    queue: VecDeque<QueuedCommand>,
    is_processing: bool,
    is_consolidating: bool,
}

/// Port of `CommandHandler` (`src/handlers/command.ts:23`).
pub struct CommandHandler {
    config: Config,
    llm: LlmClient,
    short_term: Arc<tokio::sync::Mutex<ShortTermMemory>>,
    long_term: Arc<tokio::sync::Mutex<LongTermMemory>>,
    helix: Arc<tokio::sync::Mutex<HelixClient>>,
    logger: Logger,
    personality_prompt: String,
    command_pattern: Regex,
    state: Mutex<HandlerState>,
}

impl CommandHandler {
    /// JS constructor (`src/handlers/command.ts:41`).
    pub fn new(
        config: Config,
        llm: LlmClient,
        short_term: Arc<tokio::sync::Mutex<ShortTermMemory>>,
        long_term: Arc<tokio::sync::Mutex<LongTermMemory>>,
        helix: Arc<tokio::sync::Mutex<HelixClient>>,
    ) -> Self {
        let logger = Logger::new();
        let global_limiter =
            RollingWindowRateLimiter::new(config.bot.max_requests_per_window, config.bot.window_ms);
        let personality_prompt = match load_system_prompt(&config.bot.system_prompt_file) {
            Ok(p) => p,
            Err(error) => {
                // The TS original recurses into a missing friendly.txt until
                // it crashes; the app ships friendly.txt, so this is
                // unreachable in practice.
                eprintln!("[ERROR] {error}");
                String::new()
            }
        };

        // JS: remove one leading '!' or '/' from the configured prefix so we
        // can prepend [!/] in the regex, then escape regex metacharacters.
        let prefix_raw = config.bot.command_prefix.as_str();
        let prefix = match prefix_raw.chars().next() {
            Some('!') | Some('/') => &prefix_raw[1..],
            _ => prefix_raw,
        };
        let escaped: String = prefix
            .chars()
            .map(|c| match c {
                '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']'
                | '\\' => format!("\\{c}"),
                other => other.to_string(),
            })
            .collect();
        // JS `\s` spelled out: Rust's `\s` (Unicode White_Space) lacks
        // U+FEFF, which JS includes. Raw string so `\u{...}` reaches the
        // regex engine.
        let ws_class = r"[\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]";
        let pattern_body = format!("^[!/]{escaped}{ws_class}+(.+)$");
        // JS `/pattern/i` = case-insensitive; the regex crate uses `(?i)`.
        // Safe: every regex metacharacter in the prefix is escaped above, so the
        // pattern is always valid. The TS original likewise throws at startup on
        // an invalid pattern (uncaught `new RegExp` error).
        let command_pattern = Regex::new(&format!("(?i){pattern_body}")).unwrap();
        // JS: `logger.info(`Command pattern: ${this.commandPattern}`)` — a
        // RegExp stringifies as `/pattern/flags`.
        logger.info(&format!("Command pattern: /{pattern_body}/i"));

        Self {
            config,
            llm,
            short_term,
            long_term,
            helix,
            logger,
            personality_prompt,
            command_pattern,
            state: Mutex::new(HandlerState {
                last_response_time: 0.0,
                user_cooldowns: HashMap::new(),
                cooldown_announced: HashMap::new(),
                global_limiter,
                queue: VecDeque::new(),
                is_processing: false,
                is_consolidating: false,
            }),
        }
    }

    /// JS `isBusy()` (`src/handlers/command.ts:68`): true while the handler
    /// is processing a command or consolidating memory. Used by the autonomy
    /// manager to avoid concurrent LLM/sends.
    pub fn is_busy(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.is_processing || state.is_consolidating
    }

    /// JS `handleEvent` (`src/handlers/command.ts:72`). Synchronous fast
    /// path; queue processing is spawned fire-and-forget, like the TS
    /// `this.processQueue()` call.
    pub fn handle_event(self: &Arc<Self>, event: &ChatMessageEvent) {
        let caps = match self.command_pattern.captures(&event.message_text) {
            Some(c) => c,
            None => return,
        };

        let user_message = js_trim(caps.get(1).unwrap().as_str()).to_string();
        let user_id = event.chatter_user_id.clone();
        let username = event.chatter_user_login.clone();

        // Log received message.
        self.logger
            .chat_message(&username, &user_message, &event.message_id);

        // Check per-user cooldown. Note: use `contains_key` (not
        // truthiness) so a stored timestamp of 0 is still a valid cooldown,
        // like the TS `!== undefined`.
        let now = now_ms();
        let user_cooldown_ms = self.config.bot.user_cooldown_ms;
        {
            let state = self.state.lock().unwrap();
            if let Some(&last) = state.user_cooldowns.get(&user_id) {
                if now - last < user_cooldown_ms {
                    let remaining = user_cooldown_ms - (now - last);
                    drop(state);
                    self.announce_cooldown_once(&user_id, &username, remaining);
                    self.logger.cooldown_hit(&username, remaining);
                    return;
                }
            }
        }

        // Cooldown expired: allow the next cooldown window to announce again.
        {
            let mut state = self.state.lock().unwrap();
            state.cooldown_announced.insert(user_id.clone(), false);
        }

        // Check message length (JS `.length` counts UTF-16 code units).
        let utf16_len = user_message.encode_utf16().count();
        if (utf16_len as f64) > 400.0 {
            self.logger.message_rejected(
                &username,
                "Message too long",
                Some(&format!("{utf16_len}/400 chars")),
            );
            return;
        }

        // Check global LLM rate limit (protects the local GPU from spam).
        // try_acquire() must be used (not just wait_time()) so accepted
        // requests are actually recorded; otherwise the window never fills
        // up.
        {
            let mut state = self.state.lock().unwrap();
            if !state.global_limiter.try_acquire(now) {
                // Still apply the per-user cooldown so it can't be retried
                // right away, and drop the request instead of queueing it up
                // into a long GPU grind.
                state.user_cooldowns.insert(user_id.clone(), now);
                let pending = state.global_limiter.pending(now);
                let max = state.global_limiter.max_requests();
                let window = state.global_limiter.window_ms();
                drop(state);
                self.logger.rate_limited(&username, pending, max, window);
                return;
            }
            // Set user cooldown.
            state.user_cooldowns.insert(user_id.clone(), now);
        }

        let consolidating = {
            let state = self.state.lock().unwrap();
            state.is_consolidating
        };

        // Queue the command for processing.
        self.enqueue_command(event);
        if consolidating {
            return;
        }

        // TS: fire-and-forget `this.processQueue()`.
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.process_queue().await;
        });
    }

    /// JS `announceCooldownOnce` (`src/handlers/command.ts:141`): tell a
    /// user (once per cooldown window) how long they must wait. Repeated
    /// !bot while on cooldown is logged but never answered again, so it can't
    /// be used as a "how many seconds left?" poll.
    fn announce_cooldown_once(self: &Arc<Self>, user_id: &str, username: &str, remaining_ms: f64) {
        {
            let state = self.state.lock().unwrap();
            if *state.cooldown_announced.get(user_id).unwrap_or(&false) {
                return;
            }
        }

        let remaining_sec = (remaining_ms / 1000.0).ceil();
        // Mark before sending to avoid duplicate replies on fast repeated
        // commands; if the send fails, undo it so the next attempt can retry.
        {
            let mut state = self.state.lock().unwrap();
            state.cooldown_announced.insert(user_id.to_string(), true);
        }

        let message = format!("@{username}, the bot is in cooldown for {remaining_sec} seconds!");
        let user_id_owned = user_id.to_string();
        let this = Arc::clone(self);
        // TS: `void this.helix.sendMessage(...).then(...)`.
        tokio::spawn(async move {
            let channel_user_id = this.config.twitch.channel_user_id.clone();
            let bot_user_id = this.helix.lock().await.get_bot_user_id();
            let sent = this
                .helix
                .lock()
                .await
                .send_message(&channel_user_id, &bot_user_id, &message)
                .await;
            if !sent {
                let mut state = this.state.lock().unwrap();
                state.cooldown_announced.insert(user_id_owned, false);
            }
        });
    }

    /// JS `enqueueCommand` (`src/handlers/command.ts:164`): drop-oldest when
    /// the queue is full.
    fn enqueue_command(&self, event: &ChatMessageEvent) {
        let mut state = self.state.lock().unwrap();
        if state.queue.len() >= MAX_QUEUE_SIZE {
            self.logger
                .warn("Command queue full, dropping oldest command");
            state.queue.pop_front();
        }
        state.queue.push_back(QueuedCommand {
            event: event.clone(),
            timestamp: now_ms(),
        });
    }

    /// JS `processQueue` (`src/handlers/command.ts:176`).
    async fn process_queue(&self) {
        {
            let state = self.state.lock().unwrap();
            if state.is_processing || state.is_consolidating {
                return;
            }
        }

        while {
            let state = self.state.lock().unwrap();
            !state.queue.is_empty()
        } {
            let queued = {
                let mut state = self.state.lock().unwrap();
                state.is_processing = true;
                state.queue.pop_front()
            };
            let Some(queued) = queued else {
                break;
            };

            // The TS try/catch is dead code (nothing in processCommand
            // throws); a panic in the spawned task is caught by tokio and
            // kills only this task, the same effective isolation.
            self.process_command(&queued.event).await;
            {
                let mut state = self.state.lock().unwrap();
                state.is_processing = false;
            }

            // Check if consolidation is needed after each command.
            let should = {
                let st = self.short_term.lock().await;
                st.should_consolidate(self.config.bot.long_term_memory_interval)
            };
            if should {
                // The TS catch around runConsolidation is dead code too
                // (consolidate never throws).
                self.run_consolidation().await;
            }
        }
    }

    /// JS `processCommand` (`src/handlers/command.ts:207`).
    async fn process_command(&self, event: &ChatMessageEvent) {
        let caps = match self.command_pattern.captures(&event.message_text) {
            Some(c) => c,
            None => return,
        };

        let username = event.chatter_user_login.clone();
        let user_message = js_trim(caps.get(1).unwrap().as_str()).to_string();

        // Check global rate limit (spacing between LLM responses).
        let now = now_ms();
        let last_response_time = {
            let state = self.state.lock().unwrap();
            state.last_response_time
        };
        if now - last_response_time < self.config.bot.rate_limit_ms {
            let wait_time = self.config.bot.rate_limit_ms - (now - last_response_time);
            tokio::time::sleep(Duration::from_millis(wait_time as u64)).await;
        }

        // Build system prompt with current memory.
        let long_term_content = {
            let lt = self.long_term.lock().await;
            lt.load()
        };
        let system_prompt = build_full_system_prompt(
            &self.personality_prompt,
            &long_term_content,
            self.config.bot.max_response_length,
        );

        // Build conversation messages.
        let mut messages: Vec<ChatMessage> = vec![ChatMessage::text("system", &system_prompt)];

        // Add short-term memory as conversation history.
        let entries = {
            let st = self.short_term.lock().await;
            st.get_entries()
        };
        for entry in &entries {
            messages.push(ChatMessage::text(
                "user",
                &format!("{}: {}", entry.username, entry.user_message),
            ));
            messages.push(ChatMessage::text("assistant", &entry.bot_response));
        }

        // Add current message.
        messages.push(ChatMessage::text(
            "user",
            &format!("{username}: {user_message}"),
        ));

        // Check context size (rough estimate: ~4 chars per token; JS
        // `.length` counts UTF-16 code units).
        let total_chars: usize = messages
            .iter()
            .map(|m| {
                m.content
                    .as_ref()
                    .map(|c| c.encode_utf16().count())
                    .unwrap_or(0)
            })
            .sum();
        let estimated_tokens = ((total_chars as f64) / 4.0).round();
        let max_tokens = 128_000.0; // typical context window
        let context_percent = (estimated_tokens / max_tokens) * 100.0;
        if context_percent > 75.0 {
            self.logger
                .context_warning(estimated_tokens, max_tokens, context_percent);
        }

        // Call LLM.
        let raw_response = match self.llm.chat_completion(&messages).await {
            Some(r) => r,
            None => {
                self.logger
                    .message_rejected(&username, "LLM returned no response", None);
                return;
            }
        };

        // Process response.
        let response = self.process_response(&raw_response);

        // Send response.
        let bot_user_id = self.helix.lock().await.get_bot_user_id();
        let sent = self
            .helix
            .lock()
            .await
            .send_message(&self.config.twitch.channel_user_id, &bot_user_id, &response)
            .await;

        if sent {
            {
                let mut state = self.state.lock().unwrap();
                state.last_response_time = now_ms();
            }
            {
                let mut st = self.short_term.lock().await;
                st.add_entry(&username, &user_message, &response);
            }
            self.logger.llm_response(&username, &response, None);
        } else {
            self.logger
                .message_rejected(&username, "Failed to send response", None);
        }
    }

    /// JS `processResponse` (`src/handlers/command.ts:279`):
    /// `cleanResponse(raw, maxResponseLength)`. The TS `cleanResponse` also
    /// calls `logger.responseTruncated` when it truncates; that log is
    /// emitted here (the pure `clean_response` stays logger-free, like the
    /// utils-rs unit).
    fn process_response(&self, raw: &str) -> String {
        let max_length = self.config.bot.max_response_length;
        let (units, truncation) = clean_response_report(raw, max_length);
        if let Some((original_length, final_length)) = truncation {
            self.logger.response_truncated(
                original_length,
                final_length,
                &format!("exceeded {} char limit", js_number_string(max_length)),
            );
        }
        String::from_utf16_lossy(&units)
    }

    /// JS `runConsolidation` (`src/handlers/command.ts:283`).
    async fn run_consolidation(&self) {
        {
            let mut state = self.state.lock().unwrap();
            // The TS original assigns `isConsolidating = true` twice (a
            // duplicated line); once suffices.
            state.is_consolidating = true;
        }
        let queued_count = {
            let state = self.state.lock().unwrap();
            state.queue.len() as f64
        };
        let entries_count = {
            let st = self.short_term.lock().await;
            st.get_entries().len() as f64
        };
        let counter = {
            let st = self.short_term.lock().await;
            st.get_consolidation_counter()
        };
        let interval = self.config.bot.long_term_memory_interval;

        self.logger
            .memory_consolidation_start(entries_count, counter, interval);

        let start_time = now_ms();
        let result = {
            let mut lt = self.long_term.lock().await;
            let mut st = self.short_term.lock().await;
            lt.consolidate(&mut st).await
        };
        let duration_ms = now_ms() - start_time;

        {
            let mut state = self.state.lock().unwrap();
            state.is_consolidating = false;
        }
        self.logger.memory_consolidation_end(
            result.saved,
            result.entries_saved,
            duration_ms,
            Some(result.file_stats),
        );

        if queued_count > 0.0 {
            self.logger.info(&format!(
                "Processing {} queued commands",
                js_number_string(queued_count)
            ));
        }
        // TS calls `this.processQueue()` here (fire-and-forget) to drain
        // commands that arrived during consolidation; the caller's loop
        // re-checks the queue and drains them instead (ADR-012).
    }

    /// JS `flush()` (`src/handlers/command.ts:317`): persist short-term
    /// memory on shutdown.
    pub async fn flush(&self) {
        let st = self.short_term.lock().await;
        st.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Point LEXIS_HOME at a throwaway dir so `LongTermMemory::new` (which
    /// creates `facts.json`/`MEMORY.md` when missing) never writes into the
    /// crate directory. Process-global, set once.
    static TEST_HOME_INIT: std::sync::Once = std::sync::Once::new();
    fn test_home() {
        TEST_HOME_INIT.call_once(|| {
            let dir = std::env::temp_dir().join("lexis-rust-test-home");
            let _ = std::fs::create_dir_all(&dir);
            std::env::set_var("LEXIS_HOME", dir);
        });
    }

    /// Build a handler with an in-memory config; the personality prompt
    /// loading falls back to an empty string when the prompts dir is absent
    /// (which it is in the test sandbox).
    fn test_handler(prefix: &str) -> CommandHandler {
        test_home();
        let config = Config {
            bot: crate::config::BotConfig {
                command_prefix: prefix.into(),
                max_response_length: 400.0,
                rate_limit_ms: 2000.0,
                user_cooldown_ms: 15000.0,
                max_requests_per_window: 6.0,
                window_ms: 60000.0,
                short_term_memory_size: 20.0,
                long_term_memory_interval: 50.0,
                system_prompt_file: "missing_in_tests".into(),
                autonomy: crate::config::AutonomyConfig {
                    enabled: false,
                    interval_ms: 120000.0,
                    cooldown_ms: 300000.0,
                    min_recent_entries: 1.0,
                    recent_context_entries: 8.0,
                    max_response_length: 250.0,
                },
            },
            ..Config::default()
        };
        let logger = Logger::new();
        let llm = LlmClient::new(config.llm.clone(), logger.clone());
        CommandHandler::new(
            config,
            llm.clone(),
            Arc::new(tokio::sync::Mutex::new(ShortTermMemory::new(
                &crate::config::BotConfig {
                    command_prefix: "x".into(),
                    max_response_length: 400.0,
                    rate_limit_ms: 2000.0,
                    user_cooldown_ms: 15000.0,
                    max_requests_per_window: 6.0,
                    window_ms: 60000.0,
                    short_term_memory_size: 20.0,
                    long_term_memory_interval: 50.0,
                    system_prompt_file: "missing_in_tests".into(),
                    autonomy: crate::config::AutonomyConfig {
                        enabled: false,
                        interval_ms: 120000.0,
                        cooldown_ms: 300000.0,
                        min_recent_entries: 1.0,
                        recent_context_entries: 8.0,
                        max_response_length: 250.0,
                    },
                },
                &logger,
            ))),
            Arc::new(tokio::sync::Mutex::new(LongTermMemory::new(
                llm.clone(),
                &logger,
            ))),
            Arc::new(tokio::sync::Mutex::new(HelixClient::new(
                crate::auth::TokenData {
                    access_token: "a".into(),
                    refresh_token: "r".into(),
                    user_id: "1".into(),
                    user_login: "bot".into(),
                    expires_at: f64::MAX,
                },
                None,
            ))),
        )
    }

    #[test]
    fn command_pattern_matches_prefix_variants() {
        let h = test_handler("!lexis");
        let text = |h: &CommandHandler, s: &str| {
            h.command_pattern
                .captures(s)
                .map(|c| c.get(1).unwrap().as_str().to_string())
        };
        // Leading ! or / both match (case-insensitive).
        assert_eq!(
            text(&h, "!lexis hello world").as_deref(),
            Some("hello world")
        );
        assert_eq!(
            text(&h, "/lexis hello world").as_deref(),
            Some("hello world")
        );
        assert_eq!(
            text(&h, "!LEXIS Hello World").as_deref(),
            Some("Hello World")
        );
        // No match: missing prefix, missing body.
        assert!(h.command_pattern.captures("lexis hello").is_none());
        assert!(h.command_pattern.captures("!lexis").is_none());
        // JS quirk (verified in Node): `"!lexis   "` DOES match — `\s+`
        // backtracks and `(.+)` captures a single space (JS `.` matches
        // space). The port must behave the same.
        assert_eq!(
            h.command_pattern
                .captures("!lexis   ")
                .map(|c| c.get(1).unwrap().as_str()),
            Some(" ")
        );
    }

    #[test]
    fn command_pattern_escapes_metacharacters() {
        // A prefix containing regex metacharacters must be matched literally.
        let h = test_handler("!a.b");
        assert!(h.command_pattern.captures("!a.b hello").is_some());
        assert!(h.command_pattern.captures("!aXb hello").is_none());
    }

    #[test]
    fn command_pattern_strips_only_one_leading_char() {
        // JS `replace(/^[!\/]/, '')` removes exactly one leading char.
        let h = test_handler("/lexis");
        assert!(h.command_pattern.captures("!lexis hello").is_some());
        assert!(h.command_pattern.captures("/lexis hello").is_some());
        // A prefix that still starts with a slash after stripping one char:
        // pattern is `^[!/]/!weird\s+(.+)$`.
        let h2 = test_handler("//!weird");
        assert!(h2.command_pattern.captures("//!weird hi").is_some());
        assert!(h2.command_pattern.captures("!/!weird hi").is_some());
    }
}
