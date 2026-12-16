//! EventSub WebSocket connection.
//!
//! Port of `src/twitch/websocket.ts` (`EventSubWebSocket`). Connects to
//! `wss://eventsub.wss.twitch.tv/ws`, subscribes to `channel.chat.message`
//! v1 on `session_welcome`, and forwards validated chat events to a
//! callback.
//!
//! The TS class is event-callback based (`ws.on('open'|'message'|'close'|
//! 'error')`); the Rust port runs the same state machine as a single tokio
//! task (ADR-012). Log lines, the keepalive timeout (30 s) and the
//! reconnect backoff (`min(1000 * 2^(attempts-1), 30000)`) match the
//! original.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::helix::HelixClient;

/// Port of the `ChatMessageEvent` interface (`src/twitch/websocket.ts:5`).
#[derive(Debug, Clone)]
pub struct ChatMessageEvent {
    pub broadcaster_user_id: String,
    pub broadcaster_user_login: String,
    pub chatter_user_id: String,
    pub chatter_user_login: String,
    pub chatter_user_name: String,
    /// `event.message.text`.
    pub message_text: String,
    pub message_id: String,
}

const EVENTSUB_URL: &str = "wss://eventsub.wss.twitch.tv/ws";
const KEEPALIVE_TIMEOUT_MS: u64 = 30_000;

/// What a received WS frame implies for the connection state machine.
enum WsAction {
    /// Nothing time-related happened.
    None,
    /// A keepalive or welcome arrived: reset the 30 s deadline.
    Keepalive,
    /// The server asked for a reconnect to a specific URL.
    Reconnect(String),
    /// Subscription failed (e.g. HTTP 429 cap): drop the session and
    /// reconnect to the default URL after backoff.
    ReconnectNow,
}

/// Why the read loop ended.
enum BreakReason {
    /// The socket closed cleanly or errored, or the keepalive timed out.
    Closed,
    /// The initial/reconnect TCP+TLS+WS handshake failed.
    Error,
    /// The server sent `session_reconnect` (with the URL to use).
    ReconnectRequested(String),
    /// `disconnect()` was called (graceful shutdown).
    Stopped,
}

/// Port of `EventSubWebSocket` (`src/twitch/websocket.ts:26`).
pub struct EventSubWebSocket {
    broadcaster_user_id: String,
    helix: Arc<tokio::sync::Mutex<HelixClient>>,
    on_message_callback: Option<Arc<dyn Fn(ChatMessageEvent) + Send + Sync>>,
    stop: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl EventSubWebSocket {
    /// JS constructor (`src/twitch/websocket.ts:42`): stores the broadcaster
    /// user id (from `broadcasterTokens.user_id`) and the shared
    /// HelixClient.
    pub fn new(broadcaster_user_id: String, helix: Arc<tokio::sync::Mutex<HelixClient>>) -> Self {
        Self {
            broadcaster_user_id,
            helix,
            on_message_callback: None,
            stop: Arc::new(AtomicBool::new(false)),
            task: None,
        }
    }

    /// JS `setOnMessageCallback` (`src/twitch/websocket.ts:47`).
    pub fn set_on_message_callback<F>(&mut self, callback: F)
    where
        F: Fn(ChatMessageEvent) + Send + Sync + 'static,
    {
        self.on_message_callback = Some(Arc::new(callback));
    }

    /// JS `connect()` (`src/twitch/websocket.ts:51`): spawns the connection
    /// task. The TS version is async but returns before the socket opens;
    /// spawning mirrors that. The TS guard (`isConnecting || OPEN`) maps to
    /// "the task is already running".
    pub fn connect(&mut self) {
        if self.task.is_some() {
            return;
        }
        let stop = Arc::clone(&self.stop);
        let helix = Arc::clone(&self.helix);
        let broadcaster_user_id = self.broadcaster_user_id.clone();
        let on_message = match &self.on_message_callback {
            Some(cb) => Arc::clone(cb),
            None => Arc::new(|_event: ChatMessageEvent| {}),
        };
        self.task = Some(tokio::spawn(run_ws(
            stop,
            helix,
            broadcaster_user_id,
            on_message,
        )));
    }

    /// JS `disconnect()` (`src/twitch/websocket.ts:263`). The process exits
    /// right after (graceful shutdown), so flag + abort is sufficient.
    pub fn disconnect(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

/// The connection state machine (TS `connect` + `connectWithReconnectUrl` +
/// `scheduleReconnect` + the ws event handlers, collapsed into one loop).
async fn run_ws(
    stop: Arc<AtomicBool>,
    helix: Arc<tokio::sync::Mutex<HelixClient>>,
    broadcaster_user_id: String,
    on_message: Arc<dyn Fn(ChatMessageEvent) + Send + Sync>,
) {
    let mut reconnect_attempts: u64 = 0;
    let mut reconnect_url: Option<String> = None;

    // Startup cleanup: stale subscriptions from a previous process count
    // against Twitch's cap of 3 per type+condition and block new ones with
    // HTTP 429 "maximum subscriptions with type and condition exceeded".
    {
        let bot_user_id = {
            let h = helix.lock().await;
            h.get_bot_user_id()
        };
        reap_stale_chat_subscriptions(&helix, &broadcaster_user_id, &bot_user_id).await;
    }

    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }

        // JS `scheduleReconnect`'s timer picks `reconnectUrl` when set, else
        // the default URL; `connectWithReconnectUrl` clears it when used.
        let (url, via_reconnect_url) = match reconnect_url.take() {
            Some(u) => (u, true),
            None => (EVENTSUB_URL.to_string(), false),
        };

        if via_reconnect_url {
            println!("[INFO] Reconnecting to EventSub using reconnect URL...");
        } else {
            println!("[INFO] Connecting to EventSub WebSocket...");
        }

        let stream = match connect_async(&url).await {
            Ok((stream, _)) => {
                if via_reconnect_url {
                    println!("[INFO] EventSub reconnected");
                } else {
                    println!("[INFO] EventSub WebSocket connected");
                }
                reconnect_attempts = 0;
                Some(stream)
            }
            Err(error) => {
                // The ws library reports a failed connection as an 'error'
                // event followed by a 'close' event (code 1006);
                // tokio-tungstenite surfaces it as a connect error, so only
                // the error line is logged (ADR-013).
                if via_reconnect_url {
                    eprintln!("[ERROR] EventSub reconnection error: {error}");
                } else {
                    eprintln!("[ERROR] EventSub WebSocket error: {error}");
                }
                None
            }
        };

        let break_reason = match stream {
            Some(ws) => {
                read_loop(
                    ws,
                    &stop,
                    &helix,
                    &broadcaster_user_id,
                    &on_message,
                    via_reconnect_url,
                )
                .await
            }
            None => BreakReason::Error,
        };

        match break_reason {
            BreakReason::Stopped => return,
            // JS `handleReconnect`: disconnect + immediate reconnect via the
            // URL, no backoff.
            BreakReason::ReconnectRequested(url) => {
                reconnect_url = Some(url);
                continue;
            }
            _ => {
                // JS `scheduleReconnect()`.
                reconnect_attempts += 1;
                let delay_ms = (1000.0 * 2f64.powi((reconnect_attempts - 1) as i32)).min(30_000.0);
                println!(
                    "[INFO] Reconnecting in {}ms (attempt {})",
                    delay_ms as u64, reconnect_attempts
                );
                tokio::time::sleep(Duration::from_millis(delay_ms as u64)).await;
            }
        }
    }
}

/// The socket read loop with the keepalive watchdog (TS `handleMessage` +
/// `resetKeepaliveTimeout` + the 'message'/'close'/'error' handlers).
#[allow(clippy::too_many_arguments)]
async fn read_loop<S>(
    mut ws: S,
    stop: &Arc<AtomicBool>,
    helix: &Arc<tokio::sync::Mutex<HelixClient>>,
    broadcaster_user_id: &str,
    on_message: &Arc<dyn Fn(ChatMessageEvent) + Send + Sync>,
    reconnect_mode: bool,
) -> BreakReason
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + futures_util::Sink<Message>
        + Unpin,
{
    // The keepalive deadline starts on `session_welcome` /
    // `session_keepalive` (TS `resetKeepaliveTimeout`), not on socket open.
    let mut keepalive_deadline: Option<Instant> = None;

    loop {
        if stop.load(Ordering::SeqCst) {
            return BreakReason::Stopped;
        }

        let item = match keepalive_deadline {
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(wait, ws.next()).await {
                    Ok(item) => item,
                    Err(_) => {
                        println!("[WARN] EventSub keepalive timeout, reconnecting");
                        return BreakReason::Closed;
                    }
                }
            }
            None => ws.next().await,
        };

        match item {
            Some(Ok(Message::Text(text))) => {
                match handle_ws_message(&text, helix, broadcaster_user_id, on_message).await {
                    WsAction::Keepalive => {
                        keepalive_deadline =
                            Some(Instant::now() + Duration::from_millis(KEEPALIVE_TIMEOUT_MS));
                    }
                    WsAction::Reconnect(url) => return BreakReason::ReconnectRequested(url),
                    // Subscription failed: drop the session, reconnect fresh.
                    WsAction::ReconnectNow => return BreakReason::Closed,
                    WsAction::None => {}
                }
            }
            Some(Ok(Message::Close(frame))) => {
                // JS `reason?.toString()` renders as "undefined" when the
                // close frame (or its reason) is absent.
                let (code, reason) = match frame.as_ref() {
                    Some(f) => (f.code.to_string(), f.reason.clone()),
                    None => ("1006".into(), "undefined".into()),
                };
                if reconnect_mode {
                    println!("[INFO] EventSub reconnection closed: {code} {reason}");
                } else {
                    println!("[INFO] EventSub WebSocket disconnected: {code} {reason}");
                }
                return BreakReason::Closed;
            }
            Some(Ok(Message::Ping(payload))) => {
                // The ws library answers pings automatically;
                // tokio-tungstenite does not.
                let _ = ws.send(Message::Pong(payload)).await;
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => {
                if reconnect_mode {
                    eprintln!("[ERROR] EventSub reconnection error: {error}");
                } else {
                    eprintln!("[ERROR] EventSub WebSocket error: {error}");
                }
                return BreakReason::Closed;
            }
            None => {
                // Stream ended without a Close frame (peer went away). The
                // ws library reports that as close code 1006, no reason.
                if reconnect_mode {
                    println!("[INFO] EventSub reconnection closed: 1006 undefined");
                } else {
                    println!("[INFO] EventSub WebSocket disconnected: 1006 undefined");
                }
                return BreakReason::Closed;
            }
        }
    }
}

/// JS `handleMessage` (`src/twitch/websocket.ts:88`) + the per-type handlers.
async fn handle_ws_message(
    raw: &str,
    helix: &Arc<tokio::sync::Mutex<HelixClient>>,
    broadcaster_user_id: &str,
    on_message: &Arc<dyn Fn(ChatMessageEvent) + Send + Sync>,
) -> WsAction {
    let message: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(error) => {
            eprintln!("[ERROR] Failed to parse EventSub message: {error}");
            return WsAction::None;
        }
    };
    let metadata = message.get("metadata");
    let message_type = metadata
        .and_then(|m| m.get("message_type"))
        .and_then(|v| v.as_str());

    match message_type {
        Some("session_welcome") => {
            // JS `handleSessionWelcome` (`src/twitch/websocket.ts:114`).
            let session_id = message
                .get("payload")
                .and_then(|p| p.get("session"))
                .and_then(|s| s.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let Some(session_id) = session_id.filter(|s| !s.is_empty()) else {
                eprintln!("[ERROR] session_welcome missing session ID");
                return WsAction::None;
            };

            println!("[INFO] EventSub session welcome, session ID: {session_id}");

            let bot_user_id = {
                let h = helix.lock().await;
                h.get_bot_user_id()
            };
            // Condition key order matches the TS object literal.
            let condition = json!({
                "broadcaster_user_id": broadcaster_user_id,
                "user_id": bot_user_id,
            });
            let subscribed = helix
                .lock()
                .await
                .subscribe_eventsub("channel.chat.message", "1", condition, &session_id)
                .await;

            if subscribed {
                println!("[INFO] Subscribed to channel.chat.message");
            } else {
                eprintln!("[ERROR] Failed to subscribe to channel.chat.message");
                // A failure here (typically HTTP 429 "maximum subscriptions
                // with type and condition exceeded") means stale disconnected
                // subscriptions fill the cap. Reap them, then force a fresh
                // connection so the retry starts from a clean session.
                reap_stale_chat_subscriptions(helix, broadcaster_user_id, &bot_user_id).await;
                return WsAction::ReconnectNow;
            }
            // TS: `this.isConnecting = false; this.resetKeepaliveTimeout();`
            WsAction::Keepalive
        }
        Some("session_keepalive") => WsAction::Keepalive,
        Some("session_reconnect") => {
            // JS `handleReconnect` (`src/twitch/websocket.ts:148`).
            let reconnect_url = message
                .get("payload")
                .and_then(|p| p.get("session"))
                .and_then(|s| s.get("reconnect_url"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            match reconnect_url {
                Some(url) => {
                    println!("[INFO] EventSub requesting reconnect");
                    WsAction::Reconnect(url)
                }
                None => WsAction::None,
            }
        }
        Some("notification") => {
            handle_notification(&message, metadata, helix, broadcaster_user_id, on_message).await;
            WsAction::None
        }
        _ => {
            let label = message_type
                .map(str::to_string)
                .unwrap_or_else(|| "undefined".into());
            println!("[INFO] Unknown EventSub message type: {label}");
            WsAction::None
        }
    }
}

/// JS `handleNotification` (`src/twitch/websocket.ts:158`).
#[allow(clippy::too_many_arguments)]
async fn handle_notification(
    message: &Value,
    metadata: Option<&Value>,
    helix: &Arc<tokio::sync::Mutex<HelixClient>>,
    broadcaster_user_id: &str,
    on_message: &Arc<dyn Fn(ChatMessageEvent) + Send + Sync>,
) {
    let subscription_type = metadata
        .and_then(|m| m.get("subscription_type"))
        .and_then(|v| v.as_str());

    let Some(payload) = message.get("payload").filter(|p| !p.is_null()) else {
        eprintln!("[WARN] Notification missing payload");
        return;
    };

    // Validate subscription type.
    if subscription_type != Some("channel.chat.message") {
        return;
    }

    let Some(event) = payload.get("event") else {
        // The TS original throws here (reading a property of undefined) and
        // logs it as a parse error; Twitch always sends `event`, so the port
        // just skips.
        return;
    };

    // Validate required fields (JS truthiness).
    let chatter_login = event
        .get("chatter_user_login")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let message_text = event
        .get("message")
        .and_then(|m| m.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let message_id = event
        .get("message_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if chatter_login.is_empty() || message_text.is_empty() || message_id.is_empty() {
        eprintln!("[WARN] Malformed chat message event, skipping");
        return;
    }

    // Filter out the bot's own messages (only when the bot is a separate
    // account; in broadcaster mode the bot IS the broadcaster, so its own
    // ID must not be filtered out).
    let bot_user_id = {
        let h = helix.lock().await;
        h.get_bot_user_id()
    };
    let chatter_id = event
        .get("chatter_user_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if bot_user_id != broadcaster_user_id && chatter_id == bot_user_id {
        return;
    }

    println!("[CHAT] {chatter_login}: {message_text}");

    on_message(ChatMessageEvent {
        broadcaster_user_id: event
            .get("broadcaster_user_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        broadcaster_user_login: event
            .get("broadcaster_user_login")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        chatter_user_id: chatter_id.to_string(),
        chatter_user_login: chatter_login.to_string(),
        chatter_user_name: event
            .get("chatter_user_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        message_text: message_text.to_string(),
        message_id: message_id.to_string(),
    });
}

/// A `websocket_disconnected` subscription younger than this is left alone:
/// bots that recover via `reconnect_url` reconnect within seconds, so a
/// subscription disconnected for minutes is abandoned.
const STALE_SUB_MIN_AGE_SECS: i64 = 300;

/// Deletes abandoned chat-message subscriptions: same type and condition,
/// status `websocket_disconnected`, disconnected for at least
/// [`STALE_SUB_MIN_AGE_SECS`].
///
/// Twitch counts disconnected-but-not-reaped subscriptions against the cap
/// of 3 per type+condition, so stale ones left by a dead process block new
/// subscriptions with HTTP 429. The age threshold protects subscriptions
/// that are mid-reconnect via `reconnect_url`: they reconnect within
/// seconds, so only subscriptions disconnected for minutes are touched.
///
/// Best-effort: listing or deleting failures are logged and skipped.
async fn reap_stale_chat_subscriptions(
    helix: &Arc<tokio::sync::Mutex<HelixClient>>,
    broadcaster_user_id: &str,
    bot_user_id: &str,
) {
    let Some(listing) = helix.lock().await.list_eventsub_subscriptions().await else {
        return;
    };
    let stale = stale_subscriptions(
        &listing,
        "channel.chat.message",
        broadcaster_user_id,
        bot_user_id,
        chrono::Utc::now(),
    );
    for (id, connected_at) in stale {
        if helix.lock().await.delete_eventsub_subscription(&id).await {
            println!("[INFO] Reaped stale EventSub subscription {id} (connected_at={connected_at})");
        }
    }
}

/// Picks the subscriptions to delete from a `GET /eventsub/subscriptions`
/// listing: same type and condition, status `websocket_disconnected`, and
/// `transport.connected_at` older than [`STALE_SUB_MIN_AGE_SECS`] (a missing
/// timestamp counts as abandoned). Returns `(id, connected_at)` pairs.
fn stale_subscriptions(
    listing: &Value,
    event_type: &str,
    broadcaster_user_id: &str,
    bot_user_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String)> {
    let min_age = chrono::Duration::seconds(STALE_SUB_MIN_AGE_SECS);
    listing
        .get("data")
        .and_then(|d| d.as_array())
        .map(|subs| {
            subs.iter()
                .filter_map(|s| {
                    let same_type_condition = s.get("type").and_then(|t| t.as_str())
                        == Some(event_type)
                        && s.get("condition").is_some_and(|c| {
                            c.get("broadcaster_user_id").and_then(|v| v.as_str())
                                == Some(broadcaster_user_id)
                                && c.get("user_id").and_then(|v| v.as_str()) == Some(bot_user_id)
                        });
                    if !same_type_condition
                        || s.get("status").and_then(|v| v.as_str())
                            != Some("websocket_disconnected")
                    {
                        return None;
                    }
                    let connected_at_raw = s
                        .get("transport")
                        .and_then(|t| t.get("connected_at"))
                        .and_then(|v| v.as_str());
                    let abandoned = match connected_at_raw
                        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
                    {
                        Some(ts) => now.signed_duration_since(ts) >= min_age,
                        // No timestamp: treat as abandoned.
                        None => true,
                    };
                    if abandoned {
                        Some((
                            s.get("id")?.as_str()?.to_string(),
                            connected_at_raw.unwrap_or("?").to_string(),
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub_json(id: &str, status: &str, connected_at: Option<&str>) -> Value {
        json!({
            "id": id,
            "type": "channel.chat.message",
            "status": status,
            "condition": {
                "broadcaster_user_id": "111",
                "user_id": "222",
            },
            "transport": {
                "method": "websocket",
                "session_id": "sess",
                "connected_at": connected_at,
            },
        })
    }

    fn reap(subs: &[Value], now: chrono::DateTime<chrono::Utc>) -> Vec<(String, String)> {
        stale_subscriptions(
            &json!({ "data": subs }),
            "channel.chat.message",
            "111",
            "222",
            now,
        )
    }

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&chrono::Utc)
    }

    #[test]
    fn reap_removes_old_disconnected_sub() {
        let old = sub_json("aaa", "websocket_disconnected", Some("2026-12-15T21:00:00Z"));
        let ids = reap(&[old], at("2026-12-15T22:00:00Z"));
        assert_eq!(ids, vec![("aaa".to_string(), "2026-12-15T21:00:00Z".to_string())]);
    }

    #[test]
    fn reap_keeps_recent_disconnected_sub() {
        // A bot mid-reconnect via reconnect_url must not lose its sub.
        let young = sub_json("aaa", "websocket_disconnected", Some("2026-12-15T21:59:00Z"));
        assert!(reap(&[young], at("2026-12-15T22:00:00Z")).is_empty());
    }

    #[test]
    fn reap_keeps_enabled_and_foreign_subs() {
        let enabled = sub_json("aaa", "enabled", Some("2026-12-15T10:00:00Z"));
        let mut other_channel = sub_json("bbb", "websocket_disconnected", Some("2026-12-15T10:00:00Z"));
        other_channel["condition"]["broadcaster_user_id"] = json!("999");
        let mut other_bot = sub_json("ccc", "websocket_disconnected", Some("2026-12-15T10:00:00Z"));
        other_bot["condition"]["user_id"] = json!("999");
        let no_timestamp = sub_json("ddd", "websocket_disconnected", None);
        let ids = reap(&[enabled, other_channel, other_bot, no_timestamp], at("2026-12-15T22:00:00Z"));
        // Only the missing-timestamp one is reaped.
        assert_eq!(ids, vec![("ddd".to_string(), "?".to_string())]);
    }
}
