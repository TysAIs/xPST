//! Rich-text facets for links.
//!
//! Bluesky only renders a link as a link when a facet annotates it, and facet
//! indices are **UTF-8 byte offsets** into the post text — not character or
//! grapheme offsets. A post published without facets keeps its URLs as inert
//! text, which is a fidelity loss a reader notices immediately.
//!
//! Mentions are deliberately not faceted: turning `@someone` into a clickable
//! mention needs a handle→DID resolution call per mention, and a wrong DID is
//! worse than an unfaceted plain-text handle.

use crate::transport::{LinkFacet, TagFacet};
use unicode_segmentation::UnicodeSegmentation;

const PREFIXES: [&str; 2] = ["http://", "https://"];

/// Sentence punctuation that glues itself to the end of a URL.
///
/// `see https://example.com.` must facet `https://example.com`: a facet whose
/// URI carries the full stop is a dead link, which is the same fidelity problem
/// as having no facet at all.
const TRAILING: &str = ".,;:!?)]}'\"";

/// Every link in `text`, in order, with byte offsets.
pub fn link_facets(text: &str) -> Vec<LinkFacet> {
    let mut facets = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(start) = find_prefix(text, cursor) else {
            break;
        };
        let mut end = start;
        for (offset, ch) in text[start..].char_indices() {
            if ch.is_whitespace() {
                break;
            }
            end = start + offset + ch.len_utf8();
        }
        // Word boundary (`M-02`): a scheme glued to a word character
        // (`foohttps://bar.com`) is not a link a reader typed.
        if start > 0 {
            let before = text[..start].chars().next_back();
            if before.is_some_and(|ch| ch.is_alphanumeric()) {
                cursor = start + 1;
                continue;
            }
        }
        let token = trim_trailing(&text[start..end]);
        if has_host(token) {
            let stop = start + token.len();
            facets.push(LinkFacet {
                byte_start: start,
                byte_end: stop,
                uri: token.to_owned(),
            });
        }
        cursor = if end > start { end } else { start + 1 };
    }
    facets
}

/// Every hashtag in `text`, in order, with byte offsets (§4.3.3).
///
/// A `#tag` token counts only at the start of the text or after
/// whitespace, outside every link facet's byte range, with a body that
/// is not numeric-only, at most 64 graphemes and at most 640 bytes (the
/// AT Protocol lexicon caps for `app.bsky.richtext.facet#tag`).
pub fn tag_facets(text: &str, links: &[LinkFacet]) -> Vec<TagFacet> {
    let mut facets = Vec::new();
    for (start, ch) in text.char_indices() {
        if ch != '#' {
            continue;
        }
        if start > 0 {
            let before = text[..start].chars().next_back();
            if !before.is_some_and(|c| c.is_whitespace()) {
                continue;
            }
        }
        if links
            .iter()
            .any(|link| start >= link.byte_start && start < link.byte_end)
        {
            continue;
        }
        let mut end = start + 1;
        for (offset, c) in text[start + 1..].char_indices() {
            if c.is_alphanumeric() || matches!(c, '_' | '-' | '.') {
                end = start + 1 + offset + c.len_utf8();
            } else {
                break;
            }
        }
        let body = text[start + 1..end].trim_end_matches(['.', '-']);
        if body.is_empty() || body.chars().all(|c| c.is_numeric()) {
            continue;
        }
        let byte_end = start + 1 + body.len();
        if body.graphemes(true).count() > 64 || body.len() > 640 {
            continue;
        }
        facets.push(TagFacet {
            byte_start: start,
            byte_end,
            tag: body.to_owned(),
        });
    }
    facets
}

/// The lowest byte index at or after `from` where a scheme prefix starts.
fn find_prefix(text: &str, from: usize) -> Option<usize> {
    // Only ASCII bytes change under this mapping, so byte offsets stay aligned
    // with the original string and remain valid slice indices.
    let lowered = text[from..].to_ascii_lowercase();
    PREFIXES
        .iter()
        .filter_map(|prefix| lowered.find(prefix))
        .min()
        .map(|index| from + index)
}

fn trim_trailing(token: &str) -> &str {
    // Balanced parentheses (`M-02`): a trailing `)` that closes a `(`
    // inside the URL belongs to the URL (Wikipedia titles); an
    // unmatched one is sentence punctuation and is trimmed, as are
    // trailing non-ASCII characters (an emoji glued to a URL).
    let mut end = token.len();
    loop {
        let trimmed = token[..end].trim_end_matches(|ch: char| !ch.is_ascii());
        end = trimmed.len();
        let Some(last) = token[..end].chars().next_back() else {
            return &token[..end];
        };
        if last == ')' {
            let opens = token[..end].matches('(').count();
            let closes = token[..end].matches(')').count();
            if closes > opens {
                end -= 1;
                continue;
            }
            return &token[..end];
        }
        if TRAILING.contains(last) {
            end -= last.len_utf8();
            continue;
        }
        return &token[..end];
    }
}

fn has_host(token: &str) -> bool {
    match token.split_once("://") {
        Some((_, rest)) => {
            !rest.is_empty() && !rest.starts_with('/') && !rest.contains(char::is_whitespace)
        }
        None => false,
    }
}
