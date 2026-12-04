//! Sending one webhook: the address is resolved and every address it
//! resolves to is checked, the connection is made to the address that
//! was checked, and the body is signed the way Mercury signs to Payvy.
//! No transaction and no lock is held here; callers claim first and
//! record after.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use payvy_domain::webhooks::{UrlShape, check_url_shape, loopback_ip, refused_ip};

/// What one attempt came back with: an HTTP status, or a fixed failure
/// word (never a response body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub status_code: Option<i32>,
    pub failure: Option<&'static str>,
}

impl Outcome {
    pub fn delivered(&self) -> bool {
        matches!(self.status_code, Some(200..=299))
    }
}

/// Resolve a webhook URL and check every resulting address. Returns
/// the shape and the exact address the connection must be made to, so
/// a DNS change between check and connect cannot redirect it inward.
pub async fn resolve_checked(url: &str) -> Result<(UrlShape, SocketAddr), String> {
    let shape = check_url_shape(url, cfg!(debug_assertions))?;
    let addrs: Vec<SocketAddr> = if let Ok(ip) = shape.host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, shape.port)]
    } else {
        tokio::net::lookup_host((shape.host.as_str(), shape.port))
            .await
            .map_err(|_| "connect".to_string())?
            .collect()
    };
    if addrs.is_empty() {
        return Err("connect".into());
    }
    for addr in &addrs {
        let ip = addr.ip();
        if refused_ip(ip) || (loopback_ip(ip) && !cfg!(debug_assertions)) {
            return Err("refused_address".into());
        }
    }
    Ok((shape, addrs[0]))
}

/// The signature header: Mercury's shape, one `v1=` per live secret
/// (two during a rotation's overlap).
pub fn signature_header(secrets: &[String], t: i64, body: &[u8]) -> String {
    let mut parts = vec![format!("t={t}")];
    for secret in secrets {
        let signed = crate::mercury_webhook::sign(secret, t, body);
        if let Some(v1) = signed.split("v1=").nth(1) {
            parts.push(format!("v1={v1}"));
        }
    }
    parts.join(",")
}

/// POST the body once. Redirects are not followed; the response body is
/// read only to discard it.
pub async fn post(
    shape: &UrlShape,
    addr: SocketAddr,
    url: &str,
    body: &str,
    secrets: &[String],
    now_unix: i64,
) -> Outcome {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .user_agent("Payvy-Webhooks");
    if shape.host.parse::<IpAddr>().is_err() {
        builder = builder.resolve(&shape.host, addr);
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(_) => {
            return Outcome {
                status_code: None,
                failure: Some("connect"),
            };
        }
    };
    let header = signature_header(secrets, now_unix, body.as_bytes());
    match client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Payvy-Signature", header)
        .body(body.to_owned())
        .send()
        .await
    {
        Ok(resp) => {
            let code = resp.status().as_u16() as i32;
            let _ = resp.bytes().await;
            if (200..=299).contains(&code) {
                Outcome {
                    status_code: Some(code),
                    failure: None,
                }
            } else {
                Outcome {
                    status_code: Some(code),
                    failure: Some("status"),
                }
            }
        }
        Err(e) => {
            let failure = if e.is_timeout() {
                "timeout"
            } else if e.is_connect() {
                "connect"
            } else if format!("{e:?}").to_lowercase().contains("tls")
                || format!("{e}").to_lowercase().contains("certificate")
            {
                "tls"
            } else {
                "connect"
            };
            Outcome {
                status_code: None,
                failure: Some(failure),
            }
        }
    }
}

/// Resolve, check, and send; a refused address never reaches HTTP.
pub async fn deliver(url: &str, body: &str, secrets: &[String], now_unix: i64) -> Outcome {
    match resolve_checked(url).await {
        Ok((shape, addr)) => post(&shape, addr, url, body, secrets, now_unix).await,
        Err(word) => Outcome {
            status_code: None,
            failure: Some(if word == "connect" {
                "connect"
            } else {
                "refused_address"
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example in docs/webhooks.md.
    #[test]
    fn signature_matches_the_docs_vector() {
        let body = "{\"delivery_id\":\"00000000-0000-0000-0000-000000000001\",\"events\":[]}";
        let header = signature_header(
            &["whsec_example_secret_for_docs".to_string()],
            1_767_225_600,
            body.as_bytes(),
        );
        assert_eq!(
            header,
            "t=1767225600,v1=c2a15aba7de62270da46f47f009819c63bc150d7ab093b1d0b31f2a86bdbb0ec"
        );
        crate::mercury_webhook::verify(
            "whsec_example_secret_for_docs",
            &header,
            body.as_bytes(),
            1_767_225_600,
        )
        .unwrap();
    }
}
