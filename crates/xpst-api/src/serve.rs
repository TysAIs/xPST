//! Binding and serving the surface, with a graceful shutdown.
//!
//! `xpst dashboard` and `xpst ui` are the two commands that *run* this crate
//! rather than call it, so the lifecycle lives here instead of in the CLI:
//!
//! ```text
//! plan_bind ──▶ std TcpListener::bind ──▶ install SIGINT/SIGTERM ──▶ on_ready(local_port) ──▶ axum::serve
//!   (auth rule)      (a real socket)        (before the socket accepts)  (the readiness line)   (graceful drain)
//! ```
//!
//! Four properties are deliberate:
//!
//! * **The bind is a real socket the caller can report on.** A port that is
//!   already in use is a bind error the caller prints, not a panic inside a
//!   worker thread — Python's uvicorn exits 3 in that case, and the CLI
//!   reproduces the code. The socket is opened inside the runtime (the signal
//!   streams need a reactor to register with) but before anything serves it.
//! * **The signal handlers are installed before the socket can accept.** A
//!   `tokio::signal::unix::signal` stream registers its handler when it is
//!   *created*, not when it is first polled, so the streams are built here and
//!   only then handed to the graceful-shutdown future. Without that ordering a
//!   SIGINT arriving between "the port accepts" and "the handler exists" hits
//!   the default disposition and kills the process (exit 130, no shutdown
//!   block) where Python exits 0 (`dashboard`) or 1 (`ui`) with the full block.
//!   Python binds *after* uvicorn's `capture_signals`, so "the port accepts" is
//!   a hard readiness signal there; this ordering is what makes it one here.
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
///
/// The socket is opened **inside** the runtime, and the SIGINT/SIGTERM streams
/// are installed **before** it starts listening. A `tokio::signal::unix::signal`
/// stream registers its handler when it is created, so by the time this value
/// exists a signal is already caught rather than fatal — and because the socket
/// is not listening yet, there is no moment at which a client can connect while
/// the process still has the default disposition. [`serve_with`] moves the
/// receivers into the graceful-shutdown future.
#[derive(Debug)]
pub struct Bound {
    pub plan: BindPlan,
    listener: StdTcpListener,
    /// The port the OS actually assigned. Equal to `plan.port` unless the
    /// caller asked for port 0.
    pub local_port: u16,
    signals: Signals,
    runtime: tokio::runtime::Runtime,
}

/// The installed SIGINT/SIGTERM streams.
///
/// `None` on a platform without POSIX signals (and when the runtime could not
/// register them), in which case [`serve_with`] falls back to `ctrl_c`.
#[derive(Debug)]
struct Signals {
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
}

impl Signals {
    /// Register the handlers now, before the socket can accept.
    ///
    /// A registration failure is not fatal: the fallback is `ctrl_c`, which is
    /// what the non-unix path uses anyway.
    fn install() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Self {
                interrupt: signal(SignalKind::interrupt()).ok(),
                terminate: signal(SignalKind::terminate()).ok(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    /// Wait for one of them, reporting the signal number.
    async fn wait(mut self) -> i32 {
        #[cfg(unix)]
        {
            match (self.interrupt.as_mut(), self.terminate.as_mut()) {
                (Some(interrupt), Some(terminate)) => {
                    tokio::select! {
                        _ = interrupt.recv() => 2,
                        _ = terminate.recv() => 15,
                    }
                }
                _ => {
                    let _ = tokio::signal::ctrl_c().await;
                    2
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            2
        }
    }
}

/// Decide the bind rule and open the socket.
///
/// Port 0 is allowed here (and only here): it is the OS's "any free port",
/// which is what a test harness and the desktop shell's port picker use, and
/// Python's `--port 0` binds an ephemeral port rather than refusing. The
/// *configured* value still may not be 0 — [`crate::bind::plan_bind`] keeps
/// that refusal for every other caller.
///
/// The order inside the runtime is the point: **install the handlers, then
/// listen**. Python's uvicorn does the same (`capture_signals` runs before
/// `Server.startup` binds), which is why "the port accepts" is a hard readiness
/// signal there. Doing it the other way round leaves a window — measured at
/// 1.5–2.0 s in a debug build — in which a SIGINT kills the process with the
/// default disposition (exit 130, no shutdown block) instead of draining it.
pub fn bind(host: &str, port: u16, auth: &AuthConfig) -> Result<Bound, ServeError> {
    let plan = plan_bind_with(host, port, auth, true).map_err(ServeError::Refused)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| ServeError::Runtime(error.to_string()))?;
    let (listener, local_port, signals) = runtime.block_on(async {
        let signals = Signals::install();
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
        Ok::<_, ServeError>((listener, local_port, signals))
    })?;
    Ok(Bound {
        plan,
        listener,
        local_port,
        signals,
        runtime,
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
    let Bound {
        plan,
        listener,
        local_port,
        signals,
        runtime,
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
        // The handlers were registered in `bind`, before this socket could
        // accept; the future only waits on the streams that already exist.
        let shutdown = async move {
            let number = signals.wait().await;
            captured.store(number, Ordering::SeqCst);
        };
        on_ready(local_port);
        let served = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown)
        .await;
        served.map_err(|error| ServeError::Listener(error.to_string()))?;
        Ok(signal.load(Ordering::SeqCst))
    })
}

/// Serve until a signal arrives, reporting which one.
///
/// Installs the handlers itself, so a caller that has no [`Bound`] still gets
/// the same behaviour. [`serve_with`] does not use this: it waits on the
/// streams [`bind`] already installed, which is what closes the window between
/// the socket accepting and the handler existing.
pub async fn shutdown_signal() -> i32 {
    Signals::install().wait().await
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
