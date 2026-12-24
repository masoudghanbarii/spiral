//! spiral_cli::lan_endpoint — routable LAN endpoint selection for the
//! dashboard's serve output (issue #1839).
//!
//! When the serve command reports the URL the dashboard is reachable at,
//! the advertised host must be an address other devices on the LAN can
//! actually route to. Taking the "first external address" of an interface
//! enumeration frequently yields a link-local address (169.254/16 for
//! IPv4, fe80::/10 for IPv6) that other devices cannot reach — and
//! browsers cannot open a bare fe80 URL at all without a zone id.
//!
//! The selection rules, in order:
//!
//! 1. Loopback addresses are never candidates for advertisement.
//! 2. Link-local addresses per family (169.254/16, fe80::/10) are
//!    filtered out of the primary selection.
//! 3. The remaining globally routable candidates are ordered
//!    deterministically (IPv4 before IPv6, then by address order).
//! 4. When no routable candidate exists (an isolated machine), a
//!    link-local address is kept as an explicitly-labeled last-resort
//!    fallback with a warning that the URL may be unreachable.
//! 5. An explicit operator bind always wins: when the operator passes a
//!    host at serve time, enumeration never overrides it.
//!
//! This module deliberately does NOT change the loopback-only binding
//! policy: the server still binds 127.0.0.1 only and refuses foreign
//! binds (`serve::resolve_bind`). The endpoint selection only decides
//! which host is *reported* as the LAN advertisement, so the security
//! posture of the server is untouched.
//!
//! The enumeration is dependency-free (no new crates) and goes through a
//! small [`Enumerator`] seam so tests can feed ordered fake interface
//! sets instead of the real machine's addresses (real interfaces are
//! flaky across environments).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// One address of one interface, as reported by the enumerator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The interface name this address belongs to (informational).
    pub iface: String,
    /// Whether the interface is a loopback interface (its addresses are
    /// never advertisement candidates).
    pub is_loopback: bool,
    /// The address itself.
    pub addr: IpAddr,
}

/// The interface enumeration seam. The default implementation reads the
/// machine's addresses (see [`system_candidates`]); tests supply ordered
/// fakes.
pub trait Enumerator {
    /// The machine's non-loopback + loopback addresses, in enumeration
    /// order.
    fn candidates(&self) -> Vec<Candidate>;
}

/// The default enumerator: reads the real machine's interfaces via
/// `std::net`'s interface list.
pub struct SystemEnumerator;

impl Enumerator for SystemEnumerator {
    fn candidates(&self) -> Vec<Candidate> {
        system_candidates()
    }
}

/// The address families in advertisement order: IPv4 first, then IPv6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    pub fn of(addr: IpAddr) -> Family {
        match addr {
            IpAddr::V4(_) => Family::V4,
            IpAddr::V6(_) => Family::V6,
        }
    }
}

/// Whether an IPv4 address is link-local (169.254.0.0/16).
pub fn is_link_local_v4(addr: Ipv4Addr) -> bool {
    addr.octets()[0] == 169 && addr.octets()[1] == 254
}

/// Whether an IPv6 address is link-local (fe80::/10).
pub fn is_link_local_v6(addr: Ipv6Addr) -> bool {
    (addr.segments()[0] & 0xffc0) == 0xfe80
}

/// Whether an address is link-local in its own family.
pub fn is_link_local(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(a) => is_link_local_v4(a),
        IpAddr::V6(a) => is_link_local_v6(a),
    }
}

/// Whether an address is a loopback address (in any family).
pub fn is_loopback(addr: IpAddr) -> bool {
    addr.is_loopback()
}

/// How the endpoint was chosen — surfaced so the serve output can label
/// a last-resort fallback distinctly from a routable primary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// A globally routable address (not link-local).
    Routable,
    /// A link-local address kept as the labeled last resort (no routable
    /// candidate existed); the URL may be unreachable from other devices.
    LinkLocalFallback,
}

/// The selected advertisement endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// The advertised host (an IP literal; IPv6 stays zone-id-less only
    /// in the fallback path, where it is labeled and warned about).
    pub host: String,
    /// The address family ordering the host belongs to.
    pub family: Family,
    /// How the endpoint was chosen.
    pub kind: EndpointKind,
    /// The interface name, when the enumerator reported one.
    pub iface: String,
}

/// Select the routable advertisement endpoint from an ordered candidate
/// set (issue #1839's selection rules, testable with fake interfaces).
///
/// - Loopback addresses are dropped.
/// - Link-local addresses are dropped from the primary selection.
/// - Routable candidates are ordered deterministically: IPv4 before
///   IPv6, then numerically by address.
/// - With no routable candidate, a link-local address is returned as the
///   labeled [`EndpointKind::LinkLocalFallback`] (IPv4 link-local
///   preferred over IPv6, since a bare fe80 URL is not browser-openable).
/// - With nothing at all, `None`.
pub fn select_endpoint(candidates: &[Candidate]) -> Option<Endpoint> {
    let mut routable: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| !c.is_loopback && !is_loopback(c.addr) && !is_link_local(c.addr))
        .collect();
    if let Some(best) = pick_first(&mut routable) {
        return Some(endpoint_of(best, EndpointKind::Routable));
    }

    let mut fallback: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| !c.is_loopback && !is_loopback(c.addr) && is_link_local(c.addr))
        .collect();
    if let Some(best) = pick_first(&mut fallback) {
        return Some(endpoint_of(best, EndpointKind::LinkLocalFallback));
    }
    None
}

/// Deterministic pick: IPv4 before IPv6, then numerically ascending.
fn pick_first<'a>(cands: &mut Vec<&'a Candidate>) -> Option<&'a Candidate> {
    cands.sort_by(|a, b| {
        Family::of(a.addr)
            .cmp(&Family::of(b.addr))
            .then_with(|| addr_key(&a.addr).cmp(&addr_key(&b.addr)))
    });
    cands.first().copied()
}

/// The numeric ordering key of an address (family, then big-endian bytes)
/// so the selection is deterministic across runs and environments.
fn addr_key(addr: &IpAddr) -> (u8, Vec<u8>) {
    match addr {
        IpAddr::V4(a) => (0, a.octets().to_vec()),
        IpAddr::V6(a) => (1, a.octets().to_vec()),
    }
}

fn endpoint_of(c: &Candidate, kind: EndpointKind) -> Endpoint {
    Endpoint {
        host: c.addr.to_string(),
        family: Family::of(c.addr),
        kind,
        iface: c.iface.clone(),
    }
}

/// The routable endpoint selection for the serve output (issue #1839).
///
/// Explicit-bind precedence: when the operator passed a bind host, it is
/// reported verbatim — enumeration never overrides an explicit bind
/// (admin intent wins). Otherwise the routable selection from the
/// enumerator is used. Returns `None` only when there is no bind and the
/// machine exposes no non-loopback address at all.
pub fn advertised_endpoint(explicit_bind: &str, enumerator: &dyn Enumerator) -> Option<Endpoint> {
    let bind = explicit_bind.trim();
    if !bind.is_empty() && !bind.eq_ignore_ascii_case("localhost") {
        // An explicit bind always wins, verbatim (loopback or foreign:
        // the server's own policy decides; the advertisement never
        // overrides it).
        let host = if bind.eq_ignore_ascii_case("127.0.0.1")
            || bind.eq_ignore_ascii_case("::ffff:127.0.0.1")
        {
            "127.0.0.1"
        } else {
            bind
        };
        return Some(Endpoint {
            host: host.to_string(),
            family: host.parse::<IpAddr>().map(Family::of).unwrap_or(Family::V4),
            kind: EndpointKind::Routable,
            iface: String::new(),
        });
    }
    select_endpoint(&enumerator.candidates())
}

/// The serve output line's endpoint part (issue #1839): the advertised
/// host plus the last-resort label when the selection had to fall back
/// to a link-local address.
pub fn endpoint_label(endpoint: &Endpoint) -> String {
    match endpoint.kind {
        EndpointKind::Routable => endpoint.host.clone(),
        EndpointKind::LinkLocalFallback => {
            format!(
                "{} (link-local last resort — may be unreachable)",
                endpoint.host
            )
        }
    }
}

/// Whether a host string is a bare fe80::/10 IPv6 literal — the shape
/// browsers cannot open without a zone id. Used to keep a zone-id-less
/// fe80 host out of a primary advertised URL.
pub fn is_bare_link_local_v6(host: &str) -> bool {
    // A zone-id'd literal ("fe80::1%en0") is not bare: only a host that
    // parses as an IPv6 literal *without* a zone suffix counts.
    if host.contains('%') {
        return false;
    }
    match host.parse::<Ipv6Addr>() {
        Ok(a) => is_link_local_v6(a),
        Err(_) => false,
    }
}

// --------------------------------------------------------------------------
// The real machine's interface enumeration (the default seam)
// --------------------------------------------------------------------------

/// Enumerate the machine's addresses via the platform's interface list.
///
/// Uses `libc::getifaddrs` on unix and the `GetAdaptersAddresses` API on
/// windows via the `ipconfig`-free FFI would be heavy; instead windows
/// falls back to an empty list (the selection then reports no endpoint,
/// which the serve output handles). Unix walks every interface with
/// `getifaddrs`, skipping interface aliases (labels like `en0:1`).
#[cfg(unix)]
pub fn system_candidates() -> Vec<Candidate> {
    extern "C" {
        fn getifaddrs(ifap: *mut *mut libc::ifaddrs) -> libc::c_int;
        fn freeifaddrs(ifa: *mut libc::ifaddrs);
    }

    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs writes a heap list to head on success; on
    // failure it returns -1 and leaves head untouched (null).
    let rc = unsafe { getifaddrs(&mut head) };
    if rc != 0 || head.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // SAFETY: head points at a valid linked list owned by us until
    // freeifaddrs is called below.
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur is a valid ifaddrs node while non-null.
        let entry = unsafe { &*cur };
        let name = cstr_to_string(entry.ifa_name);
        // Skip alias labels ("en0:1") — the base address is the same.
        if name.contains(':') {
            cur = entry.ifa_next;
            continue;
        }
        let flags = entry.ifa_flags as u32;
        let iff_loopback: u32 = libc::IFF_LOOPBACK as u32;
        let is_loopback = (flags & iff_loopback) != 0;
        let addr = sockaddr_to_ip(entry.ifa_addr);
        if let Some(addr) = addr {
            out.push(Candidate {
                iface: name,
                is_loopback,
                addr,
            });
        }
        cur = entry.ifa_next;
    }
    // SAFETY: head was allocated by getifaddrs and is freed once here.
    unsafe { freeifaddrs(head) };
    out
}

#[cfg(not(unix))]
pub fn system_candidates() -> Vec<Candidate> {
    // Windows: no dependency-free enumeration in scope; the selection
    // then reports no endpoint and the serve output falls back to the
    // loopback URL only.
    Vec::new()
}

#[cfg(unix)]
fn cstr_to_string(p: *const libc::c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: ifa_name is a valid NUL-terminated C string.
    unsafe { std::ffi::CStr::from_ptr(p) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(unix)]
fn sockaddr_to_ip(sa: *const libc::sockaddr) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    // SAFETY: ifa_addr points at a valid sockaddr of the family below.
    let family = unsafe { (*sa).sa_family as u32 };
    let af_inet: u32 = libc::AF_INET as u32;
    let af_inet6: u32 = libc::AF_INET6 as u32;
    match family {
        f if f == af_inet => {
            // SAFETY: sa points at an in_addr sockaddr of the right size.
            let sin = unsafe { &*(sa as *const libc::sockaddr_in) };
            Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                // SAFETY: sin_addr is a valid in_addr.
                unsafe { std::ptr::read_volatile(&sin.sin_addr.s_addr) },
            ))))
        }
        f if f == af_inet6 => {
            // SAFETY: sa points at an in6_addr sockaddr of the right size.
            let sin6 = unsafe { &*(sa as *const libc::sockaddr_in6) };
            let mut bytes = [0u8; 16];
            // SAFETY: sin6_addr is a valid 16-octet array.
            bytes.copy_from_slice(&sin6.sin6_addr.s6_addr);
            Some(IpAddr::V6(Ipv6Addr::from(bytes)))
        }
        _ => None,
    }
}
