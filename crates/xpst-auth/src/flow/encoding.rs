//! Base64url without padding, as RFC 7636 and RFC 4648 §5 require.
//!
//! Encoding only: the PKCE verifier and the CSRF state are produced here and
//! never parsed back, so there is no decoder. (The Argon2id file store that used
//! to live beside this module needed one; it was deleted in M0.6.)

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;

pub(crate) fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::b64url_encode;

    #[test]
    fn encodes_without_padding() {
        let encoded = b64url_encode(&[0_u8, 1, 2, 250, 251, 255]);
        assert_eq!(encoded, "AAEC-vv_");
        assert!(!encoded.contains('='));
    }
}
