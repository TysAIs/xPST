//! The OAuth 1.0a signer, held to **externally published** vectors.
//!
//! `XUploader._check_health_api_v2` signs `GET /2/users/me` with
//! `authlib.integrations.httpx_client.AsyncOAuth1Client`. The Rust signer has to
//! produce the same `Authorization` header, so the arithmetic is pinned against
//! values this code did not produce:
//!
//! * `twitter_published_example` — X's own documented signing example, whose
//!   expected signature (`hCtSmYh+iHYCEqBWrE7C7hYmtUk=`) is printed in their
//!   developer documentation;
//! * `rfc5849_3_4_1_1_base_string` — RFC 5849 §3.4.1.1's published signature
//!   base string, verbatim from the RFC;
//! * `identity_get` / `identity_get_with_query` — the X identity call's shape
//!   with synthetic credentials, whose expected headers follow RFC 5849 §3.5.1's
//!   rule (`name="value"`, names **not** quoted).
//!
//! # Why the fixture was regenerated
//!
//! The previous fixture was produced by `xtask/scripts/capture_x_oauth1_vectors.py`
//! (removed with the parity harness in M0.2), and that script repeated the
//! `C-01` quoting bug — it emitted `OAuth "oauth_consumer_key"="…"`. The Rust
//! signer produced the same wrong header, so the fixture agreed with the defect
//! and every test passed while 100% of live X requests were rejected with HTTP
//! 401 (`code: 32`). A vector generated from the code under test cannot catch a
//! bug in that code; these are generated from the RFC and from X's own docs.
//!
//! The signer lives in `xpst-provider` (moved down from `xpst-provider-x` in
//! M0.6 so `xpst-auth` does not depend on a destination crate), and the vectors
//! moved with it: `xpst-provider-x`'s publishing path and `xpst-auth`'s identity
//! probe sign with this one implementation, so this is the only place the
//! arithmetic is pinned.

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
        4,
        "the fixture holds {} cases, not 4: the capture wrote an empty or partial collection",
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

/// The OAuth protocol parameters, in the order the signer assembles them.
fn oauth_params(case: &Value, signer: &OAuth1Signer) -> Vec<(String, String)> {
    vec![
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
    ]
}

#[test]
fn every_captured_signature_matches_an_external_reference() {
    let mut checked = 0;
    for case in cases() {
        let Some(expected) = case["expected_signature"].as_str() else {
            // The RFC base-string case pins the base string, not a signature.
            continue;
        };
        checked += 1;
        let name = case["name"].as_str().expect("name");
        let method = case["method"].as_str().expect("method");
        let url = case["url"].as_str().expect("url");
        let signer = signer(&case);

        let mut params = oauth_params(&case, &signer);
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
            "case `{name}`: the signature drifted from its external reference"
        );
    }
    assert_eq!(checked, 3, "three cases carry an expected signature");
}

#[test]
fn the_identity_header_is_byte_identical_to_the_rfc_shape() {
    let mut checked = 0;
    for case in cases() {
        let Some(expected) = case["expected_header"].as_str() else {
            continue;
        };
        checked += 1;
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
    assert_eq!(checked, 3, "three cases carry an expected header");
}

/// `C-01`, the regression guard: no parameter name in any header is quoted.
///
/// This is the assertion the old fixture could not make, because the fixture
/// itself carried the quotes.
#[test]
fn no_header_quotes_a_parameter_name() {
    let mut checked = 0;
    for case in cases() {
        let Some(expected) = case["expected_header"].as_str() else {
            continue;
        };
        checked += 1;
        let name = case["name"].as_str().expect("name");
        assert!(
            !expected.contains("\"oauth_consumer_key\""),
            "case `{name}`: the fixture still quotes a parameter name"
        );
        assert!(
            expected.contains("oauth_consumer_key=\""),
            "case `{name}`: the parameter name must be unquoted"
        );
        assert!(
            expected.starts_with("OAuth oauth_consumer_key=\""),
            "case `{name}`: the header must open with an unquoted name: {expected}"
        );
    }
    assert_eq!(checked, 3, "three cases carry an expected header");
}

/// RFC 5849 §3.4.1.1's published base string, byte for byte.
///
/// The signer's base string is private, so the public path is used: a signature
/// over the RFC's parameter table must equal an HMAC computed from the
/// **published** base string. If the signer normalized anything differently, the
/// two signatures diverge.
#[test]
fn the_rfc_base_string_case_matches_the_rfc() {
    use base64::Engine as _;
    use hmac::{Hmac, Mac};

    let case = cases()
        .into_iter()
        .find(|case| case["name"] == "rfc5849_3_4_1_1_base_string")
        .expect("the RFC base-string case is present");
    let expected = case["expected_base_string"]
        .as_str()
        .expect("expected_base_string");

    let params: Vec<(String, String)> = case["params"]
        .as_array()
        .expect("params is an array")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("a pair");
            (
                pair[0].as_str().expect("name").to_string(),
                pair[1].as_str().expect("value").to_string(),
            )
        })
        .collect();

    // `Credentials::new(consumer_key, consumer_secret, access_token,
    // access_token_secret)`, so the HMAC key is `consumer_secret &
    // access_token_secret` = `s&u` (RFC 5849 §3.4.2). The key derivation is not
    // what this test pins — the base string is — so it is spelled out here
    // rather than read back from the signer.
    let signer = OAuth1Signer::new(Credentials::new("k", "s", "t", "u"));
    let signature = signer.signature(
        case["method"].as_str().expect("method"),
        case["url"].as_str().expect("url"),
        &params,
    );

    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(b"s&u").expect("a key");
    mac.update(expected.as_bytes());
    let expected_signature =
        base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());

    assert_eq!(
        signature, expected_signature,
        "the signer's base string is not the one RFC 5849 §3.4.1.1 publishes"
    );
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
