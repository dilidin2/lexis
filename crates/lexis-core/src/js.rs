//! ECMAScript semantics shared by the ports.
//!
//! JS `number`/`string` behavior differs from Rust in specific ways. These
//! helpers reproduce the JS behavior exactly (verified against Node).

use serde_json::{Number, Value};

/// ECMAScript WhiteSpace + LineTerminator (the set `String.prototype.trim`
/// uses). Differs from `char::is_whitespace`: JS includes U+FEFF but not
/// U+0085 (NEL).
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// The same set as UTF-16 code units (all JS whitespace is in the BMP).
pub fn is_js_space_unit(u: u16) -> bool {
    matches!(
        u,
        0x09 | 0x0A | 0x0B | 0x0C | 0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000
            ..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF
    )
}

/// JS `String.prototype.trim` over the JS whitespace set.
pub fn js_trim(s: &str) -> &str {
    let mut start = 0;
    for (i, c) in s.char_indices() {
        if is_js_space(c) {
            start = i + c.len_utf8();
        } else {
            break;
        }
    }
    let mut end = s.len();
    for (i, c) in s.char_indices().rev() {
        if is_js_space(c) {
            end = i;
        } else {
            break;
        }
    }
    // All-whitespace input: start runs past end (JS trim returns "").
    if start > end {
        return "";
    }
    &s[start..end]
}

/// JS `trim` on raw code units (used after a UTF-16 cut, where the string may
/// hold lone surrogates a Rust `String` cannot).
pub fn js_trim_units(units: &[u16]) -> Vec<u16> {
    let mut start = 0;
    while start < units.len() && is_js_space_unit(units[start]) {
        start += 1;
    }
    let mut end = units.len();
    while end > start && is_js_space_unit(units[end - 1]) {
        end -= 1;
    }
    units[start..end].to_vec()
}

/// JS `String(n)` (ECMAScript `Number::toString`): shortest round-trip digits,
/// exponential form when `x >= 1e21` or `x < 1e-6`.
pub fn js_number_string(x: f64) -> String {
    if x.is_nan() {
        "NaN".into()
    } else if x.is_infinite() {
        if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else if x == 0.0 {
        // JS: String(-0) === "0".
        "0".into()
    } else if x < 0.0 {
        format!("-{}", js_number_string(-x))
    } else if x >= 1e21 || x < 1e-6 {
        let s = format!("{x:e}");
        // INFALLIBLE: Rust's LowerExp always renders as "<digits>e<decimal>".
        let (mantissa, exp) = s.split_once('e').expect("LowerExp mantissa");
        let exp_i: i32 = exp.parse().expect("LowerExp exponent");
        // JS writes the exponent as sign + decimal digits, no zero padding.
        format!("{mantissa}e{exp_i:+}")
    } else {
        format!("{x}")
    }
}

/// JS `Number(string)` (ECMAScript `StringToNumber`).
pub fn js_string_to_number(s: &str) -> f64 {
    let t = js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    let bytes = t.as_bytes();
    let (sign, rest) = match bytes[0] {
        b'-' => (-1.0, &t[1..]),
        b'+' => (1.0, &t[1..]),
        _ => (1.0, t),
    };
    if rest == "Infinity" {
        return sign * f64::INFINITY;
    }
    // Hexadecimal: "0x"/"0X" followed by a HexIntegerLiteral only (Node:
    // Number("0x1.8") and Number("0x1.8p2") are both NaN).
    let rest_bytes = rest.as_bytes();
    if rest.len() >= 2 && rest_bytes[0] == b'0' && (rest_bytes[1] == b'x' || rest_bytes[1] == b'X')
    {
        let hex = &rest[2..];
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return f64::NAN;
        }
        let mut value: f64 = 0.0;
        for c in hex.chars() {
            value = value * 16.0 + c.to_digit(16).unwrap() as f64;
        }
        return sign * value;
    }
    parse_decimal_literal(rest)
        .map(|v| sign * v)
        .unwrap_or(f64::NAN)
}

/// Parse a decimal literal (sign already stripped): digits with an optional
/// fractional part and an optional `e`/`E` exponent.
fn parse_decimal_literal(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut int_digits = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        int_digits += 1;
    }
    let mut frac_digits = 0usize;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            frac_digits += 1;
        }
    }
    if int_digits == 0 && frac_digits == 0 {
        return None;
    }
    let mut exp = 0i32;
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        let mut sign = 1i32;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            if bytes[i] == b'-' {
                sign = -1;
            }
            i += 1;
        }
        let mut exp_digits = String::new();
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            exp_digits.push(bytes[i] as char);
            i += 1;
        }
        if exp_digits.is_empty() {
            return None;
        }
        exp = sign * exp_digits.parse::<i32>().ok()?;
    }
    if i != bytes.len() {
        return None;
    }
    // Assemble the digit sequence and apply the fractional shift.
    let mut digits = String::with_capacity(int_digits + frac_digits);
    for &byte in &bytes[..int_digits] {
        digits.push(byte as char);
    }
    let mut k = int_digits + 1; // skip the '.' when present
    if bytes.get(int_digits) == Some(&b'.') {
        for _ in 0..frac_digits {
            digits.push(bytes[k] as char);
            k += 1;
        }
    }
    let mantissa: f64 = digits.parse().ok()?;
    Some(mantissa * 10f64.powi(exp - frac_digits as i32))
}

/// JS `JSON.stringify` number rendering: whole values have no fractional part
/// (`JSON.stringify(1.0) === "1"`). Non-finite values never occur in the
/// serialized state (ids, counters, timestamps); they fall back to `0`.
pub fn js_json_number(x: f64) -> Number {
    if x.is_finite() && x.fract() == 0.0 && x.abs() <= 9_007_199_254_740_991.0 {
        Number::from(x as i64)
    } else {
        Number::from_f64(x).unwrap_or_else(|| Number::from(0))
    }
}

/// JS `Number(value)` for a JSON value (the cases that occur in tool-call
/// arguments).
pub fn js_value_to_number(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => js_string_to_number(s),
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        // JS: Number(null) === 0. (Number(undefined) === NaN, but `??`
        // replaces undefined/null before Number() is called at the call sites.)
        Value::Null => 0.0,
        // JS: Number([]) === 0, Number([x]) === Number(x), Number([a,b]) === NaN.
        Value::Array(arr) => match arr.len() {
            0 => 0.0,
            1 => js_value_to_number(&arr[0]),
            _ => f64::NAN,
        },
        // JS: Number({}) === NaN.
        Value::Object(_) => f64::NAN,
    }
}

/// JS `String(value)` for a JSON value (the cases that occur in tool-call
/// arguments).
pub fn js_value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => js_number_string(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => b.to_string(),
        // JS: String(null) === "null".
        Value::Null => "null".into(),
        // JS: String([a, b]) === "a,b"; String([x]) === String(x).
        Value::Array(arr) => arr
            .iter()
            .map(js_value_to_string)
            .collect::<Vec<_>>()
            .join(","),
        // JS: String({}) === "[object Object]".
        Value::Object(_) => "[object Object]".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn number_string_round_trips() {
        assert_eq!(js_number_string(f64::NAN), "NaN");
        assert_eq!(js_number_string(f64::INFINITY), "Infinity");
        assert_eq!(js_number_string(-0.0), "0");
        assert_eq!(js_number_string(1e21), "1e+21");
        assert_eq!(js_number_string(1e-7), "1e-7");
        assert_eq!(js_number_string(400.0), "400");
        assert_eq!(js_number_string(0.7), "0.7");
    }

    #[test]
    fn string_to_number_matches_js() {
        // Ground truth: Node `Number(...)` on the same inputs.
        assert_eq!(js_string_to_number(""), 0.0);
        assert_eq!(js_string_to_number("   "), 0.0);
        assert_eq!(js_string_to_number("5"), 5.0);
        assert_eq!(js_string_to_number("-5.5"), -5.5);
        assert_eq!(js_string_to_number(".5"), 0.5);
        assert_eq!(js_string_to_number("5."), 5.0);
        assert_eq!(js_string_to_number("5e3"), 5000.0);
        assert_eq!(js_string_to_number("5.e3"), 5000.0);
        assert_eq!(js_string_to_number("1e-7"), 1e-7);
        assert_eq!(js_string_to_number("Infinity"), f64::INFINITY);
        assert_eq!(js_string_to_number("-Infinity"), f64::NEG_INFINITY);
        assert_eq!(js_string_to_number("+Infinity"), f64::INFINITY);
        assert!(js_string_to_number("abc").is_nan());
        // Node ground truth: hex is integer-only in Number().
        assert!(js_string_to_number("0x").is_nan());
        assert_eq!(js_string_to_number("0x1A"), 26.0);
        assert!(js_string_to_number("0x1.8p2").is_nan());
        assert!(js_string_to_number("0x1.8").is_nan());
        assert!(js_string_to_number("0xG").is_nan());
        assert!(js_string_to_number("1.2.3").is_nan());
        assert!(js_string_to_number("e5").is_nan());
        assert_eq!(js_string_to_number("007"), 7.0);
    }

    #[test]
    fn value_to_number_matches_js() {
        assert_eq!(js_value_to_number(&json!(3)), 3.0);
        assert_eq!(js_value_to_number(&json!("4")), 4.0);
        assert_eq!(js_value_to_number(&json!(true)), 1.0);
        assert_eq!(js_value_to_number(&json!(null)), 0.0);
        assert_eq!(js_value_to_number(&json!([])), 0.0);
        assert_eq!(js_value_to_number(&json!([7])), 7.0);
        assert!(js_value_to_number(&json!([1, 2])).is_nan());
        assert!(js_value_to_number(&json!({})).is_nan());
    }

    #[test]
    fn value_to_string_matches_js() {
        assert_eq!(js_value_to_string(&json!("x")), "x");
        assert_eq!(js_value_to_string(&json!(5)), "5");
        assert_eq!(js_value_to_string(&json!(true)), "true");
        assert_eq!(js_value_to_string(&json!(null)), "null");
        assert_eq!(js_value_to_string(&json!([1, 2])), "1,2");
        assert_eq!(js_value_to_string(&json!({})), "[object Object]");
    }
}
