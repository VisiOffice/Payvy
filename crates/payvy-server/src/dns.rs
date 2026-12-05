//! Injectable DNS TXT resolver for SSO domain verification (`sso.domain_verify`).
//!
//! Production uses [`SystemTxtResolver`], a minimal RFC 1035 TXT query client
//! over UDP (with TCP fallback on truncation) talking to the host's configured
//! nameservers from `/etc/resolv.conf`. Tests inject an in-memory resolver so
//! they never touch real DNS.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const TYPE_TXT: u16 = 16;
const CLASS_IN: u16 = 1;

pub trait TxtResolver: Send + Sync {
    fn lookup_txt<'a>(
        &'a self,
        domain: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<String>>> + Send + 'a>>;
}

/// Production DNS TXT resolver querying system nameservers from `/etc/resolv.conf`.
#[derive(Debug, Clone, Default)]
pub struct SystemTxtResolver;

impl TxtResolver for SystemTxtResolver {
    fn lookup_txt<'a>(
        &'a self,
        domain: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<String>>> + Send + 'a>> {
        Box::pin(async move {
            let servers = system_nameservers();
            let mut last_err = anyhow::anyhow!("no DNS nameservers configured");
            for server in servers {
                match query_txt_server(server, domain).await {
                    Ok(records) => return Ok(records),
                    Err(e) => last_err = e,
                }
            }
            Err(last_err)
        })
    }
}

/// Debug-only HTTP TXT resolver for Playwright E2E tests (`PAYVY_SSO_TEST_DNS_URL`
/// on `http://127.0.0.1`), matching the fake bank pattern.
#[cfg(debug_assertions)]
pub struct HttpTestTxtResolver {
    base_url: String,
    client: reqwest::Client,
}

#[cfg(debug_assertions)]
impl HttpTestTxtResolver {
    pub fn new(base_url: String) -> anyhow::Result<Self> {
        let parsed = reqwest::Url::parse(&base_url)?;
        anyhow::ensure!(
            parsed.scheme() == "http" && parsed.host_str() == Some("127.0.0.1"),
            "PAYVY_SSO_TEST_DNS_URL must be an http://127.0.0.1 URL"
        );
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()?,
        })
    }
}

#[cfg(debug_assertions)]
impl TxtResolver for HttpTestTxtResolver {
    fn lookup_txt<'a>(
        &'a self,
        domain: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<String>>> + Send + 'a>> {
        Box::pin(async move {
            let mut url = reqwest::Url::parse(&format!("{}/_test/dns-txt", self.base_url))?;
            url.query_pairs_mut().append_pair("domain", domain);
            let records: Vec<String> = self
                .client
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            Ok(records)
        })
    }
}

fn system_nameservers() -> Vec<SocketAddr> {
    let mut out = Vec::new();
    if let Ok(text) = std::fs::read_to_string("/etc/resolv.conf") {
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if let Some(rest) = line.strip_prefix("nameserver")
                && let Some(addr_str) = rest.split_whitespace().next()
                && let Ok(ip) = addr_str.parse::<IpAddr>()
            {
                out.push(SocketAddr::new(ip, 53));
            }
        }
    }
    if out.is_empty() {
        out.push("1.1.1.1:53".parse().unwrap());
        out.push("8.8.8.8:53".parse().unwrap());
    }
    out
}

async fn query_txt_server(server: SocketAddr, domain: &str) -> anyhow::Result<Vec<String>> {
    let mut id_bytes = [0u8; 2];
    getrandom::fill(&mut id_bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let tx_id = u16::from_be_bytes(id_bytes);
    let query = encode_txt_query(tx_id, domain)?;

    let bind_addr = if server.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr).await?;
    sock.connect(server).await?;
    sock.send(&query).await?;

    let mut buf = [0u8; 4096];
    let len = tokio::time::timeout(DNS_TIMEOUT, sock.recv(&mut buf)).await??;
    let resp = &buf[..len];

    // If truncated (TC bit = 0x0200 in flags), retry over TCP.
    if resp.len() >= 4 && (u16::from_be_bytes([resp[2], resp[3]]) & 0x0200) != 0 {
        return query_txt_tcp(server, tx_id, &query).await;
    }
    parse_txt_response(tx_id, resp)
}

async fn query_txt_tcp(
    server: SocketAddr,
    tx_id: u16,
    query: &[u8],
) -> anyhow::Result<Vec<String>> {
    let mut stream = tokio::time::timeout(DNS_TIMEOUT, TcpStream::connect(server)).await??;
    let len = u16::try_from(query.len()).map_err(|_| anyhow::anyhow!("DNS query too large"))?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(query).await?;
    let mut len_buf = [0u8; 2];
    tokio::time::timeout(DNS_TIMEOUT, stream.read_exact(&mut len_buf)).await??;
    let resp_len = u16::from_be_bytes(len_buf) as usize;
    anyhow::ensure!(resp_len <= 65_535, "DNS TCP response too large");
    let mut resp = vec![0u8; resp_len];
    tokio::time::timeout(DNS_TIMEOUT, stream.read_exact(&mut resp)).await??;
    parse_txt_response(tx_id, &resp)
}

/// Encodes a standard RFC 1035 DNS query for QTYPE=TXT, QCLASS=IN.
pub fn encode_txt_query(tx_id: u16, domain: &str) -> anyhow::Result<Vec<u8>> {
    let mut msg = Vec::with_capacity(64);
    msg.extend_from_slice(&tx_id.to_be_bytes());
    msg.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
    msg.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    msg.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
    msg.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT=0
    msg.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT=0
    for label in domain.trim_end_matches('.').split('.') {
        anyhow::ensure!(!label.is_empty() && label.len() <= 63, "invalid DNS label");
        msg.push(label.len() as u8);
        msg.extend_from_slice(label.as_bytes());
    }
    msg.push(0);
    msg.extend_from_slice(&TYPE_TXT.to_be_bytes());
    msg.extend_from_slice(&CLASS_IN.to_be_bytes());
    Ok(msg)
}

fn skip_name(msg: &[u8], mut offset: usize) -> anyhow::Result<usize> {
    let mut jumps = 0;
    loop {
        anyhow::ensure!(offset < msg.len(), "DNS name truncated");
        let len = msg[offset];
        if len == 0 {
            return Ok(offset + 1);
        }
        if (len & 0xC0) == 0xC0 {
            anyhow::ensure!(offset + 1 < msg.len(), "DNS pointer truncated");
            return Ok(offset + 2);
        }
        anyhow::ensure!((len & 0xC0) == 0, "invalid DNS label header");
        offset += 1 + (len as usize);
        jumps += 1;
        anyhow::ensure!(jumps <= 128, "DNS name too deep");
    }
}

/// Parses TXT answer records from a DNS response packet.
pub fn parse_txt_response(expected_tx_id: u16, msg: &[u8]) -> anyhow::Result<Vec<String>> {
    anyhow::ensure!(msg.len() >= 12, "DNS response too short");
    let tx_id = u16::from_be_bytes([msg[0], msg[1]]);
    anyhow::ensure!(tx_id == expected_tx_id, "DNS transaction id mismatch");
    let flags = u16::from_be_bytes([msg[2], msg[3]]);
    let rcode = flags & 0x000F;
    // NXDOMAIN (3) simply means no records exist.
    if rcode == 3 {
        return Ok(Vec::new());
    }
    anyhow::ensure!(rcode == 0, "DNS lookup failed with rcode {rcode}");

    let qdcount = u16::from_be_bytes([msg[4], msg[5]]) as usize;
    let ancount = u16::from_be_bytes([msg[6], msg[7]]) as usize;

    let mut offset = 12;
    for _ in 0..qdcount {
        offset = skip_name(msg, offset)?;
        anyhow::ensure!(offset + 4 <= msg.len(), "DNS question truncated");
        offset += 4;
    }

    let mut records = Vec::new();
    for _ in 0..ancount {
        offset = skip_name(msg, offset)?;
        anyhow::ensure!(offset + 10 <= msg.len(), "DNS answer header truncated");
        let rtype = u16::from_be_bytes([msg[offset], msg[offset + 1]]);
        let rclass = u16::from_be_bytes([msg[offset + 2], msg[offset + 3]]);
        let rdlength = u16::from_be_bytes([msg[offset + 8], msg[offset + 9]]) as usize;
        offset += 10;
        anyhow::ensure!(offset + rdlength <= msg.len(), "DNS answer RDATA truncated");
        let rdata = &msg[offset..offset + rdlength];
        offset += rdlength;

        if rtype == TYPE_TXT && rclass == CLASS_IN {
            let mut pos = 0;
            let mut combined = String::new();
            while pos < rdata.len() {
                let slen = rdata[pos] as usize;
                pos += 1;
                if pos + slen > rdata.len() {
                    break;
                }
                if let Ok(chunk) = std::str::from_utf8(&rdata[pos..pos + slen]) {
                    combined.push_str(chunk);
                }
                pos += slen;
            }
            if !combined.is_empty() {
                records.push(combined);
            }
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_query_and_parses_txt_response_with_compression() {
        let q = encode_txt_query(0x1234, "acme.example").unwrap();
        assert_eq!(&q[0..2], &[0x12, 0x34]);

        // Craft a minimal valid response echoing the question + 1 TXT answer ("payvy-verify=abc123").
        let mut resp = q.clone();
        resp[2] = 0x81; // QR=1, RD=1
        resp[3] = 0x80; // RA=1, RCODE=0
        resp[6] = 0x00;
        resp[7] = 0x01; // ANCOUNT=1
        // Answer: pointer to offset 12 (0xC00C), TYPE=TXT(16), CLASS=IN(1), TTL=60
        resp.extend_from_slice(&[0xC0, 0x0C]);
        resp.extend_from_slice(&TYPE_TXT.to_be_bytes());
        resp.extend_from_slice(&CLASS_IN.to_be_bytes());
        resp.extend_from_slice(&60u32.to_be_bytes());
        // Split across two character-strings to test concatenation.
        let part1 = b"payvy-verify=";
        let part2 = b"abc123";
        let rdlen = (1 + part1.len() + 1 + part2.len()) as u16;
        resp.extend_from_slice(&rdlen.to_be_bytes());
        resp.push(part1.len() as u8);
        resp.extend_from_slice(part1);
        resp.push(part2.len() as u8);
        resp.extend_from_slice(part2);

        let txts = parse_txt_response(0x1234, &resp).unwrap();
        assert_eq!(txts, vec!["payvy-verify=abc123"]);
    }
}
