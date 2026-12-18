//! Server-only QuickBooks Online OAuth app configuration. Never returned by a command.
//!
//! Configured via environment variables:
//! - `PAYVY_QBO_CLIENT_ID`
//! - `PAYVY_QBO_CLIENT_SECRET`
//! - `PAYVY_QBO_REDIRECT_URI` (e.g. `https://app.example.com/settings/ledger`)
//! - `PAYVY_QBO_ENVIRONMENT` (`sandbox` or `production`, default `sandbox`)
//! - `PAYVY_QBO_SANDBOX_URL` (debug builds only; `http://127.0.0.1:<port>` fake server)

use payvy_ledger::{QboEnvironment, QboOAuth, oauth::LedgerOAuthProvider};

pub struct Config {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub environment: QboEnvironment,
    /// Debug loopback fake only. Production always uses Intuit's fixed origins.
    pub sandbox_url: Option<String>,
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

impl Config {
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let id = non_empty_env("PAYVY_QBO_CLIENT_ID");
        let secret = non_empty_env("PAYVY_QBO_CLIENT_SECRET");
        let redirect = non_empty_env("PAYVY_QBO_REDIRECT_URI");
        if id.is_none() && secret.is_none() && redirect.is_none() {
            return Ok(None);
        }
        let environment = match non_empty_env("PAYVY_QBO_ENVIRONMENT")
            .as_deref()
            .unwrap_or("sandbox")
        {
            "sandbox" => QboEnvironment::Sandbox,
            "production" => QboEnvironment::Production,
            other => {
                anyhow::bail!("PAYVY_QBO_ENVIRONMENT must be sandbox or production, not {other}")
            }
        };
        let config = Self {
            client_id: id.ok_or_else(|| anyhow::anyhow!("PAYVY_QBO_CLIENT_ID is required"))?,
            client_secret: secret
                .ok_or_else(|| anyhow::anyhow!("PAYVY_QBO_CLIENT_SECRET is required"))?,
            redirect_uri: redirect
                .ok_or_else(|| anyhow::anyhow!("PAYVY_QBO_REDIRECT_URI is required"))?,
            environment,
            sandbox_url: non_empty_env("PAYVY_QBO_SANDBOX_URL"),
        };
        // Validate credentials, redirect URI, and sandbox override at startup.
        let oauth = config.oauth()?;
        oauth.authorize_url("validate", None)?;
        Ok(Some(config))
    }

    pub fn oauth(&self) -> anyhow::Result<QboOAuth> {
        if let Some(url) = &self.sandbox_url {
            anyhow::ensure!(
                cfg!(debug_assertions),
                "PAYVY_QBO_SANDBOX_URL is for tests and only works in debug builds"
            );
            anyhow::ensure!(
                matches!(self.environment, QboEnvironment::Sandbox),
                "PAYVY_QBO_SANDBOX_URL requires PAYVY_QBO_ENVIRONMENT=sandbox"
            );
            #[cfg(debug_assertions)]
            {
                return Ok(QboOAuth::sandbox_at(
                    url,
                    &self.client_id,
                    &self.client_secret,
                    &self.redirect_uri,
                )?);
            }
            #[cfg(not(debug_assertions))]
            {
                let _ = url;
                anyhow::bail!("PAYVY_QBO_SANDBOX_URL is only allowed in debug builds");
            }
        }
        Ok(QboOAuth::new(
            self.environment,
            &self.client_id,
            &self.client_secret,
            &self.redirect_uri,
        )?)
    }
}
