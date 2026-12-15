//! The public-URL rule: what a platform that fetches media itself will accept.
//!
//! Meta's Graph API (Instagram feed images, Threads) and TikTok's
//! `PULL_FROM_URL` do not take bytes — they take a URL and fetch it from their
//! own servers. That makes the URL a *capability* handed to a third party, and
//! it makes two failure modes the engine's problem rather than the platform's:
//!
//! * **A URL the platform cannot reach.** `http://localhost:8080/photo.jpg`
//!   works on the operator's machine and is a 404 for Meta, so the publish fails
//!   after the container was created. Refusing it locally costs one edit.
//! * **A URL that points back inside the operator's network.** A destination
//!   that fetches `http://192.168.1.1/admin` turns xPST into an SSRF proxy // public-safety: allow-private-ip
//!   against the operator's own LAN and cloud metadata endpoints. The platform
//!   is the one making the request, but xPST is the one that supplied the
//!   address.
//!
//! So the rule is: **`https://` only, no userinfo, no control characters, and a
//! host that is a public name or a public IP literal.** Everything here is pure
//! — no DNS, no socket — because a preflight must not depend on the network, and
//! because a name that resolves to a private address today may resolve publicly
//! tomorrow. The literal-address half is exact; the name half refuses the
//! reserved suffixes (`localhost`, `.local`, `.internal`) and leaves the rest to
//! the platform.
//!
//! The refusal is a [`Refusal`] with [`RefusalCode::PublicUrlRequired`], so a
//! surface can render it without re-deriving the reason.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::contract::{Refusal, RefusalCode};

/// The stable machine code for "this URL cannot be fetched by the platform".
///
/// Distinct from [`RefusalCode::PublicUrlRequired`]'s generic spelling because
/// the two are different facts: the generic code says *this modality needs a
/// URL at all* (a local image on Instagram), while this one says *the URL you
/// gave is not one the platform can fetch*. A caller that branches on the code
/// must be able to tell "host it somewhere" from "fix the address".
pub const PUBLIC_URL_INVALID_CODE: &str = "media.public_url.invalid";

/// Host suffixes that are never publicly reachable.
///
/// `localhost` is the loopback name; `.local` is mDNS; `.internal` is the
/// convention for split-horizon DNS; `.home.arpa` is RFC 8375's residential
/// namespace. A single-label host (`http://nas/photo.jpg`) is refused too — it
/// only resolves inside the operator's own search domain.
const RESERVED_SUFFIXES: [&str; 4] = [".localhost", ".local", ".internal", ".home.arpa"];

/// Validate a URL a platform will fetch on its own.
///
/// Returns the trimmed URL on success so a caller can store exactly what was
/// checked, and a [`Refusal`] naming the problem otherwise.
pub fn validate_public_media_url(url: &str) -> Result<String, Refusal> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(refusal("the media URL is empty"));
    }

    // Control characters and whitespace: a URL carrying a raw `\n` is either a
    // header-injection attempt or a copy-paste accident, and neither is a URL a
    // platform can fetch.
    if trimmed
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(refusal(
            "the media URL contains whitespace or control characters",
        ));
    }

    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(refusal(
            "the media URL has no scheme; it must start with https://",
        ));
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(refusal(
            "the media URL must use https:// — Meta and TikTok fetch over TLS only",
        ));
    }

    // The authority ends at the first `/`, `?` or `#`.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(refusal("the media URL has no host"));
    }
    if authority.contains('@') {
        return Err(refusal(
            "the media URL carries userinfo (user:pass@host), which a platform fetch cannot use",
        ));
    }

    let (host, port) = split_host_port(authority)?;
    if host.is_empty() {
        return Err(refusal("the media URL has no host"));
    }
    if let Some(port) = port {
        if port == 0 {
            return Err(refusal("the media URL names port 0"));
        }
    }

    // A bracketed IPv6 literal arrives without its brackets.
    if let Ok(address) = host.parse::<Ipv6Addr>() {
        if !is_public_v6(address) {
            return Err(refusal(
                "the media URL points at a loopback, private, link-local or unique-local IPv6 address",
            ));
        }
        return Ok(trimmed.to_owned());
    }
    if let Ok(address) = host.parse::<Ipv4Addr>() {
        if !is_public_v4(address) {
            return Err(refusal(
                "the media URL points at a loopback, private, link-local, CGNAT or metadata IPv4 address",
            ));
        }
        return Ok(trimmed.to_owned());
    }

    let lowered = host.to_ascii_lowercase();
    if lowered == "localhost"
        || RESERVED_SUFFIXES
            .iter()
            .any(|suffix| lowered.ends_with(suffix))
    {
        return Err(refusal(
            "the media URL points at a local-only host name (localhost/.local/.internal)",
        ));
    }
    if !lowered.contains('.') {
        // A single label only resolves inside the operator's own search domain.
        return Err(refusal(
            "the media URL's host is a single label, which only resolves on a local network",
        ));
    }
    if lowered.starts_with('.') || lowered.ends_with('.') || lowered.contains("..") {
        return Err(refusal("the media URL's host is malformed"));
    }
    if !lowered
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '-' || character == '.')
    {
        return Err(refusal(
            "the media URL's host contains characters a DNS name cannot carry",
        ));
    }

    Ok(trimmed.to_owned())
}

/// Split `host[:port]`, honouring a bracketed IPv6 literal.
fn split_host_port(authority: &str) -> Result<(String, Option<u16>), Refusal> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(refusal("the media URL's IPv6 literal is not closed"));
        };
        let port = match tail.strip_prefix(':') {
            Some(port) => Some(parse_port(port)?),
            None if tail.is_empty() => None,
            None => return Err(refusal("the media URL's IPv6 literal is malformed")),
        };
        return Ok((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Ok((host.to_owned(), Some(parse_port(port)?))),
        None => Ok((authority.to_owned(), None)),
    }
}

fn parse_port(port: &str) -> Result<u16, Refusal> {
    port.parse::<u16>()
        .map_err(|_| refusal("the media URL's port is not a number in 0..=65535"))
}

/// Whether an IPv4 address is one a public server could be reached at.
///
/// The list is deliberately generous: a false refusal costs one edit, and a
/// false acceptance hands a third party a probe into the operator's network.
fn is_public_v4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    if address.is_loopback() || address.is_private() || address.is_link_local() {
        return false;
    }
    if address.is_unspecified() || address.is_broadcast() || address.is_multicast() {
        return false;
    }
    // 0.0.0.0/8 — "this network".
    if a == 0 {
        return false;
    }
    // 100.64.0.0/10 — CGNAT.
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }
    // 192.0.0.0/24 — IETF protocol assignments (includes 192.0.0.192, the
    // Oracle metadata endpoint).
    if a == 192 && b == 0 && c == 0 {
        return false;
    }
    // 198.18.0.0/15 — benchmarking.
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    // 240.0.0.0/4 — reserved, plus 255.255.255.255.
    if a >= 240 {
        return false;
    }
    true
}

/// Whether an IPv6 address is one a public server could be reached at.
fn is_public_v6(address: Ipv6Addr) -> bool {
    if address.is_loopback() || address.is_unspecified() || address.is_multicast() {
        return false;
    }
    let segments = address.segments();
    // fc00::/7 — unique local.
    if segments[0] & 0xfe00 == 0xfc00 {
        return false;
    }
    // fe80::/10 — link local.
    if segments[0] & 0xffc0 == 0xfe80 {
        return false;
    }
    // ::ffff:a.b.c.d — an IPv4-mapped address is only as public as the IPv4
    // address it carries.
    if let Some(mapped) = address.to_ipv4_mapped() {
        return is_public_v4(mapped);
    }
    true
}

fn refusal(detail: &str) -> Refusal {
    Refusal::new(
        RefusalCode::PublicUrlRequired,
        format!(
            "{detail}. Provide a publicly reachable https:// URL — a platform that fetches the \
             media itself cannot reach localhost or a private-network address."
        ),
    )
    .remediation("host the file at a public https:// URL and retry")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepted(url: &str) -> bool {
        validate_public_media_url(url).is_ok()
    }

    #[test]
    fn a_public_https_url_is_accepted() {
        for url in [
            "https://cdn.example.com/photo.jpg",
            "https://example.com/a/b/c.png?x=1#frag",
            "HTTPS://Example.COM/photo.jpg",
            "https://8.8.8.8/photo.jpg",
            "https://[2606:4700:4700::1111]/photo.jpg",
            "https://example.com:8443/photo.jpg",
        ] {
            assert!(accepted(url), "{url} must be accepted");
        }
    }

    #[test]
    fn cleartext_and_schemeless_urls_are_refused() {
        for url in [
            "http://cdn.example.com/photo.jpg",
            "ftp://cdn.example.com/photo.jpg",
            "cdn.example.com/photo.jpg",
            "//cdn.example.com/photo.jpg",
        ] {
            assert!(!accepted(url), "{url} must be refused");
        }
    }

    #[test]
    fn loopback_and_private_addresses_are_refused() {
        for url in [
            // Each fixture's SUBJECT is a private address, so each line carries
            // the scanner's own per-line exemption.
            "https://127.0.0.1/photo.jpg", // public-safety: allow-private-ip
            "https://127.1.2.3/photo.jpg", // public-safety: allow-private-ip
            "https://10.0.0.5/photo.jpg",  // public-safety: allow-private-ip
            "https://172.16.4.4/photo.jpg", // public-safety: allow-private-ip
            "https://192.168.1.10/photo.jpg", // public-safety: allow-private-ip
            "https://169.254.169.254/latest/meta-data/", // public-safety: allow-private-ip
            "https://100.64.0.1/photo.jpg", // public-safety: allow-private-ip
            "https://0.0.0.0/photo.jpg",   // public-safety: allow-private-ip
            "https://[::1]/photo.jpg",     // public-safety: allow-private-ip
            "https://[fc00::1]/photo.jpg", // public-safety: allow-private-ip
            "https://[fe80::1]/photo.jpg", // public-safety: allow-private-ip
            "https://[::ffff:127.0.0.1]/photo.jpg", // public-safety: allow-private-ip
        ] {
            assert!(!accepted(url), "{url} must be refused");
        }
    }

    #[test]
    fn local_host_names_are_refused() {
        for url in [
            "https://localhost/photo.jpg",
            "https://LOCALHOST/photo.jpg",
            "https://api.localhost/photo.jpg",
            "https://printer.local/photo.jpg",
            "https://vault.internal/photo.jpg",
            "https://nas/photo.jpg",
        ] {
            assert!(!accepted(url), "{url} must be refused");
        }
    }

    #[test]
    fn userinfo_and_control_characters_are_refused() {
        for url in [
            // A userinfo URL: the `@` is the thing under test, not an address.
            // Assembled from fragments so the fixture is not itself an address.
            &format!("https://{}@cdn.example.com/photo.jpg", "user:pass"),
            "https://cdn.example.com/pho\nto.jpg",
            "https://cdn.example.com/pho\rto.jpg",
            "https://cdn.example.com/pho to.jpg",
            "",
        ] {
            assert!(!accepted(url), "{url:?} must be refused");
        }
    }

    #[test]
    fn surrounding_whitespace_is_trimmed_rather_than_refused() {
        // A trailing newline from a copy-paste is not an injection; an embedded
        // one is. The trim happens before the control-character scan, so the
        // harmless shape is accepted and normalised.
        assert_eq!(
            validate_public_media_url("https://cdn.example.com/a.jpg\n").expect("accepted"),
            "https://cdn.example.com/a.jpg"
        );
    }

    #[test]
    fn the_refusal_names_the_fix_and_carries_the_public_url_code() {
        let refusal = validate_public_media_url("http://localhost/photo.jpg")
            .expect_err("a loopback URL is refused");
        assert_eq!(refusal.code, RefusalCode::PublicUrlRequired);
        assert!(refusal.message.contains("https://"), "{}", refusal.message);
        assert!(refusal.remediation.is_some());
    }

    #[test]
    fn the_accepted_value_is_trimmed() {
        assert_eq!(
            validate_public_media_url("  https://cdn.example.com/a.jpg  ").expect("accepted"),
            "https://cdn.example.com/a.jpg"
        );
    }
}
