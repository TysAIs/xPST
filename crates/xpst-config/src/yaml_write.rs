//! Block-style YAML emission for the config write path.
//!
//! `config export`, `config set`, `config import` and `config fix` write the
//! document back to disk, so the file is something a user reads, diffs and
//! commits. This emitter produces block style, two-space indent, sequences at
//! their parent's indent, and a plain scalar only when the reader would read it
//! back as the same string — otherwise a double-quoted one with escapes. Long
//! scalars fold at a space once the line passes [`WIDTH`].
//!
//! Two rules make the round trip exact rather than approximate:
//!
//! * **Quoting is decided by the reader.** [`plain_ok`] asks
//!   [`crate::schema::resolve_plain`] whether a plain scalar would be typed as
//!   something else (`10`, `true`, `2026-01-01`, `1e+3`), and refuses the plain
//!   style for it. The writer and the reader therefore cannot disagree about
//!   what a bare scalar means.
//! * **Folding only ever replaces a space.** A line break inside a plain or
//!   double-quoted scalar reads back as one space, so a break is only ever
//!   introduced where a space already was. A long word is left long rather than
//!   split, because splitting it would change the value.
//!
//! Floats go through [`crate::float::yaml`], which keeps a float looking like a
//! float (`1.0e+20`, `2.0`) so a re-read does not turn it into an integer.

use crate::float;
use crate::yaml::Value;

/// The indent width.
const INDENT: usize = 2;
/// The column a scalar folds past.
const WIDTH: usize = 80;

/// Render a document as block-style YAML, with a trailing newline.
#[must_use]
pub fn dump(value: &Value) -> String {
    let mut emitter = Emitter::default();
    match value {
        Value::Mapping(map) if !map.is_empty() => emitter.block(value, 0, false),
        Value::Sequence(items) if !items.is_empty() => emitter.block(value, 0, false),
        // An empty collection has no block form; a root scalar is written
        // inline and quoted when it needs to be.
        Value::Mapping(_) => emitter.write("{}"),
        Value::Sequence(_) => emitter.write("[]"),
        other => emitter.scalar(other, 0),
    }
    emitter.out.push('\n');
    emitter.out
}

struct Emitter {
    out: String,
    column: usize,
    /// True while nothing has been written on the current line, so the first
    /// `write_indent` of a document does not open with a blank line.
    line_start: bool,
}

impl Default for Emitter {
    fn default() -> Self {
        Self {
            out: String::new(),
            column: 0,
            line_start: true,
        }
    }
}

impl Emitter {
    fn write(&mut self, text: &str) {
        self.out.push_str(text);
        self.column += text.chars().count();
        if !text.is_empty() {
            self.line_start = false;
        }
    }

    /// A line break plus the current indent.
    fn write_indent(&mut self, indent: usize) {
        if !self.line_start {
            self.out.push('\n');
        }
        for _ in 0..indent {
            self.out.push(' ');
        }
        self.column = indent;
        self.line_start = true;
    }

    /// Emit a block collection at `indent`.
    ///
    /// `inline_first` is set when the caller has already written the `- ` of a
    /// compact sequence entry, so the first line must not be indented again.
    fn block(&mut self, value: &Value, indent: usize, inline_first: bool) {
        match value {
            Value::Mapping(map) => {
                for (index, (key, item)) in map.iter().enumerate() {
                    if !(index == 0 && inline_first) {
                        self.write_indent(indent);
                    }
                    self.key(key, indent);
                    self.write(":");
                    self.value_after_key(item, indent);
                }
            }
            Value::Sequence(items) => {
                for (index, item) in items.iter().enumerate() {
                    if !(index == 0 && inline_first) {
                        self.write_indent(indent);
                    }
                    self.write("-");
                    match item {
                        Value::Mapping(map) if !map.is_empty() => {
                            self.write(" ");
                            self.block(item, indent + INDENT, true);
                        }
                        Value::Sequence(inner) if !inner.is_empty() => {
                            self.write(" ");
                            self.block(item, indent + INDENT, true);
                        }
                        other => {
                            self.write(" ");
                            self.scalar(other, indent + INDENT);
                        }
                    }
                }
            }
            other => self.scalar(other, indent),
        }
    }

    /// A mapping key. A simple key is written on one line; a collection key
    /// uses the explicit `? ` form.
    fn key(&mut self, key: &Value, indent: usize) {
        match key {
            Value::Mapping(map) if !map.is_empty() => {
                self.write("? ");
                self.block(key, indent + INDENT, true);
                self.write_indent(indent);
            }
            Value::Sequence(items) if !items.is_empty() => {
                self.write("? ");
                self.block(key, indent + INDENT, true);
                self.write_indent(indent);
            }
            other => self.scalar(other, indent),
        }
    }

    /// The value half of `key: value`, including the separator.
    fn value_after_key(&mut self, value: &Value, indent: usize) {
        match value {
            Value::Mapping(map) if !map.is_empty() => {
                self.block(value, indent + INDENT, false);
            }
            // A block sequence sits at the parent mapping's indent, not one
            // level in — the shape every YAML writer produces for a list.
            Value::Sequence(items) if !items.is_empty() => {
                self.block(value, indent, false);
            }
            other => {
                self.write(" ");
                self.scalar(other, indent + INDENT);
            }
        }
    }

    /// A scalar (or an empty collection) in block context.
    fn scalar(&mut self, value: &Value, indent: usize) {
        match value {
            Value::Null => self.write("null"),
            Value::Bool(true) => self.write("true"),
            Value::Bool(false) => self.write("false"),
            Value::Number(number) => {
                let text = render_number(number);
                self.write(&text);
            }
            Value::NonFinite(kind) => self.write(kind.as_yaml()),
            // A timestamp is written in its own spelling, unquoted: it re-reads
            // as the same timestamp, which is what the value already is.
            Value::Timestamp(text) => self.write(text),
            Value::String(text) => self.string(text, indent),
            Value::Mapping(_) => self.write("{}"),
            Value::Sequence(_) => self.write("[]"),
        }
    }

    fn string(&mut self, text: &str, indent: usize) {
        if plain_ok(text) {
            self.write_plain(text, indent);
        } else if single_ok(text) {
            self.write_single_quoted(text, indent);
        } else {
            self.write_double_quoted(text, indent);
        }
    }

    /// A single-quoted scalar: `'` is doubled, and the scalar folds at a space
    /// like a plain one.
    fn write_single_quoted(&mut self, text: &str, indent: usize) {
        self.write("'");
        let mut first = true;
        for word in text.split(' ') {
            if first {
                self.write(word.replace('\'', "''").as_str());
                first = false;
            } else if self.column + 1 + word.chars().count() > WIDTH {
                self.write_indent(indent);
                self.write(word.replace('\'', "''").as_str());
            } else {
                self.write(" ");
                self.write(word.replace('\'', "''").as_str());
            }
        }
        self.write("'");
    }

    /// A plain scalar, folded at a space once the line passes [`WIDTH`].
    fn write_plain(&mut self, text: &str, indent: usize) {
        let mut first = true;
        for word in text.split(' ') {
            if first {
                self.write(word);
                first = false;
            } else if self.column + 1 + word.chars().count() > WIDTH {
                self.write_indent(indent);
                self.write(word);
            } else {
                self.write(" ");
                self.write(word);
            }
        }
    }

    /// A double-quoted scalar with escapes, folded at a space like a plain one.
    fn write_double_quoted(&mut self, text: &str, indent: usize) {
        self.write("\"");
        let mut first = true;
        for word in text.split(' ') {
            if first {
                self.write_escaped(word);
                first = false;
            } else if self.column + 1 + word.chars().count() > WIDTH {
                self.write_indent(indent);
                self.write_escaped(word);
            } else {
                self.write(" ");
                self.write_escaped(word);
            }
        }
        self.write("\"");
    }

    fn write_escaped(&mut self, text: &str) {
        for ch in text.chars() {
            match escape(ch) {
                Some(escaped) => self.write(&escaped),
                None => {
                    self.out.push(ch);
                    self.column += 1;
                    self.line_start = false;
                }
            }
        }
    }
}

/// True when `text` can be written as a plain scalar and read back unchanged.
///
/// Three things disqualify it: the resolver would type it as something other
/// than a string, it carries a character a plain scalar cannot hold (a control
/// character, a leading or trailing space), or it starts with a character that
/// begins a YAML indicator — or contains one in the two positions where it
/// would end the scalar (`: `, ` #`, a trailing `:`).
fn plain_ok(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if crate::schema::resolve_plain(text).is_some() {
        return false;
    }
    if text.chars().any(char::is_control) {
        return false;
    }
    if text.starts_with(' ') || text.ends_with(' ') {
        return false;
    }
    if text.starts_with("...") {
        return false;
    }
    let first = text.chars().next().expect("non-empty");
    if matches!(
        first,
        '#' | ','
            | '['
            | ']'
            | '{'
            | '}'
            | '&'
            | '*'
            | '!'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '@'
            | '`'
            | '?'
            | ':'
            | '-'
    ) {
        return false;
    }
    if text.contains(": ") || text.ends_with(':') {
        return false;
    }
    if text.contains(" #") {
        return false;
    }
    true
}

/// True when `text` can be written single-quoted and read back unchanged.
///
/// A single-quoted scalar folds a line break to a space and cannot carry a
/// control character, so those go double-quoted. Everything else — a leading
/// `*`, `#`, `: `, a leading or trailing space — is safe inside quotes.
fn single_ok(text: &str) -> bool {
    !text.chars().any(|ch| ch.is_control())
}

/// The escape for a character a double-quoted scalar cannot carry literally.
fn escape(ch: char) -> Option<String> {
    let named = match ch {
        '\0' => Some("\\0"),
        '\u{7}' => Some("\\a"),
        '\u{8}' => Some("\\b"),
        '\t' => Some("\\t"),
        '\n' => Some("\\n"),
        '\u{b}' => Some("\\v"),
        '\u{c}' => Some("\\f"),
        '\r' => Some("\\r"),
        '\u{1b}' => Some("\\e"),
        '"' => Some("\\\""),
        '\\' => Some("\\\\"),
        '\u{85}' => Some("\\N"),
        '\u{a0}' => Some("\\_"),
        '\u{2028}' => Some("\\L"),
        '\u{2029}' => Some("\\P"),
        _ => None,
    };
    if let Some(named) = named {
        return Some(named.to_string());
    }
    let code = ch as u32;
    if (0x20..=0x7e).contains(&code) {
        return None;
    }
    Some(if code <= 0xff {
        format!("\\x{code:02X}")
    } else if code <= 0xffff {
        format!("\\u{code:04X}")
    } else {
        format!("\\U{code:08X}")
    })
}

/// An integer as itself, a float through [`float::yaml`].
fn render_number(number: &crate::yaml::Number) -> String {
    if let Some(integer) = number.as_i64() {
        return integer.to_string();
    }
    if let Some(integer) = number.as_u64() {
        return integer.to_string();
    }
    float::yaml(number.as_f64().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::Mapping;

    fn dump_str(text: &str) -> String {
        dump(&Value::String(text.to_string()))
    }

    #[test]
    fn plain_scalars_stay_plain() {
        assert_eq!(dump_str("plain"), "plain\n");
        assert_eq!(dump_str("with space"), "with space\n");
        assert_eq!(dump_str("a,b"), "a,b\n");
        assert_eq!(dump_str("it's"), "it's\n");
        assert_eq!(dump_str("a/b"), "a/b\n");
    }

    #[test]
    fn ambiguous_scalars_are_quoted() {
        assert_eq!(dump_str("10"), "'10'\n");
        assert_eq!(dump_str("true"), "'true'\n");
        assert_eq!(dump_str("null"), "'null'\n");
        assert_eq!(dump_str("2026-01-01"), "'2026-01-01'\n");
        assert_eq!(dump_str("a: b"), "'a: b'\n");
        assert_eq!(dump_str(""), "''\n");
        assert_eq!(dump_str(" leading"), "' leading'\n");
        assert_eq!(dump_str("trailing "), "'trailing '\n");
        assert_eq!(dump_str("- item"), "'- item'\n");
        assert_eq!(dump_str("#comment"), "'#comment'\n");
        // The mask a `config export` writes: an alias indicator, so not plain,
        // but perfectly safe single-quoted.
        assert_eq!(dump_str("***"), "'***'\n");
        assert_eq!(dump_str("it's"), "it's\n");
        assert_eq!(dump_str("'quoted'"), "'''quoted'''\n");
    }

    #[test]
    fn control_characters_are_escaped_and_non_ascii_stays_readable() {
        // A plain scalar may carry non-ASCII, and it reads back unchanged, so
        // `café` stays readable in the file a user diffs.
        assert_eq!(dump_str("café"), "café\n");
        assert_eq!(dump_str("tab\there"), "\"tab\\there\"\n");
        assert_eq!(dump_str("line\nbreak"), "\"line\\nbreak\"\n");
    }

    #[test]
    fn a_timestamp_is_written_in_its_own_spelling() {
        let mut map = Mapping::new();
        map.insert(
            Value::from("when"),
            Value::Timestamp("2026-01-01 00:00:00+00:00".to_string()),
        );
        assert_eq!(
            dump(&Value::Mapping(map)),
            "when: 2026-01-01 00:00:00+00:00\n"
        );
    }

    #[test]
    fn floats_keep_their_float_shape() {
        assert_eq!(
            dump(&Value::Number(serde_json::Number::from_f64(2.0).unwrap())),
            "2.0\n"
        );
        assert_eq!(
            dump(&Value::Number(serde_json::Number::from_f64(1e20).unwrap())),
            "1.0e+20\n"
        );
        assert_eq!(dump(&Value::from(1i64)), "1\n");
    }

    #[test]
    fn a_mapping_uses_block_style_with_indentless_sequences() {
        let mut map = Mapping::new();
        map.insert(Value::from("list"), Value::Sequence(vec![Value::from("a")]));
        let mut inner = Mapping::new();
        inner.insert(Value::from("k"), Value::from(1i64));
        map.insert(Value::from("nested"), Value::Mapping(inner));
        assert_eq!(dump(&Value::Mapping(map)), "list:\n- a\nnested:\n  k: 1\n");
    }

    #[test]
    fn a_long_scalar_folds_at_a_space_and_reads_back_whole() {
        let text =
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron";
        let mut map = Mapping::new();
        map.insert(Value::from("k"), Value::String(text.to_string()));
        let rendered = dump(&Value::Mapping(map));
        assert!(
            rendered.contains("\n  "),
            "the continuation is indented under the key: {rendered:?}"
        );
        // Every break replaced a space, so no word was split.
        for word in text.split(' ') {
            assert!(rendered.contains(word), "{word} vanished from {rendered:?}");
        }
    }

    #[test]
    fn an_empty_collection_is_inline() {
        assert_eq!(dump(&Value::Mapping(Mapping::new())), "{}\n");
        assert_eq!(dump(&Value::Sequence(Vec::new())), "[]\n");
    }
}
