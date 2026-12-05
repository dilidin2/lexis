//! Configuration loading.
//!
//! Port of `src/config.ts`. Merges, in priority order: environment variables >
//! `config.json` > built-in defaults. The merge follows JS `??` (nullish
//! coalescing) semantics, not truthiness: a present value of `0`, `false` or
//! `""` is kept; only `null`/absent falls through to the next source.
//!
//! The merge logic is identical to the proven `config-rs` unit crate (2/2
//! recorded cases + `??`-semantics tests); the only difference is that the
//! `config.json` path comes from [`crate::paths`] (ADR-011) instead of
//! `CARGO_MANIFEST_DIR`.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::js::js_json_number;
use crate::paths;

// ---- Typed config (matches the TS interfaces) --------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwitchConfig {
    pub channel_user_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f64,
    pub max_tokens: f64,
    pub timeout: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutonomyConfig {
    pub enabled: bool,
    pub interval_ms: f64,
    pub cooldown_ms: f64,
    pub min_recent_entries: f64,
    pub recent_context_entries: f64,
    pub max_response_length: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotConfig {
    pub command_prefix: String,
    pub max_response_length: f64,
    pub rate_limit_ms: f64,
    pub user_cooldown_ms: f64,
    pub max_requests_per_window: f64,
    pub window_ms: f64,
    pub short_term_memory_size: f64,
    pub long_term_memory_interval: f64,
    pub system_prompt_file: String,
    pub autonomy: AutonomyConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub twitch: TwitchConfig,
    pub llm: LlmConfig,
    pub bot: BotConfig,
    #[serde(default)]
    pub peerbus: crate::peerbus::PeerBusConfig,
}

impl Default for Config {
    /// All built-in defaults (equivalent to merging an empty file with no env).
    fn default() -> Self {
        Config {
            peerbus: crate::peerbus::PeerBusConfig::default(),
            twitch: TwitchConfig {
                channel_user_id: String::new(),
            },
            llm: LlmConfig {
                base_url: "http://0.0.0.0:8099/v1".into(),
                api_key: "no-key".into(),
                model: "gpt-3.5-turbo".into(),
                temperature: 0.7,
                max_tokens: 500.0,
                timeout: 30000.0,
            },
            bot: BotConfig {
                command_prefix: "!bot".into(),
                max_response_length: 400.0,
                rate_limit_ms: 2000.0,
                user_cooldown_ms: 15000.0,
                max_requests_per_window: 6.0,
                window_ms: 60000.0,
                short_term_memory_size: 20.0,
                long_term_memory_interval: 50.0,
                system_prompt_file: "friendly".into(),
                autonomy: AutonomyConfig {
                    enabled: false,
                    interval_ms: 120000.0,
                    cooldown_ms: 300000.0,
                    min_recent_entries: 1.0,
                    recent_context_entries: 8.0,
                    max_response_length: 250.0,
                },
            },
        }
    }
}

// ---- Env overrides -----------------------------------------------------------

/// The env vars `load_config`/`get_twitch_client_id` read. Kept as an explicit
/// struct so the merge is a pure function testable without process env.
#[derive(Debug, Clone, Default)]
struct EnvOverrides {
    twitch_channel_user_id: Option<String>,
    llm_base_url: Option<String>,
    llm_api_key: Option<String>,
    llm_model: Option<String>,
    system_prompt_file: Option<String>,
}

impl EnvOverrides {
    fn from_env() -> Self {
        EnvOverrides {
            twitch_channel_user_id: env_var("TWITCH_CHANNEL_USER_ID"),
            llm_base_url: env_var("LLM_BASE_URL"),
            llm_api_key: env_var("LLM_API_KEY"),
            llm_model: env_var("LLM_MODEL"),
            system_prompt_file: env_var("SYSTEM_PROMPT_FILE"),
        }
    }
}

/// A process env var: `Some(s)` when set (even to `""`), `None` when unset.
fn env_var(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(s) => Some(s),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(os)) => Some(os.to_string_lossy().into_owned()),
    }
}

// ---- `??` helpers (identical to the proven config-rs port) --------------------

/// JS `obj?.key`: `Some(value)` when the key is present and not `null`, else `None`.
fn field<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v.get(key) {
        Some(Value::Null) | None => None,
        Some(x) => Some(x),
    }
}

/// JS `fileConfig.a?.b?.c`: `Some(value)` when every step is present and not `null`.
fn path<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let mut cur = v;
    for k in keys {
        cur = field(cur, k)?;
    }
    Some(cur)
}

/// `env ?? fileValue ?? default` for a string field.
fn str_chain(env: Option<&str>, file_val: Option<&Value>, default: &str) -> String {
    if let Some(e) = env {
        return e.to_string();
    }
    if let Some(Value::String(s)) = file_val {
        return s.clone();
    }
    default.to_string()
}

/// `fileValue ?? default` for a numeric field (no env override in the source).
fn num(file: &Value, keys: &[&str], default: f64) -> f64 {
    match path(file, keys) {
        Some(v) => v.as_f64().unwrap_or(default),
        None => default,
    }
}

/// `fileValue ?? default` for a boolean field.
fn bool_field(file: &Value, keys: &[&str], default: bool) -> bool {
    match path(file, keys) {
        Some(v) => v.as_bool().unwrap_or(default),
        None => default,
    }
}

/// Pure merge of `config.json` contents + env overrides into the final config
/// object (camelCase keys, matching the TS `Config` shape).
fn merge(file: &Value, env: &EnvOverrides) -> Value {
    let twitch = json!({
        "channelUserId": str_chain(
            env.twitch_channel_user_id.as_deref(),
            path(file, &["twitch", "channelUserId"]),
            "",
        ),
    });

    let llm = json!({
        "baseUrl": str_chain(
            env.llm_base_url.as_deref(),
            path(file, &["llm", "baseUrl"]),
            "http://0.0.0.0:8099/v1",
        ),
        "apiKey": str_chain(env.llm_api_key.as_deref(), path(file, &["llm", "apiKey"]), "no-key"),
        "model": str_chain(env.llm_model.as_deref(), path(file, &["llm", "model"]), "gpt-3.5-turbo"),
        "temperature": js_json_number(num(file, &["llm", "temperature"], 0.7)),
        "maxTokens": js_json_number(num(file, &["llm", "maxTokens"], 500.0)),
        "timeout": js_json_number(num(file, &["llm", "timeout"], 30000.0)),
    });

    let autonomy = json!({
        "enabled": bool_field(file, &["bot", "autonomy", "enabled"], false),
        "intervalMs": js_json_number(num(file, &["bot", "autonomy", "intervalMs"], 120000.0)),
        "cooldownMs": js_json_number(num(file, &["bot", "autonomy", "cooldownMs"], 300000.0)),
        "minRecentEntries": js_json_number(num(file, &["bot", "autonomy", "minRecentEntries"], 1.0)),
        "recentContextEntries": js_json_number(num(file, &["bot", "autonomy", "recentContextEntries"], 8.0)),
        "maxResponseLength": js_json_number(num(file, &["bot", "autonomy", "maxResponseLength"], 250.0)),
    });

    let bot = json!({
        "commandPrefix": str_chain(None, path(file, &["bot", "commandPrefix"]), "!bot"),
        "maxResponseLength": js_json_number(num(file, &["bot", "maxResponseLength"], 400.0)),
        "rateLimitMs": js_json_number(num(file, &["bot", "rateLimitMs"], 2000.0)),
        "userCooldownMs": js_json_number(num(file, &["bot", "userCooldownMs"], 15000.0)),
        "maxRequestsPerWindow": js_json_number(num(file, &["bot", "maxRequestsPerWindow"], 6.0)),
        "windowMs": js_json_number(num(file, &["bot", "windowMs"], 60000.0)),
        "shortTermMemorySize": js_json_number(num(file, &["bot", "shortTermMemorySize"], 20.0)),
        "longTermMemoryInterval": js_json_number(num(file, &["bot", "longTermMemoryInterval"], 50.0)),
        "systemPromptFile": str_chain(
            env.system_prompt_file.as_deref(),
            path(file, &["bot", "systemPromptFile"]),
            "friendly",
        ),
        "autonomy": autonomy,
    });

    json!({ "twitch": twitch, "llm": llm, "bot": bot })
}

/// Written once on first run so the config file exists and is editable.
const DEFAULT_CONFIG: &str = r#"{
  "llm": {
    "baseUrl": "http://127.0.0.1:8080",
    "apiKey": "dummy",
    "model": "gemma",
    "temperature": 0.7,
    "maxTokens": 5000,
    "timeout": 30000
  },
  "bot": {
    "commandPrefix": "!bot",
    "maxResponseLength": 500,
    "rateLimitMs": 2000,
    "userCooldownMs": 15000,
    "maxRequestsPerWindow": 6,
    "windowMs": 60000,
    "shortTermMemorySize": 20,
    "longTermMemoryInterval": 10,
    "systemPromptFile": "friendly",
    "autonomy": { "enabled": false, "intervalMs": 120000, "cooldownMs": 300000 }
  }
}
"#;

fn ensure_default_config() {
    let path = paths::config_path();
    if path.exists() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, DEFAULT_CONFIG);
}

/// Read + parse `config.json`, or `{}` on any error (matching the original, which
/// logs `[ERROR] Failed to load config.json: ...` and falls back to defaults).
fn load_config_file() -> Value {
    ensure_default_config();
    let path = paths::config_path();
    match std::fs::read_to_string(&path) {
        Ok(content) => match serde_json::from_str::<Value>(&content) {
            Ok(v) => v,
            Err(error) => {
                eprintln!("[ERROR] Failed to load config.json: {error}");
                json!({})
            }
        },
        Err(error) => {
            eprintln!("[ERROR] Failed to load config.json: {error}");
            json!({})
        }
    }
}

/// Port of `loadConfig` (`src/config.ts:58`).
pub fn load_config() -> Config {
    let file = load_config_file();
    let env = EnvOverrides::from_env();
    let merged = merge(&file, &env);
    // `merge` always produces a complete, valid Config shape, so this cannot fail;
    // fall back to built-in defaults defensively anyway.
    serde_json::from_value(merged).unwrap_or_default()
}

/// Port of `getTwitchClientId` (`src/config.ts:95`), now sourced from the
/// shared twitch-auth env (process env first, then
/// `~/.local/state/argus/.env`). No per-bot hardcoded default anymore.
pub fn get_twitch_client_id() -> Result<String, String> {
    twitch_auth::store::client_id().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_empty_file_uses_defaults() {
        let cfg = merge(&json!({}), &EnvOverrides::default());
        assert_eq!(cfg["twitch"]["channelUserId"], "");
        assert_eq!(cfg["llm"]["baseUrl"], "http://0.0.0.0:8099/v1");
        assert_eq!(cfg["llm"]["maxTokens"], 500);
        assert_eq!(cfg["bot"]["autonomy"]["enabled"], false);
    }

    #[test]
    fn json_null_falls_through_but_zero_does_not() {
        let file = json!({ "llm": { "maxTokens": 0, "temperature": null } });
        let cfg = merge(&file, &EnvOverrides::default());
        assert_eq!(cfg["llm"]["maxTokens"], 0, "0 is not nullish");
        assert_eq!(cfg["llm"]["temperature"], 0.7, "null is nullish");
    }

    #[test]
    fn env_overrides_file() {
        let file = json!({ "llm": { "baseUrl": "http://file" } });
        let env = EnvOverrides {
            llm_base_url: Some("http://env".into()),
            ..Default::default()
        };
        let cfg = merge(&file, &env);
        assert_eq!(cfg["llm"]["baseUrl"], "http://env");
    }

    #[test]
    fn load_config_returns_valid_shape() {
        let cfg = load_config();
        // Whatever the environment, the shape is complete.
        let _ = (
            cfg.twitch.channel_user_id,
            cfg.llm.base_url,
            cfg.bot.command_prefix,
            cfg.bot.autonomy.enabled,
        );
    }
}
