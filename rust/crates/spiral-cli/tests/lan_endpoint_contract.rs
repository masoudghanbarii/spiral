//! lan_endpoint contract tests (issue #1839): routable endpoint
//! selection for the dashboard's LAN advertisement. Ordered fake
//! interface sets pin every pitfall from the issue — real machine
//! interfaces are flaky across environments, so every test here feeds
//! the selection an explicit ordered candidate list.

use spiral_cli::lan_endpoint::{
    advertised_endpoint, endpoint_label, is_bare_link_local_v6, select_endpoint, Candidate,
    EndpointKind, Enumerator,
};

/// A fixed ordered fake interface set (the issue's test shape).
struct FakeEnumerator(Vec<Candidate>);

impl Enumerator for FakeEnumerator {
    fn candidates(&self) -> Vec<Candidate> {
        self.0.clone()
    }
}

fn cand(iface: &str, addr: &str, is_loopback: bool) -> Candidate {
    Candidate {
        iface: iface.to_string(),
        is_loopback,
        addr: addr.parse().expect("valid IP literal in fake set"),
    }
}

// (a) The first external address is link-local: the selection must
//     pick a routable candidate instead.
#[test]
fn test_first_external_link_local_yields_routable_selection() {
    // IPv4: 169.254.x.x first, routable 192.168.x.x second.
    let v4_first_ll = FakeEnumerator(vec![
        cand("en0", "169.254.10.20", false),
        cand("en0", "192.168.1.50", false),
        cand("lo0", "127.0.0.1", true),
    ]);
    let ep = select_endpoint(&v4_first_ll.candidates()).expect("a routable candidate");
    assert_eq!(ep.host, "192.168.1.50");
    assert_eq!(ep.kind, EndpointKind::Routable);

    // IPv6: fe80:: first, routable 2001:db8:: second.
    let v6_first_ll = FakeEnumerator(vec![
        cand("en0", "fe80::1", false),
        cand("en0", "2001:db8::42", false),
    ]);
    let ep = select_endpoint(&v6_first_ll.candidates()).expect("a routable candidate");
    assert_eq!(ep.host, "2001:db8::42");
    assert_eq!(ep.kind, EndpointKind::Routable);

    // The loopback address is never a candidate even when listed.
    let only_loopback = FakeEnumerator(vec![cand("lo0", "127.0.0.1", true)]);
    assert!(select_endpoint(&only_loopback.candidates()).is_none());
}

// (b) A fe80:: selection must not produce a zone-id-less browsable URL
//     as the primary endpoint.
#[test]
fn test_bare_fe80_is_never_a_primary_endpoint() {
    // The only non-loopback address is fe80:: — the selection falls
    // back to link-local, but the label marks it as a last resort, and
    // the bare-literal detector flags it.
    let ll_only = FakeEnumerator(vec![cand("en0", "fe80::abcd", false)]);
    let ep = select_endpoint(&ll_only.candidates()).expect("last-resort fallback");
    assert_eq!(ep.kind, EndpointKind::LinkLocalFallback);
    assert!(is_bare_link_local_v6(&ep.host));
    let label = endpoint_label(&ep);
    assert!(
        label.contains("link-local"),
        "label marks the fallback: {label}"
    );
    assert!(
        label.contains("unreachable"),
        "label warns unreachability: {label}"
    );

    // A routable candidate outranks any fe80:: candidate: the primary
    // is never bare-fe80 when something routable exists.
    let with_routable = FakeEnumerator(vec![
        cand("en0", "fe80::abcd", false),
        cand("en0", "10.0.0.5", false),
    ]);
    let ep = select_endpoint(&with_routable.candidates()).expect("routable");
    assert!(!is_bare_link_local_v6(&ep.host));
    assert_eq!(ep.kind, EndpointKind::Routable);

    // The detector: fe80:: with a zone id is not "bare".
    assert!(is_bare_link_local_v6("fe80::1"));
    assert!(!is_bare_link_local_v6("fe80::1%en0"));
    assert!(!is_bare_link_local_v6("192.168.1.5"));
}

// (c) Link-local-only environments still get an endpoint via the
//     labeled last-resort fallback.
#[test]
fn test_link_local_only_falls_back_with_label() {
    // IPv4 link-local only.
    let ll4 = FakeEnumerator(vec![cand("en0", "169.254.7.9", false)]);
    let ep = select_endpoint(&ll4.candidates()).expect("last-resort fallback");
    assert_eq!(ep.kind, EndpointKind::LinkLocalFallback);
    assert_eq!(ep.host, "169.254.7.9");

    // Link-local mixed with loopback: still falls back to link-local.
    let ll_and_lo = FakeEnumerator(vec![
        cand("lo0", "127.0.0.1", true),
        cand("en0", "169.254.7.9", false),
        cand("en0", "::1", true),
    ]);
    let ep = select_endpoint(&ll_and_lo.candidates()).expect("last-resort fallback");
    assert_eq!(ep.kind, EndpointKind::LinkLocalFallback);

    // In the fallback, an IPv4 link-local is preferred over IPv6 (a
    // bare fe80 URL is not browser-openable).
    let mixed = FakeEnumerator(vec![
        cand("en0", "fe80::9", false),
        cand("en0", "169.254.7.9", false),
    ]);
    let ep = select_endpoint(&mixed.candidates()).expect("last-resort fallback");
    assert_eq!(ep.host, "169.254.7.9");
    assert_eq!(ep.kind, EndpointKind::LinkLocalFallback);
}

// (d) An explicit bind is always honored over enumeration.
#[test]
fn test_explicit_bind_wins_over_enumeration() {
    // A routable candidate exists, but the explicit bind is reported
    // verbatim — no auto-selection applied.
    let en = FakeEnumerator(vec![
        cand("en0", "192.168.1.50", false),
        cand("en0", "fe80::1", false),
    ]);
    let ep = advertised_endpoint("10.1.2.3", &en).expect("explicit bind endpoint");
    assert_eq!(ep.host, "10.1.2.3");

    // The explicit loopback bind is reported verbatim (normalized to
    // the canonical loopback literal) even when routable addresses
    // exist.
    let ep = advertised_endpoint("127.0.0.1", &en).expect("explicit bind endpoint");
    assert_eq!(ep.host, "127.0.0.1");
    let ep = advertised_endpoint("", &en).expect("enumerated endpoint");
    assert_eq!(ep.host, "192.168.1.50");

    // An empty bind falls through to enumeration; a localhost bind is
    // enumerated like empty (it normalizes to loopback anyway).
    let ep = advertised_endpoint("", &en).expect("enumerated endpoint");
    assert_eq!(ep.host, "192.168.1.50");

    // A link-local-only machine with an explicit bind still reports the
    // explicit bind.
    let ll = FakeEnumerator(vec![cand("en0", "169.254.7.9", false)]);
    let ep = advertised_endpoint("172.16.0.4", &ll).expect("explicit bind endpoint");
    assert_eq!(ep.host, "172.16.0.4");
}

// Deterministic order: routable IPv4 before IPv6, numeric within family.
#[test]
fn test_selection_order_is_deterministic() {
    let en = FakeEnumerator(vec![
        cand("wlan0", "2001:db8::9", false),
        cand("en0", "192.168.30.7", false),
        cand("en0", "192.168.10.7", false),
        cand("en1", "fe80::2", false),
    ]);
    let ep = select_endpoint(&en.candidates()).expect("routable");
    // IPv4 first, numerically ascending: 192.168.10.7 < 192.168.30.7.
    assert_eq!(ep.host, "192.168.10.7");
    // Same input, same answer, repeatedly.
    for _ in 0..5 {
        let ep2 = select_endpoint(&en.candidates()).expect("routable");
        assert_eq!(ep2.host, "192.168.10.7");
    }
}

// The label surface: a routable endpoint labels plainly.
#[test]
fn test_endpoint_label_routable_is_plain() {
    let en = FakeEnumerator(vec![cand("en0", "192.168.1.50", false)]);
    let ep = select_endpoint(&en.candidates()).expect("routable");
    assert_eq!(endpoint_label(&ep), "192.168.1.50");
}
