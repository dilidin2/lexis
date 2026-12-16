//! Twitch Helix REST client.
//!
//! Port of `src/twitch/helix.ts` (`HelixClient`). One client holds both
//! accounts (broadcaster + bot) so token refreshes happen in exactly one
//! place: Twitch rotates the refresh token on every refresh, and two
//! independent refreshes would invalidate each other (ADR-008).
//!
//! Concurrency note (ADR-012): the TS original dedups concurrent refreshes
//! with a per-account in-flight promise (`refreshInFlight`). In the Rust port
//! the whole `HelixClient` sits behind one `tokio::sync::Mutex`, so a second
//! caller waiting on the mutex sees the already-refreshed tokens and skips
//! the refresh. Observable behavior is equivalent (exactly one refresh per
//! expiry); the two accounts' refreshes would be serialized instead of
//! concurrent, which never happens in practice (only the chat account is ever
//! refreshed by this app).
//!
//! The "chat account" is the account whose token signs chat sends and
//! EventSub subscriptions: the bot account when lexis runs with `--bot`,
//! the broadcaster otherwise. 401 recovery must refresh THAT account, never
//! the other one: refreshing the wrong account would swap the in-memory
//! identity mid-run (messages suddenly sent as the other account).

use serde_json::{json, Value};

use crate::auth::{is_token_expired, AccountType, TokenData};
use crate::config::get_twitch_client_id;

const CHAT_MESSAGES_URL: &str = "https://api.twitch.tv/helix/chat/messages";
const EVENTSUB_SUBSCRIPTIONS_URL: &str = "https://api.twitch.tv/helix/eventsub/subscriptions";

/// Port of `HelixClient` (`src/twitch/helix.ts:19`).
pub struct HelixClient {
    broadcaster_tokens: TokenData,
    bot_tokens: TokenData,
    /// Account whose token signs chat sends and EventSub subscriptions:
    /// `Bot` in `--bot` mode, `Broadcaster` otherwise.
    chat_account: AccountType,
}

impl HelixClient {
    /// JS constructor (`src/twitch/helix.ts:27`): `botTokens ?? broadcasterTokens`.
    pub fn new(broadcaster_tokens: TokenData, bot_tokens: Option<TokenData>) -> Self {
        let chat_account = if bot_tokens.is_some() {
            AccountType::Bot
        } else {
            AccountType::Broadcaster
        };
        let bot_tokens = bot_tokens.unwrap_or_else(|| broadcaster_tokens.clone());
        Self {
            broadcaster_tokens,
            bot_tokens,
            chat_account,
        }
    }

    /// The account that signs chat sends and EventSub subscriptions.
    pub fn chat_account(&self) -> AccountType {
        self.chat_account
    }

    /// JS `getBotUserId()` (`src/twitch/helix.ts:227`).
    pub fn get_bot_user_id(&self) -> String {
        self.bot_tokens.user_id.clone()
    }

    /// JS `ensureValidToken` (`src/twitch/helix.ts:32`): refreshes the
    /// account's tokens when expired, then returns the access token.
    async fn ensure_valid_token(&mut self, account: AccountType) -> Result<String, String> {
        if is_token_expired(match account {
            AccountType::Bot => &self.bot_tokens,
            AccountType::Broadcaster => &self.broadcaster_tokens,
        }) {
            self.refresh_account(account).await?;
        }
        Ok(match account {
            AccountType::Bot => self.bot_tokens.access_token.clone(),
            AccountType::Broadcaster => self.broadcaster_tokens.access_token.clone(),
        })
    }

    /// Refreshes the account's tokens through the shared twitch-auth store
    /// (lock + rotate + atomic write) and updates the in-memory copy.
    async fn refresh_account(&mut self, account: AccountType) -> Result<(), String> {
        let refreshed = twitch_auth::refresh_async(account.to_shared())
            .await
            .map_err(|e| format!("Token refresh failed for {}: {e}", account.as_str()))?;

        let updated = TokenData {
            access_token: refreshed.access_token,
            refresh_token: refreshed.refresh_token,
            user_id: refreshed.user_id,
            user_login: refreshed.user_login,
            expires_at: refreshed.expires_at as f64,
        };

        match account {
            AccountType::Bot => self.bot_tokens = updated,
            AccountType::Broadcaster => self.broadcaster_tokens = updated,
        }
        Ok(())
    }

    /// JS `getValidToken` (`src/twitch/helix.ts:96`): logs and returns
    /// `None` instead of throwing.
    async fn get_valid_token(&mut self, account: AccountType) -> Option<String> {
        match self.ensure_valid_token(account).await {
            Ok(token) => Some(token),
            Err(error) => {
                eprintln!(
                    "[ERROR] Could not obtain a valid {} token: {error}",
                    account.as_str()
                );
                None
            }
        }
    }

    /// JS `sendMessage` (`src/twitch/helix.ts:105`). Two attempts: the first
    /// with the current token, a second after a forced refresh if Twitch
    /// answers 401. Returns `data.data?.[0]?.is_sent ?? false`.
    pub async fn send_message(
        &mut self,
        broadcaster_id: &str,
        sender_id: &str,
        message: &str,
    ) -> bool {
        let client_id = match get_twitch_client_id() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[ERROR] Twitch client id not configured: {e}");
                return false;
            }
        };

        let account = self.chat_account;
        for attempt in 1..=2 {
            let token = match self.get_valid_token(account).await {
                Some(t) => t,
                None => return false,
            };

            // Body key order matches the TS object literal.
            let body = json!({
                "broadcaster_id": broadcaster_id,
                "sender_id": sender_id,
                "message": message,
            });

            let response = match reqwest::Client::new()
                .post(CHAT_MESSAGES_URL)
                .header("Authorization", format!("Bearer {token}"))
                .header("Client-Id", &client_id)
                .header("Content-Type", "application/json")
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(error) => {
                    eprintln!("[ERROR] Helix send message request failed: {error}");
                    return false;
                }
            };

            let status = response.status();
            if status.as_u16() == 401 {
                if attempt >= 2 {
                    eprintln!(
                        "[ERROR] Helix send message failed: token still invalid after refresh"
                    );
                    return false;
                }
                eprintln!(
                    "[WARN] Helix send message returned 401, refreshing token and retrying..."
                );
                if let Err(error) = self.refresh_account(account).await {
                    eprintln!("[ERROR] Token refresh after 401 failed: {error}");
                    return false;
                }
                continue;
            }

            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                eprintln!("[ERROR] Helix send message failed: HTTP {status} - {text}");
                return false;
            }

            // TS: `const data = await response.json()` inside the try; a
            // parse failure lands in the catch path below.
            let data: Value = match response.json().await {
                Ok(d) => d,
                Err(error) => {
                    eprintln!("[ERROR] Helix send message request failed: {error}");
                    return false;
                }
            };

            return data
                .get("data")
                .and_then(|d| d.get(0))
                .and_then(|d| d.get("is_sent"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        }

        false
    }

    /// JS `subscribeEventSub` (`src/twitch/helix.ts:163`). Same two-attempt
    /// 401-retry shape as `send_message`; returns true on any ok status.
    pub async fn subscribe_eventsub(
        &mut self,
        event_type: &str,
        event_version: &str,
        condition: Value,
        session_id: &str,
    ) -> bool {
        let client_id = match get_twitch_client_id() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[ERROR] Twitch client id not configured: {e}");
                return false;
            }
        };

        let account = self.chat_account;
        for attempt in 1..=2 {
            let token = match self.get_valid_token(account).await {
                Some(t) => t,
                None => return false,
            };

            // Body key order matches the TS object literal.
            let body = json!({
                "type": event_type,
                "version": event_version,
                "condition": condition,
                "transport": {
                    "method": "websocket",
                    "session_id": session_id,
                },
            });

            let response = match reqwest::Client::new()
                .post(EVENTSUB_SUBSCRIPTIONS_URL)
                .header("Authorization", format!("Bearer {token}"))
                .header("Client-Id", &client_id)
                .header("Content-Type", "application/json")
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(error) => {
                    eprintln!("[ERROR] EventSub subscription request failed: {error}");
                    return false;
                }
            };

            let status = response.status();
            if status.as_u16() == 401 {
                if attempt >= 2 {
                    eprintln!(
                        "[ERROR] EventSub subscription failed: token still invalid after refresh"
                    );
                    return false;
                }
                eprintln!(
                    "[WARN] EventSub subscription returned 401, refreshing token and retrying..."
                );
                if let Err(error) = self.refresh_account(account).await {
                    eprintln!("[ERROR] Token refresh after 401 failed: {error}");
                    return false;
                }
                continue;
            }

            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                eprintln!("[ERROR] EventSub subscription failed: HTTP {status} - {text}");
                return false;
            }

            return true;
        }

        false
    }

    /// Lists the chat account's EventSub subscriptions
    /// (`GET /eventsub/subscriptions`). Returns the full response body, or
    /// `None` on any failure (logged, not propagated: cleanup is best-effort).
    pub async fn list_eventsub_subscriptions(&mut self) -> Option<Value> {
        let client_id = match get_twitch_client_id() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[ERROR] Twitch client id not configured: {e}");
                return None;
            }
        };
        let token = self.get_valid_token(self.chat_account).await?;
        let response = match reqwest::Client::new()
            .get(EVENTSUB_SUBSCRIPTIONS_URL)
            .header("Authorization", format!("Bearer {token}"))
            .header("Client-Id", &client_id)
            .send()
            .await
        {
            Ok(r) => r,
            Err(error) => {
                eprintln!("[ERROR] EventSub subscription list request failed: {error}");
                return None;
            }
        };
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            eprintln!("[ERROR] EventSub subscription list failed: HTTP {status} - {text}");
            return None;
        }
        match response.json::<Value>().await {
            Ok(v) => Some(v),
            Err(error) => {
                eprintln!("[ERROR] EventSub subscription list response is not JSON: {error}");
                None
            }
        }
    }

    /// Deletes an EventSub subscription (`DELETE /eventsub/subscriptions?id=...`).
    /// Returns true on success; failures are logged, not propagated.
    pub async fn delete_eventsub_subscription(&mut self, id: &str) -> bool {
        let client_id = match get_twitch_client_id() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[ERROR] Twitch client id not configured: {e}");
                return false;
            }
        };
        let token = match self.get_valid_token(self.chat_account).await {
            Some(t) => t,
            None => return false,
        };
        let url = format!("{EVENTSUB_SUBSCRIPTIONS_URL}?id={id}");
        let response = match reqwest::Client::new()
            .delete(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Client-Id", &client_id)
            .send()
            .await
        {
            Ok(r) => r,
            Err(error) => {
                eprintln!("[ERROR] EventSub subscription delete request failed: {error}");
                return false;
            }
        };
        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            eprintln!("[ERROR] EventSub subscription delete failed: {text}");
            return false;
        }
        true
    }
}
