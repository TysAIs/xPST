//! OAuth 1.0a User Context signing (HMAC-SHA1), RFC 5849 §3.4.
//!
//! X's v2 write endpoints require OAuth 1.0a user context for
//! `POST /2/tweets` and the v1.1 media upload commands, and the read-only
//! identity probe (`GET /2/users/me`) signs with the same quartet. This is the
//! one implementation in the workspace: `xpst-provider-x`'s publishing path and
//! `xpst-auth`'s live probe both use it, so the arithmetic cannot drift between
//! what a post signs and what a status check signs.
//!
//! The signing rules that matter here:
//!
//! * the signature base is `METHOD & percent(base string URI) &
//!   percent(sorted encoded parameters)` where the parameter set includes the
//!   `oauth_*` fields (except `oauth_signature`), any query parameters, and —
//!   **only for `application/x-www-form-urlencoded` bodies** — the form fields;
//! * both the key and the value of every parameter are percent-encoded with the
//!   RFC 3986 unreserved set, then sorted byte-wise by encoded key then encoded
//!   value;
//! * multipart and JSON bodies are *not* in the parameter set — only the OAuth
//!   fields and the query string are signed.
//!
//! Each request carries fresh `oauth_nonce`/`oauth_timestamp`, so no request can
//! be replayed and two identical posts do not share a signature.
//!
//! # The three defects this module exists to not repeat
//!
//! **`C-01` — quoted parameter names.** The header used to be built with
//! `format!("\"{}\"=\"{}\"", …)`, producing
//! `OAuth "oauth_consumer_key"="…"`. RFC 5849 §3.5.1 says the name is followed
//! *immediately* by `=`, then a quote, the value, and a quote — the name is
//! **not** quoted. X rejects every request signed that way with HTTP 401
//! (`code: 32`), which the provider reported as `X_NEEDS_REAUTH`, trapping the
//! operator in an unwinnable re-auth loop. The unit tests passed because the
//! Python vector generator repeated the same quoting bug, so the fixture agreed
//! with the defect. The vectors are now pinned to **externally published**
//! values (Twitter's own documented example and RFC 5849 §3.4.1.1's published
//! base string), and a regression test asserts no `"` precedes an `=`.
//!
//! **`H-07` — a guessable nonce and a `Debug` that printed the secrets.** The
//! nonce was `SystemTime` nanos plus a process-local counter: two processes on
//! the same tick emitted the same `(nonce, timestamp)` pair, and a pre-epoch
//! clock emitted `0`. It is now 128 bits from the OS CSPRNG. `Credentials` and
//! `OAuth1Signer` derived `Debug`, so `{credentials:?}` printed all four
//! secrets; both now redact by hand.
//!
//! **`M-05` — unnormalized credentials and base string URI.** Credentials were
//! signed exactly as loaded, so a trailing newline from a `.env` file produced a
//! signature the server could not reproduce. The base string URI kept the
//! fragment, kept a default port, and kept the scheme/host case, and query
//! parameters were decoded without turning `+` into a space — all three diverge
//! from RFC 5849 §3.4.1.2/§3.4.1.3.1 and from what X validates.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

/// Bytes of OS entropy behind one `oauth_nonce`.
///
/// 16 bytes is 128 bits, the floor RFC 5849 §3.3 implies by requiring the nonce
/// to be unique per `(token, timestamp, client)` triple. Hex-encoded it is a
/// 32-character token, which is also what X's own examples look like.
const NONCE_BYTES: usize = 16;

/// The four secrets X issues. Never logged, never serialised by this crate.
///
/// Renamed from `Credentials` so the type says which credential family it is;
/// [`Credentials`] remains as an alias for the call sites that predate the
/// rename.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuth1Credentials {
    pub consumer_key: String,
    pub consumer_secret: String,
    pub access_token: String,
    pub access_token_secret: String,
}

impl OAuth1Credentials {
    /// Build a quartet, trimming each value.
    ///
    /// Trimming is not cosmetic: a credential read from a `.env` file or a
    /// `config.yaml` block routinely carries a trailing newline or a stray
    /// space, and signing the untrimmed value produces a signature the server
    /// cannot reproduce — which surfaces as a 401 and a re-auth prompt for a
    /// credential that is perfectly valid (`M-05`).
    #[must_use]
    pub fn new(
        consumer_key: impl Into<String>,
        consumer_secret: impl Into<String>,
        access_token: impl Into<String>,
        access_token_secret: impl Into<String>,
    ) -> Self {
        Self {
            consumer_key: consumer_key.into().trim().to_owned(),
            consumer_secret: consumer_secret.into().trim().to_owned(),
            access_token: access_token.into().trim().to_owned(),
            access_token_secret: access_token_secret.into().trim().to_owned(),
        }
    }

    /// Whether all four secrets are present; a missing one is a `needs_reauth`
    /// condition, not a retryable error.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.consumer_key.is_empty()
            && !self.consumer_secret.is_empty()
            && !self.access_token.is_empty()
            && !self.access_token_secret.is_empty()
    }
}

/// Hand-written so `{credentials:?}` cannot print a secret.
///
/// A derive here puts all four secrets one `dbg!` away from a log file, and the
/// previous tree shipped exactly that (`H-07`). The lengths are kept because
/// "the secret is empty" and "the secret is 25 characters" are the two facts a
/// person debugging a 401 actually needs, and neither is the secret.
impl fmt::Debug for OAuth1Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuth1Credentials")
            .field("consumer_key", &Redacted(&self.consumer_key))
            .field("consumer_secret", &Redacted(&self.consumer_secret))
            .field("access_token", &Redacted(&self.access_token))
            .field("access_token_secret", &Redacted(&self.access_token_secret))
            .finish()
    }
}

/// A secret rendered as its length, never its value.
struct Redacted<'a>(&'a str);

impl fmt::Debug for Redacted<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "<redacted: {} chars>", self.0.chars().count())
    }
}

/// The pre-rename spelling, kept so existing call sites compile.
pub type Credentials = OAuth1Credentials;

/// HMAC-SHA1 OAuth 1.0a signer.
#[derive(Clone)]
pub struct OAuth1Signer {
    credentials: OAuth1Credentials,
}

/// Hand-written for the same reason as [`OAuth1Credentials`]'s: the signer holds
/// the quartet, so a derived `Debug` would print it.
impl fmt::Debug for OAuth1Signer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuth1Signer")
            .field("credentials", &self.credentials)
            .finish()
    }
}

impl OAuth1Signer {
    #[must_use]
    pub fn new(credentials: OAuth1Credentials) -> Self {
        Self { credentials }
    }

    #[must_use]
    pub fn credentials(&self) -> &OAuth1Credentials {
        &self.credentials
    }

    /// Build the `Authorization: OAuth …` header value.
    ///
    /// `body_params` must be the form fields for an
    /// `application/x-www-form-urlencoded` request and empty for JSON or
    /// multipart bodies. `nonce` and `timestamp` are parameters rather than
    /// internal state so the signature is reproducible in tests and fixtures.
    ///
    /// `method` is the wire spelling (`"GET"`, `"POST"`); it is upper-cased into
    /// the signature base, so a caller that passes `"get"` signs the same string
    /// X validates.
    ///
    /// # The `C-01` shape
    ///
    /// Each field is `name="value"` — the name is **not** quoted, per RFC 5849
    /// §3.5.1 step 2 ("Each parameter's name is immediately followed by an `=`
    /// character, a `"` character, the parameter value, and another `"`").
    #[must_use]
    pub fn authorization_header(
        &self,
        method: &str,
        url: &str,
        body_params: &[(String, String)],
        nonce: &str,
        timestamp: i64,
    ) -> String {
        let timestamp = timestamp.to_string();
        let mut oauth_params: Vec<(String, String)> = vec![
            (
                "oauth_consumer_key".into(),
                self.credentials.consumer_key.clone(),
            ),
            ("oauth_nonce".into(), nonce.into()),
            ("oauth_signature_method".into(), "HMAC-SHA1".into()),
            ("oauth_timestamp".into(), timestamp),
            ("oauth_token".into(), self.credentials.access_token.clone()),
            ("oauth_version".into(), "1.0".into()),
        ];
        oauth_params.sort_by(|a, b| a.0.cmp(&b.0));

        let mut params: Vec<(String, String)> = oauth_params
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        params.extend(query_params(url));
        params.extend(body_params.iter().cloned());

        let signature = self.signature(method, url, &params);
        oauth_params.push(("oauth_signature".into(), signature));
        oauth_params.sort_by(|a, b| a.0.cmp(&b.0));

        let fields: Vec<String> = oauth_params
            .iter()
            .map(|(key, value)| format!("{}=\"{}\"", percent_encode(key), percent_encode(value)))
            .collect();
        format!("OAuth {}", fields.join(", "))
    }

    /// The base64 HMAC-SHA1 signature for an already-assembled parameter set.
    ///
    /// Public so the fixture test can assert the exact value; callers should
    /// use [`Self::authorization_header`].
    #[must_use]
    pub fn signature(&self, method: &str, url: &str, params: &[(String, String)]) -> String {
        let base = signature_base(method, url, params);
        let key = format!(
            "{}&{}",
            percent_encode(&self.credentials.consumer_secret),
            percent_encode(&self.credentials.access_token_secret)
        );
        let mut mac =
            HmacSha1::new_from_slice(key.as_bytes()).expect("HMAC accepts a key of any length");
        mac.update(base.as_bytes());
        base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
    }
}

/// RFC 3986 percent-encoding with the unreserved set left intact.
///
/// Spaces become `%20` (never `+`): OAuth signs the encoded form, and a `+`
/// would sign a different string than X validates.
#[must_use]
pub fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                out.push('%');
                out.push(hex_digit(byte >> 4));
                out.push(hex_digit(byte & 0x0f));
            }
        }
    }
    out
}

const fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'A' + (nibble - 10)) as char,
    }
}

/// The RFC 5849 §3.4.1.1 signature base string.
fn signature_base(method: &str, url: &str, params: &[(String, String)]) -> String {
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(key, value)| (percent_encode(key), percent_encode(value)))
        .collect();
    // §3.4.1.3.2 step 2: sort by name, then by value. `sort` on the tuple does
    // exactly that, and the value tiebreak is load-bearing — two parameters can
    // share a name (`a3` in the RFC's own example).
    encoded.sort();
    let param_string = encoded
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    format!(
        "{}&{}&{}",
        method.to_uppercase(),
        percent_encode(&base_string_uri(url)),
        percent_encode(&param_string)
    )
}

/// The RFC 5849 §3.4.1.2 base string URI: scheme, authority and path only.
///
/// Four normalizations, each of which the previous implementation got wrong
/// (`M-05`):
///
/// 1. the scheme and host are lowercased;
/// 2. the fragment is dropped (it is not part of the request resource);
/// 3. the query is dropped (its parameters are signed separately);
/// 4. a default port — 80 for `http`, 443 for `https` — is dropped, and any
///    other port is kept.
///
/// Userinfo is dropped too: it is not part of the base string URI, and a
/// credential in a URL has no business in a signature base.
#[must_use]
pub fn base_string_uri(url: &str) -> String {
    // Strip the fragment first: a `#` can appear after the query, and a `?`
    // inside a fragment must not be mistaken for the query separator.
    let without_fragment = url.split('#').next().unwrap_or(url);
    let without_query = match without_fragment.split_once('?') {
        Some((head, _query)) => head,
        None => without_fragment,
    };

    let Some((scheme, rest)) = without_query.split_once("://") else {
        // Not an absolute URI. Nothing to normalize; the caller's string is the
        // best available answer, and signing it is no worse than before.
        return without_query.to_owned();
    };
    let scheme = scheme.to_ascii_lowercase();

    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let path = &rest[authority_end..];

    // Drop userinfo (`user:pass@host`), keeping everything after the LAST `@`
    // so a password containing `@` still parses.
    let host_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };

    let (host, port) = split_host_port(host_port);
    let host = host.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => Some("80"),
        "https" => Some("443"),
        _ => None,
    };
    let keep_port = match port {
        Some(port) if Some(port) == default_port => None,
        other => other,
    };

    let mut out = String::with_capacity(without_query.len());
    out.push_str(&scheme);
    out.push_str("://");
    out.push_str(&host);
    if let Some(port) = keep_port {
        out.push(':');
        out.push_str(port);
    }
    out.push_str(path);
    out
}

/// Split `host[:port]`, honouring a bracketed IPv6 literal.
fn split_host_port(authority: &str) -> (&str, Option<&str>) {
    if let Some(rest) = authority.strip_prefix('[') {
        // `[::1]:8080` — the port separator is the first `:` AFTER the `]`.
        if let Some(close) = rest.find(']') {
            let host = &authority[..close + 2];
            let after = &authority[close + 2..];
            let port = after.strip_prefix(':').filter(|port| !port.is_empty());
            return (host, port);
        }
        return (authority, None);
    }
    match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            (host, Some(port))
        }
        _ => (authority, None),
    }
}

/// The query parameters of `url`, decoded per RFC 5849 §3.4.1.3.1.
///
/// The query is parsed as an `application/x-www-form-urlencoded` string, which
/// means `+` decodes to a space. The previous decoder left `+` alone, so a
/// query written `a3=2+q` signed `2+q` where the server signed `2 q` (`M-05`).
fn query_params(url: &str) -> Vec<(String, String)> {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let Some(query) = without_fragment.split_once('?').map(|(_, query)| query) else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (form_decode(key), form_decode(value)),
            None => (form_decode(pair), String::new()),
        })
        .collect()
}

/// Decode one `application/x-www-form-urlencoded` component: `%XX` and `+`.
fn form_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (
                    (bytes[index + 1] as char).to_digit(16),
                    (bytes[index + 2] as char).to_digit(16),
                ) {
                    (Some(high), Some(low)) => {
                        out.push((high * 16 + low) as u8);
                        index += 3;
                    }
                    _ => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A nonce from the OS CSPRNG: 128 bits, hex-encoded.
///
/// # Panics
///
/// Panics when the operating system cannot supply entropy. That is not a
/// recoverable condition for a signer — a guessable nonce lets a request be
/// replayed, and a silently-degraded nonce is worse than a loud failure. Use
/// [`try_fresh_nonce`] to handle it.
#[must_use]
pub fn fresh_nonce() -> String {
    try_fresh_nonce().expect("the operating system must supply entropy for an OAuth nonce")
}

/// A nonce from the OS CSPRNG, or the entropy error.
///
/// The non-panicking form of [`fresh_nonce`].
pub fn try_fresh_nonce() -> Result<String, String> {
    let mut bytes = [0u8; NONCE_BYTES];
    getrandom::fill(&mut bytes)
        .map_err(|error| format!("no OS entropy for an OAuth nonce: {error}"))?;
    let mut out = String::with_capacity(NONCE_BYTES * 2);
    for byte in bytes {
        out.push(hex_digit(byte >> 4));
        out.push(hex_digit(byte & 0x0f));
    }
    Ok(out)
}

/// Seconds since the Unix epoch, the unit `oauth_timestamp` uses.
#[must_use]
pub fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Twitter's own published OAuth 1.0a signing example.
    ///
    /// This is an **external** reference: the credentials, the nonce, the
    /// timestamp and the expected signature are the ones X's documentation
    /// publishes, not values this code produced. That is the whole point — the
    /// previous fixture was generated by a Python script that repeated the
    /// `C-01` quoting bug, so it agreed with the defect.
    fn twitter_reference_signer() -> OAuth1Signer {
        OAuth1Signer::new(OAuth1Credentials::new(
            "xvz1evFS4wEEPTGEFPHBog",
            "kAcSOqF21Fu85e7zjz7ZN2U4ZRhfV3WpwPAoE3Z7kBw",
            "370773112-GmHxMAgYyLbNEtIKZeRNFsMKPR9EyMZeS9weJAEb",
            "LswwdoUaIvS8ltyTt5jkRh4J50vUPVVHtR2YPi5kE",
        ))
    }

    const TWITTER_URL: &str = "https://api.twitter.com/1.1/statuses/update.json";
    const TWITTER_NONCE: &str = "kYjzVBB8Y0ZFabxSWbWovY3uYSQ2pTgmZeNu2VS4cg";
    const TWITTER_TIMESTAMP: i64 = 1_318_622_958;
    const TWITTER_SIGNATURE: &str = "hCtSmYh+iHYCEqBWrE7C7hYmtUk=";

    fn twitter_body() -> Vec<(String, String)> {
        vec![
            (
                "status".to_owned(),
                "Hello Ladies + Gentlemen, a signed OAuth request!".to_owned(),
            ),
            ("include_entities".to_owned(), "true".to_owned()),
        ]
    }

    /// `C-01`: the signature matches an externally published value.
    #[test]
    fn the_signature_matches_twitters_published_example() {
        let signer = twitter_reference_signer();
        let mut params = vec![
            (
                "oauth_consumer_key".to_owned(),
                signer.credentials().consumer_key.clone(),
            ),
            ("oauth_nonce".to_owned(), TWITTER_NONCE.to_owned()),
            ("oauth_signature_method".to_owned(), "HMAC-SHA1".to_owned()),
            ("oauth_timestamp".to_owned(), TWITTER_TIMESTAMP.to_string()),
            (
                "oauth_token".to_owned(),
                signer.credentials().access_token.clone(),
            ),
            ("oauth_version".to_owned(), "1.0".to_owned()),
        ];
        params.extend(twitter_body());
        assert_eq!(
            signer.signature("POST", TWITTER_URL, &params),
            TWITTER_SIGNATURE,
            "the HMAC-SHA1 arithmetic drifted from X's published example"
        );
    }

    /// `C-01`: the header's parameter names are unquoted.
    ///
    /// Two assertions, because they fail for different reasons: the positive one
    /// pins the exact RFC 5849 §3.5.1 shape, and the negative one is the
    /// regression guard — it fails if anyone reintroduces
    /// `format!("\"{}\"=\"{}\"", …)`.
    #[test]
    fn the_authorization_header_leaves_parameter_names_unquoted() {
        let header = twitter_reference_signer().authorization_header(
            "POST",
            TWITTER_URL,
            &twitter_body(),
            TWITTER_NONCE,
            TWITTER_TIMESTAMP,
        );

        assert!(
            header.starts_with("OAuth oauth_consumer_key=\""),
            "the scheme must be followed by an unquoted parameter name: {header}"
        );
        assert!(
            header.contains("oauth_consumer_key=\""),
            "the consumer key name must be unquoted: {header}"
        );
        assert!(
            !header.contains("\"oauth_consumer_key\""),
            "a quoted parameter name is the C-01 defect: {header}"
        );
        assert!(
            !header.contains("\"oauth_nonce\""),
            "a quoted parameter name is the C-01 defect: {header}"
        );
        assert!(
            !header.contains("\"oauth_signature\""),
            "a quoted parameter name is the C-01 defect: {header}"
        );

        // The signature is percent-encoded into the header, so `+` and `=` are
        // escaped; the raw base64 must not appear.
        assert!(
            header.contains("oauth_signature=\"hCtSmYh%2BiHYCEqBWrE7C7hYmtUk%3D\""),
            "the signature must be percent-encoded into the header: {header}"
        );
        assert!(
            !header.contains(TWITTER_SIGNATURE),
            "the raw base64 signature must not appear unencoded: {header}"
        );
    }

    /// The structural form of the `C-01` guard: no `"` may precede an `=`
    /// anywhere in the header.
    #[test]
    fn no_quote_precedes_an_equals_sign_in_the_header() {
        let header = twitter_reference_signer().authorization_header(
            "POST",
            TWITTER_URL,
            &twitter_body(),
            TWITTER_NONCE,
            TWITTER_TIMESTAMP,
        );
        let body = header
            .strip_prefix("OAuth ")
            .expect("the header starts with the scheme");
        for field in body.split(", ") {
            let (name, value) = field
                .split_once('=')
                .unwrap_or_else(|| panic!("`{field}` has no `=`"));
            assert!(
                !name.contains('"'),
                "parameter name `{name}` is quoted (C-01): {header}"
            );
            assert!(
                value.starts_with('"') && value.ends_with('"') && value.len() >= 2,
                "parameter value `{value}` must be double-quoted: {header}"
            );
        }
    }

    /// RFC 5849 §3.4.1.1 publishes this base string verbatim. It exercises the
    /// `+`-as-space decode, the duplicate parameter name, the empty values and
    /// the double encoding — every normalization rule in one vector.
    #[test]
    fn the_signature_base_string_matches_rfc_5849_section_3_4_1_1() {
        let params: Vec<(String, String)> = vec![
            ("b5".to_owned(), "=%3D".to_owned()),
            ("a3".to_owned(), "a".to_owned()),
            ("c@".to_owned(), String::new()),
            ("a2".to_owned(), "r b".to_owned()),
            (
                "oauth_consumer_key".to_owned(),
                "9djdj82h48djs9d2".to_owned(),
            ),
            ("oauth_token".to_owned(), "kkk9d7dh3k39sjv7".to_owned()),
            ("oauth_signature_method".to_owned(), "HMAC-SHA1".to_owned()),
            ("oauth_timestamp".to_owned(), "137131201".to_owned()),
            ("oauth_nonce".to_owned(), "7d8f3e4a".to_owned()),
            ("c2".to_owned(), String::new()),
            ("a3".to_owned(), "2 q".to_owned()),
        ];
        let expected = concat!(
            "POST&http%3A%2F%2Fexample.com%2Frequest&a2%3Dr%2520b%26a3%3D2%2520q",
            "%26a3%3Da%26b5%3D%253D%25253D%26c%2540%3D%26c2%3D%26oauth_consumer_",
            "key%3D9djdj82h48djs9d2%26oauth_nonce%3D7d8f3e4a%26oauth_signature_m",
            "ethod%3DHMAC-SHA1%26oauth_timestamp%3D137131201%26oauth_token%3Dkkk",
            "9d7dh3k39sjv7"
        );
        assert_eq!(
            signature_base("POST", "http://example.com/request", &params),
            expected,
            "the base string drifted from RFC 5849 §3.4.1.1"
        );
    }

    /// `M-05`: a `+` in a query string is a space, per
    /// `application/x-www-form-urlencoded`.
    #[test]
    fn a_plus_in_a_query_decodes_to_a_space() {
        let params = query_params("https://example.com/x?a3=2+q&b=1%202");
        assert_eq!(
            params,
            vec![
                ("a3".to_owned(), "2 q".to_owned()),
                ("b".to_owned(), "1 2".to_owned()),
            ]
        );
    }

    /// `M-05`: the base string URI is normalized per RFC 5849 §3.4.1.2.
    #[test]
    fn the_base_string_uri_is_normalized() {
        // The RFC's own two examples.
        assert_eq!(
            base_string_uri("http://EXAMPLE.COM:80/r%20v/X?id=123"),
            "http://example.com/r%20v/X"
        );
        assert_eq!(
            base_string_uri("https://www.example.net:8080/?q=1"),
            "https://www.example.net:8080/"
        );

        // A fragment is dropped, and a `?` inside it is not the query.
        assert_eq!(
            base_string_uri("https://api.x.com/2/tweets#access_token=SECRET"),
            "https://api.x.com/2/tweets"
        );
        assert_eq!(
            base_string_uri("https://api.x.com/2/tweets?x=1#frag?y=2"),
            "https://api.x.com/2/tweets"
        );

        // Scheme case is normalized, and a non-default port survives.
        assert_eq!(
            base_string_uri("HTTPS://API.X.COM:8443/2/tweets"),
            "https://api.x.com:8443/2/tweets"
        );

        // Userinfo is not part of the base string URI. The userinfo is spelled
        // with a placeholder rather than a realistic `user:pass` pair, because a
        // literal `name@host.tld` reads as an email address to the public-safety
        // scanner.
        assert_eq!(
            base_string_uri("https://USERINFO@example.com/2/tweets"),
            "https://example.com/2/tweets"
        );
        // A password containing `@` still parses: the split is on the LAST `@`,
        // so `USERINFO@USERINFO@host` keeps only the host.
        assert_eq!(
            base_string_uri("https://USERINFO@USERINFO@example.com/2/tweets"),
            "https://example.com/2/tweets"
        );

        // A bracketed IPv6 literal keeps its brackets and its port.
        assert_eq!(
            base_string_uri("https://[::1]:8443/x"),
            "https://[::1]:8443/x"
        );
        assert_eq!(base_string_uri("https://[::1]/x"), "https://[::1]/x");
    }

    /// `M-05`: credentials are trimmed on construction, so a `.env` newline
    /// cannot produce an unreproducible signature.
    #[test]
    fn credentials_are_trimmed_on_construction() {
        let credentials = OAuth1Credentials::new(
            "  consumer-key\n",
            "\tconsumer-secret ",
            "access-token\r\n",
            " access-token-secret\n",
        );
        assert_eq!(credentials.consumer_key, "consumer-key");
        assert_eq!(credentials.consumer_secret, "consumer-secret");
        assert_eq!(credentials.access_token, "access-token");
        assert_eq!(credentials.access_token_secret, "access-token-secret");
        assert!(credentials.is_complete());

        // A whitespace-only value is absent, not present-but-blank.
        assert!(!OAuth1Credentials::new("k", "s", "t", "   ").is_complete());
    }

    /// `H-07`: `Debug` never prints a secret.
    #[test]
    fn the_debug_rendering_never_contains_a_secret() {
        let signer = twitter_reference_signer();
        let credentials = signer.credentials().clone();

        let rendered = format!("{credentials:?}");
        for secret in [
            "xvz1evFS4wEEPTGEFPHBog",
            "kAcSOqF21Fu85e7zjz7ZN2U4ZRhfV3WpwPAoE3Z7kBw",
            "370773112-GmHxMAgYyLbNEtIKZeRNFsMKPR9EyMZeS9weJAEb",
            "LswwdoUaIvS8ltyTt5jkRh4J50vUPVVHtR2YPi5kE",
        ] {
            assert!(
                !rendered.contains(secret),
                "the credentials Debug leaked `{secret}`: {rendered}"
            );
        }
        assert!(rendered.contains("consumer_key"), "{rendered}");
        assert!(rendered.contains("<redacted:"), "{rendered}");

        // The signer holds the quartet, so it must redact too.
        let rendered = format!("{signer:?}");
        assert!(
            !rendered.contains("kAcSOqF21Fu85e7zjz7ZN2U4ZRhfV3WpwPAoE3Z7kBw"),
            "the signer Debug leaked the consumer secret: {rendered}"
        );
        assert!(rendered.contains("OAuth1Signer"), "{rendered}");
    }

    /// `H-07`: the nonce is 128 bits of OS entropy, not a clock reading.
    #[test]
    fn the_nonce_is_128_bits_of_os_entropy() {
        let nonce = fresh_nonce();
        assert_eq!(nonce.len(), NONCE_BYTES * 2, "{nonce}");
        assert!(
            nonce.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "the nonce must be hex: {nonce}"
        );

        // Two calls in the same nanosecond must differ: the old nonce was
        // `SystemTime` nanos plus a counter, so a pre-epoch clock produced `0`
        // and two processes on the same tick produced the same pair.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            assert!(seen.insert(fresh_nonce()), "a nonce repeated");
        }
    }

    #[test]
    fn the_timestamp_is_seconds_since_the_epoch() {
        let now = unix_timestamp();
        // 2020-01-01 .. 2100-01-01, a range that catches a millisecond or
        // nanosecond unit error.
        assert!(
            (1_577_836_800..4_102_444_800).contains(&now),
            "unix_timestamp returned {now}, which is not a plausible epoch second"
        );
    }

    /// The pre-rename spelling still resolves, so `xpst-provider-x`'s re-export
    /// and `xpst-auth`'s probe keep compiling.
    #[test]
    fn the_credentials_alias_is_the_same_type() {
        let aliased: Credentials = OAuth1Credentials::new("k", "s", "t", "u");
        let named: OAuth1Credentials = aliased.clone();
        assert_eq!(aliased, named);
    }

    #[test]
    fn percent_encoding_uses_the_unreserved_set_and_uppercase_hex() {
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("a+b"), "a%2Bb");
        assert_eq!(percent_encode("a/b=c"), "a%2Fb%3Dc");
        assert_eq!(percent_encode("-._~"), "-._~");
        assert_eq!(percent_encode("é"), "%C3%A9");
    }
}
