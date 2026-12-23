//! The fleet chat gateway client (ADR-002).
//!
//! Argus holds the single `channel.chat.message` subscription the whole fleet
//! shares and serves the messages over localhost. Twitch allows three
//! subscriptions per type and condition and the fleet shares one client id and
//! one bot identity, so four direct consumers cannot all hold it: the fourth
//! is answered with HTTP 429 forever.
//!
//! This module is the client side. It is optional: when the gateway does not
//! answer, the bot keeps its own EventSub connection and works standalone.

/// Where Argus listens. Every bot hardcodes it, so it is not configurable.
pub const DEFAULT_URL: &str = "http://127.0.0.1:8320";

/// One poll of `GET /v1/chat`.
#[derive(Debug, Default, PartialEq)]
pub struct Batch {
    /// Raw EventSub `payload.event` objects, oldest first.
    pub events: Vec<serde_json::Value>,
    /// The cursor to ask from next.
    pub cursor: u64,
    /// The cursor we sent fell off the front of the feed: messages were
    /// missed and cannot be recovered.
    pub dropped: bool,
}

/// True when a gateway answers `GET /v1/info` and says it is the chat
/// gateway.
pub async fn probe(client: &reqwest::Client, base: &str) -> bool {
    let Ok(response) = client.get(format!("{base}/v1/info")).send().await else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    response
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|v| {
            v.get("chatGateway")
                .and_then(|v| v.as_bool())
                .map(|yes| yes)
        })
        .unwrap_or(false)
}

/// Everything after `cursor`. `None` means the gateway did not answer.
pub async fn poll(client: &reqwest::Client, base: &str, cursor: u64) -> Option<Batch> {
    let response = client
        .get(format!("{base}/v1/chat"))
        .query(&[("cursor", cursor.to_string())])
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let value = response.json::<serde_json::Value>().await.ok()?;

    let events = value
        .get("events")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let next = value
        .get("cursor")
        .and_then(|v| v.as_u64())
        .unwrap_or(cursor);
    let dropped = value
        .get("dropped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    Some(Batch {
        events: events
            .into_iter()
            .filter_map(|entry| entry.get("event").cloned())
            .collect(),
        cursor: next.max(cursor),
        dropped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Serves one canned reply, the way the Argus gateway does.
    async fn server(body: serde_json::Value) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut head = vec![0u8; 1024];
            let _ = socket.read(&mut head).await;
            let body = body.to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\
                 \r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn probe_accepts_only_the_chat_gateway() {
        let yes = server(json!({ "chatGateway": true })).await;
        let no = server(json!({ "chatGateway": false })).await;
        let other = server(json!({ "hello": "world" })).await;
        let client = reqwest::Client::new();

        assert!(probe(&client, &yes).await);
        assert!(!probe(&client, &no).await);
        assert!(!probe(&client, &other).await);
        // Nothing listening: a dead gateway must not look alive.
        assert!(!probe(&client, "http://127.0.0.1:1").await);
    }

    #[tokio::test]
    async fn poll_unwraps_the_events_and_keeps_the_cursor() {
        let base = server(json!({
            "events": [
                { "seq": 1, "event": { "message_id": "a" } },
                { "seq": 2, "event": { "message_id": "b" } }
            ],
            "cursor": 2,
            "dropped": false
        }))
        .await;

        let batch = poll(&reqwest::Client::new(), &base, 0)
            .await
            .expect("batch");
        assert_eq!(batch.events.len(), 2);
        assert_eq!(batch.events[0]["message_id"], "a");
        assert_eq!(batch.cursor, 2);
        assert!(!batch.dropped);
    }

    #[tokio::test]
    async fn a_dead_gateway_is_none_not_an_error() {
        assert!(poll(&reqwest::Client::new(), "http://127.0.0.1:1", 0)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_batch_never_moves_the_cursor_backwards() {
        let base = server(json!({ "events": [], "cursor": 0, "dropped": true })).await;
        let batch = poll(&reqwest::Client::new(), &base, 42)
            .await
            .expect("batch");
        assert_eq!(batch.cursor, 42, "a stale reply must not rewind the feed");
        assert!(batch.dropped);
    }
}
