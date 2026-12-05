//! System-prompt loading.
//!
//! Port of `src/prompts/loader.ts`. Loads `<prompts_dir>/<name>.txt`, falling
//! back to `friendly` when the file is missing or empty. The merge/format logic
//! is identical to the proven `prompts-rs` unit crate (458/458 cases); the only
//! difference is that the prompts directory comes from [`crate::paths`]
//! (ADR-011) instead of `CARGO_MANIFEST_DIR`.

use std::path::Path;

use crate::js::{js_number_string, js_trim};
use crate::paths;

/// The prompts directory (ADR-011): `<base_dir>/prompts`.
fn prompts_dir() -> std::path::PathBuf {
    paths::prompts_dir()
}

fn load_from(name: &str, dir: &Path) -> Result<String, String> {
    let path = dir.join(format!("{name}.txt"));

    if !path.exists() {
        eprintln!(
            "[WARN] System prompt file not found: {}, falling back to 'friendly'",
            path.display()
        );
        if name == "friendly" {
            // The original recurses here forever (stack overflow, catch, recurse...);
            // the app ships friendly.txt, so this state is unreachable in practice.
            return Err(format!("system prompt file not found: {}", path.display()));
        }
        return load_from("friendly", dir);
    }

    match std::fs::read_to_string(&path) {
        Ok(content) => {
            let trimmed = js_trim(&content);
            if trimmed.is_empty() {
                eprintln!(
                    "[WARN] System prompt file is empty: {}, falling back to 'friendly'",
                    path.display()
                );
                if name == "friendly" {
                    return Err(format!("system prompt file is empty: {}", path.display()));
                }
                return load_from("friendly", dir);
            }
            Ok(trimmed.to_string())
        }
        Err(error) => {
            eprintln!("[ERROR] Failed to load system prompt: {error}");
            if name == "friendly" {
                return Err(format!("failed to load system prompt: {error}"));
            }
            load_from("friendly", dir)
        }
    }
}

/// Port of `loadSystemPrompt` (`src/prompts/loader.ts:6`).
pub fn load_system_prompt(prompt_name: &str) -> Result<String, String> {
    load_from(prompt_name, &prompts_dir())
}

/// Port of `buildFullSystemPrompt` (`src/prompts/loader.ts:28`).
pub fn build_full_system_prompt(
    personality_prompt: &str,
    long_term_memory: &str,
    max_response_length: f64,
) -> String {
    let mut parts: Vec<String> = vec![personality_prompt.to_string()];

    let memory = js_trim(long_term_memory);
    if !memory.is_empty() {
        parts.push(String::new());
        parts.push("=== LONG-TERM MEMORY ===".into());
        parts.push(memory.to_string());
        parts.push("=== END LONG-TERM MEMORY ===".into());
    }

    parts.push(String::new());
    parts.push("=== CHAT CONTEXT RULES ===".into());
    parts.push("You are Lexis, responding live in a Twitch chat with many different users.".into());
    parts.push(
        "In the conversation history, each message is prefixed like \"username: message\".".into(),
    );
    parts.push(
        "This prefix is metadata showing who sent the message — it is NOT part of what".into(),
    );
    parts.push(
        "they said, and you must never write your own replies with a \"Lexis:\" prefix.".into(),
    );
    parts.push(
        "Different messages may come from different users; do not assume they are the".into(),
    );
    parts.push(
        "same person, and never speak as if you were one of the chat users. Never write".into(),
    );
    parts.push("messages on their behalf or imitate their voice.".into());
    parts.push(String::new());
    parts.push("Always start your reply by addressing the current user as @username (using".into());
    parts.push("their exact username, no \"the user\" or other placeholder).".into());
    parts.push("Always reply in the same language the user is writing in (if they write in".into());
    parts.push("Italian, reply in Italian; if they write in English, reply in English).".into());
    parts.push(format!(
        "Keep your response under {} characters.",
        js_number_string(max_response_length)
    ));
    parts.push("Do not use markdown formatting in your response.".into());
    parts.push("=== END CHAT CONTEXT RULES ===".into());

    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_number_strings() {
        assert_eq!(js_number_string(f64::NAN), "NaN");
        assert_eq!(js_number_string(f64::INFINITY), "Infinity");
        assert_eq!(js_number_string(-0.0), "0");
        assert_eq!(js_number_string(1e21), "1e+21");
        assert_eq!(js_number_string(1e-7), "1e-7");
    }

    #[test]
    fn empty_memory_is_omitted() {
        let out = build_full_system_prompt("P", "   ", 500.0);
        assert!(!out.contains("LONG-TERM MEMORY"));
        assert!(out.starts_with("P\n\n=== CHAT CONTEXT RULES ==="));
    }

    #[test]
    fn memory_block_is_trimmed() {
        let out = build_full_system_prompt("P", "  fact  ", 500.0);
        assert!(out.contains("\n=== LONG-TERM MEMORY ===\nfact\n=== END LONG-TERM MEMORY ===\n"));
    }
}
