//! Terminal rendering: word wrapping, the console width, and the log block.
//!
//! Two surfaces print through this: the CLI's error and notice lines, and the
//! dashboard/`ui` startup block, which the shared server-launch code renders so
//! `xpst-mcp` does not need the CLI.
//!
//! The rules are the ones a terminal actually needs, not a port of a Python
//! library's layout engine:
//!
//! * [`console_width`] is `COLUMNS` when it is a positive integer, otherwise 80.
//!   A TTY's real width is not queried — the workspace forbids `unsafe`, and the
//!   ioctl that would answer it needs one — so a piped run and a TTY run both
//!   use `COLUMNS` or 80.
//! * [`wrap`] breaks at a space, keeps a word longer than the line whole rather
//!   than splitting it, and preserves blank lines. A break replaces a space, so
//!   the text re-reads identically.
//! * [`print_error`] writes `prefix + message` wrapped at the console width.
//! * [`Log`] is the startup block: `[MM/DD/YY HH:MM:SS] LEVEL    message`, with
//!   the message wrapped under a blank gutter and every row padded to the
//!   console width. A record logged in the same second as the previous one
//!   leaves the time column blank, so a burst of startup lines stays aligned.

use std::io::{self, Write};

/// The console width: `COLUMNS` when it is a positive integer, otherwise 80.
#[must_use]
pub fn console_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .filter(|value| !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()))
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|width| *width > 0)
        .unwrap_or(80)
}

/// Wrap `text` at `width` columns, breaking at a space.
///
/// A word longer than the line is left whole: splitting it would change the
/// text, and a long path or URL is more useful intact than folded.
#[must_use]
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let mut current = String::new();
        let mut cells = 0usize;
        for word in raw.split(' ') {
            let word_cells = word.chars().count();
            if current.is_empty() {
                current.push_str(word);
                cells = word_cells;
            } else if cells + 1 + word_cells > width {
                lines.push(std::mem::take(&mut current));
                current.push_str(word);
                cells = word_cells;
            } else {
                current.push(' ');
                current.push_str(word);
                cells += 1 + word_cells;
            }
        }
        lines.push(current);
    }
    lines
}

/// `prefix + message`, wrapped at the console width.
pub fn print_error(out: &mut dyn Write, prefix: &str, message: &str) -> io::Result<()> {
    let text = format!("{prefix}{message}");
    for line in wrap(&text, console_width()) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// The startup log block.
///
/// The state is the previous record's stamp, which is what lets a burst of
/// records inside one second render with a blank time column.
#[derive(Debug, Default)]
pub struct Log {
    last_stamp: Option<String>,
}

impl Log {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// One `INFO` record.
    pub fn info(&mut self, err: &mut dyn Write, message: &str) -> io::Result<()> {
        self.record(err, "INFO", message)
    }

    /// One `WARNING` record.
    pub fn warning(&mut self, err: &mut dyn Write, message: &str) -> io::Result<()> {
        self.record(err, "WARNING", message)
    }

    /// One `ERROR` record.
    pub fn error(&mut self, err: &mut dyn Write, message: &str) -> io::Result<()> {
        self.record(err, "ERROR", message)
    }

    /// One record at `level`.
    pub fn record(&mut self, err: &mut dyn Write, level: &str, message: &str) -> io::Result<()> {
        let width = console_width();
        let stamp = format!(
            "[{}]",
            jiff::ZonedDateTime::now().strftime("%m/%d/%y %H:%M:%S")
        );
        let time_cell = if self.last_stamp.as_deref() == Some(stamp.as_str()) {
            " ".repeat(stamp.chars().count())
        } else {
            self.last_stamp = Some(stamp.clone());
            stamp
        };
        let prefix = format!("{time_cell} {level:<8} ");
        let prefix_cells = prefix.chars().count();
        let message_width = width.saturating_sub(prefix_cells).max(1);
        let gutter = " ".repeat(prefix_cells);
        for (index, line) in wrap(message, message_width).into_iter().enumerate() {
            let lead = if index == 0 { &prefix } else { &gutter };
            let mut row = format!("{lead}{line}");
            let cells = row.chars().count();
            if cells < width {
                row.push_str(&" ".repeat(width - cells));
            }
            writeln!(err, "{row}")?;
        }
        Ok(())
    }
}

/// The `ERROR` block for one record, on a fresh [`Log`].
pub fn log_error(err: &mut dyn Write, message: &str) -> io::Result<()> {
    Log::new().record(err, "ERROR", message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_message_is_one_line() {
        let mut out: Vec<u8> = Vec::new();
        print_error(&mut out, "Configuration error: ", "boom").expect("writes");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Configuration error: boom\n"
        );
    }

    #[test]
    fn a_long_message_breaks_at_a_space() {
        let lines = wrap("aaa bbb ccc", 7);
        assert_eq!(lines, vec!["aaa bbb", "ccc"]);
    }

    #[test]
    fn a_word_longer_than_the_line_is_kept_whole() {
        assert_eq!(wrap("abcdefghij", 4), vec!["abcdefghij"]);
        assert_eq!(wrap("ab abcdefghij", 4), vec!["ab", "abcdefghij"]);
    }

    #[test]
    fn blank_lines_are_preserved() {
        assert_eq!(wrap("a\n\nb", 10), vec!["a", "", "b"]);
    }

    #[test]
    fn wrapping_never_loses_a_word() {
        let text = "alpha beta gamma delta epsilon zeta eta theta";
        let joined = wrap(text, 12).join(" ");
        assert_eq!(joined, text);
    }

    #[test]
    fn columns_overrides_the_default_width() {
        // The test process shares its environment with other tests, so this
        // only asserts the parsing rule, not the process-wide value.
        assert_eq!(console_width(), {
            let columns = std::env::var("COLUMNS").unwrap_or_default();
            if !columns.is_empty() && columns.chars().all(|ch| ch.is_ascii_digit()) {
                columns.parse::<usize>().unwrap_or(80).max(1)
            } else {
                80
            }
        });
    }

    #[test]
    fn the_log_block_is_a_time_level_message_table() {
        let mut out: Vec<u8> = Vec::new();
        log_error(&mut out, "XPST config file at /tmp/cfg/config.yaml is corrupted; a copy was saved to /tmp/cfg/backups/config.yaml.corrupt_1").unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() > 1, "the message wraps: {text}");
        for line in &lines {
            assert_eq!(
                line.chars().count(),
                80,
                "every row is padded to the console width: {line:?}"
            );
        }
        assert!(lines[0].starts_with('['), "{}", lines[0]);
        assert!(
            lines[0].contains("] ERROR    XPST config file at"),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].starts_with(&" ".repeat(29)),
            "the message column starts after the time and level columns: {:?}",
            lines[1]
        );
    }

    #[test]
    fn a_repeated_stamp_leaves_the_time_column_blank() {
        let mut log = Log::new();
        let mut out: Vec<u8> = Vec::new();
        log.info(&mut out, "first").unwrap();
        log.info(&mut out, "second").unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with('['), "{}", lines[0]);
        assert!(
            lines[1].starts_with(&" ".repeat(19)),
            "the second record in the same second blanks its stamp: {:?}",
            lines[1]
        );
    }
}
