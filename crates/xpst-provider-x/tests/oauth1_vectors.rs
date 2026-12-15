//! OAuth 1.0a signatures pinned against an independent implementation.
//!
//! `scripts/capture_x_oauth1_vectors.py` computed each signature with Python's
//! `hmac`/`hashlib` directly from RFC 5849 — it shares no code with this crate —
//! and the committed fixture is its output. This test asserts the full header
//! string, so parameter sorting, percent-encoding and base64 are all covered by
//! one comparison per case.
//!
//! The capture script was removed with the parity harness (M0.2), so the fixture
//! is frozen; a diff now means the fixture was hand-edited or the signer changed.
//!
//! **M1.2 regenerated it** (Ruling 3): the media cases signed the sunset
//! `upload.twitter.com/1.1/media/upload.json` URL, and the v2 migration moved
//! every media call to `api.x.com/2`. The four cases are now the four calls the
//! client actually makes — `POST /2/tweets`, `POST /2/media/upload/initialize`,
//! `POST /2/media/upload/{id}/append` (the id is in the path, so nothing is in
//! the signature base) and `GET /2/media/upload?command=STATUS` (whose query
//! string *is* in the base). The signatures were recomputed from RFC 5849 with
//! Python's own `hmac`/`hashlib`, not from this crate.

use serde_json::Value;
use xpst_provider::oauth1::OAuth1Signer;
use xpst_provider_x::Credentials;

fn fixture() -> Value {
    let raw = include_str!("fixtures/oauth1_vectors.json");
    serde_json::from_str(raw).expect("oauth1 fixture is valid JSON")
}

#[test]
fn signatures_match_the_python_rfc5849_reference() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 4, "fixture case count changed");

    for case in cases {
        let name = case["name"].as_str().unwrap_or("unnamed");
        let credentials = &case["credentials"];
        let signer = OAuth1Signer::new(Credentials::new(
            credentials["consumer_key"].as_str().unwrap(),
            credentials["consumer_secret"].as_str().unwrap(),
            credentials["access_token"].as_str().unwrap(),
            credentials["access_token_secret"].as_str().unwrap(),
        ));
        let body_params: Vec<(String, String)> = case["body_params"]
            .as_array()
            .expect("body_params array")
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().unwrap().to_string(),
                    pair[1].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let nonce = case["nonce"].as_str().unwrap();
        let timestamp = case["timestamp"].as_i64().unwrap();
        let url = case["url"].as_str().unwrap();

        let method = case["method"].as_str().unwrap_or("POST");
        let header = signer.authorization_header(method, url, &body_params, nonce, timestamp);
        assert_eq!(
            header,
            case["expected_header"].as_str().unwrap(),
            "header mismatch for {name}"
        );

        let mut params = vec![
            (
                "oauth_consumer_key".to_string(),
                credentials["consumer_key"].as_str().unwrap().to_string(),
            ),
            ("oauth_nonce".to_string(), nonce.to_string()),
            (
                "oauth_signature_method".to_string(),
                "HMAC-SHA1".to_string(),
            ),
            ("oauth_timestamp".to_string(), timestamp.to_string()),
            (
                "oauth_token".to_string(),
                credentials["access_token"].as_str().unwrap().to_string(),
            ),
            ("oauth_version".to_string(), "1.0".to_string()),
        ];
        // The signer reads the query string from the URL itself, so the
        // expected base must include it too — that is the whole point of the
        // STATUS case.
        if let Some((_, query)) = url.split_once('?') {
            for pair in query.split('&') {
                if let Some((name, value)) = pair.split_once('=') {
                    params.push((name.to_string(), value.to_string()));
                }
            }
        }
        params.extend(body_params);
        assert_eq!(
            signer.signature(method, url, &params),
            case["expected_signature"].as_str().unwrap(),
            "signature mismatch for {name}"
        );
    }
}

#[test]
fn nonces_do_not_repeat_within_a_process() {
    let first = xpst_provider::oauth1::fresh_nonce();
    let second = xpst_provider::oauth1::fresh_nonce();
    assert_ne!(first, second);
}
