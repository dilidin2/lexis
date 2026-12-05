//! LLM-response sanitization for Twitch chat.
//!
//! Port of `src/utils/response.ts` (`cleanResponse`). Strips markdown, collapses
//! newlines, and truncates to a max length (avoiding mid-word cuts). The logic is
//! identical to the proven `utils-rs` unit crate (237/237 cases).
//!
//! The result is returned as JS code units (`Vec<u16>`): `substring` can cut
//! between the two halves of a surrogate pair, and JS keeps the lone surrogate,
//! which a Rust `String` cannot hold. The app converts to a `String` (lossily)
//! before sending to Twitch.

use std::sync::LazyLock;

use regex::Regex;

use crate::js::{js_trim, js_trim_units};

/// JS `lastIndexOf` over UTF-16 code units.
fn last_index_of(haystack: &[u16], needle: &[u16]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (needle.len()..=haystack.len()).rev().find(|&end| {
        let start = end - needle.len();
        &haystack[start..end] == needle
    })
}

// The markdown passes of `cleanResponse` (`src/utils/response.ts:9-16`), in order.
// `#{1,6}\s` spells out JS's whitespace set: Rust's `\s` is Unicode White_Space,
// which has U+0085 but not U+FEFF.
static RE_BOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*(.*?)\*\*").unwrap());
static RE_ITALIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*(.*?)\*").unwrap());
static RE_CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`(.*?)`").unwrap());
static RE_STRIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~~(.*?)~~").unwrap());
static RE_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"#{1,6}[\t\n\u{0b}\u{0c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]",
    )
    .unwrap()
});
static RE_NEWLINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n+").unwrap());

/// The markdown + trim passes of `cleanResponse`, without truncation.
fn markdown_passes(raw: &str) -> String {
    let mut response = RE_BOLD.replace_all(raw, "$1").into_owned();
    response = RE_ITALIC.replace_all(&response, "$1").into_owned();
    response = RE_CODE.replace_all(&response, "$1").into_owned();
    response = RE_STRIKE.replace_all(&response, "").into_owned();
    response = RE_HEADING.replace_all(&response, "").into_owned();
    response = RE_NEWLINES.replace_all(&response, " ").into_owned();
    js_trim(&response).to_string()
}

/// Port of `cleanResponse` (`src/utils/response.ts:7`).
///
/// Returns JS code units (UTF-16). The original also calls
/// `logger.responseTruncated` when it truncates; that log line is emitted by
/// the app layer (see `clean_response_report`).
pub fn clean_response(raw: &str, max_length: f64) -> Vec<u16> {
    clean_response_report(raw, max_length).0
}

/// Like `clean_response`, but also reports the truncation the TS original
/// logs via
/// `logger.responseTruncated(originalLength, response.length, ...)`:
/// `Some((original_length, final_length))` in UTF-16 units when truncation
/// happened, `None` otherwise.
pub fn clean_response_report(raw: &str, max_length: f64) -> (Vec<u16>, Option<(f64, f64)>) {
    let response = markdown_passes(raw);

    // JS `response.length` counts UTF-16 code units; `substring` cuts in units too.
    let units: Vec<u16> = response.encode_utf16().collect();
    if (units.len() as f64) > max_length {
        let original_length = units.len() as f64;
        // JS `ToIntegerOrInfinity(maxLength)`: truncate toward zero, then clamp.
        let cut = max_length.trunc().clamp(0.0, units.len() as f64) as usize;
        let t_units: Vec<u16> = units[..cut].to_vec();
        let last_space: i64 = last_index_of(&t_units, &[0x20]).map_or(-1, |i| i as i64);
        // JS compares the raw (non-integerized) maxLength here.
        let final_units: Vec<u16> = if last_space as f64 > max_length * 0.7 {
            t_units[..last_space.max(0) as usize].to_vec()
        } else {
            t_units
        };
        let mut out = js_trim_units(&final_units);
        out.extend_from_slice(&[0x2E, 0x2E, 0x2E]); // "..."
        let final_length = out.len() as f64;
        (out, Some((original_length, final_length)))
    } else {
        (units, None)
    }
}

/// Convenience for the app: `clean_response` rendered as a `String` (lone
/// surrogates become U+FFFD, as a terminal/Twitch would show them).
pub fn clean_response_str(raw: &str, max_length: f64) -> String {
    String::from_utf16_lossy(&clean_response(raw, max_length))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(units: &[u16]) -> String {
        String::from_utf16_lossy(units)
    }

    #[test]
    fn markdown_passes_in_order() {
        // Pass 1 (`**…**`) leaves no pair; pass 2 (`*…*`) eats the first two stars.
        assert_eq!(
            s(&clean_response("./x/**/*.json", f64::INFINITY)),
            "./x//*.json"
        );
        assert_eq!(s(&clean_response("./x/**/*.json", 10.0)), "./x//*.jso...");
    }

    #[test]
    fn truncation_in_utf16_units() {
        assert_eq!(s(&clean_response("日本語のテキスト", 3.0)), "日本語...");
        assert_eq!(s(&clean_response("İstanbul", 3.0)), "İst...");
    }

    #[test]
    fn cut_between_surrogate_pair_keeps_lone_surrogate() {
        // "👍🏽 thumbs" units: [d83d dc4d d83c dffd 20 ...]; substring(0,3) keeps
        // the lone high surrogate d83c — JS does, and so must the port.
        let out = clean_response("👍🏽 thumbs", 3.0);
        assert_eq!(out[..3], [0xD83D, 0xDC4D, 0xD83C]);
        assert_eq!(&out[3..], &[0x2E, 0x2E, 0x2E]);
    }

    #[test]
    fn non_finite_max_length_never_truncates() {
        assert_eq!(
            s(&clean_response("ünïcödéline1\nline2", f64::INFINITY)),
            "ünïcödéline1 line2"
        );
        assert_eq!(s(&clean_response("abcİstanbul", f64::NAN)), "abcİstanbul");
    }

    #[test]
    fn fractional_and_negative_max_length() {
        assert_eq!(s(&clean_response("ns:key.path", 0.5)), "...");
        assert_eq!(s(&clean_response("trailing.", -1.0)), "...");
    }
}
