//! Periodic self-initiated chat participation ("autonomy").
//!
//! Port of `src/autonomy/autonomy.ts` (`AutonomyManager`). Every
//! `autonomy.intervalMs` the manager checks whether the bot should say
//! something on its own initiative: it asks the LLM (with a single
//! `respond_in_chat` tool) whether there is anything worth adding to the
//! live conversation, and sends the message if so.
//!
//! `task.lock().unwrap()` is safe: poisoning would require a panic while
//! holding the lock, and the critical section only stores/takes a
//! `JoinHandle`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::chat_activity::ChatActivityBuffer;
use crate::command::CommandHandler;
use crate::config::Config;
use crate::helix::HelixClient;
use crate::js::{js_number_string, js_trim};
use crate::llm::{ChatMessage, LlmClient, ToolDefinition, ToolDefinitionFn};
use crate::logger::Logger;
use crate::memory_long_term::LongTermMemory;
use crate::memory_short_term::ShortTermMemory;
use crate::prompts::load_system_prompt;
use crate::rate_limiter::now_ms;
use crate::response::clean_response_report;

/// Port of `RESPOND_TOOL` (`src/autonomy/autonomy.ts:11`). Key order matches
/// the TS object literal (serde_json `preserve_order`).
fn respond_tool() -> ToolDefinition {
    ToolDefinition {
        kind: "function".into(),
        function: ToolDefinitionFn {
            name: "respond_in_chat".into(),
            description: "Send a spontaneous message to the Twitch chat. Only call this if you genuinely have something worth adding to the ongoing conversation. Do NOT call it if you have nothing to add \u{2014} staying silent is the right answer most of the time.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "message": {
                        "type": "string",
                        "description": "The message to send to chat. Plain text, no markdown, keep it short.",
                    },
                },
                "required": ["message"],
            }),
        },
    }
}

/// Port of `AUTONOMY_QUESTION` (`src/autonomy/autonomy.ts:37`). The internal
/// "check-in" question appended to the conversation context. The model
/// answers it implicitly: calling respond_in_chat means "yes, here is my
/// message", no tool call means "no, nothing to add".
const AUTONOMY_QUESTION: &str = "[Internal check-in] Do you want to add something to the conversation? If yes, call the respond_in_chat tool with your message. If no, do not call any tool.";

/// Port of `buildAutonomyRules` (`src/autonomy/autonomy.ts:41`).
fn build_autonomy_rules(max_response_length: f64) -> String {
    [
        "=== AUTONOMY RULES ===",
        "You are checking in on the chat on your own initiative, not because a user asked you.",
        "Think of yourself as a real person in the chat who decides to jump in.",
        "",
        "You SHOULD add a short message when:",
        "- A user just said something that deserves a reaction (agree, disagree, joke, add info).",
        "- The chat is discussing a topic you can naturally contribute to.",
        "- The conversation is slowing down and you can revive it.",
        "",
        "The \"CURRENT CHAT\" block shows what people are saying RIGHT NOW. React to that,",
        "not to the older conversation history above it. The history is only there so you",
        "do not repeat yourself; the live topic is what is happening in CURRENT CHAT.",
        "",
        "You MUST stay silent when:",
        "- You already commented on this exact topic. Check the history, including your own",
        "  spontaneous messages (marked \"lexis: (spontaneous)\"). If nothing new happened since",
        "  your last message on the topic, say nothing \u{2014} do not answer the same person twice",
        "  on the same topic.",
        "- The conversation is already flowing well without you.",
        "",
        "Language: always write in the same language the chat is currently using. If the chat",
        "is in Italian, write in Italian; if in English, write in English. Match the chat's tone.",
        "",
        &format!(
            "Format: short (under {} characters), plain text, no markdown, no",
            js_number_string(max_response_length)
        ),
        "@username, and never start your message with \"Lexis:\" (that prefix only appears in",
        "the history).",
        "=== END AUTONOMY RULES ===",
    ]
    .join("\n")
}

/// Port of `AutonomyManager` (`src/autonomy/autonomy.ts:73`).
pub struct AutonomyManager {
    config: Config,
    llm: LlmClient,
    short_term: Arc<tokio::sync::Mutex<ShortTermMemory>>,
    long_term: Arc<tokio::sync::Mutex<LongTermMemory>>,
    helix: Arc<tokio::sync::Mutex<HelixClient>>,
    chat_activity: Arc<ChatActivityBuffer>,
    command_handler: Arc<CommandHandler>,
    logger: Logger,
    personality_prompt: String,
    evaluating: AtomicBool,
    /// Epoch milliseconds of the last autonomous message (0 = never).
    last_message_time: AtomicU64,
    task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AutonomyManager {
    /// JS constructor (`src/autonomy/autonomy.ts:86`).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        llm: LlmClient,
        short_term: Arc<tokio::sync::Mutex<ShortTermMemory>>,
        long_term: Arc<tokio::sync::Mutex<LongTermMemory>>,
        helix: Arc<tokio::sync::Mutex<HelixClient>>,
        chat_activity: Arc<ChatActivityBuffer>,
        command_handler: Arc<CommandHandler>,
    ) -> Self {
        let logger = Logger::new();
        let personality_prompt = match load_system_prompt(&config.bot.system_prompt_file) {
            Ok(p) => p,
            Err(error) => {
                // See CommandHandler::new for why this is unreachable in
                // practice.
                eprintln!("[ERROR] {error}");
                String::new()
            }
        };
        Self {
            config,
            llm,
            short_term,
            long_term,
            helix,
            chat_activity,
            command_handler,
            logger,
            personality_prompt,
            evaluating: AtomicBool::new(false),
            last_message_time: AtomicU64::new(0),
            task: std::sync::Mutex::new(None),
        }
    }

    /// JS `start()` (`src/autonomy/autonomy.ts:105`).
    pub fn start(self: &Arc<Self>) {
        let a = &self.config.bot.autonomy;
        if !a.enabled {
            self.logger.info("Autonomy is disabled");
            return;
        }
        self.logger.info(&format!(
            "Autonomy enabled: checks every {}s, min gap between autonomous messages {}s",
            (a.interval_ms / 1000.0).round(),
            (a.cooldown_ms / 1000.0).round()
        ));
        let interval = Duration::from_millis(a.interval_ms as u64);
        let me = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            // JS `setInterval` waits a full period before the first fire;
            // tokio's interval completes its first tick immediately. Discard
            // it.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                me.evaluate().await;
            }
        });
        *self.task.lock().unwrap() = Some(handle);
    }

    /// JS `stop()` (`src/autonomy/autonomy.ts:120`).
    pub fn stop(&self) {
        if let Some(handle) = self.task.lock().unwrap().take() {
            handle.abort();
        }
    }

    /// JS `buildSystemPrompt` (`src/autonomy/autonomy.ts:127`).
    async fn build_system_prompt(&self) -> String {
        let mut parts: Vec<String> = vec![self.personality_prompt.clone()];

        let long_term_content = {
            let lt = self.long_term.lock().await;
            lt.load()
        };
        let trimmed = js_trim(&long_term_content);
        if !trimmed.is_empty() {
            parts.push(String::new());
            parts.push("=== LONG-TERM MEMORY ===".into());
            parts.push(trimmed.to_string());
            parts.push("=== END LONG-TERM MEMORY ===".into());
        }

        parts.push(String::new());
        parts.push(build_autonomy_rules(
            self.config.bot.autonomy.max_response_length,
        ));

        parts.join("\n")
    }

    /// JS `evaluate` (`src/autonomy/autonomy.ts:144`).
    async fn evaluate(&self) {
        // The TS `finally` resets `evaluating`; the ticker awaits
        // `evaluate()` before the next tick, so reentry is impossible in
        // practice. The flag is kept for fidelity.
        if self
            .evaluating
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        self.evaluate_inner().await;
        self.evaluating.store(false, Ordering::SeqCst);
    }

    async fn evaluate_inner(&self) {
        let a = &self.config.bot.autonomy;

        if self.command_handler.is_busy() {
            self.logger.info("Autonomy check skipped: bot is busy");
            return;
        }
        let now = now_ms();
        let last_message_time = self.last_message_time.load(Ordering::SeqCst) as f64;
        if now - last_message_time < a.cooldown_ms {
            self.logger
                .info("Autonomy check skipped: still in autonomous cooldown");
            return;
        }
        let entries = {
            let st = self.short_term.lock().await;
            st.get_recent_entries(a.recent_context_entries)
        };
        if (entries.len() as f64) < a.min_recent_entries {
            self.logger.info(&format!(
                "Autonomy check skipped: not enough recent conversation ({}/{})",
                entries.len(),
                js_number_string(a.min_recent_entries)
            ));
            return;
        }

        let mut messages: Vec<ChatMessage> = vec![ChatMessage::text(
            "system",
            &self.build_system_prompt().await,
        )];
        for entry in &entries {
            messages.push(ChatMessage::text(
                "user",
                &format!("{}: {}", entry.username, entry.user_message),
            ));
            messages.push(ChatMessage::text("assistant", &entry.bot_response));
        }

        // The Q&A history above ends on the bot's last (stale) reply. Append
        // the live chat so the model can see what is being said RIGHT NOW
        // instead of defaulting to the most recent topic in the history.
        let activity = self.chat_activity.format_recent();
        if !js_trim(&activity).is_empty() {
            messages.push(ChatMessage::text(
                "user",
                &format!(
                    "=== CURRENT CHAT (what people are saying right now) ===\n{activity}\n=== END CURRENT CHAT ==="
                ),
            ));
        }

        messages.push(ChatMessage::text("user", AUTONOMY_QUESTION));

        // TS: `agenticToolCompletion(messages, [RESPOND_TOOL], 0.8)` —
        // maxTokens defaults to 1000 in the TS signature.
        let result = self
            .llm
            .agentic_tool_completion(&messages, &[respond_tool()], 0.8, 1000.0)
            .await;
        let Some((_, tool_calls)) = result else {
            self.logger.info("Autonomy check: LLM returned no result");
            return;
        };

        let call = tool_calls.and_then(|calls| {
            calls
                .into_iter()
                .find(|t| t.function.name == "respond_in_chat")
        });
        let Some(call) = call else {
            self.logger.info("Autonomy check: nothing to add");
            return;
        };

        let args: Value = match serde_json::from_str(&call.function.arguments) {
            Ok(v) => v,
            Err(_) => {
                self.logger.error(&format!(
                    "Autonomy: invalid tool arguments: {}",
                    call.function.arguments
                ));
                return;
            }
        };
        // TS: `message = (args.message as string) ?? ''`.
        let message = args
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();

        let max_length = a.max_response_length;
        let (units, truncation) = clean_response_report(&message, max_length);
        if let Some((original_length, final_length)) = truncation {
            self.logger.response_truncated(
                original_length,
                final_length,
                &format!("exceeded {} char limit", js_number_string(max_length)),
            );
        }
        let message = String::from_utf16_lossy(&units);
        if message.is_empty() {
            return;
        }

        let bot_user_id = self.helix.lock().await.get_bot_user_id();
        let sent = self
            .helix
            .lock()
            .await
            .send_message(&self.config.twitch.channel_user_id, &bot_user_id, &message)
            .await;

        if sent {
            self.last_message_time
                .store(now_ms() as u64, Ordering::SeqCst);
            // Store in short-term memory so future !bot responses know the
            // bot spoke on its own initiative (and can reference it).
            {
                let mut st = self.short_term.lock().await;
                st.add_entry("lexis", "(spontaneous)", &message);
            }
            self.logger.info(&format!("Autonomy: sent \"{message}\""));
        } else {
            self.logger.info("Autonomy: failed to send message");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autonomy_rules_layout() {
        let rules = build_autonomy_rules(250.0);
        let lines: Vec<&str> = rules.lines().collect();
        assert_eq!(lines[0], "=== AUTONOMY RULES ===");
        assert_eq!(*lines.last().unwrap(), "=== END AUTONOMY RULES ===");
        // The interpolated line uses JS number rendering (250, not 250.0).
        assert!(
            lines.contains(&"Format: short (under 250 characters), plain text, no markdown, no")
        );
        // The em dash (U+2014) is part of the original source text.
        assert!(rules.contains("say nothing \u{2014} do not answer"));
    }

    #[test]
    fn respond_tool_json_matches_ts_literal() {
        let v = serde_json::to_string(&respond_tool()).unwrap();
        // Key order matches the TS object literal (serde_json preserve_order).
        assert!(v.starts_with(
            r#"{"type":"function","function":{"name":"respond_in_chat","description":"#
        ));
        assert!(v.ends_with(r#""required":["message"]}}}"#));
        // The em dash (U+2014) is part of the original source text.
        assert!(v.contains("nothing to add \u{2014} staying silent"));
        let parsed: Value = serde_json::from_str(&v).unwrap();
        assert_eq!(parsed["function"]["name"], "respond_in_chat");
        assert_eq!(
            parsed["function"]["parameters"]["properties"]["message"]["type"],
            "string"
        );
    }
}
