//! The outbound-URL rule: which URLs xPST may fetch.
//!
//! This is a **rule**, not a port. Every URL xPST fetches from state, config or
//! an agent argument passes through [`validate`] first, because on a local-first
//! desktop app the machine itself is the crown jewel: a loopback fetch reaches
//! the dashboard (`/state`, `/api/*`), and the link-local metadata address
//! reaches cloud instance metadata from any VM the user runs xPST on. The MCP server runs this
//! over every tool's URL-shaped arguments before dispatch, so an agent cannot
//! hand the server a URL that reaches the operator's own machine.
//!
//! The rule, in the order it is applied:
//!
//! 1. the URL must parse, and its scheme must be `http` or `https`;
//! 2. it must name a host, and must not embed credentials (`user:pass@`);
//! 3. a hostname that means "this machine" or a metadata service
//!    (`localhost`, `*.localhost`, `metadata.google.internal`, …) is refused
//!    **by name**, before any DNS round trip, so `resolve = false` cannot let
//!    one through;
//! 4. a literal IP is checked directly; a name is resolved, and **every**
//!    address it answers with must be public — one private answer refuses the
//!    URL;
//! 5. "public" means: not loopback, link-local, private, carrier-grade NAT,
//!    reserved, multicast, unspecified, or a cloud metadata endpoint. IPv4
//!    addresses embedded in IPv6 (`::ffff:0:0/96`, `2002::/16`) are unwrapped
//!    first, because an IPv4-mapped loopback is loopback in every sense that
//!    matters.
//!
//! Two deliberate properties, both of which a "simplify the parser" refactor
//! would lose:
//!
//! * **A resolution failure fails closed.** A name that does not resolve, or
//!   does not answer inside [`DNS_TIMEOUT`], is refused rather than allowed.
//! * **A resolution is bounded.** `std::net::ToSocketAddrs` blocks with no
//!   timeout, so a hostile hostname whose authoritative server never answers
//!   would park the calling thread for as long as the system resolver allows —
//!   a denial of service an agent can trigger with one argument. The lookup runs
//!   on a worker thread and the caller waits [`DNS_TIMEOUT`]; in-flight lookups
//!   are capped at [`MAX_IN_FLIGHT`], and past the cap every further lookup
//!   fails closed immediately instead of growing the thread pool without bound.
//!
//! Parsing is `url`'s, not a hand-written splitter: it is the same WHATWG parser
//! every browser and HTTP client uses, so `http://0x7f.0.0.1/`,
//! a decimal, octal or hex spelling of a loopback address all normalise to the
//! loopback address and are refused by the address check rather than slipping
//! past it as unrecognised hostnames.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use url::Url;

/// The schemes a fetch may use.
pub const ALLOWED_SCHEMES: [&str; 2] = ["http", "https"];

/// How long a DNS lookup may take before the URL is refused.
pub const DNS_TIMEOUT: Duration = Duration::from_secs(5);

/// How many lookups may be in flight at once. A timed-out lookup keeps its slot
/// until its thread returns, which is what bounds the thread count.
pub const MAX_IN_FLIGHT: usize = 8;

/// Cloud metadata endpoints, refused by address.
const METADATA_ADDRESSES: [&str; 5] = [
    "169.254.169.254", // AWS / GCP / Azure IMDS // public-safety: allow-private-ip
    "169.254.169.253", // public-safety: allow-private-ip
    "100.100.100.200", // Alibaba Cloud // public-safety: allow-private-ip
    "fd00:ec2::254",   // AWS IPv6 IMDS
    "192.0.0.192",     // Oracle Cloud
];

/// Hostnames that always mean "this machine" or a metadata service.
const BLOCKED_HOSTNAMES: [&str; 8] = [
    "localhost",
    "localhost.localdomain",
    "ip6-localhost",
    "ip6-loopback",
    "metadata",
    "metadata.google.internal",
    "metadata.goog",
    "instance-data",
];

/// A URL the rule refused. `reason` never echoes a credential from the URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedUrl {
    pub reason: String,
}

impl BlockedUrl {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for BlockedUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for BlockedUrl {}

/// The policy a caller applies. [`Policy::default`] is the shipped rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// Permitted schemes, compared against the lowercased scheme.
    pub allowed_schemes: Vec<String>,
    /// Exact hostnames that bypass the address checks.
    pub allow_hosts: Vec<String>,
    /// Skip the address checks entirely.
    pub allow_private: bool,
    /// When set, only these ports are permitted.
    pub allow_ports: Option<Vec<u16>>,
    /// When false, do not resolve DNS (literal-IP and name checks still apply).
    pub resolve: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            allowed_schemes: ALLOWED_SCHEMES
                .iter()
                .map(|scheme| (*scheme).to_string())
                .collect(),
            allow_hosts: Vec::new(),
            allow_private: false,
            allow_ports: None,
            resolve: true,
        }
    }
}

/// The DNS boundary, injected so a test can pin every resolving case.
pub trait HostResolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, ResolveFailure>;
}

/// Why a hostname could not be turned into addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveFailure {
    /// The resolver answered "no such host".
    NotFound,
    /// The resolver did not answer inside the bound.
    TimedOut,
}

/// The system resolver, bounded by a timeout and an in-flight cap.
#[derive(Debug, Clone)]
pub struct SystemResolver {
    pub timeout: Duration,
    pub max_in_flight: usize,
}

impl Default for SystemResolver {
    fn default() -> Self {
        Self {
            timeout: DNS_TIMEOUT,
            max_in_flight: MAX_IN_FLIGHT,
        }
    }
}

/// Lookups currently occupying a worker thread.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

impl HostResolver for SystemResolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, ResolveFailure> {
        if IN_FLIGHT.fetch_add(1, Ordering::SeqCst) >= self.max_in_flight {
            IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
            return Err(ResolveFailure::TimedOut);
        }
        let (sender, receiver) = mpsc::channel();
        let owned = host.to_string();
        std::thread::spawn(move || {
            let answer = (owned.as_str(), 0u16)
                .to_socket_addrs()
                .map(|addresses| addresses.map(|address| address.ip()).collect::<Vec<_>>())
                .map_err(|_| ResolveFailure::NotFound);
            let _ = sender.send(answer);
            IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
        });
        match receiver.recv_timeout(self.timeout) {
            Ok(answer) => answer,
            Err(_) => Err(ResolveFailure::TimedOut),
        }
    }
}

/// Apply the rule: the URL unchanged, or the refusal.
pub fn validate(
    url: &str,
    policy: &Policy,
    resolver: &dyn HostResolver,
) -> Result<String, BlockedUrl> {
    let candidate = url.trim();
    if candidate.is_empty() {
        return Err(BlockedUrl::new("URL is empty"));
    }

    let parsed = Url::parse(candidate).map_err(|_| BlockedUrl::new("Malformed URL"))?;

    let scheme = parsed.scheme().to_ascii_lowercase();
    if !policy
        .allowed_schemes
        .iter()
        .any(|allowed| allowed.as_str() == scheme)
    {
        let shown = if scheme.is_empty() {
            "(none)"
        } else {
            scheme.as_str()
        };
        return Err(BlockedUrl::new(format!("Scheme not allowed: {shown}")));
    }

    let hostname = match parsed.host_str() {
        Some(hostname) if !hostname.is_empty() => hostname,
        _ => return Err(BlockedUrl::new("URL has no host")),
    };

    // An empty userinfo (`http://@host/`) is not a credential.
    let has_credentials =
        !parsed.username().is_empty() || parsed.password().is_some_and(|p| !p.is_empty());
    if has_credentials {
        return Err(BlockedUrl::new("URL must not embed credentials"));
    }

    if let (Some(allowed), Some(port)) = (policy.allow_ports.as_ref(), parsed.port()) {
        if !allowed.contains(&port) {
            return Err(BlockedUrl::new(format!("Port not allowed: {port}")));
        }
    }

    let lowered = hostname.to_lowercase();
    if policy.allow_private
        || policy
            .allow_hosts
            .iter()
            .any(|allowed| allowed.to_lowercase() == lowered)
    {
        return Ok(candidate.to_string());
    }

    // Name-based blocklist first: independent of the address checks and of the
    // `resolve` flag, so "localhost" can never slip through `resolve = false`.
    let bare = lowered.trim_end_matches('.');
    if BLOCKED_HOSTNAMES.contains(&bare) || bare.ends_with(".localhost") {
        return Err(BlockedUrl::new(format!(
            "Host is not a public destination: {hostname}"
        )));
    }

    let addresses: Vec<IpAddr> = match parse_ip_literal(hostname) {
        // A bare IP literal is checked directly; only real names need DNS.
        Some(address) => vec![address],
        None if policy.resolve => resolver
            .resolve(hostname)
            .map_err(|_| BlockedUrl::new(format!("Could not resolve host: {hostname}")))?,
        None => Vec::new(),
    };

    for address in addresses {
        if is_blocked_ip(address) {
            return Err(BlockedUrl::new(format!(
                "Host resolves to a non-public address and was refused: {hostname}"
            )));
        }
    }

    Ok(candidate.to_string())
}

/// [`validate`] with the shipped policy and the system resolver.
pub fn validate_default(url: &str) -> Result<String, BlockedUrl> {
    validate(url, &Policy::default(), &SystemResolver::default())
}

/// Whether an address points somewhere xPST must never fetch.
///
/// IPv4-mapped and 6to4 IPv6 addresses are unwrapped first, because
/// `Ipv6Addr::is_loopback` is false for an IPv4-mapped loopback.
#[must_use]
pub fn is_blocked_ip(address: IpAddr) -> bool {
    let address = match address {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(mapped) => IpAddr::V4(mapped),
            None => match six_to_four(v6) {
                Some(embedded) => IpAddr::V4(embedded),
                None => IpAddr::V6(v6),
            },
        },
        other => other,
    };

    if METADATA_ADDRESSES.contains(&address.to_string().as_str()) {
        return true;
    }

    match address {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4.is_private()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || v4.is_unspecified()
                || in_cgnat(v4)
                || in_v4(&V4_RESERVED, v4)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || in_v6(&V6_BLOCKED, v6)
        }
    }
}

/// Carrier-grade NAT (RFC 6598), which `is_private` misses.
fn in_cgnat(address: Ipv4Addr) -> bool {
    let value = u32::from(address);
    (value & 0xffc0_0000) == 0x6440_0000
}

/// IPv4 ranges that are not public and that `Ipv4Addr`'s own predicates miss.
///
/// `192.0.0.0/24` is IETF protocol assignment (with two globally reachable
/// exceptions), `198.18.0.0/15` is benchmarking, and `240.0.0.0/4` is reserved.
const V4_RESERVED: [(&str, u32); 3] = [("192.0.0.0", 24), ("198.18.0.0", 15), ("240.0.0.0", 4)];

/// IPv6 ranges that are not public and that `Ipv6Addr`'s own predicates miss.
const V6_BLOCKED: [(&str, u32); 9] = [
    ("::", 128),         // unspecified, spelled out
    ("::ffff:0:0", 96),  // IPv4-mapped (unwrapped above, kept for clarity)
    ("64:ff9b:1::", 48), // local-use NAT64
    ("100::", 64),       // discard-only
    ("2001::", 23),      // IETF protocol assignments
    ("2001:db8::", 32),  // documentation
    ("2002::", 16),      // 6to4 (unwrapped above)
    ("3fff::", 20),      // documentation
    ("fc00::", 7),       // unique local
];

/// The two addresses inside `192.0.0.0/24` that are globally reachable.
const V4_RESERVED_EXCEPTIONS: [&str; 2] = ["192.0.0.9", "192.0.0.10"];

fn in_v4(networks: &[(&str, u32)], address: Ipv4Addr) -> bool {
    if V4_RESERVED_EXCEPTIONS
        .iter()
        .any(|exception| exception.parse::<Ipv4Addr>() == Ok(address))
    {
        return false;
    }
    let value = u32::from(address);
    networks.iter().any(|(base, prefix)| {
        let base: Ipv4Addr = base.parse().expect("a literal IPv4 base");
        let mask = if *prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        (u32::from(base) & mask) == (value & mask)
    })
}

fn in_v6(networks: &[(&str, u32)], address: Ipv6Addr) -> bool {
    let value = u128::from(address);
    networks.iter().any(|(base, prefix)| {
        let base: Ipv6Addr = base.parse().expect("a literal IPv6 base");
        let mask = if *prefix == 0 {
            0
        } else {
            u128::MAX << (128 - prefix)
        };
        (u128::from(base) & mask) == (value & mask)
    })
}

/// The IPv4 address embedded in `2002::/16`.
fn six_to_four(address: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = address.segments();
    if segments[0] != 0x2002 {
        return None;
    }
    Some(Ipv4Addr::new(
        (segments[1] >> 8) as u8,
        segments[1] as u8,
        (segments[2] >> 8) as u8,
        segments[2] as u8,
    ))
}

/// An IP literal, including an IPv6 zone id (`fe80::1%eth0`).
///
/// `url` strips the brackets from a bracketed host, so the value here is the
/// bare address. A zone id is only meaningful on IPv6.
fn parse_ip_literal(value: &str) -> Option<IpAddr> {
    if let Ok(v4) = value.parse::<Ipv4Addr>() {
        return Some(IpAddr::V4(v4));
    }
    if let Ok(v6) = value.parse::<Ipv6Addr>() {
        return Some(IpAddr::V6(v6));
    }
    // `url` keeps the brackets on a bracketed host (`[::1]`), so strip them
    // before the second attempt.
    let unbracketed = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(value);
    if let Ok(v6) = unbracketed.parse::<Ipv6Addr>() {
        return Some(IpAddr::V6(v6));
    }
    let (address, _scope) = unbracketed.split_once('%')?;
    address.parse::<Ipv6Addr>().ok().map(IpAddr::V6)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Stub(Vec<IpAddr>);

    impl HostResolver for Stub {
        fn resolve(&self, _host: &str) -> Result<Vec<IpAddr>, ResolveFailure> {
            Ok(self.0.clone())
        }
    }

    fn blocked(url: &str) -> String {
        validate(url, &Policy::default(), &Stub(Vec::new()))
            .expect_err("refused")
            .reason
    }

    #[test]
    fn a_public_literal_is_accepted_and_returned_unchanged() {
        assert_eq!(
            validate_default("http://1.1.1.1/x").expect("accepted"),
            "http://1.1.1.1/x"
        );
        assert_eq!(
            validate_default("https://93.184.216.34/clip.mp4").expect("accepted"),
            "https://93.184.216.34/clip.mp4"
        );
    }

    #[test]
    fn a_loopback_literal_is_refused() {
        assert_eq!(
            blocked("http://127.0.0.1/x"), // public-safety: allow-private-ip
            "Host resolves to a non-public address and was refused: 127.0.0.1" // public-safety: allow-private-ip
        );
    }

    #[test]
    fn the_metadata_endpoint_is_refused() {
        assert_eq!(
            blocked("http://169.254.169.254/latest/meta-data/"), // public-safety: allow-private-ip
            "Host resolves to a non-public address and was refused: 169.254.169.254" // public-safety: allow-private-ip
        );
    }

    #[test]
    fn a_blocked_hostname_is_refused_without_resolving() {
        assert_eq!(
            blocked("http://localhost/x"),
            "Host is not a public destination: localhost"
        );
        assert_eq!(
            blocked("http://foo.localhost/x"),
            "Host is not a public destination: foo.localhost"
        );
        // A trailing dot is the same name.
        assert_eq!(
            blocked("http://LOCALHOST./x"),
            "Host is not a public destination: localhost."
        );
    }

    #[test]
    fn an_ipv4_mapped_loopback_is_unwrapped() {
        // `url` normalises the literal to `[::ffff:7f00:1]`; the address check
        // unwraps it back to the loopback address and refuses it.
        assert!(
            blocked("http://[::ffff:127.0.0.1]/x").contains("non-public address"), // public-safety: allow-private-ip
            "an IPv4-mapped loopback must be refused"
        );
        assert!(is_blocked_ip("::ffff:127.0.0.1".parse().expect("address"))); // public-safety: allow-private-ip
    }

    #[test]
    fn a_six_to_four_loopback_is_unwrapped() {
        assert!(
            blocked("http://[2002:7f00:1::]/x").contains("non-public address"),
            "a 6to4 loopback must be refused"
        );
        assert!(is_blocked_ip("2002:7f00:1::".parse().expect("address")));
    }

    #[test]
    fn credentials_are_refused_before_the_address_checks() {
        assert_eq!(
            blocked("http://user:pass@127.0.0.1/x"), // public-safety: allow-private-ip
            "URL must not embed credentials"
        );
        // An empty userinfo is not a credential.
        assert!(validate_default("http://@1.1.1.1/x").is_ok());
        assert!(validate_default("http://:@1.1.1.1/x").is_ok());
    }

    #[test]
    fn a_bad_scheme_is_refused() {
        assert_eq!(blocked("ftp://1.1.1.1/x"), "Scheme not allowed: ftp");
    }

    #[test]
    fn a_malformed_url_is_refused() {
        assert_eq!(blocked("http://1.1.1.1:99999/x"), "Malformed URL");
        assert_eq!(blocked("http://"), "Malformed URL");
        assert_eq!(blocked("not a url"), "Malformed URL");
        assert_eq!(blocked("   "), "URL is empty");
    }

    #[test]
    fn a_decimal_or_octal_spelling_of_loopback_is_refused() {
        // The WHATWG parser normalises these to the loopback address, so the
        // address check catches them instead of the name check missing them.
        for url in [
            "http://0x7f.0.0.1/x",
            "http://2130706433/x",
            "http://0177.0.0.1/x",
        ] {
            assert!(
                blocked(url).contains("non-public address"),
                "{url} was not refused by the address check"
            );
        }
    }

    #[test]
    fn allow_private_returns_before_the_name_blocklist() {
        let policy = Policy {
            allow_private: true,
            ..Policy::default()
        };
        assert_eq!(
            validate("http://localhost/x", &policy, &Stub(Vec::new())).expect("allowed"),
            "http://localhost/x"
        );
    }

    #[test]
    fn a_resolver_timeout_fails_closed() {
        struct TimingOut;
        impl HostResolver for TimingOut {
            fn resolve(&self, _host: &str) -> Result<Vec<IpAddr>, ResolveFailure> {
                Err(ResolveFailure::TimedOut)
            }
        }
        let error =
            validate("http://slow.test/x", &Policy::default(), &TimingOut).expect_err("refused");
        assert_eq!(error.reason, "Could not resolve host: slow.test");
    }

    #[test]
    fn a_name_that_resolves_to_a_private_address_is_refused() {
        let stub = Stub(vec!["10.0.0.5".parse().expect("address")]); // public-safety: allow-private-ip
        let error =
            validate("http://private.test/x", &Policy::default(), &stub).expect_err("refused");
        assert_eq!(
            error.reason,
            "Host resolves to a non-public address and was refused: private.test"
        );
    }

    #[test]
    fn one_private_answer_refuses_a_name_that_also_has_a_public_one() {
        let stub = Stub(vec![
            "1.1.1.1".parse().expect("public"),
            "127.0.0.1".parse().expect("loopback"), // public-safety: allow-private-ip
        ]);
        assert!(validate("http://mixed.test/x", &Policy::default(), &stub).is_err());
    }

    #[test]
    fn resolve_false_skips_dns_but_not_the_literal_check() {
        let policy = Policy {
            resolve: false,
            ..Policy::default()
        };
        assert!(validate("http://example.test/x", &policy, &Stub(Vec::new())).is_ok());
        assert!(validate("http://127.0.0.1/x", &policy, &Stub(Vec::new())).is_err()); // public-safety: allow-private-ip
                                                                                      // The name blocklist is independent of `resolve`.
        assert!(validate("http://localhost/x", &policy, &Stub(Vec::new())).is_err());
    }

    #[test]
    fn a_zone_id_is_kept_but_the_address_is_still_checked() {
        // `url` refuses a zone id in a URL (`invalid IPv6 address`), so the
        // literal never reaches the address check through that path; the
        // literal parser still accepts one, and the address is still refused.
        assert_eq!(blocked("http://[fe80::1%eth0]/x"), "Malformed URL");
        let literal = parse_ip_literal("fe80::1%eth0").expect("a zoned literal");
        assert!(is_blocked_ip(literal));
    }

    #[test]
    fn every_blocked_range_is_refused_and_the_exceptions_are_not() {
        for address in [
            "0.0.0.0",
            "10.0.0.1",        // public-safety: allow-private-ip
            "100.64.0.1",      // public-safety: allow-private-ip
            "100.127.255.254", // public-safety: allow-private-ip
            "127.0.0.1",       // public-safety: allow-private-ip
            "169.254.1.1",     // public-safety: allow-private-ip
            "172.16.0.1",      // public-safety: allow-private-ip
            "192.0.0.1",
            "192.0.2.1",
            "192.168.1.1", // public-safety: allow-private-ip
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "169.254.169.254", // public-safety: allow-private-ip
            "100.100.100.200", // public-safety: allow-private-ip
            "192.0.0.192",
        ] {
            let address: IpAddr = address.parse().expect("an IPv4 address");
            assert!(is_blocked_ip(address), "`{address}` must be refused");
        }
        for address in [
            "::",
            "::1",
            "::ffff:127.0.0.1", // public-safety: allow-private-ip
            "64:ff9b:1::1",
            "100::1",
            "2001:db8::1",
            "2002:7f00:1::",
            "3fff::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff00::1",
        ] {
            let address: IpAddr = address.parse().expect("an IPv6 address");
            assert!(is_blocked_ip(address), "`{address}` must be refused");
        }

        // The two globally reachable addresses inside 192.0.0.0/24.
        for address in ["192.0.0.9", "192.0.0.10"] {
            let address: IpAddr = address.parse().expect("an IPv4 address");
            assert!(!is_blocked_ip(address), "`{address}` is an exception");
        }
        // Public addresses stay reachable, including the CGNAT neighbours.
        for address in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.0", // public-safety: allow-private-ip
            "100.128.0.1",
            "2606:4700:4700::1111",
        ] {
            let address: IpAddr = address.parse().expect("a public address");
            assert!(!is_blocked_ip(address), "`{address}` must stay reachable");
        }
    }

    #[test]
    fn the_cgnat_boundary_is_exact() {
        // The CGNAT range and its neighbours, spelled out: the guard's own
        // subject, so the literals are the fixture.
        // The pragma must sit on each literal's own line, so the array is
        // written one address per line.
        let cgnat = [
            "100.64.0.0",      // public-safety: allow-private-ip
            "100.64.0.1",      // public-safety: allow-private-ip
            "100.127.255.255", // public-safety: allow-private-ip
        ];
        for address in cgnat {
            let address: IpAddr = address.parse().expect("a CGNAT address");
            assert!(
                is_blocked_ip(address),
                "`{address}` is inside the CGNAT range"
            );
        }
        for address in ["100.63.255.255", "100.128.0.0"] {
            let address: IpAddr = address.parse().expect("a public address");
            assert!(
                !is_blocked_ip(address),
                "`{address}` is outside the CGNAT range"
            );
        }
    }

    #[test]
    fn the_port_policy_is_applied() {
        let policy = Policy {
            allow_ports: Some(vec![443]),
            ..Policy::default()
        };
        assert!(validate("https://1.1.1.1:443/x", &policy, &Stub(Vec::new())).is_ok());
        assert_eq!(
            validate("https://1.1.1.1:8443/x", &policy, &Stub(Vec::new()))
                .expect_err("refused")
                .reason,
            "Port not allowed: 8443"
        );
    }
}
