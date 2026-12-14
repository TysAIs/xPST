//! The one place a socket is opened.
//!
//! [`Transport`] is a trait so the orchestration can be driven by fakes in
//! tests (no network in the test suite), and [`HttpTransport`] is the only
//! implementation that talks to a provider. It sends exactly one request and
//! returns what came back; it has no retry, no redirect-following into a login
//! wall, and no credential persistence.
//!
//! Transport errors are summarised without the URL: a Graph endpoint carries an
//! account id in its path, and the report must not.

use std::time::Duration;

use crate::probe::classify::Attempt;
use crate::probe::platform::{Method, Request};

/// Send one request and say what happened.
pub trait Transport {
    /// Perform the request once. Never retries.
    fn send(&self, request: &Request, timeout: Duration) -> Attempt;
}

/// The real HTTP transport.
pub struct HttpTransport {
    user_agent: String,
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpTransport {
    /// Build the transport.
    #[must_use]
    pub fn new() -> Self {
        Self {
            user_agent: format!("xpst-auth-probe/{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

impl Transport for HttpTransport {
    fn send(&self, request: &Request, timeout: Duration) -> Attempt {
        // `reqwest::blocking` builds its own runtime and drops it when the
        // client goes out of scope. Dropping a runtime from inside an async
        // context panics ("Cannot drop a runtime in a context where blocking is
        // not allowed"), and the MCP server calls this from a tokio worker — so
        // the blocking work runs on its own thread, where the runtime is
        // created and dropped outside any async context. One thread per request,
        // at most four requests per report.
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| self.send_blocking(request, timeout));
            match handle.join() {
                Ok(attempt) => attempt,
                Err(_) => Attempt::Transport {
                    detail: "the request thread panicked".to_owned(),
                },
            }
        })
    }
}

impl HttpTransport {
    /// The blocking half of [`Transport::send`], run on its own thread.
    fn send_blocking(&self, request: &Request, timeout: Duration) -> Attempt {
        let client = match reqwest::blocking::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .user_agent(self.user_agent.clone())
            // The identity endpoints answer directly; a redirect means
            // something else is in the way (a login wall, a shim), which is not
            // a verdict about the credential.
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(client) => client,
            Err(_) => {
                return Attempt::Transport {
                    detail: "could not build the HTTP client".to_owned(),
                }
            }
        };

        let mut builder = match request.method {
            Method::Get => client.get(&request.url),
            Method::Post => client
                .post(&request.url)
                .header(reqwest::header::CONTENT_TYPE, "application/json"),
        };
        if !request.query.is_empty() {
            // `query_pairs` percent-encodes the values, which is what Python's
            // `httpx` does with `params=` — a Graph token carrying `/` or `+`
            // must not be sent raw.
            builder = builder.query(
                &request
                    .query
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.expose()))
                    .collect::<Vec<_>>(),
            );
        }
        if let Some(token) = &request.bearer {
            builder = builder.header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", token.expose()),
            );
        }
        if let Some(credential) = &request.oauth1 {
            // Signed here, not at plan time: the signature covers a fresh
            // nonce and timestamp, exactly as `AsyncOAuth1Client` signs each
            // request it sends.
            let signer = credential.signer();
            builder = builder.header(
                reqwest::header::AUTHORIZATION,
                signer.authorization_header(
                    request.method.as_str(),
                    &request.url,
                    &[],
                    &xpst_provider::oauth1::fresh_nonce(),
                    xpst_provider::oauth1::unix_timestamp(),
                ),
            );
        }
        if let Some(body) = &request.body {
            builder = builder.body(body.expose().to_owned());
        }
        let response = builder
            .header(reqwest::header::ACCEPT, "application/json")
            .send();

        match response {
            Ok(response) => {
                let code = response.status().as_u16();
                let body = response.text().unwrap_or_default();
                Attempt::Status { code, body }
            }
            Err(error) if error.is_timeout() => Attempt::Timeout {
                millis: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            },
            Err(error) if error.is_connect() => Attempt::Transport {
                detail: connect_detail(&error),
            },
            Err(_) => Attempt::Transport {
                detail: "request could not be completed".to_owned(),
            },
        }
    }
}

/// The sentence for a connection that never opened.
///
/// A refused connection was the one shape a parity row could pin without a
/// listener, and the shipped engine words it `All connection attempts failed`
/// (httpx's `ConnectError` text, which `_graph_api_probe` copies into the
/// payload). Reproducing that exact sentence is what let the
/// `auth_status_graph_without_ig_id` row byte-compare the whole document
/// instead of masking eighteen copies of the same string; the row was removed
/// with the parity harness in M0.2, and the sentence is kept because it is the
/// shipped engine's wording.
///
/// Every other connect failure keeps the engine's own wording: a DNS miss is
/// `[Errno -2] Name or service not known` in httpx, and no fixture pins one.
fn connect_detail(error: &reqwest::Error) -> String {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    let mut depth = 0;
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::ConnectionRefused {
                return "All connection attempts failed".to_owned();
            }
        }
        source = cause.source();
        depth += 1;
        if depth > 8 {
            break;
        }
    }
    "connection failed (DNS, TLS or refused)".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Secret;

    /// A refused connection is worded the way the shipped engine words it.
    ///
    /// `_graph_api_probe` copies httpx's `ConnectError` text straight into the
    /// payload, and httpx says `All connection attempts failed` for a refused
    /// connect. The `auth_status_graph_without_ig_id` parity row pins a refused
    /// loopback port and byte-compares the whole document, so this sentence is
    /// the contract that row rests on — not a cosmetic string.
    ///
    /// Port 1 is `tcpmux`; nothing listens there, so the connect is refused
    /// immediately and no packet leaves the machine.
    #[test]
    fn a_refused_connection_is_worded_like_the_shipped_engine() {
        let transport = HttpTransport::new();
        let request = Request::query_get(
            crate::probe::platform::Platform::Instagram,
            "http://127.0.0.1:1/me".to_string(),
            vec![("fields", Secret::new("id"))],
        );
        match transport.send(&request, Duration::from_secs(5)) {
            Attempt::Transport { detail } => {
                assert_eq!(detail, "All connection attempts failed");
            }
            other => panic!("expected a transport failure, got {other:?}"),
        }
    }

    /// A name that does not resolve keeps the engine's own wording.
    ///
    /// httpx answers `[Errno -2] Name or service not known` here, which no
    /// fixture pins; the point of the test is that the refused-connection
    /// sentence is not applied to every connect failure.
    #[test]
    fn a_dns_failure_keeps_the_engines_own_wording() {
        let transport = HttpTransport::new();
        let request = Request::query_get(
            crate::probe::platform::Platform::Instagram,
            "http://no-such-host.invalid/me".to_string(),
            vec![("fields", Secret::new("id"))],
        );
        match transport.send(&request, Duration::from_secs(5)) {
            Attempt::Transport { detail } => {
                assert_eq!(detail, "connection failed (DNS, TLS or refused)");
            }
            other => panic!("expected a transport failure, got {other:?}"),
        }
    }
}
