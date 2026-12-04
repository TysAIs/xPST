//! OAuth 1.0a User Context signing (HMAC-SHA1), RFC 5849 §3.4.
//!
//! X's v2 endpoints accept **either** an OAuth 2.0 bearer token **or** the
//! OAuth 1.0a user-context quartet (`api_key`, `api_secret`, `access_token`,
//! `access_token_secret`). `xpst connect x` writes the quartet, so a real X
//! account's `auth status` probe has to sign `GET /2/users/me` with it —
//! `XUploader._check_health_api_v2` does exactly that through
//! `authlib.integrations.httpx_client.AsyncOAuth1Client`.
//!
//! This is a second implementation of the same arithmetic `xpst-provider-x`
//! already ships for `POST /2/tweets`. It is duplicated rather than shared
//! because `xpst-provider-x` is a *destination* crate (it carries the media
//! upload graph, the cost model and the duplicate rule) and `xpst-verify` is
//! the read-only smoke: depending on the destination crate from the smoke would
//! put a publisher in the smoke's dependency graph, which is the one property
//! that crate's manifest comment promises it does not have. The arithmetic is
//! pinned against vectors produced independently by Python's `hmac`/`hashlib`
//! (`tests/oauth1_vectors.rs`), not against this implementation's own output.
//!
//! The signing rules that matter here:
//!
//! * the signature base is `METHOD & percent(url without query) &
//!   percent(sorted encoded parameters)` where the parameter set includes the
//!   `oauth_*` fields (except `oauth_signature`) and any query parameters;
//! * both the key and the value of every parameter are percent-encoded with the
//!   RFC 3986 unreserved set, then sorted byte-wise by encoded key then encoded
//!   value;
//! * a JSON body is *not* in the parameter set — only the OAuth fields and the
//!   query string are signed.
//!
//! Each request carries a fresh `oauth_nonce`/`oauth_timestamp`, so no request
//! can be replayed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

static NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The four secrets X issues for OAuth 1.0a user context.
///
/// Never logged, never serialised: [`Credentials`] has no `Serialize` impl and
/// its `Debug` redacts every field, so a future edit that formats a request
/// cannot leak one.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    /// `accounts.x.api_key`.
    pub consumer_key: String,
    /// `accounts.x.api_secret`.
    pub consumer_secret: String,
    /// `accounts.x.access_token`.
    pub access_token: String,
    /// `accounts.x.access_token_secret`.
    pub access_token_secret: String,
}

impl Credentials {
    /// Build the quartet.
    #[must_use]
    pub fn new(
        consumer_key: impl Into<String>,
        consumer_secret: impl Into<String>,
        access_token: impl Into<String>,
        access_token_secret: impl Into<String>,
    ) -> Self {
        Self {
            consumer_key: consumer_key.into(),
            consumer_secret: consumer_secret.into(),
            access_token: access_token.into(),
            access_token_secret: access_token_secret.into(),
        }
    }

    /// Whether all four secrets are present.
    ///
    /// `_check_health_api_v2` uses `all(getattr(x_config, field, "") for field
    /// in (...))`, i.e. Python truthiness — an empty string is missing, and so
    /// is whitespace-only text once it has been stripped by the config reader.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.consumer_key.trim().is_empty()
            && !self.consumer_secret.trim().is_empty()
            && !self.access_token.trim().is_empty()
            && !self.access_token_secret.trim().is_empty()
    }
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("consumer_key", &"***")
            .field("consumer_secret", &"***")
            .field("access_token", &"***")
            .field("access_token_secret", &"***")
            .finish()
    }
}

/// HMAC-SHA1 OAuth 1.0a signer.
#[derive(Debug, Clone)]
pub struct OAuth1Signer {
    credentials: Credentials,
}

impl OAuth1Signer {
    /// Build a signer for one credential quartet.
    #[must_use]
    pub fn new(credentials: Credentials) -> Self {
        Self { credentials }
    }

    /// The quartet this signer signs with.
    #[must_use]
    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// The `Authorization: OAuth …` header value for a GET.
    ///
    /// `nonce` and `timestamp` are parameters rather than internal state so the
    /// signature is reproducible in tests and fixtures.
    #[must_use]
    pub fn authorization_header(
        &self,
        method: &str,
        url: &str,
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

        let mut params: Vec<(String, String)> = oauth_params.clone();
        params.extend(query_params(url));

        let signature = self.signature(method, url, &params);
        oauth_params.push(("oauth_signature".into(), signature));
        oauth_params.sort_by(|a, b| a.0.cmp(&b.0));

        let fields: Vec<String> = oauth_params
            .iter()
            .map(|(key, value)| {
                format!("\"{}\"=\"{}\"", percent_encode(key), percent_encode(value))
            })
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

fn signature_base(method: &str, url: &str, params: &[(String, String)]) -> String {
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(key, value)| (percent_encode(key), percent_encode(value)))
        .collect();
    encoded.sort();
    let param_string = encoded
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    let base_url = url.split('?').next().unwrap_or(url);
    format!(
        "{}&{}&{}",
        method.to_uppercase(),
        percent_encode(base_url),
        percent_encode(&param_string)
    )
}

/// The query parameters of a URL, decoded, as `(name, value)` pairs.
///
/// `GET /2/users/me` carries none, but the signer is a general RFC 5849
/// implementation and a query string that is silently dropped from the
/// signature is the classic OAuth 1.0a bug.
fn query_params(url: &str) -> Vec<(String, String)> {
    let Some((_, query)) = url.split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(name), percent_decode(value))
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16);
                let low = (bytes[index + 2] as char).to_digit(16);
                match (high, low) {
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
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A fresh `oauth_nonce`: 32 hex digits of nanoseconds plus a counter.
#[must_use]
pub fn fresh_nonce() -> String {
    let counter = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{nanos:032x}{counter:016x}")
}

/// The current epoch second, for `oauth_timestamp`.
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

    fn signer() -> OAuth1Signer {
        OAuth1Signer::new(Credentials::new(
            "xvz1evFS4wEEPTGEFPHBog",
            "kAcSOqF21Fu85e7zjz7ZN2U4ZRhfV3WpwPAoE3Z7kBw",
            "370773112-GmHxMAgYyLbNEtIKZeRNFsMKPR9EyMZeS9weJAEb",
            "LswwdoUaIvS8ltyTt5jkRh4J50vUPVVHtR2YPi5kE",
        ))
    }

    /// The RFC 5849 §3.4.1 worked example, which is the vector every OAuth 1.0a
    /// implementation is checked against. If this passes, the arithmetic is
    /// right; the X-specific vectors in `tests/oauth1_vectors.rs` then pin the
    /// exact header X receives.
    #[test]
    fn the_rfc_5849_worked_example_signs() {
        let signer = signer();
        let params: Vec<(String, String)> = vec![
            ("oauth_consumer_key".into(), "xvz1evFS4wEEPTGEFPHBog".into()),
            (
                "oauth_nonce".into(),
                "kYjzVBB8Y0ZFabxSWbWovY3uYSQ2pTgmZeNu2VS4cg".into(),
            ),
            ("oauth_signature_method".into(), "HMAC-SHA1".into()),
            ("oauth_timestamp".into(), "1318622958".into()),
            (
                "oauth_token".into(),
                "370773112-GmHxMAgYyLbNEtIKZeRNFsMKPR9EyMZeS9weJAEb".into(),
            ),
            ("oauth_version".into(), "1.0".into()),
            (
                "status".into(),
                "Hello Ladies + Gentlemen, a signed OAuth request!".into(),
            ),
            ("include_entities".into(), "true".into()),
        ];
        let signature = signer.signature(
            "POST",
            "https://api.twitter.com/1.1/statuses/update.json?include_entities=true",
            &params,
        );
        assert_eq!(signature, "hCtSmYh+iHYCEqBWrE7C7hYmtUk=");
    }

    #[test]
    fn percent_encoding_uses_the_unreserved_set() {
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("a+b"), "a%2Bb");
        assert_eq!(percent_encode("a/b"), "a%2Fb");
        assert_eq!(percent_encode("AZaz09-._~"), "AZaz09-._~");
        assert_eq!(percent_encode("é"), "%C3%A9");
    }

    #[test]
    fn a_query_string_is_part_of_the_signature() {
        let signer = signer();
        let bare = signer.signature("GET", "https://api.twitter.com/2/users/me", &[]);
        let with_query = signer.signature(
            "GET",
            "https://api.twitter.com/2/users/me?user.fields=id",
            &[("user.fields".into(), "id".into())],
        );
        assert_ne!(bare, with_query);
    }

    #[test]
    fn the_header_carries_every_oauth_field_and_no_secret_in_debug() {
        let signer = signer();
        let header = signer.authorization_header(
            "GET",
            "https://api.twitter.com/2/users/me",
            "nonce-value",
            1_700_000_000,
        );
        assert!(header.starts_with("OAuth "));
        for field in [
            "oauth_consumer_key",
            "oauth_nonce",
            "oauth_signature_method",
            "oauth_timestamp",
            "oauth_token",
            "oauth_version",
            "oauth_signature",
        ] {
            assert!(
                header.contains(field),
                "header is missing {field}: {header}"
            );
        }
        assert!(!format!("{:?}", signer.credentials()).contains("kAcSOqF21"));
        assert!(!format!("{signer:?}").contains("kAcSOqF21"));
    }

    #[test]
    fn an_incomplete_quartet_is_not_complete() {
        let mut credentials = signer().credentials().clone();
        assert!(credentials.is_complete());
        credentials.access_token_secret = "   ".into();
        assert!(!credentials.is_complete());
    }
}
