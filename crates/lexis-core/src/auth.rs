//! lexis authentication: thin adapter over the shared `twitch-auth` crate.
//!
//! There is NO local Device Code Flow and NO local token file anymore.
//! Tokens live in the fleet store (`~/.local/state/argus/tokens/`), owned by
//! twitch-auth (lock + rotating refresh + atomic write). Login happens via
//! `twitch-auth login <broadcaster|bot>` or the Argus hub.
//!
//! This module keeps the historical lexis API surface (`TokenData`,
//! `AccountType`, `load_tokens`, ...) so helix.rs and main.rs stay unchanged
//! where possible.

use serde::{Deserialize, Serialize};

use twitch_auth::{Account, TokenData as StoreToken};

/// The two Twitch accounts the bot can run with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountType {
    Broadcaster,
    Bot,
}

impl AccountType {
    pub fn as_str(self) -> &'static str {
        match self {
            AccountType::Broadcaster => "broadcaster",
            AccountType::Bot => "bot",
        }
    }

    pub fn to_shared(self) -> Account {
        match self {
            AccountType::Broadcaster => Account::Broadcaster,
            AccountType::Bot => Account::Bot,
        }
    }
}

/// Token data as lexis uses it (epoch milliseconds as f64, historical shape).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenData {
    pub access_token: String,
    pub refresh_token: String,
    pub user_id: String,
    pub user_login: String,
    /// Epoch milliseconds.
    pub expires_at: f64,
}

impl TokenData {
    pub fn from_store(t: StoreToken) -> Self {
        Self {
            access_token: t.access_token,
            refresh_token: t.refresh_token,
            user_id: t.user_id,
            user_login: t.user_login,
            expires_at: t.expires_at as f64,
        }
    }

    fn to_store(&self) -> StoreToken {
        StoreToken {
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
            expires_at: self.expires_at as u64,
            scopes: String::new(),
            user_id: self.user_id.clone(),
            user_login: self.user_login.clone(),
        }
    }
}

fn now_ms() -> f64 {
    StoreToken::now_ms() as f64
}

/// Load the stored token for an account, if present.
pub fn load_tokens(account: AccountType) -> Option<TokenData> {
    twitch_auth::store::load(account.to_shared()).map(TokenData::from_store)
}

/// Persist a token for an account into the shared store (locked, atomic).
pub fn save_tokens(account: AccountType, tokens: &TokenData) {
    let shared = account.to_shared();
    let payload = tokens.to_store();
    let _ = twitch_auth::store::with_lock(shared, || {
        twitch_auth::store::save_unlocked(shared, &payload)
    });
}

/// Remove the stored token for an account.
pub fn delete_tokens(account: AccountType) {
    let path = twitch_auth::store::paths::token_file(account.as_str());
    let _ = std::fs::remove_file(path);
}

/// True when the access token has passed its expiry.
pub fn is_token_expired(tokens: &TokenData) -> bool {
    now_ms() >= tokens.expires_at
}

/// True when the access token expires within `threshold_ms`.
pub fn is_token_nearly_expired(tokens: &TokenData, threshold_ms: f64) -> bool {
    now_ms() >= (tokens.expires_at - threshold_ms)
}
