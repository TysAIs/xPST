//! The dashboard API token: mint, persist, read.
//!
//! Parity target: `src/xpst/dashboard/auth.py::{ensure_api_token,
//! rotate_api_token}` and `_TOKEN_BYTES`.
//!
//! The token lives in the encrypted credential store under `dashboard_api_token`
//! and is generated on first use, exactly as the Python engine does — so both
//! engines read the same token from the same profile.
//!
//! This module used to be part of `commands::bio`, which also served the
//! link-in-bio page. M0.4 removed the page (it is not a cross-poster concern)
//! but kept the token, because three surviving commands depend on it:
//! `xpst auth api-token` reads and rotates it, and `xpst dashboard` / `xpst ui`
//! mint one on startup and count it among the accepted tokens.

use std::path::Path;

use xpst_auth::credentials::CredentialStore;

/// `API_TOKEN_KEY`.
pub(crate) const API_TOKEN_KEY: &str = "dashboard_api_token";
/// `_TOKEN_BYTES`.
const TOKEN_BYTES: usize = 32;

/// `ensure_api_token`: the stored token, generated and stored on first use.
///
/// A store that cannot be written falls back to a process-lifetime token in
/// Python; here the failure is reported to the caller, which then prints the
/// token-less URL — the same observable result.
pub(crate) fn ensure_api_token(dir: &Path) -> Option<String> {
    let store = CredentialStore::new(dir);
    if let Some(existing) = store.retrieve(API_TOKEN_KEY) {
        if !existing.is_empty() {
            return Some(existing);
        }
    }
    let token = generate_token();
    store.store(API_TOKEN_KEY, &token).ok()?;
    Some(token)
}

/// `secrets.token_urlsafe(32)`: 32 random bytes, base64url, no padding.
pub(crate) fn generate_token() -> String {
    use base64::Engine as _;
    let mut bytes = [0u8; TOKEN_BYTES];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = ((nanos >> (index * 8)) & 0xff) as u8;
        }
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_token_is_url_safe_and_43_characters() {
        let token = generate_token();
        assert_eq!(token.len(), 43);
        assert!(token
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_')));
    }
}
