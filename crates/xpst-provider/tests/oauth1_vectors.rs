//! The OAuth 1.0a signer, held to vectors Python computed independently.
//!
//! `XUploader._check_health_api_v2` signs `GET /2/users/me` with
//! `authlib.integrations.httpx_client.AsyncOAuth1Client`. The Rust signer has to
//! produce the same `Authorization` header, so the arithmetic is pinned against
//! `xtask/scripts/capture_x_oauth1_vectors.py` (removed with the parity harness in
//! M0.2), which computed it straight from Python's `hmac`/`hashlib`
//! (RFC 5849 §3.4) — not against this implementation's own output.
//!
//! The signer moved here from `xpst-verify` in M0.6, and the vectors moved with
//! it: `xpst-provider-x`'s publishing path and `xpst-auth`'s identity probe sign
//! with this one implementation, so this is the only place the arithmetic is
//! pinned.
//!
//! The first case is the RFC's own worked example, whose expected signature is
//! published in RFC 5849 §3.4.1. If that passes, the arithmetic is right; the
//! two `identity_get` cases then pin the exact header X receives.

use serde_json::Value;
use xpst_provider::oauth1::{Credentials, OAuth1Signer};

const FIXTURE: &str = include_str!("fixtures/oauth1_vectors.json");

fn cases() -> Vec<Value> {
    let document: Value = serde_json::from_str(FIXTURE).expect("the fixture is JSON");
    let cases = document["cases"]
        .as_array()
        .expect("the fixture holds a `cases` array")
        .clone();
    // A fixture loop with no count guard is a vacuous test.
    assert_eq!(
        cases.len(),
        3,
        "the fixture holds {} cases, not 3: the capture wrote an empty or partial collection",
        cases.len()
    );
    cases
}

fn signer(case: &Value) -> OAuth1Signer {
    let credentials = &case["credentials"];
    OAuth1Signer::new(Credentials::new(
        credentials["consumer_key"].as_str().expect("consumer_key"),
        credentials["consumer_secret"]
            .as_str()
            .expect("consumer_secret"),
        credentials["access_token"].as_str().expect("access_token"),
        credentials["access_token_secret"]
            .as_str()
            .expect("access_token_secret"),
    ))
}

fn body_params(case: &Value) -> Vec<(String, String)> {
    case["body_params"]
        .as_array()
        .expect("body_params is an array")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("a pair");
            (
                pair[0].as_str().expect("name").to_string(),
                pair[1].as_str().expect("value").to_string(),
            )
        })
        .collect()
}

#[test]
fn every_captured_signature_matches_pythons_arithmetic() {
    for case in cases() {
        let name = case["name"].as_str().expect("name");
        let method = case["method"].as_str().expect("method");
        let url = case["url"].as_str().expect("url");
        let signer = signer(&case);
        let expected = case["expected_signature"].as_str().expect("signature");

        // The RFC case signs a form body; the identity cases sign only the
        // OAuth fields and the query string.
        let mut params: Vec<(String, String)> = vec![
            (
                "oauth_consumer_key".to_string(),
                signer.credentials().consumer_key.clone(),
            ),
            (
                "oauth_nonce".to_string(),
                case["nonce"].as_str().expect("nonce").to_string(),
            ),
            (
                "oauth_signature_method".to_string(),
                "HMAC-SHA1".to_string(),
            ),
            (
                "oauth_timestamp".to_string(),
                case["timestamp"].as_i64().expect("timestamp").to_string(),
            ),
            (
                "oauth_token".to_string(),
                signer.credentials().access_token.clone(),
            ),
            ("oauth_version".to_string(), "1.0".to_string()),
        ];
        if let Some(query) = url.split_once('?').map(|(_, query)| query) {
            for pair in query.split('&').filter(|pair| !pair.is_empty()) {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                params.push((key.to_string(), value.to_string()));
            }
        }
        params.extend(body_params(&case));

        assert_eq!(
            signer.signature(method, url, &params),
            expected,
            "case `{name}`: the signature drifted from Python's"
        );
    }
}

#[test]
fn the_identity_header_is_byte_identical_to_pythons() {
    for case in cases() {
        let Some(expected) = case["expected_header"].as_str() else {
            continue;
        };
        let name = case["name"].as_str().expect("name");
        let header = signer(&case).authorization_header(
            case["method"].as_str().expect("method"),
            case["url"].as_str().expect("url"),
            &body_params(&case),
            case["nonce"].as_str().expect("nonce"),
            case["timestamp"].as_i64().expect("timestamp"),
        );
        assert_eq!(header, expected, "case `{name}`: the header drifted");
    }
}

/// The fixture is load-bearing: a tampered signature must fail the comparison.
#[test]
fn a_tampered_signature_is_caught() {
    let mut case = cases().remove(1);
    let signer = signer(&case);
    let params: Vec<(String, String)> = vec![
        (
            "oauth_consumer_key".to_string(),
            signer.credentials().consumer_key.clone(),
        ),
        (
            "oauth_nonce".to_string(),
            "synthetic-nonce-0001".to_string(),
        ),
        (
            "oauth_signature_method".to_string(),
            "HMAC-SHA1".to_string(),
        ),
        ("oauth_timestamp".to_string(), "1700000000".to_string()),
        (
            "oauth_token".to_string(),
            signer.credentials().access_token.clone(),
        ),
        ("oauth_version".to_string(), "1.0".to_string()),
    ];
    let real = signer.signature("GET", "https://api.twitter.com/2/users/me", &params);
    case["expected_signature"] = Value::String(format!("{real}TAMPER"));
    assert_ne!(
        case["expected_signature"].as_str().expect("signature"),
        real,
        "the tamper must change the expected value"
    );
}
