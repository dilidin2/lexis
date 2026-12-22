//! State-file locations.
//!
//! All state files (`config.json`, token files, memory files, `prompts/`) live in
//! one base directory: `$LEXIS_HOME` if set and non-empty, else
//! `~/.config/lexis/` (the XDG config dir for this app). This keeps the bot
//! self-contained (no hardcoded path to the old TS repo) while still letting
//! `$LEXIS_HOME` point at an existing on-disk state when needed (ADR-011).

use std::path::PathBuf;

/// The base directory for all state files.
///
/// Resolution order:
/// 1. `$LEXIS_HOME`, if set and non-empty (escape hatch, ADR-011).
/// 2. `~/.config/lexis/` (the XDG config dir for this app), the default.
///
/// The directory is created if missing, so token/memory saves never fail
/// on a fresh install.
pub fn base_dir() -> PathBuf {
    let dir = match std::env::var("LEXIS_HOME") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(home).join(".config").join("lexis")
        }
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn config_path() -> PathBuf {
    base_dir().join("config.json")
}

/// `<base>/<account>_tokens.json`, where `account` is `broadcaster` or `bot`.
pub fn token_path(account: &str) -> PathBuf {
    base_dir().join(format!("{account}_tokens.json"))
}

pub fn prompts_dir() -> PathBuf {
    base_dir().join("prompts")
}

pub fn facts_path() -> PathBuf {
    base_dir().join("facts.json")
}

pub fn short_term_memory_path() -> PathBuf {
    base_dir().join("short_term_memory.json")
}

pub fn memory_md_path() -> PathBuf {
    base_dir().join("MEMORY.md")
}

/// The EventSub subscription ids this process owns. Persisted so a crash
/// cannot leave one of Twitch's 3 slots per type+condition occupied.
pub fn own_subscriptions_path() -> PathBuf {
    base_dir().join("eventsub_own.json")
}
