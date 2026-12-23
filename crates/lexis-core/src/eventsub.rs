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
    /// The subscribe call failed (typically HTTP 429 "maximum subscriptions
    /// with type and condition exceeded"): drop the session, back off, and
    /// retry from the default URL.
    SubscribeFailed,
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
    /// Where the fleet chat gateway listens. A field, not a constant, so a
    /// test can point it at a stub.
    gateway_url: String,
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
            gateway_url: crate::gateway::DEFAULT_URL.to_string(),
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
    ///
    /// The task picks its chat source: the fleet gateway when one answers,
    /// the direct EventSub connection otherwise (ADR-002).
    pub fn connect(&mut self) {
        if self.task.is_some() {
            return;
        }
        let stop = Arc::clone(&self.stop);
        let helix = Arc::clone(&self.helix);
        let broadcaster_user_id = self.broadcaster_user_id.clone();
        let gateway_url = self.gateway_url.clone();
        let on_message = match &self.on_message_callback {
            Some(cb) => Arc::clone(cb),
            None => Arc::new(|_event: ChatMessageEvent| {}),
        };
        self.task = Some(tokio::spawn(run_source(
            stop,
            helix,
            broadcaster_user_id,
            gateway_url,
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

/// Consecutive `/v1/info` hits required before trusting the gateway.
const GATEWAY_ADOPT_HITS: usize = 3;
/// Probe attempts made before giving up on the gateway at startup.
const GATEWAY_PROBE_ATTEMPTS: usize = 6;
/// Gateway sessions to retry before settling on the direct connection.
const GATEWAY_RETRY_SESSIONS: u32 = 2;
/// Consecutive failed polls that end a gateway session.
const GATEWAY_POLL_MISSES: u32 = 6;
/// Delay between polls while the feed is idle.
const GATEWAY_POLL_INTERVAL: Duration = Duration::from_millis(1000);
/// Delay between failed probes.
const GATEWAY_PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// Where the chat comes from, and keeping it alive (ADR-002).
///
/// The fleet gateway serves every bot from a single EventSub subscription, so
/// it wins whenever it answers. The direct connection stays as the standalone
/// path: no Argus, no peers, one subscription, no coordination.
///
/// A source is only re-chosen when the active one ends, so a gateway that
/// blinks does not flap the fleet between two feeds.
async fn run_source(
    stop: Arc<AtomicBool>,
    helix: Arc<tokio::sync::Mutex<HelixClient>>,
    broadcaster_user_id: String,
    gateway_url: String,
    on_message: Arc<dyn Fn(ChatMessageEvent) + Send + Sync>,
) {
    let client = reqwest::Client::new();
    let mut retries = 0u32;

    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }

        if retries < GATEWAY_RETRY_SESSIONS && probe_gateway(&client, &gateway_url, &stop).await {
            println!("[INFO] Chat gateway at {gateway_url} is up, using it instead of our own subscription");
            // Gateway mode holds no subscription, so an id left behind by an
            // earlier run of this process only wastes one of Twitch's slots.
            let mut state = SubscribeState::load();
            free_owned_subscriptions(&helix, &mut state).await;

            match run_gateway(
                &client,
                &gateway_url,
                &stop,
                &helix,
                &broadcaster_user_id,
                &on_message,
            )
            .await
            {
                SessionEnd::Stopped => return,
                SessionEnd::Ended => {
                    retries += 1;
                    continue;
                }
            }
        }

        // Direct mode. `run_ws` reconnects and backs off on its own and only
        // returns on shutdown, so this is the terminal branch of the loop.
        run_ws(stop, helix, broadcaster_user_id, on_message).await;
        return;
    }
}

/// Three hits in a row, or the gateway is not to be trusted yet.
async fn probe_gateway(client: &reqwest::Client, base: &str, stop: &Arc<AtomicBool>) -> bool {
    let mut hits = 0usize;
    for _ in 0..GATEWAY_PROBE_ATTEMPTS {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        if crate::gateway::probe(client, base).await {
            hits += 1;
            if hits >= GATEWAY_ADOPT_HITS {
                return true;
            }
        } else {
            hits = 0;
        }
        tokio::time::sleep(GATEWAY_PROBE_INTERVAL).await;
    }
    false
}

/// How a gateway session ended.
enum SessionEnd {
    /// Shutdown was requested.
    Stopped,
    /// The gateway stopped answering: fall back to the direct connection.
    Ended,
}

/// Pulls the feed from the gateway and feeds it through the same validation
/// and filtering the direct connection uses.
async fn run_gateway(
    client: &reqwest::Client,
    base: &str,
    stop: &Arc<AtomicBool>,
    helix: &Arc<tokio::sync::Mutex<HelixClient>>,
    broadcaster_user_id: &str,
    on_message: &Arc<dyn Fn(ChatMessageEvent) + Send + Sync>,
) -> SessionEnd {
    let mut cursor = 0u64;
    let mut misses = 0u32;

    loop {
        if stop.load(Ordering::SeqCst) {
            return SessionEnd::Stopped;
        }

        let Some(batch) = crate::gateway::poll(client, base, cursor).await else {
            misses += 1;
            if misses >= GATEWAY_POLL_MISSES {
                eprintln!(
                    "[WARN] Chat gateway stopped answering, back to our own EventSub subscription"
                );
                return SessionEnd::Ended;
            }
            tokio::time::sleep(GATEWAY_POLL_INTERVAL).await;
            continue;
        };
        misses = 0;

        if batch.dropped {
            eprintln!(
                "[WARN] Chat gateway dropped messages while we were away, resuming from cursor {}",
                batch.cursor
            );
        }

        for event in &batch.events {
            // Rebuild the frame the direct path receives, so one parser and
            // one set of filters serve both sources.
            let frame = json!({
                "metadata": { "subscription_type": "channel.chat.message" },
                "payload": { "event": event },
            });
            handle_notification(
                &frame,
                Some(&frame["metadata"]),
                helix,
                broadcaster_user_id,
                on_message,
            )
            .await;
        }
        cursor = batch.cursor;

        // Drain without waiting while the feed is busy; idle feeds are polled
        // once a second.
        if batch.events.is_empty() {
            tokio::time::sleep(GATEWAY_POLL_INTERVAL).await;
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

    // Startup cleanup: a previous run of this process (crash, kill -9) can
    // leave its own subscription registered, and that slot counts against
    // Twitch's cap of 3 per type+condition. Only ids this process wrote are
    // deleted: scanning for subscriptions that look abandoned deletes the
    // live feeds of other bots.
    let mut state = SubscribeState::load();
    free_owned_subscriptions(&helix, &mut state).await;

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
                    &mut state,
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
                // JS `scheduleReconnect()`, extended: a socket that connects
                // but cannot subscribe must grow its delay too. Resetting the
                // counter on every successful connect turned a permanent
                // HTTP 429 into a 1 Hz retry storm.
                reconnect_attempts += 1;
                let attempt = (reconnect_attempts as u32).max(state.failures);
                let delay_ms =
                    (1000.0 * 2f64.powi(attempt.saturating_sub(1) as i32)).min(300_000.0);
                println!(
                    "[INFO] Reconnecting in {}ms (attempt {})",
                    delay_ms as u64, attempt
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
    state: &mut SubscribeState,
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
                match handle_ws_message(&text, helix, broadcaster_user_id, on_message, state).await
                {
                    WsAction::Keepalive => {
                        keepalive_deadline =
                            Some(Instant::now() + Duration::from_millis(KEEPALIVE_TIMEOUT_MS));
                    }
                    WsAction::Reconnect(url) => return BreakReason::ReconnectRequested(url),
                    // Subscription failed: drop the session, the backoff in
                    // `run_ws` grows with the failure count.
                    WsAction::SubscribeFailed => return BreakReason::Closed,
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
    state: &mut SubscribeState,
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

            match subscribed {
                Some(id) => {
                    println!("[INFO] Subscribed to channel.chat.message");
                    state.failures = 0;
                    // A re-subscribe after a dropped socket mints a new id:
                    // free the superseded one, or every reconnect spends one
                    // of the 3 slots until this process locks itself out.
                    let superseded = state.own.replace(id);
                    for old in superseded {
                        if helix.lock().await.delete_eventsub_subscription(&old).await {
                            println!("[INFO] Freed superseded EventSub subscription {old}");
                        }
                    }
                }
                None => {
                    eprintln!("[ERROR] Failed to subscribe to channel.chat.message");
                    // A failure here is usually HTTP 429 "maximum
                    // subscriptions with type and condition exceeded". The
                    // slots are held by other processes, so deleting anything
                    // would cut a healthy peer's feed. Back off and retry.
                    state.failures = state.failures.saturating_add(1);
                    return WsAction::SubscribeFailed;
                }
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
/// The EventSub subscription ids this process created, persisted so a crash
/// or a `kill -9` does not leave one of Twitch's 3 slots per type+condition
/// occupied.
///
/// Deliberately narrow: only these ids are ever deleted. Listing the
/// subscriptions and deleting the ones that look abandoned cuts the live
/// feed of every other bot listening to the same channel.
#[derive(Default)]
struct OwnSubscriptions {
    path: std::path::PathBuf,
    ids: Vec<String>,
}

impl OwnSubscriptions {
    /// Reads the store. A missing or corrupted file means "no ids": the
    /// worst case is one slot left occupied until the next restart.
    fn load(path: std::path::PathBuf) -> Self {
        let ids = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| {
                Some(
                    v.get("subscriptionIds")?
                        .as_array()?
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default();
        Self { path, ids }
    }

    /// Stores `id` as the current subscription and returns the ids it
    /// supersedes, which the caller can delete.
    fn replace(&mut self, id: String) -> Vec<String> {
        let superseded = std::mem::take(&mut self.ids);
        self.ids.push(id);
        self.save();
        superseded
    }

    /// Empties the store and returns the ids, for the caller to delete.
    fn take(&mut self) -> Vec<String> {
        let ids = std::mem::take(&mut self.ids);
        self.save();
        ids
    }

    fn save(&self) {
        if let Ok(raw) = serde_json::to_string(&json!({ "subscriptionIds": self.ids })) {
            let _ = std::fs::write(&self.path, raw);
        }
    }
}

/// Per-connection bookkeeping: the subscription ids this process owns and
/// the subscribe failure count that drives the reconnect backoff.
struct SubscribeState {
    own: OwnSubscriptions,
    /// Consecutive subscribe failures, reset on a successful subscribe.
    failures: u32,
}

impl SubscribeState {
    fn load() -> Self {
        Self {
            own: OwnSubscriptions::load(crate::paths::own_subscriptions_path()),
            failures: 0,
        }
    }
}

/// Deletes the subscriptions a previous run of this process left behind
/// (crash, `kill -9`), so their slot is free again. Best-effort: a failure
/// is logged by the Helix client and skipped.
async fn free_owned_subscriptions(
    helix: &Arc<tokio::sync::Mutex<HelixClient>>,
    state: &mut SubscribeState,
) {
    for id in state.own.take() {
        if helix.lock().await.delete_eventsub_subscription(&id).await {
            println!("[INFO] Freed EventSub subscription left by a previous run: {id}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stub gateway: answers `/v1/info` with `fail_first` failures before
    /// it starts saying yes. Returns the base URL.
    async fn stub_gateway(fail_first: usize) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let counter = Arc::clone(&counter);
                tokio::spawn(async move {
                    let mut head = vec![0u8; 512];
                    let _ = socket.read(&mut head).await;
                    let mut count = counter.lock().await;
                    *count += 1;
                    let body = if *count <= fail_first {
                        "{\"error\":\"not ready\"}".to_string()
                    } else {
                        "{\"chatGateway\":true}".to_string()
                    };
                    let status = if body.starts_with('{') && body.contains("error") {
                        503
                    } else {
                        200
                    };
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn the_gateway_is_adopted_only_after_repeated_agreement() {
        let stop = Arc::new(AtomicBool::new(false));
        let client = reqwest::Client::new();

        // Solid from the first probe: adopted.
        let up = stub_gateway(0).await;
        assert!(probe_gateway(&client, &up, &stop).await);

        // Two failures then success: the hit counter resets, but the gateway
        // still recovers inside the attempt budget.
        let flaky = stub_gateway(2).await;
        assert!(probe_gateway(&client, &flaky, &stop).await);

        // Never answers: standalone mode.
        assert!(!probe_gateway(&client, "http://127.0.0.1:1", &stop).await);
    }

    #[tokio::test]
    async fn shutdown_stops_the_probe_loop() {
        let stop = Arc::new(AtomicBool::new(false));
        stop.store(true, Ordering::SeqCst);
        let base = stub_gateway(0).await;
        assert!(
            !probe_gateway(&reqwest::Client::new(), &base, &stop).await,
            "a shutting-down bot must not adopt anything"
        );
    }

    /// Stub gateway that answers `/v1/info` and serves `events` once, then
    /// empty batches. Returns the base URL.
    async fn stub_feed(events: Vec<Value>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pending = Arc::new(Mutex::new(events));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let pending = Arc::clone(&pending);
                tokio::spawn(async move {
                    let mut head = vec![0u8; 1024];
                    let _ = socket.read(&mut head).await;
                    let request = String::from_utf8_lossy(&head).to_lowercase();

                    let body = if request.contains("/v1/info") {
                        json!({ "chatGateway": true }).to_string()
                    } else {
                        let batch: Vec<Value> = pending.lock().await.drain(..).collect();
                        let count = batch.len() as u64;
                        json!({
                            "events": batch.into_iter().enumerate()
                                .map(|(i, event)| json!({ "seq": i + 1, "event": event }))
                                .collect::<Vec<_>>(),
                            "cursor": count,
                            "dropped": false,
                        })
                        .to_string()
                    };

                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn tokens(user_id: &str) -> crate::auth::TokenData {
        crate::auth::TokenData {
            access_token: "t".into(),
            refresh_token: "r".into(),
            user_id: user_id.into(),
            user_login: user_id.into(),
            expires_at: 0.0,
        }
    }

    /// The gateway path must deliver exactly what the direct path delivers:
    /// same parsing, same filter on the bot's own messages.
    #[tokio::test]
    async fn a_gateway_message_reaches_the_callback() {
        let base = stub_feed(vec![
            json!({
                "broadcaster_user_id": "host",
                "chatter_user_id": "friend",
                "chatter_user_login": "friend",
                "chatter_user_name": "Friend",
                "message_id": "m1",
                "message": { "text": "ciao" }
            }),
            // The bot talking to itself: filtered out, as on the direct path.
            json!({
                "broadcaster_user_id": "host",
                "chatter_user_id": "bot",
                "chatter_user_login": "bot",
                "message_id": "m2",
                "message": { "text": "me too" }
            }),
        ])
        .await;

        let helix = Arc::new(tokio::sync::Mutex::new(HelixClient::new(
            tokens("host"),
            Some(tokens("bot")),
        )));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let stop = Arc::new(AtomicBool::new(false));
        let task_stop = Arc::clone(&stop);

        let on_message: Arc<dyn Fn(ChatMessageEvent) + Send + Sync> =
            Arc::new(move |event: ChatMessageEvent| {
                let _ = tx.try_send(event);
            });

        let callback = Arc::clone(&on_message);
        let task = tokio::spawn(async move {
            run_gateway(
                &reqwest::Client::new(),
                &base,
                &task_stop,
                &helix,
                "host",
                &callback,
            )
            .await
        });

        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the gateway event never arrived")
            .expect("the callback channel closed");
        assert_eq!(event.chatter_user_login, "friend");
        assert_eq!(event.message_text, "ciao");
        assert_eq!(event.message_id, "m1");

        stop.store(true, Ordering::SeqCst);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    fn temp_store(name: &str) -> OwnSubscriptions {
        let path = std::env::temp_dir().join(format!("lexis-own-subs-{name}.json"));
        let _ = std::fs::remove_file(&path);
        OwnSubscriptions::load(path)
    }

    #[test]
    fn replace_returns_the_superseded_id_and_persists() {
        let mut store = temp_store("replace");
        assert!(store.replace("aaa".to_string()).is_empty());
        assert_eq!(store.replace("bbb".to_string()), vec!["aaa".to_string()]);
        // A reload sees only the latest id.
        let reloaded = OwnSubscriptions::load(store.path.clone());
        assert_eq!(reloaded.ids, vec!["bbb".to_string()]);
        let _ = std::fs::remove_file(store.path);
    }

    #[test]
    fn take_returns_the_current_id_and_empties_the_store() {
        let mut store = temp_store("take");
        store.replace("aaa".to_string());
        store.replace("bbb".to_string());
        // Only the live id remains: a superseded id is deleted by the caller
        // of `replace`, it is never accumulated here.
        assert_eq!(store.take(), vec!["bbb".to_string()]);
        assert!(OwnSubscriptions::load(store.path.clone()).ids.is_empty());
        let _ = std::fs::remove_file(store.path);
    }

    #[test]
    fn load_tolerates_a_missing_or_corrupted_file() {
        let missing = temp_store("missing");
        assert!(missing.ids.is_empty());

        let path = std::env::temp_dir().join("lexis-own-subs-corrupt.json");
        std::fs::write(&path, "not json").unwrap();
        let store = OwnSubscriptions::load(path.clone());
        assert!(store.ids.is_empty());
        let _ = std::fs::remove_file(path);
    }
}
