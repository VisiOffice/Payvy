//! Outbound email: sign-in links and workflow notifications. One small adapter
//! with a backend per sender, like document storage. Without one configured,
//! mail is written to the log, which is enough to sign in on a development
//! machine and never enough in production (the server warns at startup).

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    pub to: String,
    /// Where a reply goes, when the sender wants one somewhere other
    /// than its own address (a company's AP inbox). None is as before.
    pub reply_to: Option<String>,
    /// The name the mail comes from, in place of the configured sender's
    /// (a company's vendor portal sender name). The address never changes.
    pub from_name: Option<String>,
    pub subject: String,
    /// Always present, and complete on its own.
    pub text: String,
    /// The same message as HTML, sent beside the text as an alternative.
    /// `None` sends text alone, exactly as before HTML mail existed.
    pub html: Option<String>,
}

/// Safe, bounded delivery classifications. Never persist provider response bodies.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum DeliveryFailure {
    #[error("email provider rate limited the request")]
    RateLimited,
    #[error("email provider refused the message")]
    Refused,
    #[error("email delivery is uncertain; not retried automatically")]
    Uncertain,
}
fn failure(status: reqwest::StatusCode) -> DeliveryFailure {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        DeliveryFailure::RateLimited
    } else if status.is_client_error() {
        DeliveryFailure::Refused
    } else {
        DeliveryFailure::Uncertain
    }
}

pub enum Mailer {
    /// Writes each message to the log.
    Log,
    /// Keeps each message, for tests.
    Memory(Arc<Mutex<Vec<Mail>>>),
    /// Cloudflare Email Service: the same Cloudflare account that receives
    /// mail can send it, from an address on a domain it serves.
    Cloudflare {
        account_id: String,
        token: String,
        from: String,
        api_base: String,
        http: reqwest::Client,
    },
    /// Amazon SES (API v2), from an address or domain verified in SES.
    Ses {
        region: String,
        access_key_id: String,
        secret_access_key: String,
        from: String,
        /// https://email.{region}.amazonaws.com unless a test points it elsewhere.
        endpoint: String,
        http: reqwest::Client,
    },
}

/// The configured sender (`Payvy <no-reply@payvy.com>` or a bare address)
/// under another display name. The name loses quotes, angle brackets,
/// backslashes and control characters, so it can't add an address or a
/// header; an empty name keeps the sender as configured.
pub fn from_with_name(from: &str, name: Option<&str>) -> String {
    let Some(name) = name else {
        return from.to_owned();
    };
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '<' | '>' | '\\'))
        .take(80)
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        return from.to_owned();
    }
    let from = from.trim();
    let address = match (from.rfind('<'), from.ends_with('>')) {
        (Some(start), true) => &from[start + 1..from.len() - 1],
        _ => from,
    };
    format!("\"{clean}\" <{address}>")
}

pub const CLOUDFLARE_API: &str = "https://api.cloudflare.com/client/v4";
const SES_PATH: &str = "/v2/email/outbound-emails";

fn http() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

impl Mailer {
    pub fn cloudflare(account_id: &str, token: &str, from: &str) -> anyhow::Result<Self> {
        Ok(Self::Cloudflare {
            account_id: account_id.to_owned(),
            token: token.to_owned(),
            from: from.to_owned(),
            api_base: CLOUDFLARE_API.to_owned(),
            http: http()?,
        })
    }

    pub fn ses(
        region: &str,
        access_key_id: &str,
        secret_access_key: &str,
        from: &str,
    ) -> anyhow::Result<Self> {
        Ok(Self::Ses {
            region: region.to_owned(),
            access_key_id: access_key_id.to_owned(),
            secret_access_key: secret_access_key.to_owned(),
            from: from.to_owned(),
            endpoint: format!("https://email.{region}.amazonaws.com"),
            http: http()?,
        })
    }

    pub fn is_log(&self) -> bool {
        matches!(self, Self::Log)
    }

    pub async fn deliver(&self, mail: Mail) -> Result<(), DeliveryFailure> {
        self.send(mail).await.map_err(|e| {
            e.downcast_ref::<DeliveryFailure>()
                .copied()
                .unwrap_or(DeliveryFailure::Uncertain)
        })
    }

    pub async fn send(&self, mail: Mail) -> anyhow::Result<()> {
        match self {
            Self::Log => {
                tracing::warn!(
                    to = %mail.to,
                    subject = %mail.subject,
                    "no mail sender configured; this message was not sent to {}:\n{}",
                    mail.to,
                    mail.text
                );
                if let Some(html) = &mail.html {
                    tracing::debug!(to = %mail.to, "its HTML part:\n{html}");
                }
                Ok(())
            }
            Self::Memory(sent) => {
                sent.lock().expect("mail log").push(mail);
                Ok(())
            }
            Self::Cloudflare {
                account_id,
                token,
                from,
                api_base,
                http,
            } => {
                let from = from_with_name(from, mail.from_name.as_deref());
                let mut message = json!({
                    "from": from, "to": mail.to, "subject": mail.subject, "text": mail.text,
                });
                if let Some(reply_to) = &mail.reply_to {
                    message["reply_to"] = json!(reply_to);
                }
                if let Some(html) = mail.html {
                    message["html"] = json!(html);
                }
                let res = http
                    .post(format!(
                        "{api_base}/accounts/{account_id}/email/sending/send"
                    ))
                    .bearer_auth(token)
                    .json(&message)
                    .send()
                    .await?;
                let status = res.status();
                let body: Value = res.json().await.unwrap_or(Value::Null);
                if !status.is_success() {
                    return Err(anyhow::Error::new(failure(status)).context(format!(
                        "Cloudflare refused the message ({status}): {}",
                        body["errors"]
                    )));
                }
                if body["success"] != json!(true) {
                    return Err(DeliveryFailure::Uncertain.into());
                }
                if body["result"]["permanent_bounces"]
                    .as_array()
                    .is_some_and(|b| !b.is_empty())
                {
                    return Err(DeliveryFailure::Refused.into());
                }
                Ok(())
            }
            Self::Ses {
                region,
                access_key_id,
                secret_access_key,
                from,
                endpoint,
                http,
            } => {
                let from = from_with_name(from, mail.from_name.as_deref());
                let mut message = json!({
                    "FromEmailAddress": from,
                    "Destination": { "ToAddresses": [mail.to] },
                    "Content": { "Simple": {
                        "Subject": { "Data": mail.subject, "Charset": "UTF-8" },
                        "Body": { "Text": { "Data": mail.text, "Charset": "UTF-8" } },
                    } },
                });
                if let Some(reply_to) = &mail.reply_to {
                    message["ReplyToAddresses"] = json!([reply_to]);
                }
                if let Some(html) = mail.html {
                    message["Content"]["Simple"]["Body"]["Html"] =
                        json!({ "Data": html, "Charset": "UTF-8" });
                }
                let body = serde_json::to_vec(&message)?;
                let url = reqwest::Url::parse(&format!("{endpoint}{SES_PATH}"))?;
                let host = match (url.host_str(), url.port()) {
                    (Some(h), Some(p)) => format!("{h}:{p}"),
                    (Some(h), None) => h.to_owned(),
                    _ => anyhow::bail!("SES endpoint has no host: {endpoint}"),
                };
                let signed = crate::sigv4::sign(
                    &crate::sigv4::Credentials {
                        access_key_id,
                        secret_access_key,
                        region,
                        service: "ses",
                    },
                    &crate::sigv4::Request {
                        method: "POST",
                        host: &host,
                        path: SES_PATH,
                        headers: &[("content-type", "application/json")],
                        body: &body,
                    },
                    chrono::Utc::now(),
                );
                let mut req = http
                    .post(url)
                    .header("content-type", "application/json")
                    .body(body);
                for (k, v) in signed {
                    req = req.header(k, v);
                }
                let res = req.send().await?;
                let status = res.status();
                if !status.is_success() {
                    // Keep the existing operator diagnostics for sign-in. The
                    // notification deliver() boundary discards this context and
                    // persists only the bounded DeliveryFailure classification.
                    let body: Value = res.json().await.unwrap_or(Value::Null);
                    return Err(anyhow::Error::new(failure(status)).context(format!(
                        "SES refused the message ({status}): {}",
                        body["message"].as_str().unwrap_or("no reason given")
                    )));
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::from_with_name;

    #[test]
    fn a_display_name_never_changes_the_address() {
        assert_eq!(
            from_with_name("Payvy <no-reply@payvy.com>", Some("Acme Payables")),
            "\"Acme Payables\" <no-reply@payvy.com>"
        );
        assert_eq!(
            from_with_name("no-reply@payvy.com", Some("Acme")),
            "\"Acme\" <no-reply@payvy.com>"
        );
        assert_eq!(
            from_with_name(
                "Payvy <no-reply@payvy.com>",
                Some("Evil\" <x@evil.example>\r\nBcc: y")
            ),
            "\"Evil x@evil.exampleBcc: y\" <no-reply@payvy.com>"
        );
        assert_eq!(
            from_with_name("Payvy <no-reply@payvy.com>", Some(" \"<>")),
            "Payvy <no-reply@payvy.com>"
        );
        assert_eq!(
            from_with_name("Payvy <no-reply@payvy.com>", None),
            "Payvy <no-reply@payvy.com>"
        );
    }
}
