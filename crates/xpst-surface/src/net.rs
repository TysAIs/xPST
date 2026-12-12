//! The connectivity answer (`xpst.utils.net.check_network`).
//!
//! `doctor`, `health` and `run` all ask "can this host reach the internet at
//! all?" so a first run on an offline machine says so in plain language instead
//! of surfacing an unrelated error. One implementation, three callers.
//!
//! The probe is best-effort and never raises: a DNS failure is reported as
//! offline (the common airplane-mode case) and a TCP refusal as offline with
//! the refused endpoint named, so the message says *why* rather than just
//! "failed".
//!
//! `XPST_NETWORK_PROBE_HOST`/`_PORT` point the probe at one endpoint, which is
//! how the parity harness (removed in M0.2) made the answer deterministic on any
//! runner.

use std::net::ToSocketAddrs;

/// Well-known hosts, tried in order until one answers. A single hard-coded
/// target would report "offline" on networks that block just that host.
const PROBE_TARGETS: [(&str, u16); 3] = [
    ("one.one.one.one", 443),
    ("dns.google", 443),
    ("api.github.com", 443),
];

/// The connectivity answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkStatus {
    /// True only when a probe target answered.
    pub online: bool,
    /// Human-readable one-liner safe for logs/JSON (no traceback).
    pub detail: String,
    /// Raw error string when offline, else `None`.
    pub error: Option<String>,
}

impl NetworkStatus {
    /// `NetworkStatus.to_dict()`.
    #[must_use]
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::json!({
            "online": self.online,
            "detail": self.detail,
            "error": self.error,
        })
    }
}

/// `_probe_targets()`: the environment override, else the fixed list.
fn probe_targets() -> Vec<(String, u16)> {
    match std::env::var("XPST_NETWORK_PROBE_HOST") {
        Ok(host) if !host.is_empty() => vec![(
            host,
            std::env::var("XPST_NETWORK_PROBE_PORT")
                .ok()
                .and_then(|port| port.parse().ok())
                .unwrap_or(443),
        )],
        _ => PROBE_TARGETS
            .iter()
            .map(|(host, port)| ((*host).to_string(), *port))
            .collect(),
    }
}

/// `OSError.__str__`: `[Errno 111] Connection refused`.
///
/// Rust's `io::Error` renders the same failure as `Connection refused (os error
/// 111)`, which is a different sentence in the payload. The errno and the
/// `strerror` text are both available, so the Python form is reproducible.
fn python_os_error(error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(errno) => {
            let text = error.to_string();
            let suffix = format!(" (os error {errno})");
            let message = text.strip_suffix(&suffix).unwrap_or(&text);
            format!("[Errno {errno}] {message}")
        }
        None => error.to_string(),
    }
}

/// `check_network()`: best-effort DNS + TCP probe, never raises.
#[must_use]
pub fn check_network() -> NetworkStatus {
    let targets = probe_targets();
    let mut last_error = String::new();
    for (host, port) in &targets {
        let started = std::time::Instant::now();
        let address = match (host.as_str(), *port).to_socket_addrs() {
            Ok(mut addresses) => addresses.next(),
            Err(error) => {
                last_error = format!(
                    "DNS resolution failed for {host} ({})",
                    python_os_error(&error)
                );
                continue;
            }
        };
        let Some(address) = address else {
            last_error = format!("DNS resolution failed for {host} (no address)");
            continue;
        };
        match std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(2)) {
            Ok(_) => {
                let elapsed = started.elapsed().as_secs_f64();
                return NetworkStatus {
                    online: true,
                    detail: format!("online (reached {host}:{port} in {elapsed:.2}s)"),
                    error: None,
                };
            }
            Err(error) => {
                last_error = format!(
                    "could not reach {host}:{port} ({})",
                    python_os_error(&error)
                );
            }
        }
    }
    NetworkStatus {
        online: false,
        detail: format!(
            "offline — {last_error}. Nothing can be downloaded or posted until connectivity returns."
        ),
        error: Some(last_error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_payload_carries_the_three_documented_keys() {
        let status = NetworkStatus {
            online: false,
            detail: "offline — nothing".to_string(),
            error: Some("nothing".to_string()),
        };
        let value = status.to_value();
        assert_eq!(value["online"], serde_json::json!(false));
        assert_eq!(value["detail"], serde_json::json!("offline — nothing"));
        assert_eq!(value["error"], serde_json::json!("nothing"));
    }

    #[test]
    fn an_online_answer_has_a_null_error() {
        let status = NetworkStatus {
            online: true,
            detail: "online (reached x:443 in 0.01s)".to_string(),
            error: None,
        };
        assert_eq!(status.to_value()["error"], serde_json::Value::Null);
    }
}
