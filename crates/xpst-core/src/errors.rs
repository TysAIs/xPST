//! `xpst.utils.errors`'s text helpers, shared by every crate that reports a
//! provider failure.
//!
//! One function lives here because two crates need it and a second copy is the
//! defect: [`truncate_error`] is the bound the shipped engine puts on every
//! persisted or logged error string (`src/xpst/utils/errors.py:442`), and a
//! provider adapter that slices at a fixed width instead panics on a multi-byte
//! boundary *and* silently drops the `Retry-After` hint the cooldown machine
//! needs (design risk #2).
//!
//! It lives in `xpst-core` because that crate is the dependency-free base both
//! `xpst-auth`'s live probes and `xpst-publish` already sit above.

/// `truncate_error()`: bound a message at 600 characters on a word boundary.
///
/// Python's version counts `len(text)` — characters, not bytes — so a message
/// of 600 emoji is *not* truncated. The cut is the last space before the limit
/// when that space is past the halfway mark, otherwise the hard limit; trailing
/// ` ,;:` are stripped and the marker says how much was dropped.
///
/// A fixed-width byte slice (`&s[..600]`) is the bug this exists to prevent: it
/// panics when byte 600 lands inside a multi-byte character.
#[must_use]
pub fn truncate_error(message: &str) -> String {
    truncate_error_at(message, 600)
}

/// [`truncate_error`] with an explicit limit, for a caller with its own bound.
#[must_use]
pub fn truncate_error_at(message: &str, limit: usize) -> String {
    let total = message.chars().count();
    if total <= limit {
        return message.to_owned();
    }
    let cut: String = message.chars().take(limit).collect();
    // `cut.rfind(" ")` in Python is a character index; `rfind` on a `String`
    // returns a BYTE index, so the boundary is computed in characters and the
    // slice is taken by characters too.
    let boundary = cut
        .char_indices()
        .filter(|(_, character)| *character == ' ')
        .map(|(index, _)| cut[..index].chars().count())
        .next_back()
        .filter(|index| *index > limit / 2);
    let (kept, boundary) = match boundary {
        Some(index) => (cut.chars().take(index).collect::<String>(), index),
        None => (cut, limit),
    };
    let kept = kept.trim_end_matches([' ', ',', ';', ':']);
    format!("{kept}… [+{} chars]", total - boundary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_message_is_returned_unchanged() {
        assert_eq!(truncate_error("boom"), "boom");
        let exact: String = "a".repeat(600);
        assert_eq!(truncate_error(&exact), exact, "600 is inside the bound");
    }

    #[test]
    fn a_long_message_is_cut_on_a_word_boundary_and_says_how_much_was_dropped() {
        let message = format!("{} tail", "word ".repeat(200));
        let bounded = truncate_error(&message);
        assert!(bounded.contains("… [+"), "{bounded}");
        // The kept head is a whole number of words and the cut is on a space.
        let head = bounded.split("… [+").next().expect("a head");
        assert!(head.ends_with("word"), "{head}");
        assert!(!head.ends_with(' '), "{head}");
        // The count is what was dropped, and head + the boundary space + the
        // dropped tail is the whole message.
        let dropped: usize = bounded
            .rsplit("[+")
            .next()
            .and_then(|tail| tail.split(' ').next())
            .and_then(|digits| digits.parse().ok())
            .expect("a count");
        assert_eq!(dropped, 406, "{bounded}");
        assert_eq!(
            head.chars().count() + dropped,
            message.chars().count(),
            "the boundary space is dropped with the tail"
        );
    }

    #[test]
    fn a_multi_byte_message_does_not_panic_and_is_cut_by_characters() {
        // 700 three-byte characters: a byte slice at 600 would land mid-character.
        let message: String = "é".repeat(700);
        let bounded = truncate_error(&message);
        assert!(bounded.starts_with(&"é".repeat(600)), "{}", bounded.len());
        assert!(bounded.ends_with("… [+100 chars]"), "{bounded}");
    }

    #[test]
    fn a_message_with_no_space_past_the_halfway_mark_is_cut_hard() {
        let message = format!("{} {}", "x".repeat(700), "y".repeat(10));
        let bounded = truncate_error(&message);
        // The only space is at index 700, past the limit, so the cut is at 600.
        assert!(bounded.starts_with(&"x".repeat(600)), "{bounded}");
        assert!(bounded.ends_with("… [+111 chars]"), "{bounded}");
    }

    #[test]
    fn trailing_punctuation_is_stripped_from_the_kept_head() {
        let message = format!("{} ,;: {}", "a".repeat(590), "b".repeat(50));
        let bounded = truncate_error(&message);
        assert!(!bounded.contains(" ,;:"), "{bounded}");
    }
}
