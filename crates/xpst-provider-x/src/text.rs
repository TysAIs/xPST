//! X's weighted text length, and the URL scanner the cost model shares.
//!
//! X does not count characters. It counts **weighted units** over the NFC form
//! of the text, and it replaces every URL with a fixed weight of 23 regardless
//! of how long the URL is. A client that counts `char`s therefore:
//!
//! * **over-counts** a post with a long link (`https://example.com/a/very/long/
//!   path?with=query` is 23 units, not 50), refusing a post X would accept;
//! * **under-counts** a post in CJK or emoji (each is 2 units), accepting a post
//!   X rejects with `186`.
//!
//! Both directions are user-visible, so this module implements the rule rather
//! than approximating it:
//!
//! * Normalise to NFC (`H-10`). `e` + combining acute is one unit after
//!   normalisation and two before it.
//! * Scan for URLs with the same scanner [`crate::cost`] uses, so the price and
//!   the length cannot disagree about what a URL is.
//! * Every URL token counts as [`URL_WEIGHT`] (23).
//! * Outside URLs, weight 1 for the ranges X documents as single-width
//!   (`U+0000..=U+10FF`, `U+2000..=U+200D`, `U+2010..=U+201F`,
//!   `U+2032..=U+2037`) and 2 for everything else (CJK ideographs, Hangul,
//!   emoji, astral characters).
//!
//! The limit itself is read from `xpst_core::content::TEXT_LIMITS` — the same
//! table the Python preflight reads — so the planner and the sender cannot
//! disagree about 280.

use unicode_normalization::UnicodeNormalization;

/// The weight X assigns to any URL, regardless of its length.
pub const URL_WEIGHT: usize = 23;

/// The weight of one code point outside a URL.
///
/// X's `v3` weighted ranges: Latin, Greek, Cyrillic and the general-punctuation
/// blocks are single-width; CJK, Hangul, emoji and everything astral are double.
#[must_use]
pub fn code_point_weight(character: char) -> usize {
    let code = character as u32;
    let single = (0x0000..=0x10FF).contains(&code)
        || (0x2000..=0x200D).contains(&code)
        || (0x2010..=0x201F).contains(&code)
        || (0x2032..=0x2037).contains(&code);
    if single {
        1
    } else {
        2
    }
}

/// The weighted length of `text`, as X counts it.
///
/// NFC-normalised, URLs counted as [`URL_WEIGHT`], everything else by
/// [`code_point_weight`].
#[must_use]
pub fn weighted_length(text: &str) -> usize {
    let normalized: String = text.nfc().collect();
    let mut total = 0usize;
    let mut cursor = 0usize;
    for (start, end) in url_spans(&normalized) {
        total += normalized[cursor..start]
            .chars()
            .map(code_point_weight)
            .sum::<usize>();
        total += URL_WEIGHT;
        cursor = end;
    }
    total += normalized[cursor..]
        .chars()
        .map(code_point_weight)
        .sum::<usize>();
    total
}

/// The byte spans of every URL token in `text`.
///
/// A URL is a whitespace-delimited token that starts with `http://`,
/// `https://` or `www.`, or that is a bare host with a plausible top-level
/// label (`example.com`, `x.com/status/1`). The scanner is shared with
/// [`crate::cost`] so the price and the length agree.
///
/// Trailing punctuation is excluded from the span: `see https://example.com.`
/// links `https://example.com`, and the full stop is a full stop.
#[must_use]
pub fn url_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut offset = 0usize;
    for token in text.split_whitespace() {
        // `split_whitespace` drops the separators, so recover each token's
        // position by searching forward from the last one.
        let Some(relative) = text[offset..].find(token) else {
            continue;
        };
        let start = offset + relative;
        let end = start + token.len();
        offset = end;
        if crate::cost::token_is_url(token) {
            let trimmed = trim_trailing_punctuation(token);
            if !trimmed.is_empty() {
                spans.push((start, start + trimmed.len()));
            }
        }
    }
    spans
}

/// Drop the punctuation a sentence puts after a link.
fn trim_trailing_punctuation(token: &str) -> &str {
    token.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '"', '\''])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_text_weighs_one_per_character() {
        assert_eq!(weighted_length("hello"), 5);
        assert_eq!(weighted_length(""), 0);
        assert_eq!(weighted_length("a b"), 3);
    }

    #[test]
    fn a_url_weighs_twenty_three_whatever_its_length() {
        let short = "https://x.co";
        let long = "https://example.com/a/very/long/path?with=query&and=more";
        assert_eq!(weighted_length(short), URL_WEIGHT);
        assert_eq!(weighted_length(long), URL_WEIGHT);
        assert_eq!(weighted_length(&format!("see {long}")), 4 + URL_WEIGHT);
    }

    #[test]
    fn cjk_and_emoji_weigh_two() {
        assert_eq!(weighted_length("日本語"), 6);
        assert_eq!(weighted_length("🎬"), 2);
        assert_eq!(weighted_length("한국어"), 6);
        // A Latin letter beside a CJK one.
        assert_eq!(weighted_length("a日"), 3);
    }

    #[test]
    fn nfc_normalisation_collapses_a_combining_mark() {
        let decomposed = "e\u{0301}"; // e + combining acute
        let composed = "é";
        assert_eq!(weighted_length(decomposed), weighted_length(composed));
        assert_eq!(weighted_length(composed), 1);
    }

    #[test]
    fn a_bare_host_is_a_url_and_a_path_is_not() {
        assert_eq!(weighted_length("x.com/status/1"), URL_WEIGHT);
        assert_eq!(weighted_length("docs/x.py"), 9);
        assert_eq!(weighted_length("1.2.3"), 5);
    }

    #[test]
    fn trailing_punctuation_is_not_part_of_the_link() {
        let spans = url_spans("see https://example.com.");
        assert_eq!(spans.len(), 1);
        let (start, end) = spans[0];
        assert_eq!(
            &"see https://example.com."[start..end],
            "https://example.com"
        );
    }

    #[test]
    fn an_at_path_url_is_a_url() {
        // `H-09`: `https://youtube.com/@channel` is a link, not an email.
        assert_eq!(weighted_length("https://youtube.com/@channel"), URL_WEIGHT);
    }

    #[test]
    fn the_weighted_limit_is_the_shared_table_number() {
        assert_eq!(crate::preflight::x_text_limit(), Some(280));
    }
}
