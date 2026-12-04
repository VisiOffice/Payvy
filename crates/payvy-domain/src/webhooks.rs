//! Outgoing webhooks: the pure rules — which addresses Payvy may send
//! to, which kinds an endpoint subscribes to, and the retry schedule.
//! A webhook is a nudge, never the truth: it lists event ids and kinds,
//! and the receiver reads the events themselves from the event feed.

use std::net::IpAddr;

/// Whether an address may never receive a webhook: private, link-local
/// (including the cloud metadata range), or unspecified. Loopback is
/// judged separately by the caller (debug builds allow it, for tests).
/// The same rules the ledger's outbound origin check uses.
///
/// An IPv4 address written as IPv6 (`::ffff:10.0.0.1`, or behind the
/// NAT64 prefix) is judged as the IPv4 address it reaches. Shared
/// address space (100.64.0.0/10, which carrier NAT and private overlay
/// networks use) and the other ranges that are not the public internet
/// are refused too.
pub fn refused_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && o[1] & 0xc0 == 64)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && o[1] & 0xfe == 18)
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            // NAT64 (64:ff9b::/96): the last 32 bits are an IPv4 address.
            if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
                let v4 = std::net::Ipv4Addr::new(
                    (s[6] >> 8) as u8,
                    s[6] as u8,
                    (s[7] >> 8) as u8,
                    s[7] as u8,
                );
                return v4.is_loopback() || refused_ip(IpAddr::V4(v4));
            }
            v6.is_unspecified()
                || v6.is_multicast()
                || s[0] & 0xffc0 == 0xfe80
                || s[0] & 0xfe00 == 0xfc00
        }
    }
}

/// Loopback, including an IPv4 loopback address written as IPv6.
pub fn loopback_ip(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// The shape of a webhook URL that can be checked without resolving
/// anything: scheme, credentials, length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlShape {
    pub https: bool,
    /// The host is a loopback literal or `localhost`.
    pub loopback_host: bool,
    pub host: String,
    pub port: u16,
}

/// Checks a webhook URL's shape. `allow_loopback_http` is the debug-build
/// allowance for tests on this machine, matching the bank sandboxes.
/// Host resolution and the per-address rules happen at send time.
pub fn check_url_shape(url: &str, allow_loopback_http: bool) -> Result<UrlShape, String> {
    if url.chars().count() > 2000 {
        return Err("the address is at most 2,000 characters".into());
    }
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "the address must start with https://".to_string())?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("the address has no host".into());
    }
    if authority.contains('@') {
        return Err("the address must not contain credentials".into());
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| "the port is not valid".to_string())?,
        ),
        _ => (
            authority.to_string(),
            if scheme == "https" { 443 } else { 80 },
        ),
    };
    if host.is_empty() {
        return Err("the address has no host".into());
    }
    let loopback_host = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    match scheme {
        "https" => Ok(UrlShape {
            https: true,
            loopback_host,
            host,
            port,
        }),
        "http" if allow_loopback_http && loopback_host => Ok(UrlShape {
            https: false,
            loopback_host,
            host,
            port,
        }),
        "http" => Err("the address must use https".into()),
        _ => Err("the address must start with https://".into()),
    }
}

/// A kinds entry: an exact event kind (`bill.paid`) or a prefix ending
/// in `.*` (`bill.*`). New kinds appear over time, so any well-shaped
/// entry is accepted.
pub fn valid_kind_pattern(s: &str) -> bool {
    let body = s.strip_suffix(".*").unwrap_or(s);
    !body.is_empty()
        && body.len() <= 60
        && body
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_')
        && !body.starts_with('.')
        && !body.ends_with('.')
}

/// Whether an event of `kind` matches a subscription list. An empty
/// list subscribes to everything.
pub fn kind_matches(patterns: &[String], kind: &str) -> bool {
    patterns.is_empty()
        || patterns.iter().any(|p| match p.strip_suffix(".*") {
            Some(prefix) => {
                kind.starts_with(prefix)
                    && kind.len() > prefix.len()
                    && kind.as_bytes().get(prefix.len()) == Some(&b'.')
            }
            None => p == kind,
        })
}

/// Retry delay after this many consecutive failures: 1 min, 5 min,
/// 30 min, 2 h, 6 h, then every 6 h.
pub fn backoff_seconds(consecutive_failures: i32) -> i64 {
    match consecutive_failures {
        i32::MIN..=1 => 60,
        2 => 300,
        3 => 1800,
        4 => 7200,
        _ => 21_600,
    }
}

/// After this long failing without a break, an endpoint stops until an
/// Admin resumes it.
pub const FAILING_AFTER_SECONDS: i64 = 24 * 60 * 60;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_that_are_refused() {
        for s in [
            "10.0.0.5",
            "172.16.1.1",
            "192.168.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "fe80::1",
            "fd00::1",
            "::",
        ] {
            assert!(refused_ip(s.parse().unwrap()), "{s}");
        }
        for s in ["8.8.8.8", "1.1.1.1", "203.0.113.7", "2606:4700:4700::1111"] {
            assert!(!refused_ip(s.parse().unwrap()), "{s}");
        }
        assert!(!refused_ip("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn an_inside_address_in_another_spelling_is_still_refused() {
        // IPv4 written as IPv6, NAT64, shared address space (carrier NAT
        // and private overlay networks), and ranges that aren't the
        // public internet.
        for s in [
            "::ffff:10.0.0.5",
            "::ffff:169.254.169.254",
            "64:ff9b::a00:5",
            "64:ff9b::7f00:1",
            "100.64.0.1",
            "100.95.75.126",
            "100.127.255.254",
            "198.18.0.1",
            "192.0.0.8",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "0.1.2.3",
            "ff02::1",
        ] {
            assert!(refused_ip(s.parse().unwrap()), "{s}");
        }
        // Either side of shared address space is public.
        for s in [
            "100.63.255.255",
            "100.128.0.1",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
        ] {
            assert!(!refused_ip(s.parse().unwrap()), "{s}");
        }
        assert!(loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(loopback_ip("::1".parse().unwrap()));
        assert!(!loopback_ip("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn url_shapes() {
        assert!(check_url_shape("https://hooks.example.com/payvy", false).is_ok());
        assert!(check_url_shape("http://hooks.example.com/payvy", false).is_err());
        assert!(check_url_shape("http://127.0.0.1:9000/x", true).is_ok());
        assert!(check_url_shape("http://127.0.0.1:9000/x", false).is_err());
        assert!(check_url_shape("http://localhost/x", true).is_ok());
        assert!(check_url_shape("https://user:pass@hooks.example.com/x", true).is_err());
        assert!(
            check_url_shape("https://hooks.example.com/x", true)
                .unwrap()
                .port
                == 443
        );
        assert!(check_url_shape(&format!("https://h.example/{}", "x".repeat(2000)), true).is_err());
    }

    #[test]
    fn kind_patterns() {
        assert!(valid_kind_pattern("bill.paid"));
        assert!(valid_kind_pattern("bill.*"));
        assert!(!valid_kind_pattern("Bill.*"));
        assert!(!valid_kind_pattern("bill.*.paid"));
        assert!(!valid_kind_pattern(""));
        let pats = vec!["bill.*".to_string()];
        assert!(kind_matches(&pats, "bill.paid"));
        assert!(!kind_matches(&pats, "bill"));
        assert!(!kind_matches(&pats, "billing.paid"));
        assert!(kind_matches(&[], "anything.at.all"));
        assert!(kind_matches(&["bill.paid".to_string()], "bill.paid"));
        assert!(!kind_matches(&["bill.paid".to_string()], "bill.voided"));
    }

    #[test]
    fn backoff_walks_the_schedule() {
        assert_eq!(backoff_seconds(1), 60);
        assert_eq!(backoff_seconds(2), 300);
        assert_eq!(backoff_seconds(3), 1800);
        assert_eq!(backoff_seconds(4), 7200);
        assert_eq!(backoff_seconds(5), 21600);
        assert_eq!(backoff_seconds(50), 21600);
    }
}
