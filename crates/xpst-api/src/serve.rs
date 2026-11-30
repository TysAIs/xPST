//! Binding and serving the surface, with a graceful shutdown.
//!
//! `xpst dashboard` and `xpst ui` are the two commands that *run* this crate
//! rather than call it, so the lifecycle lives here instead of in the CLI:
//!
//! ```text
//! plan_bind ──▶ std TcpListener::bind ──▶ on_ready(local_port) ──▶ axum::serve
//!   (auth rule)      (a real socket)        (the readiness line)     (SIGINT/SIGTERM)
//! ```
//!
//! Three properties are deliberate:
//!
//! * **The bind happens before the runtime starts.** A port that is already in
//!   use is reported as a bind error the caller can print, not as a panic
//!   inside a worker thread — Python's uvicorn exits 3 in that case, and the
//!   CLI reproduces the code.
//! * **`on_ready` fires after the socket is listening and before the first
//!   request is served.** That is the moment Python's `_ReadyServer.startup`
//!   invokes its callback, and it is what makes the readiness line a hard
//!   signal rather than a guess.
//! * **SIGINT and SIGTERM stop the server gracefully** and the process exits
//!   with `128 + signal`, which is what a shell reports for a process that
//!   died of a signal. Python's `dashboard` swallows SIGINT (exit 0) and its
//!   `ui` lets Click turn it into `Aborted!` (exit 1); the CLI decides which
//!   code to return, this module only reports which signal arrived.

use std::net::TcpListener as StdTcpListener;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use tokio::net::TcpListener;

use crate::app::AppState;
use crate::auth::AuthConfig;
use crate::bind::{plan_bind_with, BindError, BindPlan};

/// Why a server could not start.
#[derive(Debug)]
pub enum ServeError {
    /// The bind rule refused the address (see [`crate::bind`]).
    Refused(BindError),
    /// The socket could not be opened: the port is taken, or the address is
    /// not local.
    ///
    /// `errno` is the OS error number, because uvicorn's own sentence carries
    /// it twice (`[Errno 98] … : [errno 98] address already in use`) and the
    /// CLI reproduces that line verbatim.
    Bind {
        host: String,
        port: u16,
        errno: i32,
        message: String,
    },
    /// The async runtime could not be built.
    Runtime(String),
    /// The listener could not be handed to the runtime.
    Listener(String),
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(error) => write!(formatter, "{error}"),
            Self::Bind {
                host,
                port,
                errno,
                message,
            } => write!(
                formatter,
                "[Errno {errno}] error while attempting to bind on address ('{host}', {port}): \
                 [errno {errno}] {message}"
            ),
            Self::Runtime(message) => {
                write!(formatter, "cannot start the async runtime: {message}")
            }
            Self::Listener(message) => write!(formatter, "cannot serve the listener: {message}"),
        }
    }
}

impl std::error::Error for ServeError {}

/// A socket that is listening, with the plan that authorised it.
#[derive(Debug)]
pub struct Bound {
    pub plan: BindPlan,
    listener: StdTcpListener,
    /// The port the OS actually assigned. Equal to `plan.port` unless the
    /// caller asked for port 0.
    pub local_port: u16,
}

/// Decide the bind rule and open the socket.
///
/// Port 0 is allowed here (and only here): it is the OS's "any free port",
/// which is what a test harness and the desktop shell's port picker use, and
/// Python's `--port 0` binds an ephemeral port rather than refusing. The
/// *configured* value still may not be 0 — [`crate::bind::plan_bind`] keeps
/// that refusal for every other caller.
pub fn bind(host: &str, port: u16, auth: &AuthConfig) -> Result<Bound, ServeError> {
    let plan = plan_bind_with(host, port, auth, true).map_err(ServeError::Refused)?;
    let listener = StdTcpListener::bind((plan.host.as_str(), plan.port)).map_err(|error| {
        ServeError::Bind {
            host: plan.host.clone(),
            port: plan.port,
            errno: error.raw_os_error().unwrap_or(0),
            // Python's `strerror` is lowercase (`address already in use`);
            // Rust's `Display` capitalises it.
            message: error
                .to_string()
                .split_once(" (os error")
                .map_or_else(|| error.to_string(), |(text, _)| text.to_lowercase()),
        }
    })?;
    let local_port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(plan.port);
    Ok(Bound {
        plan,
        listener,
        local_port,
    })
}

/// Serve until SIGINT or SIGTERM, then shut down gracefully.
///
/// `on_ready` receives the port the socket is listening on, once, after the
/// bind and before the first request. It runs on the runtime's main thread, so
/// it may write to stdout/stderr directly.
///
/// Returns the signal number that stopped the server (2 for SIGINT, 15 for
/// SIGTERM), or `0` if the server stopped without one.
pub fn serve<F>(state: Arc<AppState>, bound: Bound, on_ready: F) -> Result<i32, ServeError>
where
    F: FnOnce(u16) + Send + 'static,
{
    serve_with(state, bound, on_ready, |_peer, _line, _status| {})
}

/// [`serve`] with a per-request observer (the access log).
///
/// The observer runs on the runtime's worker threads, so it must be `Send +
/// Sync`; it receives the peer address, the request line and the status code.
pub fn serve_with<F, O>(
    state: Arc<AppState>,
    bound: Bound,
    on_ready: F,
    observer: O,
) -> Result<i32, ServeError>
where
    F: FnOnce(u16) + Send + 'static,
    O: Fn(std::net::SocketAddr, &str, u16) + Clone + Send + Sync + 'static,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| ServeError::Runtime(error.to_string()))?;

    let Bound {
        plan,
        listener,
        local_port,
    } = bound;
    listener
        .set_nonblocking(true)
        .map_err(|error| ServeError::Listener(error.to_string()))?;

    let router = crate::app::build_router_with(state, observer);
    let signal = Arc::new(AtomicI32::new(0));
    let captured = Arc::clone(&signal);
    runtime.block_on(async move {
        let listener = TcpListener::from_std(listener)
            .map_err(|error| ServeError::Listener(error.to_string()))?;
        let _ = &plan;
        on_ready(local_port);
        let served = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let number = shutdown_signal().await;
            captured.store(number, Ordering::SeqCst);
        })
        .await;
        served.map_err(|error| ServeError::Listener(error.to_string()))?;
        Ok(signal.load(Ordering::SeqCst))
    })
}

/// Serve until a signal arrives, reporting which one.
///
/// The graceful shutdown future is awaited by `axum::serve`; the signal number
/// is captured in a shared cell so the caller can turn it into an exit code
/// after the server has finished draining.
pub async fn shutdown_signal() -> i32 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut interrupt = match signal(SignalKind::interrupt()) {
            Ok(stream) => stream,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return 2;
            }
        };
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(stream) => stream,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return 2;
            }
        };
        tokio::select! {
            _ = interrupt.recv() => 2,
            _ = terminate.recv() => 15,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_port_is_a_bind_error_not_a_panic() {
        let held = StdTcpListener::bind(("127.0.0.1", 0)).expect("bind a port");
        let port = held.local_addr().expect("local addr").port();
        let error = bind("127.0.0.1", port, &AuthConfig::new()).unwrap_err();
        assert!(
            matches!(error, ServeError::Bind { .. }),
            "expected a bind error, got {error}"
        );
        assert!(error.to_string().contains("error while attempting to bind"));
    }

    #[test]
    fn port_zero_binds_an_ephemeral_port_and_reports_it() {
        let bound = bind("127.0.0.1", 0, &AuthConfig::new()).expect("ephemeral bind");
        assert_ne!(bound.local_port, 0, "the OS assigned a real port");
        assert_eq!(bound.plan.port, 0, "the plan keeps the requested value");
        assert!(!bound.plan.exposed);
    }

    #[test]
    fn a_non_loopback_bind_without_a_credential_is_still_refused() {
        let error = bind("0.0.0.0", 0, &AuthConfig::new()).unwrap_err();
        assert!(matches!(error, ServeError::Refused(_)));
        assert!(error.to_string().contains("requires a credential"));
    }
}
