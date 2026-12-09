//! An optional malware scan with `clamd` (`INSTREAM` over TCP). The
//! file is never written to disk here. When the scanner can't be
//! reached a configured scan fails closed, never skipped quietly.
//! Shared by the Payvy server (portal uploads) and the converter service.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What the scan says about a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    /// The scanner's name for what it found. Kept out of anything a
    /// vendor or a converter caller sees.
    Infected(String),
}

pub enum Scanner {
    /// `clamd` at `host:port`.
    Clamd { addr: String },
    /// Tests: a fixed rule instead of a scanner.
    Rule(fn(&[u8]) -> Verdict),
}

const TIMEOUT: Duration = Duration::from_secs(60);
const CHUNK: usize = 64 * 1024;
/// clamd answers in one short line.
const MAX_REPLY: usize = 4096;

impl Scanner {
    /// From `PAYVY_CLAMAV_ADDR`; None when unset or empty.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        match std::env::var("PAYVY_CLAMAV_ADDR") {
            Ok(addr) if !addr.trim().is_empty() => Ok(Some(Self::clamd(addr.trim())?)),
            _ => Ok(None),
        }
    }

    /// From a named variable; None when unset or empty.
    pub fn from_env_var(name: &str) -> anyhow::Result<Option<Self>> {
        match std::env::var(name) {
            Ok(addr) if !addr.trim().is_empty() => Ok(Some(Self::clamd(addr.trim())?)),
            _ => Ok(None),
        }
    }

    pub fn clamd(addr: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            addr.rsplit_once(':')
                .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok()),
            "clamd address must be host:port, where clamd listens on TCP"
        );
        Ok(Self::Clamd {
            addr: addr.to_owned(),
        })
    }

    pub fn rule(rule: fn(&[u8]) -> Verdict) -> Self {
        Self::Rule(rule)
    }

    pub async fn scan(&self, bytes: &[u8]) -> anyhow::Result<Verdict> {
        match self {
            Scanner::Rule(rule) => Ok(rule(bytes)),
            Scanner::Clamd { addr } => tokio::time::timeout(TIMEOUT, clamd(addr, bytes))
                .await
                .map_err(|_| anyhow::anyhow!("the malware scanner didn't answer in time"))?,
        }
    }

    /// Whether a configured `clamd` answers `PING`, for `/health`.
    pub async fn reachable(&self) -> bool {
        match self {
            Scanner::Rule(_) => true,
            Scanner::Clamd { addr } => tokio::time::timeout(Duration::from_secs(3), ping(addr))
                .await
                .is_ok_and(|r| r),
        }
    }
}

async fn ping(addr: &str) -> bool {
    let Ok(mut stream) = tokio::net::TcpStream::connect(addr).await else {
        return false;
    };
    if stream.write_all(b"zPING\0").await.is_err() {
        return false;
    }
    let mut buf = [0u8; 32];
    match stream.read(&mut buf).await {
        Ok(n) => String::from_utf8_lossy(&buf[..n]).contains("PONG"),
        Err(_) => false,
    }
}

async fn clamd(addr: &str, bytes: &[u8]) -> anyhow::Result<Verdict> {
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|e| anyhow::anyhow!("couldn't reach the malware scanner: {e}"))?;
    stream.write_all(b"zINSTREAM\0").await?;
    for chunk in bytes.chunks(CHUNK) {
        let len = u32::try_from(chunk.len())?;
        stream.write_all(&len.to_be_bytes()).await?;
        stream.write_all(chunk).await?;
    }
    stream.write_all(&0u32.to_be_bytes()).await?;
    stream.flush().await?;
    let mut reply = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        reply.extend_from_slice(&buf[..n]);
        if reply.contains(&0) || reply.len() > MAX_REPLY {
            break;
        }
    }
    parse_reply(&reply)
}

/// `stream: OK`, `stream: <signature> FOUND`, or an error line.
fn parse_reply(raw: &[u8]) -> anyhow::Result<Verdict> {
    let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
    let text = String::from_utf8_lossy(&raw[..end]);
    let text = text.trim();
    let body = text.strip_prefix("stream:").map_or(text, str::trim);
    if body == "OK" {
        return Ok(Verdict::Clean);
    }
    if let Some(name) = body.strip_suffix("FOUND") {
        return Ok(Verdict::Infected(name.trim().to_owned()));
    }
    anyhow::bail!("the malware scanner couldn't scan the file")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn replies_are_read() {
        assert_eq!(parse_reply(b"stream: OK\0").unwrap(), Verdict::Clean);
        assert_eq!(
            parse_reply(b"stream: Eicar-Signature FOUND\0").unwrap(),
            Verdict::Infected("Eicar-Signature".into())
        );
        assert!(parse_reply(b"INSTREAM size limit exceeded. ERROR\0").is_err());
        assert!(parse_reply(b"").is_err());
    }

    #[test]
    fn the_address_is_host_and_port() {
        assert!(Scanner::clamd("clamav:3310").is_ok());
        assert!(Scanner::clamd("127.0.0.1:3310").is_ok());
        assert!(Scanner::clamd("clamav").is_err());
        assert!(Scanner::clamd(":3310").is_err());
    }

    #[tokio::test]
    async fn speaks_instream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut command = [0u8; 10];
                s.read_exact(&mut command).await.unwrap();
                assert_eq!(&command, b"zINSTREAM\0");
                let mut file = Vec::new();
                loop {
                    let mut len = [0u8; 4];
                    s.read_exact(&mut len).await.unwrap();
                    let len = u32::from_be_bytes(len) as usize;
                    if len == 0 {
                        break;
                    }
                    let mut chunk = vec![0u8; len];
                    s.read_exact(&mut chunk).await.unwrap();
                    file.extend(chunk);
                }
                let bad = file.windows(5).any(|w| w == b"EICAR");
                let reply: &[u8] = if bad {
                    b"stream: Eicar-Test FOUND\0"
                } else {
                    b"stream: OK\0"
                };
                s.write_all(reply).await.unwrap();
            }
        });
        let scanner = Scanner::clamd(&addr).unwrap();
        let mut big = vec![b'a'; CHUNK * 2 + 17];
        assert_eq!(scanner.scan(&big).await.unwrap(), Verdict::Clean);
        big.extend_from_slice(b"EICAR");
        assert_eq!(
            scanner.scan(&big).await.unwrap(),
            Verdict::Infected("Eicar-Test".into())
        );
    }

    #[tokio::test]
    async fn an_unreachable_scanner_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        assert!(
            Scanner::clamd(&addr)
                .unwrap()
                .scan(b"%PDF-1.7")
                .await
                .is_err()
        );
    }
}
