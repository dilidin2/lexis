//! Console logger with ANSI-colored, tagged log lines.
//!
//! Port of `src/logger.ts`. Reproduces the exact log-line templates (ANSI codes,
//! tags, structure) so the Rust bot's console output matches the TS bot's. The
//! timestamp is local `HH:MM:SS`: the original uses
//! `toLocaleTimeString('it-IT', {hour,minute,second: '2-digit'})`, which renders
//! 24-hour `HH:MM:SS`.
//!
//! `console.log` maps to stdout (`println!`); `console.warn`/`console.error` map
//! to stderr (`eprintln!`), matching the original's stream choice per method.

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const BLACK: &str = "\x1b[30m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const BLUE: &str = "\x1b[34m";
const MAGENTA: &str = "\x1b[35m";
const CYAN: &str = "\x1b[36m";
const WHITE: &str = "\x1b[37m";
const BRIGHT_RED: &str = "\x1b[91m";
const BRIGHT_GREEN: &str = "\x1b[92m";
const BRIGHT_YELLOW: &str = "\x1b[93m";
const BRIGHT_CYAN: &str = "\x1b[96m";
const BG_RED: &str = "\x1b[41m";
const BG_GREEN: &str = "\x1b[42m";
const BG_YELLOW: &str = "\x1b[43m";
const BG_BLUE: &str = "\x1b[44m";
const BG_MAGENTA: &str = "\x1b[45m";
const BG_CYAN: &str = "\x1b[46m";

fn timestamp() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// JS `truncate(str, maxLen)`: cut in UTF-16 code units (JS `length`/`substring`
/// operate on units, not chars), appending `...` when truncated. Lone surrogates
/// render as U+FFFD, as a terminal would.
fn truncate(s: &str, max_len: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() <= max_len {
        return s.to_string();
    }
    String::from_utf16_lossy(&units[..max_len]) + "..."
}

/// JS `str.substring(0, n)` in UTF-16 units (used for the message-id preview).
fn prefix_units(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    String::from_utf16_lossy(&units[..units.len().min(n)])
}

/// JS `Number.toLocaleString()` (comma grouping, en-US style).
fn locale_string(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        let i = n as i64;
        let neg = i < 0;
        let digits = i.abs().to_string();
        let mut out = String::new();
        for (idx, c) in digits.chars().rev().enumerate() {
            if idx > 0 && idx % 3 == 0 {
                out.push(',');
            }
            out.push(c);
        }
        let out: String = out.chars().rev().collect();
        if neg {
            format!("-{out}")
        } else {
            out
        }
    } else {
        format!("{n}")
    }
}

fn box_top(text: &str, width: usize) -> String {
    let padding = 3;
    let available_width = width - padding * 2;
    // JS `text.padEnd(availableWidth).substring(0, availableWidth)` in UTF-16 units.
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut padded = units.clone();
    while padded.len() < available_width {
        padded.push(0x20);
    }
    if padded.len() > available_width {
        padded.truncate(available_width);
    }
    let padded_text = String::from_utf16_lossy(&padded);
    let trail = " ".repeat(available_width.saturating_sub(units.len()));
    format!(
        "╔{}╗\n║ {}{}{} {}║",
        "═".repeat(width - 2),
        BOLD,
        padded_text,
        RESET,
        trail
    )
}

fn box_bottom(width: usize) -> String {
    format!("╚{}╝", "═".repeat(width - 2))
}

fn bar(char: &str, value: f64, max: f64, width: usize, color: &str) -> String {
    let filled = ((value / max) * width as f64).round() as i64;
    let empty = width as i64 - filled;
    format!(
        "{}{}{}{}{}{}",
        color,
        char.repeat(filled.max(0) as usize),
        RESET,
        DIM,
        char.repeat(empty.max(0) as usize),
        RESET
    )
}

/// Stats about `MEMORY.md`, passed to [`Logger::memory_consolidation_end`].
#[derive(Debug, Clone, Copy)]
pub struct MemoryFileStats {
    pub size_kb: f64,
    pub line_count: f64,
    pub section_count: f64,
}

/// Port of the `Logger` class (`src/logger.ts:65`). The `prefix` field is stored
/// but never read (the original sets it in the constructor and never uses it).
/// Cloned into the components that log (the TS original shares one module-level
/// singleton; cloning the cheap struct is the Rust equivalent).
#[derive(Clone)]
pub struct Logger {
    #[allow(dead_code)]
    prefix: String,
}

impl Default for Logger {
    fn default() -> Self {
        Self::new()
    }
}

impl Logger {
    /// JS `new Logger()` (default prefix `'LEXIS'`).
    pub fn new() -> Self {
        Self {
            prefix: "LEXIS".to_string(),
        }
    }

    /// JS private `tag(label, bgColor, fgColor)`.
    fn tag(&self, label: &str, bg_color: &str, fg_color: &str) -> String {
        format!("{}{}{} {} {}", bg_color, fg_color, BOLD, label, RESET)
    }

    // ---- Standard log levels --------------------------------------------------

    pub fn info(&self, message: &str) {
        println!(
            "[{}{}{}] {} {}",
            DIM,
            timestamp(),
            RESET,
            self.tag("INFO", BG_BLUE, WHITE),
            message
        );
    }

    pub fn warn(&self, message: &str) {
        eprintln!(
            "[{}{}{}] {} {}{}{}",
            DIM,
            timestamp(),
            RESET,
            self.tag("WARN", BG_YELLOW, BLACK),
            YELLOW,
            message,
            RESET
        );
    }

    pub fn error(&self, message: &str) {
        eprintln!(
            "[{}{}{}] {} {}{}{}",
            DIM,
            timestamp(),
            RESET,
            self.tag("ERR", BG_RED, WHITE),
            RED,
            message,
            RESET
        );
    }

    pub fn success(&self, message: &str) {
        println!(
            "[{}{}{}] {} {}{}{}",
            DIM,
            timestamp(),
            RESET,
            self.tag("OK", BG_GREEN, WHITE),
            GREEN,
            message,
            RESET
        );
    }

    pub fn debug(&self, message: &str) {
        println!(
            "[{}{}{}] {}DEBUG {}{}",
            DIM,
            timestamp(),
            RESET,
            DIM,
            message,
            RESET
        );
    }

    // ---- Chat -----------------------------------------------------------------

    pub fn chat_message(&self, username: &str, message: &str, message_id: &str) {
        let user_tag = format!("{}{}@{}{}", CYAN, BOLD, username, RESET);
        let msg_preview = truncate(message, 80);
        let id_preview = prefix_units(message_id, 8);
        println!(
            "[{}{}{}] {} {}💬{} {} → {}\"{}\"{} {}[{}]{}",
            DIM,
            timestamp(),
            RESET,
            self.tag("CHAT", BG_MAGENTA, WHITE),
            BRIGHT_CYAN,
            RESET,
            user_tag,
            DIM,
            msg_preview,
            RESET,
            DIM,
            id_preview,
            RESET
        );
    }

    pub fn message_rejected(&self, username: &str, reason: &str, details: Option<&str>) {
        let user_tag = format!("{}{}@{}{}", CYAN, BOLD, username, RESET);
        let details_part = match details {
            Some(d) => format!(" {}{}{}", DIM, d, RESET),
            None => String::new(),
        };
        println!(
            "[{}{}{}] {} {}✗{} {} {}{}{}{}",
            DIM,
            timestamp(),
            RESET,
            self.tag("REJECT", BG_RED, WHITE),
            BRIGHT_RED,
            RESET,
            user_tag,
            RED,
            reason,
            RESET,
            details_part
        );
    }

    /// `tokens` is `None` in the app (the TS call site never passes it); `Some(0)`
    /// also yields no info, matching JS truthiness (`tokens ? ... : ''`).
    pub fn llm_response(&self, username: &str, response: &str, tokens: Option<f64>) {
        let user_tag = format!("{}{}→ @{}{}", CYAN, BOLD, username, RESET);
        let resp_preview = truncate(response, 80);
        let token_info = match tokens {
            Some(t) if t != 0.0 => format!(" {}({} tokens){}", DIM, locale_string(t), RESET),
            _ => String::new(),
        };
        println!(
            "[{}{}{}] {} {}✓{} {} {}\"{}\"{}{}",
            DIM,
            timestamp(),
            RESET,
            self.tag("LLM", BG_CYAN, WHITE),
            BRIGHT_GREEN,
            RESET,
            user_tag,
            DIM,
            resp_preview,
            RESET,
            token_info
        );
    }

    // ---- Memory consolidation -------------------------------------------------

    pub fn memory_consolidation_start(&self, entries_count: f64, counter: f64, interval: f64) {
        println!("\n{}", box_top("MEMORY CONSOLIDATION", 60));
        println!("║ {}Started at {}{}", DIM, timestamp(), RESET);
        println!(
            "║ {}Short-term entries:{} {}{}{}",
            CYAN, RESET, BOLD, entries_count, RESET
        );
        println!(
            "║ {}Consolidation counter:{} {}{}/{}{} {}",
            MAGENTA,
            RESET,
            BOLD,
            counter,
            interval,
            RESET,
            bar("█", counter, interval, 15, BRIGHT_YELLOW)
        );
        println!("{}\n", box_bottom(60));
    }

    pub fn memory_consolidation_end(
        &self,
        saved: bool,
        entries_saved: f64,
        duration_ms: f64,
        file_stats: Option<MemoryFileStats>,
    ) {
        let verb = if saved { BRIGHT_GREEN } else { DIM };
        let icon = if saved { "💾" } else { "📭" };
        let action = if saved {
            "Entries saved"
        } else {
            "Nothing to save"
        };

        println!("\n{}", box_top("MEMORY CONSOLIDATION COMPLETE", 60));
        println!("║ {}Completed at {}{}", DIM, timestamp(), RESET);
        let saved_suffix = if saved {
            format!(": {}{}{} new entries", BOLD, entries_saved, RESET)
        } else {
            String::new()
        };
        println!("║ {}{} {}{}{}", verb, icon, action, RESET, saved_suffix);
        println!(
            "║ {}Duration:{} {}{:.1}s{}",
            DIM,
            RESET,
            BOLD,
            duration_ms / 1000.0,
            RESET
        );
        if let Some(fs) = file_stats {
            println!("║ {}MEMORY.md stats:{}", DIM, RESET);
            println!(
                "║   {}Size:{} {:.1} KB | {}Lines:{} {} | {}Sections:{} {}",
                BLUE, RESET, fs.size_kb, BLUE, RESET, fs.line_count, BLUE, RESET, fs.section_count
            );
        }
        println!("{}\n", box_bottom(60));
    }

    pub fn memory_file_loaded(&self, size_kb: f64, line_count: f64) {
        println!(
            "[{}{}{}] {} {}MEMORY.md loaded: {:.1} KB, {} lines{}",
            DIM,
            timestamp(),
            RESET,
            self.tag("MEM", BG_GREEN, WHITE),
            DIM,
            size_kb,
            line_count,
            RESET
        );
    }

    // ---- Warnings -------------------------------------------------------------

    pub fn context_warning(&self, current_tokens: f64, max_tokens: f64, percentage: f64) {
        let color = if percentage > 90.0 {
            BRIGHT_RED
        } else if percentage > 75.0 {
            BRIGHT_YELLOW
        } else {
            YELLOW
        };
        println!(
            "[{}{}{}] {} {}⚠ Context: {}/{} tokens ({:.0}%) {}{}",
            DIM,
            timestamp(),
            RESET,
            self.tag("CTX", BG_YELLOW, BLACK),
            color,
            locale_string(current_tokens),
            locale_string(max_tokens),
            percentage,
            bar("░", percentage, 100.0, 20, color),
            RESET
        );
    }

    pub fn response_truncated(&self, original_length: f64, truncated_length: f64, reason: &str) {
        println!(
            "[{}{}{}] {} {}✂ Response truncated: {} → {} chars ({}){}",
            DIM,
            timestamp(),
            RESET,
            self.tag("TRUNC", BG_YELLOW, BLACK),
            YELLOW,
            original_length,
            truncated_length,
            reason,
            RESET
        );
    }

    pub fn rate_limited(&self, username: &str, used: f64, max: f64, window_ms: f64) {
        let user_tag = format!("{}{}@{}{}", CYAN, BOLD, username, RESET);
        // JS `(windowMs / 1000).toFixed(0)`.
        let window_sec = format!("{:.0}", window_ms / 1000.0);
        println!(
            "[{}{}{}] {} {}🚦{} {} {}global LLM limit reached{} {}({}/{} requests in {}s, dropped){}",
            DIM,
            timestamp(),
            RESET,
            self.tag("RATE", BG_RED, WHITE),
            BRIGHT_RED,
            RESET,
            user_tag,
            RED,
            RESET,
            DIM,
            used,
            max,
            window_sec,
            RESET
        );
    }

    pub fn cooldown_hit(&self, username: &str, remaining_ms: f64) {
        println!(
            "[{}{}{}] {} {}⏱ @{} on cooldown ({:.1}s remaining){}",
            DIM,
            timestamp(),
            RESET,
            self.tag("COOL", BG_YELLOW, BLACK),
            YELLOW,
            username,
            remaining_ms / 1000.0,
            RESET
        );
    }

    pub fn separator(&self, char: &str, width: usize) {
        println!(
            "[{}{}{}] {}{}{}",
            DIM,
            timestamp(),
            RESET,
            DIM,
            char.repeat(width),
            RESET
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_cuts_in_utf16_units() {
        // "日本語のテキスト" is 8 UTF-16 units; cutting at 5 keeps the first 5.
        assert_eq!(truncate("日本語のテキスト", 8), "日本語のテキスト");
        assert_eq!(truncate("日本語のテキスト", 5), "日本語のテ...");
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 5), "hello...");
    }

    #[test]
    fn locale_string_groups_thousands() {
        assert_eq!(locale_string(1500.0), "1,500");
        assert_eq!(locale_string(1234567.0), "1,234,567");
        assert_eq!(locale_string(0.0), "0");
    }

    #[test]
    fn bar_fills_proportionally() {
        // value=max → the colored (filled) part is the full width.
        let b = bar("█", 100.0, 100.0, 20, GREEN);
        assert!(b.contains(&format!("{GREEN}{}{RESET}", "█".repeat(20))));
        // value=0 → the colored (filled) part is empty; the char only appears
        // in the DIM "empty" part (the original reuses the same char, dimmed).
        let b0 = bar("█", 0.0, 100.0, 20, GREEN);
        assert!(!b0.contains(&format!("{GREEN}█{RESET}")));
    }
}
