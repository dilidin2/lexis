//! OpenAI-compatible chat-completions client.
//!
//! Port of `src/llm/client.ts` (`LLMClient`). Talks to `{baseUrl}/v1/chat/completions`
//! (the local llama.cpp / OpenAI-compatible server). Network I/O uses `reqwest`;
//! verified with a live run (ADR-006).

use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::LlmConfig;
use crate::logger::Logger;

/// Port of the `ToolCall` interface (`src/llm/client.ts:4`).
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolFunction,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct ToolFunction {
    pub name: String,
    pub arguments: String,
}

/// Port of the `ToolDefinition` interface (`src/llm/client.ts:13`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolDefinitionFn,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolDefinitionFn {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Port of the `ChatMessage` interface (`src/llm/client.ts:22`).
///
/// `content` is ALWAYS serialized (as `null` when absent): the TS original
/// always includes the key in its object literals, and `JSON.stringify`
/// keeps `null` values. `tool_calls`/`tool_call_id` are omitted when absent,
/// matching the TS object literals.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    /// `null` when absent (tool-call assistant messages have no content).
    pub content: Option<String>,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub tool_call_id: Option<String>,
}

impl serde::Serialize for ChatMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        // Key order matches the TS object literals per message kind:
        //   tool message:      {role, tool_call_id, content}   (longTerm.ts:305)
        //   assistant w/tools: {role, content, tool_calls}     (longTerm.ts:298)
        //   plain message:     {role, content}
        let mut len = 2;
        if self.tool_calls.is_some() {
            len += 1;
        }
        if self.tool_call_id.is_some() {
            len += 1;
        }
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("role", &self.role)?;
        if let Some(ref id) = self.tool_call_id {
            map.serialize_entry("tool_call_id", id)?;
        }
        map.serialize_entry("content", &self.content)?;
        if let Some(ref calls) = self.tool_calls {
            map.serialize_entry("tool_calls", calls)?;
        }
        map.end()
    }
}

impl ChatMessage {
    /// Convenience for a plain user/assistant/system message.
    pub fn text(role: &str, content: &str) -> Self {
        Self {
            role: role.to_string(),
            content: Some(content.to_string()),
            tool_calls: None,
            tool_call_id: None,
        }
    }
}

/// Truncate `s` to at most `max_chars` characters, never splitting a char.
fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut count = 0;
    for (i, _) in s.char_indices() {
        count += 1;
        if count > max_chars {
            return s[..i].to_string();
        }
    }
    s.to_string()
}

/// Port of `LLMClient` (`src/llm/client.ts:59`). `Clone` is cheap (the TS
/// original shares one instance by reference; the app clones it into the
/// components that need it).
use crate::peerbus::PeerBus;

#[derive(Clone)]
pub struct LlmClient {
    config: LlmConfig,
    logger: Logger,
    max_retries: u32,
    bus: Option<PeerBus>,
}

impl LlmClient {
    pub fn new(config: LlmConfig, logger: Logger) -> Self {
        Self {
            config,
            logger,
            max_retries: 1,
            bus: None,
        }
    }

    /// Attach the peerbus so inference coordinates with the other bots.
    pub fn with_bus(mut self, bus: PeerBus) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Port of `chatCompletion` (`src/llm/client.ts:67`). Returns the trimmed
    /// assistant content, or `None` on failure.
    ///
    /// Control flow mirrors the TS try/catch: HTTP-level failures return
    /// immediately (after logging); only a network/timeout failure (or a
    /// throwing `response.json()`) on the FINAL attempt falls through to the
    /// post-loop "giving up" log, exactly like the original.
    pub async fn chat_completion(&self, messages: &[ChatMessage]) -> Option<String> {
        if let Some(bus) = &self.bus {
            let _guard = bus.enter(Duration::from_secs(5)).await;
        }
        let request = json!({
            "model": self.config.model,
            "messages": messages,
            "temperature": self.config.temperature,
            "max_tokens": self.config.max_tokens,
        });

        self.logger.debug(&format!(
            "Full outgoing request: {}",
            serde_json::to_string_pretty(&request).unwrap_or_default()
        ));

        for attempt in 0..=self.max_retries {
            let client = match reqwest::Client::builder()
                .timeout(Duration::from_millis(self.config.timeout as u64))
                .build()
            {
                Ok(c) => c,
                Err(_) => return None,
            };

            let response = match client
                .post(format!("{}/v1/chat/completions", self.config.base_url))
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {}", self.config.api_key))
                .json(&request)
                .send()
                .await
            {
                Ok(r) => r,
                Err(error) => {
                    // TS catch path.
                    if error.is_timeout() {
                        self.logger.error(&format!(
                            "LLM request timed out after {}ms",
                            self.config.timeout
                        ));
                    } else {
                        self.logger.error(&format!("LLM request failed: {error}"));
                    }
                    if attempt < self.max_retries {
                        continue;
                    }
                    // Final attempt: TS falls out of the loop into the
                    // giving-up log below.
                    break;
                }
            };

            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                if status.as_u16() >= 500 {
                    self.logger.error(&format!(
                        "LLM server error: status={}, model={}, retry={}/{}",
                        status.as_u16(),
                        self.config.model,
                        attempt,
                        self.max_retries
                    ));
                    if attempt < self.max_retries {
                        tokio::time::sleep(Duration::from_millis(2000)).await;
                        continue;
                    }
                } else if status.as_u16() == 400 && body.contains("context") {
                    self.logger.error(&format!(
                        "Context limit exceeded by LLM: {}...",
                        truncate_chars(&body, 150)
                    ));
                    return None;
                } else {
                    self.logger.error(&format!(
                        "LLM client error: status={} - {}...",
                        status.as_u16(),
                        truncate_chars(&body, 200)
                    ));
                }
                return None;
            }

            // TS guards the success path with `response.status === 200`; any
            // other success status skips it and moves to the next attempt.
            if status.as_u16() != 200 {
                continue;
            }

            let data: Value = match response.json().await {
                Ok(d) => d,
                Err(error) => {
                    // TS: a throwing response.json() lands in the same catch
                    // block as the network error.
                    self.logger.error(&format!("LLM request failed: {error}"));
                    if attempt < self.max_retries {
                        continue;
                    }
                    break;
                }
            };

            let content = data
                .get("choices")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            match content {
                Some(text) => {
                    if let Some(usage) = data.get("usage") {
                        self.logger.debug(&format!(
                            "Token usage: prompt={}, completion={}, total={}",
                            usage.get("prompt_tokens").unwrap_or(&json!(0)),
                            usage.get("completion_tokens").unwrap_or(&json!(0)),
                            usage.get("total_tokens").unwrap_or(&json!(0))
                        ));
                    }
                    return Some(text);
                }
                None => {
                    self.logger.warn("LLM returned empty response");
                    if attempt < self.max_retries {
                        continue;
                    }
                    return None;
                }
            }
        }

        self.logger.error("LLM max retries exceeded, giving up");
        None
    }

    /// Port of `agenticToolCompletion` (`src/llm/client.ts:142`). Returns
    /// `(content, tool_calls)` or `None` on failure.
    pub async fn agentic_tool_completion(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        temperature: f64,
        max_tokens: f64,
    ) -> Option<(Option<String>, Option<Vec<ToolCall>>)> {
        if let Some(bus) = &self.bus {
            let _guard = bus.enter(Duration::from_secs(5)).await;
        }
        let request = json!({
            "model": self.config.model,
            "messages": messages,
            "temperature": temperature,
            "max_tokens": max_tokens,
            "tools": tools,
            "tool_choice": "auto",
        });

        const MAX_ATTEMPTS: u32 = 2;

        for attempt in 0..MAX_ATTEMPTS {
            let client = match reqwest::Client::builder()
                .timeout(Duration::from_millis(60_000))
                .build()
            {
                Ok(c) => c,
                Err(_) => return None,
            };

            let response = match client
                .post(format!("{}/v1/chat/completions", self.config.base_url))
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {}", self.config.api_key))
                .json(&request)
                .send()
                .await
            {
                Ok(r) => r,
                Err(error) => {
                    // TS catch path.
                    if error.is_timeout() {
                        self.logger.error("LLM agentic tool request timed out");
                    } else {
                        self.logger
                            .error(&format!("LLM agentic tool request failed: {error}"));
                    }
                    if attempt < MAX_ATTEMPTS - 1 {
                        continue;
                    }
                    return None;
                }
            };

            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                // llama.cpp fails to parse tool-call JSON if the model emits a
                // lone UTF-16 surrogate (common with emojis). Retry.
                if status.as_u16() == 400
                    && body.contains("surrogate")
                    && attempt < MAX_ATTEMPTS - 1
                {
                    self.logger
                        .warn("LLM emitted invalid surrogate in tool call JSON, retrying...");
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                    continue;
                }
                self.logger.error(&format!(
                    "LLM agentic tool request failed: HTTP {} - {}",
                    status.as_u16(),
                    truncate_chars(&body, 200)
                ));
                return None;
            }

            let data: Value = match response.json().await {
                Ok(d) => d,
                Err(error) => {
                    // TS: a throwing response.json() lands in the catch path.
                    self.logger
                        .error(&format!("LLM agentic tool request failed: {error}"));
                    if attempt < MAX_ATTEMPTS - 1 {
                        continue;
                    }
                    return None;
                }
            };

            // TS: `data.choices?.[0]?.message` then `if (!message)` — covers
            // missing choices, empty array, missing message, or null message.
            let message = data
                .get("choices")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("message"));
            match message {
                Some(m) if !m.is_null() => {
                    if let Some(usage) = data.get("usage") {
                        self.logger.debug(&format!(
                            "Consolidation token usage: prompt={}, completion={}, total={}",
                            usage.get("prompt_tokens").unwrap_or(&json!(0)),
                            usage.get("completion_tokens").unwrap_or(&json!(0)),
                            usage.get("total_tokens").unwrap_or(&json!(0))
                        ));
                    }

                    // TS: `content: message.content ?? null` — an empty string
                    // stays an empty string; only missing/null becomes null.
                    let content = m
                        .get("content")
                        .and_then(|c| c.as_str())
                        .map(|s| s.to_string());
                    let tool_calls = m
                        .get("tool_calls")
                        .and_then(|t| serde_json::from_value::<Vec<ToolCall>>(t.clone()).ok());

                    return Some((content, tool_calls));
                }
                _ => {
                    self.logger
                        .warn("LLM agentic tool response missing message");
                    return None;
                }
            }
        }

        // Unreachable in the TS original too (every path returns first); kept
        // to mirror the source.
        self.logger
            .error("LLM agentic tool request failed after retries");
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_message_serializes_content() {
        let m = ChatMessage::text("user", "hello");
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["role"], "user");
        assert_eq!(v["content"], "hello");
        assert!(v.get("tool_calls").is_none());
    }

    #[test]
    fn plain_message_key_order_and_null_content() {
        // {role, content} with content always present (null when absent).
        let m = ChatMessage {
            role: "assistant".into(),
            content: None,
            tool_calls: None,
            tool_call_id: None,
        };
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"role":"assistant","content":null}"#
        );
    }

    #[test]
    fn tool_message_key_order_matches_ts() {
        // TS literal (longTerm.ts:305): {role, tool_call_id, content}.
        let m = ChatMessage {
            role: "tool".into(),
            content: Some("result".into()),
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
        };
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"role":"tool","tool_call_id":"call_1","content":"result"}"#
        );
    }

    #[test]
    fn assistant_message_key_order_matches_ts() {
        // TS literal (longTerm.ts:298): {role, content, tool_calls}.
        let m = ChatMessage {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: ToolFunction {
                    name: "f".into(),
                    arguments: "{}".into(),
                },
            }]),
            tool_call_id: None,
        };
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"f","arguments":"{}"}}]}"#
        );
    }

    #[test]
    fn truncate_chars_is_safe() {
        assert_eq!(truncate_chars("hello", 3), "hel");
        assert_eq!(truncate_chars("hello", 10), "hello");
        // Multi-byte char boundary: does not panic.
        assert_eq!(truncate_chars("日本語", 2), "日本");
    }
}
