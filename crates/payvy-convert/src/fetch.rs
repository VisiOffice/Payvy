//! Fetching the original and uploading the PDF: only from the one
//! configured storage host, only `https` (plain `http` only to a
//! loopback host, for local stores), redirects never followed, the
//! resolved address checked with the outgoing-webhook rules
//! (`payvy_domain::webhooks::refused_ip`) and the connection made to
//! the checked address. Bodies are streamed under a size cap. Signed
//! links are secrets: nothing here logs a URL.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use payvy_domain::webhooks::{loopback_ip, refused_ip};
use url::Url;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// One transfer's limit. The service's overall deadline (see
/// `service`) is shorter than the caller's, and download, scan,
/// conversion and upload must all fit inside it.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Whether private, loopback and link-local storage addresses are
/// allowed: only with `PAYVY_CONVERTER_ALLOW_PRIVATE_STORAGE=true`.
pub fn allow_private_from_env() -> bool {
    std::env::var("PAYVY_CONVERTER_ALLOW_PRIVATE_STORAGE")
        .is_ok_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    #[error("refused link")]
    Refused,
    #[error("fetch failed")]
    Failed,
    #[error("file too large")]
    TooLarge,
}

/// Checks scheme and exact host before any request is made. The allowed
/// host is `host` or `host:port`; with a port, the link's port must match.
pub fn check_link(raw: &str, allowed_host: &str) -> Result<Url, FetchError> {
    let url = Url::parse(raw).map_err(|_| FetchError::Refused)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FetchError::Refused);
    }
    let host = url.host_str().ok_or(FetchError::Refused)?;
    let (allowed_name, allowed_port) = parse_allowed_host(allowed_host);
    if !bare_host(host).eq_ignore_ascii_case(allowed_name) {
        return Err(FetchError::Refused);
    }
    // With a configured port the link's port must match it exactly;
    // with none, only the scheme's default port is allowed.
    let default_port = match url.scheme() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    match allowed_port {
        Some(port) => {
            if url.port_or_known_default() != Some(port) {
                return Err(FetchError::Refused);
            }
        }
        None => {
            if url.port_or_known_default() != default_port {
                return Err(FetchError::Refused);
            }
        }
    }
    let loopback = host.eq_ignore_ascii_case("localhost")
        || bare_host(host)
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback => Ok(url),
        _ => Err(FetchError::Refused),
    }
}

/// A host without brackets: `url` keeps them on an IPv6 literal.
fn bare_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// Splits the configured host into name and optional port, handling a
/// bracketed IPv6 literal (`[::1]:8336` or `[::1]`).
fn parse_allowed_host(allowed_host: &str) -> (&str, Option<u16>) {
    let allowed_host = allowed_host.trim();
    if let Some(rest) = allowed_host.strip_prefix('[')
        && let Some((name, after)) = rest.split_once(']')
    {
        let port = after.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        return (name, port);
    }
    match allowed_host.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
            (h, p.parse::<u16>().ok())
        }
        _ => (allowed_host, None),
    }
}

/// Resolves the host, checks every resulting address, and returns the
/// exact address the connection must be made to. Loopback, private and
/// link-local addresses are refused unless `allow_private` (from
/// `PAYVY_CONVERTER_ALLOW_PRIVATE_STORAGE=true`), whatever the build.
pub async fn resolve_checked(url: &Url, allow_private: bool) -> Result<SocketAddr, FetchError> {
    let host = bare_host(url.host_str().ok_or(FetchError::Refused)?);
    let port = url.port_or_known_default().ok_or(FetchError::Refused)?;
    let addrs: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else if host.eq_ignore_ascii_case("localhost") {
        vec![SocketAddr::new(IpAddr::from([127, 0, 0, 1]), port)]
    } else {
        tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| FetchError::Failed)?
            .collect()
    };
    if addrs.is_empty() {
        return Err(FetchError::Failed);
    }
    for addr in &addrs {
        let ip = addr.ip();
        if !allow_private && (refused_ip(ip) || loopback_ip(ip)) {
            return Err(FetchError::Refused);
        }
    }
    Ok(addrs[0])
}

/// A client pinned to the checked address, with no redirects.
pub fn client_for(url: &Url, addr: SocketAddr) -> Result<reqwest::Client, FetchError> {
    let host = bare_host(url.host_str().ok_or(FetchError::Refused)?);
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .no_proxy()
        .user_agent("Payvy-Converter");
    if host.parse::<IpAddr>().is_err() && !host.eq_ignore_ascii_case("localhost") {
        builder = builder.resolve(host, addr);
    }
    builder.build().map_err(|_| FetchError::Failed)
}

/// Downloads with a streamed cap: an oversize body is cut off, never held.
pub async fn download_capped(
    client: &reqwest::Client,
    url: &Url,
    cap: usize,
) -> Result<Vec<u8>, FetchError> {
    let mut res = client
        .get(url.clone())
        .send()
        .await
        .map_err(|_| FetchError::Failed)?;
    if !res.status().is_success() {
        // A redirect (3xx) lands here too: it is never followed.
        return Err(FetchError::Failed);
    }
    if res.content_length().is_some_and(|n| n as usize > cap) {
        return Err(FetchError::TooLarge);
    }
    let mut out = Vec::new();
    loop {
        let chunk = res.chunk().await.map_err(|_| FetchError::Failed)?;
        let Some(chunk) = chunk else { break };
        if out.len() + chunk.len() > cap {
            return Err(FetchError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Uploads the PDF. A redirect or any non-success status is a failure.
pub async fn upload_pdf(
    client: &reqwest::Client,
    url: &Url,
    pdf: Vec<u8>,
) -> Result<(), FetchError> {
    let res = client
        .put(url.clone())
        .header(reqwest::header::CONTENT_TYPE, "application/pdf")
        .body(pdf)
        .send()
        .await
        .map_err(|_| FetchError::Failed)?;
    if res.status().is_success() {
        Ok(())
    } else {
        Err(FetchError::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_storage_host_and_https_pass() {
        assert!(check_link("https://storage.example.com/a?sig=1", "storage.example.com").is_ok());
        assert_eq!(
            check_link("https://other.example.com/a", "storage.example.com"),
            Err(FetchError::Refused)
        );
        assert_eq!(
            check_link("http://storage.example.com/a", "storage.example.com"),
            Err(FetchError::Refused)
        );
        assert_eq!(
            check_link("https://user@storage.example.com/a", "storage.example.com"),
            Err(FetchError::Refused)
        );
        assert!(check_link("http://127.0.0.1:8336/a", "127.0.0.1:8336").is_ok());
        assert_eq!(
            check_link("http://127.0.0.1:9999/a", "127.0.0.1:8336"),
            Err(FetchError::Refused)
        );
        // No configured port: only the scheme's default port passes.
        assert_eq!(
            check_link("https://storage.example.com:8443/a", "storage.example.com"),
            Err(FetchError::Refused)
        );
        assert!(check_link("https://storage.example.com:443/a", "storage.example.com").is_ok());
        // A bracketed IPv6 literal host, with and without a port.
        assert!(check_link("http://[::1]:8336/a", "[::1]:8336").is_ok());
        assert_eq!(
            check_link("http://[::1]:9999/a", "[::1]:8336"),
            Err(FetchError::Refused)
        );
    }
}
