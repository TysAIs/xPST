//! Python's `repr()` for a JSON value.
//!
//! One error sentence quotes the provider's payload verbatim —
//! `RUMBLE_UPLOAD_UNVERIFIED: response had no video id ({payload!r})` — and the
//! shipped engine's `repr()` is part of that text. A `serde_json` rendering
//! (`{"id":null}`) is a different sentence from Python's (`{'id': None}`), so
//! the payload is rendered the way Python renders it: single-quoted strings
//! (double-quoted when the string holds a single quote and no double quote),
//! `None`/`True`/`False`, `, ` between items, and non-printable characters
//! escaped as `\xNN`/`\uNNNN`/`\UNNNNNNNN`.
//!
//! The printability test is Python's `str.isprintable()`: a character is
//! printable unless it is a control character, a whitespace character other
//! than the space, or a format character. Unassigned and private-use code
//! points are treated as printable here (Python escapes them); a provider
//! payload carrying one is not a shape this crate has seen, and the
//! approximation is recorded rather than hidden.

use serde_json::Value;

/// `repr(value)` for a JSON value.
#[must_use]
pub fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer.to_string()
            } else if let Some(integer) = number.as_u64() {
                integer.to_string()
            } else {
                xpst_config::float::json(number.as_f64().unwrap_or_default())
            }
        }
        Value::String(text) => repr_str(text),
        Value::Array(items) => {
            let rendered: Vec<String> = items.iter().map(repr).collect();
            format!("[{}]", rendered.join(", "))
        }
        Value::Object(map) => {
            let rendered: Vec<String> = map
                .iter()
                .map(|(key, item)| format!("{}: {}", repr_str(key), repr(item)))
                .collect();
            format!("{{{}}}", rendered.join(", "))
        }
    }
}

/// `str(value)` for a JSON value: a string is itself, anything else is its
/// `repr()`.
#[must_use]
pub fn str_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => repr(other),
    }
}

/// `repr(text)` for a string.
#[must_use]
pub fn repr_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if is_printable(c) => out.push(c),
            c => {
                let code = c as u32;
                if code < 0x100 {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code < 0x1_0000 {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

/// Python's `str.isprintable()` for one character.
fn is_printable(character: char) -> bool {
    if character == ' ' {
        return true;
    }
    if character.is_control() || character.is_whitespace() {
        return false;
    }
    !is_format_char(character)
}

/// Unicode general category `Cf` (format characters), which Python escapes.
///
/// The ranges that occur in real text: soft hyphen, the bidi controls, the
/// zero-width characters, the word joiner family and the BOM.
fn is_format_char(character: char) -> bool {
    let code = character as u32;
    matches!(
        code,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scalars_render_the_way_python_prints_them() {
        assert_eq!(repr(&Value::Null), "None");
        assert_eq!(repr(&json!(true)), "True");
        assert_eq!(repr(&json!(false)), "False");
        assert_eq!(repr(&json!(123)), "123");
        assert_eq!(repr(&json!(1.5)), "1.5");
        assert_eq!(repr(&json!(1.0)), "1.0");
        assert_eq!(repr(&json!(1e16)), "1e+16");
        assert_eq!(repr(&json!(-0.0)), "-0.0");
    }

    #[test]
    fn strings_pick_their_quote_and_escape_like_python() {
        assert_eq!(repr_str("plain"), "'plain'");
        assert_eq!(repr_str("it's"), "\"it's\"");
        assert_eq!(repr_str("say \"hi\""), "'say \"hi\"'");
        assert_eq!(repr_str("it's \"x\""), "'it\\'s \"x\"'");
        assert_eq!(repr_str("a\\b"), "'a\\\\b'");
        assert_eq!(repr_str("a\nb\tc\rd"), "'a\\nb\\tc\\rd'");
        assert_eq!(repr_str("a\x01\x7f"), "'a\\x01\\x7f'");
        assert_eq!(repr_str("Tïtle 😀"), "'Tïtle 😀'");
        assert_eq!(repr_str("\u{a0}"), "'\\xa0'");
        assert_eq!(repr_str("\u{200b}"), "'\\u200b'");
        assert_eq!(repr_str("\u{2028}"), "'\\u2028'");
    }

    #[test]
    fn containers_keep_their_order_and_spacing() {
        let value = json!({"title": "no id"});
        assert_eq!(repr(&value), "{'title': 'no id'}");
        let value = json!(["a", 1]);
        assert_eq!(repr(&value), "['a', 1]");
        let value = json!({"id": null, "raw": ["a", 1]});
        assert_eq!(repr(&value), "{'id': None, 'raw': ['a', 1]}");
        assert_eq!(repr(&json!({})), "{}");
        assert_eq!(repr(&json!([])), "[]");
    }

    #[test]
    fn str_value_keeps_a_string_and_renders_anything_else() {
        assert_eq!(str_value(&json!("abc")), "abc");
        assert_eq!(str_value(&json!(123)), "123");
        assert_eq!(str_value(&json!({"a": 1})), "{'a': 1}");
    }
}
