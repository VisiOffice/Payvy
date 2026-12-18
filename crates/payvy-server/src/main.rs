use clap::{Parser, Subcommand, ValueEnum};
use payvy_store::ActorKind;

#[derive(Parser)]
#[command(about = "payvy: open-source, agent-first accounts payable")]
struct Cli {
    #[arg(long, env = "DATABASE_URL", hide_env_values = true, global = true)]
    database_url: Option<String>,
    #[command(subcommand)]
    command: Command,
}

// Parsed once at startup; boxing the big variant would buy nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve {
        #[arg(long, env = "PAYVY_BIND", default_value = "127.0.0.1:7430")]
        bind: std::net::SocketAddr,
        /// Bootstrap key: authenticates as the person `admin` and signs
        /// confirm tokens. At least 32 characters.
        #[arg(long, env = "PAYVY_API_KEY", hide_env_values = true)]
        api_key: String,
        /// Cross-company service credential for `/operator/*` (provisioning
        /// and usage summaries). Never tied to a company or stored in `api_keys`.
        /// At least 32 characters and distinct from PAYVY_API_KEY.
        #[arg(long, env = "PAYVY_OPERATOR_KEY", hide_env_values = true)]
        operator_key: Option<String>,
        /// Hosted Payvy: each company's plan (`entitlement.set`, operator
        /// only) gates the built-in reader and new payments; a company with
        /// none is provisional. Needs PAYVY_OPERATOR_KEY. Self-hosted leaves
        /// it off: no plans, everything on.
        #[arg(long, env = "PAYVY_HOSTED", default_value_t = false, action = clap::ArgAction::Set)]
        hosted: bool,
        /// Hosted only: the management app behind Settings > Billing
        /// (Stripe Checkout and the portal). Set with PAYVY_BILLING_KEY.
        #[arg(long, env = "PAYVY_BILLING_URL")]
        billing_url: Option<String>,
        /// The management app's key for its billing API, at least 32
        /// characters. Sent only to PAYVY_BILLING_URL.
        #[arg(long, env = "PAYVY_BILLING_KEY", hide_env_values = true)]
        billing_key: Option<String>,
        #[command(flatten)]
        storage: StorageArgs,
        #[command(flatten)]
        inbound: InboundArgs,
        #[command(flatten)]
        extract: ExtractArgs,
        /// Read new inbox documents in the background as the agent
        /// `extractor`. Off: they are read only when document.extract is
        /// called.
        #[arg(long, env = "PAYVY_EXTRACT_AUTO", default_value_t = true, action = clap::ArgAction::Set)]
        extract_auto: bool,
        /// Seals customers' bank tokens in the database: 64 hex characters
        /// (`openssl rand -hex 32`). Without it, bills are paid outside
        /// Payvy and marked paid. Losing it means reconnecting every bank.
        #[arg(long, env = "PAYVY_SECRETS_KEY", hide_env_values = true)]
        secrets_key: Option<String>,
        /// Dedicated key sealing NACHA vendor bank details and exported batch
        /// files in Postgres: 64 hex characters (`openssl rand -hex 32`),
        /// distinct from PAYVY_SECRETS_KEY. Without it, NACHA connections and
        /// writes are disabled.
        #[arg(long, env = "PAYVY_NACHA_KEY", hide_env_values = true)]
        nacha_key: Option<String>,
        /// Where a sandbox Mercury connection talks to, instead of
        /// Mercury's own sandbox. For tests against a fake bank; production
        /// connections always go to Mercury.
        #[arg(long, env = "PAYVY_MERCURY_SANDBOX_URL")]
        mercury_sandbox_url: Option<String>,
        /// The same for a sandbox Rho connection.
        #[arg(long, env = "PAYVY_RHO_SANDBOX_URL")]
        rho_sandbox_url: Option<String>,
        /// The same for a sandbox Airwallex connection.
        #[arg(long, env = "PAYVY_AIRWALLEX_SANDBOX_URL")]
        airwallex_sandbox_url: Option<String>,
        /// Debug builds only: local HTTP stub for SSO DNS TXT verification
        /// in end-to-end tests (`http://127.0.0.1:...`).
        #[arg(long, env = "PAYVY_SSO_TEST_DNS_URL")]
        sso_test_dns_url: Option<String>,
        /// Where Mercury can reach this server, e.g. https://dev.payvy.com.
        /// Connecting Mercury then registers a webhook at
        /// {url}/webhooks/mercury/… so payment updates arrive at once.
        #[arg(long, env = "PAYVY_WEBHOOK_URL")]
        webhook_url: Option<String>,
        /// The public address this server's requests to a bank come from,
        /// or several separated by commas. Settings > Bank shows it so a
        /// person can add it to a Mercury token's IP allowlist (direct mode).
        #[arg(long, env = "PAYVY_OUTBOUND_IP")]
        outbound_ip: Option<String>,
        /// Optional scheduled background catalog refresh interval in seconds
        /// for active ledger connections (minimum 300; unset or 0 disables
        /// scheduled sync, keeping manual `ledger.sync` / Sync now).
        #[arg(long, env = "PAYVY_LEDGER_SYNC_INTERVAL_SECS")]
        ledger_sync_interval_secs: Option<u64>,
        #[command(flatten)]
        web: WebArgs,
        #[command(flatten)]
        suite: SuiteArgs,
    },
    /// Score the configured extraction model against sample documents with
    /// known answers, e.g. fixtures/invoices. Sends each one to the model.
    ExtractEval {
        dir: std::path::PathBuf,
        #[command(flatten)]
        extract: ExtractArgs,
    },
    /// Print every command with its input schema as JSON. The web app's
    /// typed client is generated from this (web/scripts/gen-api.mjs).
    Commands,
    /// Provision and list organizations across this install.
    Org {
        #[command(subcommand)]
        command: OrgCommand,
    },
    /// Let someone sign in to the web app (the same as person.add, run as
    /// admin). For the first person; after that, people add each other.
    Person {
        /// Organization UUID (defaults to the initial single-company org).
        #[arg(long, global = true, default_value_t = payvy_store::DEFAULT_ORG)]
        org: uuid::Uuid,
        #[command(subcommand)]
        command: PersonCommand,
    },
    /// Manage API keys for people and agents.
    Key {
        /// Organization UUID (defaults to the initial single-company org).
        #[arg(long, global = true, default_value_t = payvy_store::DEFAULT_ORG)]
        org: uuid::Uuid,
        #[command(subcommand)]
        command: KeyCommand,
    },
    /// Break-glass single sign-on recovery for self-hosted installs.
    Sso {
        /// Organization UUID (defaults to the initial single-company org).
        #[arg(long, global = true, default_value_t = payvy_store::DEFAULT_ORG)]
        org: uuid::Uuid,
        #[command(subcommand)]
        command: SsoCommand,
    },
    /// Break-glass shared sign-in recovery for linked companies.
    Suite {
        /// Organization UUID.
        #[arg(long, global = true, default_value_t = payvy_store::DEFAULT_ORG)]
        org: uuid::Uuid,
        #[command(subcommand)]
        command: SuiteCommand,
    },
}

/// Document storage: any S3-compatible store (Cloudflare R2, Backblaze B2,
/// AWS S3, Garage, SeaweedFS). Without it, document commands report that
/// storage isn't configured.
#[derive(clap::Args)]
struct StorageArgs {
    /// e.g. https://<account>.r2.cloudflarestorage.com or
    /// https://s3.us-west-004.backblazeb2.com
    #[arg(long, env = "PAYVY_S3_ENDPOINT", requires_all = ["s3_bucket", "s3_access_key", "s3_secret_key"])]
    s3_endpoint: Option<String>,
    #[arg(long, env = "PAYVY_S3_BUCKET")]
    s3_bucket: Option<String>,
    /// "auto" for R2; the bucket's region for B2 and AWS.
    #[arg(long, env = "PAYVY_S3_REGION", default_value = "auto")]
    s3_region: String,
    #[arg(long, env = "PAYVY_S3_ACCESS_KEY", hide_env_values = true)]
    s3_access_key: Option<String>,
    #[arg(long, env = "PAYVY_S3_SECRET_KEY", hide_env_values = true)]
    s3_secret_key: Option<String>,
    /// Path-style URLs (endpoint/bucket/key): right for R2, B2 and
    /// self-hosted stores. Set false for AWS virtual-hosted buckets.
    #[arg(long, env = "PAYVY_S3_PATH_STYLE", default_value_t = true, action = clap::ArgAction::Set)]
    s3_path_style: bool,
    /// Create the bucket at startup if it doesn't exist: for a fresh local
    /// store (SeaweedFS, Garage) or the end-to-end tests. Off by default;
    /// production keys usually can't create buckets, and shouldn't.
    #[arg(long, env = "PAYVY_S3_CREATE_BUCKET", default_value_t = false, action = clap::ArgAction::Set)]
    s3_create_bucket: bool,
}

impl StorageArgs {
    fn config(self) -> Option<payvy_storage::Config> {
        Some(payvy_storage::Config {
            endpoint: self.s3_endpoint?,
            bucket: self.s3_bucket?,
            region: self.s3_region,
            access_key: self.s3_access_key?,
            secret_key: self.s3_secret_key?,
            path_style: self.s3_path_style,
        })
    }
}

/// Email intake: bills sent to `{token}@{domain}` land in the inbox. Mail
/// reaches the server through a front end that signs each message, such as
/// the Cloudflare Email Worker in `workers/email-inbound` (see
/// docs/email-intake.md).
#[derive(clap::Args)]
struct InboundArgs {
    /// The domain inbound addresses live on, e.g. in.example.com.
    #[arg(long, env = "PAYVY_INBOUND_DOMAIN", requires = "inbound_secret")]
    inbound_domain: Option<String>,
    /// Shared with the front end, which signs each message with it. At least
    /// 32 characters.
    #[arg(long, env = "PAYVY_INBOUND_SECRET", hide_env_values = true)]
    inbound_secret: Option<String>,
}

/// Reading bills from documents: Claude, or any OpenAI-compatible API
/// (OpenAI, Gemini, Grok, OpenRouter, or a local model through Ollama or
/// vLLM). Without it, documents wait in the inbox to be entered by hand or
/// by an agent that reads them itself.
#[derive(clap::Args)]
struct ExtractArgs {
    /// anthropic or openai-compatible.
    #[arg(long, env = "PAYVY_EXTRACT_PROVIDER")]
    extract_provider: Option<String>,
    /// Defaults to claude-sonnet-5-5 for anthropic; required otherwise.
    #[arg(long, env = "PAYVY_EXTRACT_MODEL")]
    extract_model: Option<String>,
    /// Anthropic: https://api.anthropic.com. OpenAI-compatible: the URL
    /// `/chat/completions` hangs off; defaults to https://api.openai.com/v1.
    #[arg(long, env = "PAYVY_EXTRACT_BASE_URL")]
    extract_base_url: Option<String>,
    /// Optional for a local server that doesn't check one.
    #[arg(long, env = "PAYVY_EXTRACT_API_KEY", hide_env_values = true)]
    extract_api_key: Option<String>,
}

impl ExtractArgs {
    fn extractor(self) -> anyhow::Result<Option<payvy_extract::Extractor>> {
        use payvy_extract::Provider;
        let Some(name) = self.extract_provider else {
            return Ok(None);
        };
        let provider = Provider::parse(&name).ok_or_else(|| {
            anyhow::anyhow!("PAYVY_EXTRACT_PROVIDER is anthropic or openai-compatible, not {name}")
        })?;
        let model = match (self.extract_model, provider) {
            (Some(m), _) => m,
            (None, Provider::Anthropic) => payvy_extract::DEFAULT_CLAUDE_MODEL.into(),
            (None, Provider::OpenAiCompatible) => {
                anyhow::bail!("set PAYVY_EXTRACT_MODEL for an openai-compatible provider")
            }
        };
        anyhow::ensure!(
            provider != Provider::Anthropic || self.extract_api_key.is_some(),
            "set PAYVY_EXTRACT_API_KEY for anthropic"
        );
        Ok(Some(payvy_extract::Extractor::new(
            payvy_extract::Config {
                provider,
                base_url: self
                    .extract_base_url
                    .unwrap_or_else(|| provider.default_base_url().into()),
                api_key: self.extract_api_key,
                model,
            },
        )?))
    }
}

/// The web app, and signing in to it with links sent by email.
#[derive(clap::Args)]
struct WebArgs {
    /// Where people open the app, e.g. https://beta.payvy.com; sign-in links
    /// point here. Without it, nobody can sign in (API keys still work).
    #[arg(long, env = "PAYVY_PUBLIC_URL")]
    public_url: Option<String>,
    /// Where vendors open the vendor portal: a scheme and host, e.g.
    /// https://vendors.example.com (a separate hostname keeps its cookie
    /// apart from the company app's). Pages are under /portal. Defaults to
    /// PAYVY_PUBLIC_URL.
    #[arg(long, env = "PAYVY_PORTAL_URL")]
    portal_url: Option<String>,
    /// `off` turns the vendor portal off on this server, for installs kept
    /// on a private network: no portal routes, no invitations.
    #[arg(long, env = "PAYVY_PORTAL")]
    portal: Option<String>,
    /// Comma-separated exact `Origin` values allowed on `/mcp` in addition to
    /// `PAYVY_PUBLIC_URL` (default: `https://claude.ai,https://claude.com`).
    #[arg(long, env = "PAYVY_MCP_ALLOWED_ORIGINS")]
    mcp_allowed_origins: Option<String>,
    /// The built web app (web/dist) to serve beside the API.
    #[arg(long, env = "PAYVY_WEB_DIR")]
    web_dir: Option<std::path::PathBuf>,
    /// The address mail comes from, e.g. Payvy <no-reply@payvy.com>. Needs
    /// one sender below: Cloudflare Email Service or Amazon SES.
    #[arg(long, env = "PAYVY_MAIL_FROM")]
    mail_from: Option<String>,
    /// Sends mail through Cloudflare Email Service from this account.
    #[arg(long, env = "PAYVY_CLOUDFLARE_ACCOUNT_ID")]
    cloudflare_account_id: Option<String>,
    /// A Cloudflare API token allowed to send email.
    #[arg(long, env = "PAYVY_CLOUDFLARE_EMAIL_TOKEN", hide_env_values = true)]
    cloudflare_email_token: Option<String>,
    /// Sends mail through Amazon SES in this region, e.g. us-west-2.
    #[arg(long, env = "PAYVY_SES_REGION")]
    ses_region: Option<String>,
    /// An IAM access key allowed ses:SendEmail.
    #[arg(long, env = "PAYVY_SES_ACCESS_KEY_ID")]
    ses_access_key_id: Option<String>,
    #[arg(long, env = "PAYVY_SES_SECRET_ACCESS_KEY", hide_env_values = true)]
    ses_secret_access_key: Option<String>,
}

impl WebArgs {
    fn mailer(&self) -> anyhow::Result<payvy_server::mailer::Mailer> {
        use payvy_server::mailer::Mailer;
        let cloudflare = match (&self.cloudflare_account_id, &self.cloudflare_email_token) {
            (Some(a), Some(t)) => Some((a, t)),
            (None, None) => None,
            _ => anyhow::bail!(
                "set both PAYVY_CLOUDFLARE_ACCOUNT_ID and PAYVY_CLOUDFLARE_EMAIL_TOKEN, or neither"
            ),
        };
        let ses = match (
            &self.ses_region,
            &self.ses_access_key_id,
            &self.ses_secret_access_key,
        ) {
            (Some(r), Some(k), Some(s)) => Some((r, k, s)),
            (None, None, None) => None,
            _ => anyhow::bail!(
                "set PAYVY_SES_REGION, PAYVY_SES_ACCESS_KEY_ID and PAYVY_SES_SECRET_ACCESS_KEY together, or none"
            ),
        };
        Ok(match (&self.mail_from, cloudflare, ses) {
            (None, None, None) => Mailer::Log,
            (Some(_), Some(_), Some(_)) => {
                anyhow::bail!("mail is set up for both Cloudflare and SES; choose one")
            }
            (Some(from), Some((account, token)), None) => Mailer::cloudflare(account, token, from)?,
            (Some(from), None, Some((region, key, secret))) => {
                Mailer::ses(region, key, secret, from)?
            }
            (Some(_), None, None) => anyhow::bail!(
                "PAYVY_MAIL_FROM is set but no sender: set the Cloudflare or the SES settings"
            ),
            (None, _, _) => {
                anyhow::bail!("a mail sender is set up but PAYVY_MAIL_FROM isn't")
            }
        })
    }
}

/// Server-wide shared OIDC sign-in and organisation directory. Leave all
/// unset for self-hosted behaviour (emailed links and per-company SSO).
#[derive(clap::Args)]
struct SuiteArgs {
    /// HTTPS issuer URL of the shared OpenID Connect provider.
    #[arg(long, env = "PAYVY_SUITE_ISSUER")]
    suite_issuer: Option<String>,
    /// OIDC client ID registered at the shared provider.
    #[arg(long, env = "PAYVY_SUITE_CLIENT_ID")]
    suite_client_id: Option<String>,
    /// OIDC client secret registered at the shared provider (never logged).
    #[arg(long, env = "PAYVY_SUITE_CLIENT_SECRET", hide_env_values = true)]
    suite_client_secret: Option<String>,
    /// Base URL of the upstream organisation directory API (defaults to
    /// PAYVY_SUITE_ISSUER when shared sign-in is configured).
    #[arg(long, env = "PAYVY_DIRECTORY_URL")]
    directory_url: Option<String>,
    /// Shared HMAC-SHA256 secret verifying signed directory membership webhooks
    /// at `/webhooks/directory` (never logged).
    #[arg(long, env = "PAYVY_MEMBERSHIP_WEBHOOK_SECRET", hide_env_values = true)]
    membership_webhook_secret: Option<String>,
    /// Optional ID token claim listing enabled app keys (defaults to `apps`).
    #[arg(long, env = "PAYVY_SUITE_APPS_CLAIM")]
    suite_apps_claim: Option<String>,
    /// Optional application key checked in the enabled-apps claim (defaults to `payvy`).
    #[arg(long, env = "PAYVY_SUITE_APP_KEY")]
    suite_app_key: Option<String>,
    /// Optional upstream sign-out URL override (defaults to OIDC discovery
    /// `end_session_endpoint`; when neither is set, sign-out ends only the
    /// local Payvy session).
    #[arg(long, env = "PAYVY_SUITE_END_SESSION_URL")]
    suite_end_session_url: Option<String>,
    /// Optional query parameter name for the post-logout return URL
    /// (defaults to standard OIDC `post_logout_redirect_uri`).
    #[arg(long, env = "PAYVY_SUITE_END_SESSION_REDIRECT_PARAM")]
    suite_end_session_redirect_param: Option<String>,
    /// Optional upstream URL where an organisation owner can enable this
    /// application, linked from the app-not-enabled sign-in page.
    #[arg(long, env = "PAYVY_SUITE_APPS_URL")]
    suite_apps_url: Option<String>,
    /// Optional relative path on `PAYVY_DIRECTORY_URL` for listing/checking
    /// organisations (defaults to `/organisations`).
    #[arg(long, env = "PAYVY_DIRECTORY_ORGANISATIONS_PATH")]
    directory_organisations_path: Option<String>,
    /// Optional relative path template on `PAYVY_DIRECTORY_URL` for listing
    /// organisation members (defaults to `/organisations/{organisation_id}/members`).
    #[arg(long, env = "PAYVY_DIRECTORY_MEMBERS_PATH")]
    directory_members_path: Option<String>,
    /// Optional relative path on `PAYVY_DIRECTORY_URL` for inviting members
    /// (defaults to `/invitations`).
    #[arg(long, env = "PAYVY_DIRECTORY_INVITATIONS_PATH")]
    directory_invitations_path: Option<String>,
    /// Optional relative path on `PAYVY_DIRECTORY_URL` for adding seats
    /// (defaults to `/seats`).
    #[arg(long, env = "PAYVY_DIRECTORY_SEATS_PATH")]
    directory_seats_path: Option<String>,
    /// Optional header prefix for membership webhook timestamp/signature headers
    /// (defaults to `X-Webhook`).
    #[arg(long, env = "PAYVY_MEMBERSHIP_WEBHOOK_HEADER_PREFIX")]
    membership_webhook_header_prefix: Option<String>,
}

#[derive(Subcommand)]
enum OrgCommand {
    /// Create a company, its first Admin person, and built-in defaults in one transaction.
    Create {
        #[arg(long)]
        name: String,
        /// IANA time zone for the company calendar.
        #[arg(long, default_value = "UTC")]
        time_zone: String,
        #[arg(long)]
        admin_email: String,
        #[arg(long)]
        admin_name: String,
        /// Defaults to the normalized part of admin_email before @.
        #[arg(long)]
        admin_actor: Option<String>,
        /// Caller-supplied idempotency key; defaults to a fresh UUID v4.
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// List organizations across this install.
    List {
        #[arg(long, default_value_t = 500)]
        limit: i64,
    },
    /// Set what a company's plan allows (hosted mode). The version must be
    /// higher than the stored one.
    Entitle {
        #[arg(long)]
        org: uuid::Uuid,
        /// Payvy's built-in reader may read this company's documents.
        #[arg(long, action = clap::ArgAction::Set)]
        reader: bool,
        /// This company may send new payments through its bank.
        #[arg(long, action = clap::ArgAction::Set)]
        payments: bool,
        /// This company may configure and activate OpenID Connect single sign-on.
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        sso: bool,
        #[arg(long)]
        version: i64,
    },
    /// Show a company's stored plan and what is in force in hosted mode.
    Entitlement {
        #[arg(long)]
        org: uuid::Uuid,
    },
}

#[derive(Subcommand)]
enum PersonCommand {
    Add {
        #[arg(long)]
        email: String,
        #[arg(long)]
        name: String,
        /// Defaults to the part of the email before @.
        #[arg(long)]
        actor: Option<String>,
        /// Comma-separated roles. The trusted operator CLI defaults to Admin
        /// for initial setup/recovery; adding someone in the app defaults to AP clerk.
        #[arg(long, value_delimiter = ',', default_value = "admin")]
        roles: Vec<String>,
    },
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Create a key. It is printed once and never stored.
    Create {
        /// Who acts with this key, as it appears in approvals and the audit
        /// log: "robert", "claude-ap".
        #[arg(long)]
        actor: String,
        /// A person can approve, release and accept workflows; an agent can't.
        #[arg(long, value_enum)]
        kind: Kind,
    },
}

#[derive(Subcommand)]
enum SsoCommand {
    /// Disable SSO and turn off SSO requirement for a company so an Admin can
    /// sign back in with an emailed link.
    Disable {
        /// Optional reason recorded in the audit event.
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Subcommand)]
enum SuiteCommand {
    /// Temporarily disable shared sign-in enforcement for a linked company so
    /// an Admin can sign back in with an emailed link (break-glass).
    Disable {
        /// Optional reason recorded in the audit event.
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Person,
    Agent,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let database_url = || {
        cli.database_url
            .clone()
            .ok_or_else(|| anyhow::anyhow!("set DATABASE_URL or --database-url"))
    };

    match cli.command {
        Command::ExtractEval { ref dir, extract } => {
            let extractor = extract
                .extractor()?
                .ok_or_else(|| anyhow::anyhow!("set PAYVY_EXTRACT_PROVIDER and its key"))?;
            let score = payvy_server::eval::run(&extractor, dir).await?;
            if score.right < score.total {
                std::process::exit(1);
            }
        }
        Command::Serve {
            bind,
            ref api_key,
            ref operator_key,
            hosted,
            ref billing_url,
            ref billing_key,
            storage,
            inbound,
            extract,
            extract_auto,
            ref secrets_key,
            ref nacha_key,
            ref mercury_sandbox_url,
            ref rho_sandbox_url,
            ref airwallex_sandbox_url,
            ref sso_test_dns_url,
            ref webhook_url,
            ref outbound_ip,
            ledger_sync_interval_secs,
            ref web,
            ref suite,
        } => {
            let api_key = api_key.clone();
            anyhow::ensure!(
                api_key.len() >= 32,
                "PAYVY_API_KEY must be at least 32 characters"
            );
            if let Some(op_key) = operator_key {
                anyhow::ensure!(
                    op_key.len() >= 32,
                    "PAYVY_OPERATOR_KEY must be at least 32 characters"
                );
                anyhow::ensure!(
                    !payvy_server::secret_eq(op_key, &api_key),
                    "PAYVY_OPERATOR_KEY must differ from PAYVY_API_KEY"
                );
            }
            // Settings mistakes fail now, before anything connects.
            let ledger_sync_interval =
                payvy_server::ledger_sync_worker::parse_interval(ledger_sync_interval_secs)?;
            let mailer = web.mailer()?;
            let mut state = payvy_server::AppState::connect(&database_url()?, &api_key).await?;
            // Browser integration tests move the same injected clock as command tests.
            // Only the test server opts in. Release builds always use the real clock.
            #[cfg(debug_assertions)]
            if let Some(path) = std::env::var_os("PAYVY_E2E_CLOCK_FILE") {
                state = state.with_clock(std::sync::Arc::new(move || {
                    std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|iso| iso.trim().parse().ok())
                        .unwrap_or_else(chrono::Utc::now)
                }));
            }

            if let Some(op_key) = operator_key {
                tracing::info!("operator API enabled");
                state = state.with_operator_key(op_key);
            }
            if hosted {
                anyhow::ensure!(
                    operator_key.is_some(),
                    "PAYVY_HOSTED=true needs PAYVY_OPERATOR_KEY: only the operator grants a plan"
                );
                tracing::info!("hosted mode: plan entitlements are enforced");
                state = state.hosted();
            }
            match (billing_url, billing_key) {
                (Some(url), Some(key)) => {
                    anyhow::ensure!(
                        hosted,
                        "PAYVY_BILLING_URL is for hosted Payvy: set PAYVY_HOSTED=true or leave it unset"
                    );
                    state = state.with_billing(payvy_server::billing::Billing::new(url, key)?);
                    tracing::info!(%url, "billing: Settings > Billing asks the management app");
                }
                (None, None) => {}
                _ => anyhow::bail!("set both PAYVY_BILLING_URL and PAYVY_BILLING_KEY, or neither"),
            }
            let create_bucket = storage.s3_create_bucket;
            match storage.config() {
                Some(config) => {
                    tracing::info!(endpoint = %config.endpoint, bucket = %config.bucket, "document storage");
                    let store = payvy_storage::Storage::new(&config)?;
                    if create_bucket {
                        store.ensure_bucket().await?;
                    }
                    state = state.with_storage(store);
                }
                None => tracing::warn!("no document storage configured; document commands are off"),
            }
            match (inbound.inbound_domain, inbound.inbound_secret) {
                (Some(domain), Some(secret)) => {
                    tracing::info!(%domain, "email intake");
                    state =
                        state.with_inbound(payvy_server::inbound::Inbound::new(&domain, &secret)?);
                }
                _ => tracing::warn!("no inbound email domain configured; email intake is off"),
            }
            // Workers start once the state is complete (below): one started
            // here would hold a copy without the bank's sealer, and couldn't
            // open a company's own model key.
            let mut reading = false;
            match extract.extractor()? {
                Some(extractor) => {
                    tracing::info!(model = extractor.model(), provider = %extractor.provider_label(), "document reading");
                    state = state.with_extractor(extractor);
                    reading = true;
                }
                None => tracing::warn!(
                    "no extraction model configured; documents aren't read automatically"
                ),
            }
            let mut paying = false;
            match secrets_key {
                Some(key) => {
                    let sealer = payvy_server::secrets::Sealer::from_hex(key)?;
                    let mut bank = payvy_server::Bank::new(sealer);
                    bank.ramp = payvy_server::ramp::Config::from_env()?;
                    // Browser tests point sandbox connections at a local fake
                    // bank. Only debug builds accept it, and only on loopback;
                    // production connections always reach the real bank.
                    for (name, url, slot) in [
                        (
                            "PAYVY_MERCURY_SANDBOX_URL",
                            mercury_sandbox_url,
                            &mut bank.mercury_sandbox,
                        ),
                        (
                            "PAYVY_RHO_SANDBOX_URL",
                            rho_sandbox_url,
                            &mut bank.rho_sandbox,
                        ),
                        (
                            "PAYVY_AIRWALLEX_SANDBOX_URL",
                            airwallex_sandbox_url,
                            &mut bank.airwallex.sandbox,
                        ),
                    ] {
                        let Some(url) = url else { continue };
                        anyhow::ensure!(
                            cfg!(debug_assertions),
                            "{name} is for tests and only works in debug builds"
                        );
                        let parsed = reqwest::Url::parse(url)?;
                        anyhow::ensure!(
                            parsed.scheme() == "http" && parsed.host_str() == Some("127.0.0.1"),
                            "{name} must be an http://127.0.0.1 URL"
                        );
                        *slot = url.clone();
                    }
                    if let Some(url) = webhook_url {
                        let parsed = reqwest::Url::parse(url)?;
                        anyhow::ensure!(
                            parsed.scheme() == "https",
                            "PAYVY_WEBHOOK_URL must be an https URL Mercury can reach"
                        );
                        bank.webhook_base = Some(url.trim_end_matches('/').to_owned());
                        tracing::info!(%url, "Mercury webhooks");
                    }
                    if let Some(value) = outbound_ip {
                        bank.outbound_ips = payvy_server::parse_outbound_ips(value)?;
                    }
                    state = state.with_bank(bank);
                    paying = true;
                    tracing::info!("paying through connected banks");
                }
                None => tracing::warn!("PAYVY_SECRETS_KEY not set; bills are paid outside Payvy"),
            }
            if let Some(qbo) = payvy_server::qbo::Config::from_env()? {
                anyhow::ensure!(
                    paying,
                    "PAYVY_QBO_CLIENT_ID requires PAYVY_SECRETS_KEY to seal QuickBooks Online OAuth credentials"
                );
                let env_label = qbo.environment.as_str();
                state = state.with_ledger_oauth(qbo.oauth()?);
                tracing::info!(environment = env_label, "QuickBooks Online OAuth enabled");
            }
            if let Some(xero) = payvy_server::xero::Config::from_env()? {
                anyhow::ensure!(
                    paying,
                    "PAYVY_XERO_CLIENT_ID requires PAYVY_SECRETS_KEY to seal Xero OAuth credentials"
                );
                state = state.with_ledger_oauth(xero.oauth()?);
                tracing::info!("Xero OAuth enabled");
            }
            if let Some(key) = nacha_key {
                if let Some(sec) = secrets_key {
                    // Compared as keys, not as text: the same key in
                    // another letter case is still the same key.
                    anyhow::ensure!(
                        !key.trim().eq_ignore_ascii_case(sec.trim()),
                        "PAYVY_NACHA_KEY must differ from PAYVY_SECRETS_KEY"
                    );
                }
                let vault = payvy_server::secrets::SealerVault::from_hex(key)?;
                state = state.with_nacha_vault(std::sync::Arc::new(vault));
                tracing::info!("NACHA file export configured");
            }
            if let Some(url) = sso_test_dns_url {
                anyhow::ensure!(
                    cfg!(debug_assertions),
                    "PAYVY_SSO_TEST_DNS_URL is for tests and only works in debug builds"
                );
                let parsed = reqwest::Url::parse(url)?;
                anyhow::ensure!(
                    parsed.scheme() == "http" && parsed.host_str() == Some("127.0.0.1"),
                    "PAYVY_SSO_TEST_DNS_URL must be an http://127.0.0.1 URL"
                );
                #[cfg(debug_assertions)]
                {
                    state = state.with_txt_resolver(std::sync::Arc::new(
                        payvy_server::dns::HttpTestTxtResolver::new(url.clone())?,
                    ));
                }
            }
            // One converter backend or none: local converters on this
            // host (`PAYVY_OFFICE_VWRITE` / `PAYVY_OFFICE_CONVERTER`),
            // or the remote converter service. Both is an error.
            let local = payvy_server::convert::LocalConverter::from_env()?;
            let remote = payvy_server::convert::RemoteConverter::from_env()?;
            payvy_server::convert::check_backend_choice(local.is_some(), remote.is_some())?;
            match (local, remote) {
                (Some(_), Some(_)) => unreachable!("checked above"),
                (Some(converter), None) => {
                    tracing::info!("Word and Excel files are converted to PDF locally");
                    state = state.with_office_converter(std::sync::Arc::new(converter));
                }
                (None, Some(converter)) => {
                    tracing::info!(
                        "Word and Excel files are converted to PDF by the converter service"
                    );
                    state = state.with_office_converter(std::sync::Arc::new(converter));
                }
                (None, None) => {}
            }
            if let Some(raw_origins) = &web.mcp_allowed_origins {
                let origins: Vec<String> = raw_origins
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                state = state.with_mcp_allowed_origins(origins);
            }
            let mut notifying = false;
            match &web.public_url {
                Some(url) => {
                    if mailer.is_log() {
                        tracing::warn!(
                            "no mail sender configured; sign-in links are written to this log, not sent"
                        );
                    }
                    tracing::info!(%url, "web sign-in");
                    state = state.with_auth(payvy_server::auth::Auth::new(url, mailer));
                    notifying = true;
                    match web.portal.as_deref().map(str::trim) {
                        Some("off") => tracing::info!("PAYVY_PORTAL=off: the vendor portal is off"),
                        Some(other) if !other.is_empty() && other != "on" => {
                            anyhow::bail!("PAYVY_PORTAL is `off` or unset, not {other:?}")
                        }
                        _ => {
                            let portal_url = web.portal_url.as_deref().unwrap_or(url);
                            let portal = payvy_server::portal::Portal::new(portal_url)?;
                            tracing::info!(url = %portal.sign_in_page(), "vendor portal");
                            state = state.with_portal(portal);
                            if let Some(scanner) = payvy_server::scan::Scanner::from_env()? {
                                tracing::info!("vendor portal uploads are scanned by clamd");
                                state = state.with_scanner(scanner);
                            }
                        }
                    }
                }
                None => {
                    tracing::warn!("PAYVY_PUBLIC_URL not set; nobody can sign in to the web app")
                }
            }
            let mut suite_enabled = false;
            match (
                &suite.suite_issuer,
                &suite.suite_client_id,
                &suite.suite_client_secret,
            ) {
                (Some(issuer), Some(client_id), Some(client_secret)) => {
                    anyhow::ensure!(
                        web.public_url.is_some(),
                        "shared sign-in (PAYVY_SUITE_ISSUER) requires PAYVY_PUBLIC_URL"
                    );
                    let suite_cfg = payvy_server::suite_auth::SuiteConfig::with_urls(
                        issuer,
                        client_id,
                        client_secret,
                        suite.suite_apps_claim.as_deref(),
                        suite.suite_app_key.as_deref(),
                        suite.suite_end_session_url.as_deref(),
                        suite.suite_end_session_redirect_param.as_deref(),
                        suite.suite_apps_url.as_deref(),
                    )?;
                    let dir_url = suite.directory_url.as_deref().unwrap_or(&suite_cfg.issuer);
                    let mut dir_paths = payvy_server::directory::DirectoryPaths::default();
                    if let Some(ref p) = suite.directory_organisations_path {
                        dir_paths.organisations = p.clone();
                    }
                    if let Some(ref p) = suite.directory_members_path {
                        dir_paths.members = p.clone();
                    }
                    if let Some(ref p) = suite.directory_invitations_path {
                        dir_paths.invitations = p.clone();
                    }
                    if let Some(ref p) = suite.directory_seats_path {
                        dir_paths.seats = p.clone();
                    }
                    let directory = payvy_server::directory::HttpOrganisationDirectory::with_paths(
                        dir_url,
                        &suite_cfg.client_id,
                        client_secret,
                        dir_paths,
                    )?;
                    tracing::info!(issuer = %suite_cfg.issuer, directory = %dir_url, "shared OIDC sign-in and organisation directory enabled");
                    state = state
                        .with_suite(suite_cfg)
                        .with_directory(std::sync::Arc::new(directory));
                    suite_enabled = true;
                }
                (None, None, None) => {
                    anyhow::ensure!(
                        suite.directory_url.is_none(),
                        "PAYVY_DIRECTORY_URL requires PAYVY_SUITE_ISSUER, PAYVY_SUITE_CLIENT_ID and PAYVY_SUITE_CLIENT_SECRET"
                    );
                }
                _ => {
                    anyhow::bail!(
                        "set PAYVY_SUITE_ISSUER, PAYVY_SUITE_CLIENT_ID and PAYVY_SUITE_CLIENT_SECRET together, or none"
                    );
                }
            }
            if let Some(secret) = &suite.membership_webhook_secret {
                anyhow::ensure!(
                    suite_enabled,
                    "PAYVY_MEMBERSHIP_WEBHOOK_SECRET requires shared sign-in (PAYVY_SUITE_ISSUER)"
                );
                let wh = payvy_server::directory_webhook::MembershipWebhookConfig::new(
                    secret,
                    suite.membership_webhook_header_prefix.as_deref(),
                )?;
                state = state.with_membership_webhook(wh);
                tracing::info!("directory membership webhook enabled at /webhooks/directory");
            }
            // Queued ledger posts drain whether or not anyone can sign
            // in; without this they would pile up silently.
            tokio::spawn(payvy_server::ledger_worker::run(state.clone()));
            tokio::spawn(payvy_server::ledger_oauth_worker::run(state.clone()));
            if let Some(interval) = ledger_sync_interval {
                tracing::info!(
                    interval_secs = interval.as_secs(),
                    "scheduled ledger catalog sync enabled"
                );
                tokio::spawn(payvy_server::ledger_sync_worker::run(
                    state.clone(),
                    interval,
                ));
            }
            if suite_enabled {
                tokio::spawn(payvy_server::directory_worker::run(state.clone()));
            }
            if reading && state.storage.is_some() {
                if extract_auto {
                    tokio::spawn(payvy_server::extract_worker::run(state.clone()));
                }
                // Bills asked for from a file of several invoices are read
                // and made whether or not the background reader is on.
                tokio::spawn(payvy_server::bill_batch_worker::run(state.clone()));
            }
            if paying {
                tokio::spawn(payvy_server::payment_worker::run(state.clone()));
                tokio::spawn(payvy_server::ramp_worker::run(state.clone()));
            }
            if notifying {
                tokio::spawn(payvy_server::notification_worker::run(state.clone()));
                tokio::spawn(payvy_server::webhook_worker::run(state.clone()));
                tokio::spawn(payvy_server::oauth::prune_loop(state.clone()));
            }
            if let Some(dir) = &web.web_dir {
                anyhow::ensure!(
                    dir.join("index.html").is_file(),
                    "PAYVY_WEB_DIR {} has no index.html; build it with pnpm --dir web build",
                    dir.display()
                );
                tracing::info!(dir = %dir.display(), "serving the web app");
                state = state.with_web(dir);
            }
            let listener = tokio::net::TcpListener::bind(bind).await?;
            tracing::info!("payvy listening on http://{bind}");
            axum::serve(listener, payvy_server::router(state))
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
        }
        Command::Commands => {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "commands": payvy_domain::commands::COMMANDS
                }))?
            );
        }
        Command::Org { command } => {
            let store = payvy_store::Store::connect(&database_url()?).await?;
            let (unused, _) = payvy_server::new_api_key()?;
            let state = payvy_server::AppState::new(store, &unused);
            let (name, input) = match command {
                OrgCommand::Create {
                    name,
                    time_zone,
                    admin_email,
                    admin_name,
                    admin_actor,
                    idempotency_key,
                } => {
                    let key = idempotency_key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    (
                        "org.create",
                        serde_json::json!({
                            "idempotency_key": key,
                            "name": name,
                            "time_zone": time_zone,
                            "admin_email": admin_email,
                            "admin_name": admin_name,
                            "admin_actor": admin_actor,
                        }),
                    )
                }
                OrgCommand::List { limit } => ("org.list", serde_json::json!({ "limit": limit })),
                OrgCommand::Entitle {
                    org,
                    reader,
                    payments,
                    sso,
                    version,
                } => (
                    "entitlement.set",
                    serde_json::json!({ "org_id": org, "reader": reader,
                                        "payments": payments, "sso": sso, "version": version }),
                ),
                OrgCommand::Entitlement { org } => {
                    ("entitlement.get", serde_json::json!({ "org_id": org }))
                }
            };
            let out = payvy_server::operator::run(
                &state,
                name,
                input,
                payvy_server::commands::Mode::Commit {
                    confirm_token: None,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&out["result"])?);
        }
        Command::Person {
            org,
            command:
                PersonCommand::Add {
                    email,
                    name,
                    actor,
                    roles,
                },
        } => {
            let store = payvy_store::Store::connect(&database_url()?).await?;
            {
                let mut tx = store.begin(org).await?;
                anyhow::ensure!(
                    payvy_store::organization(&mut tx, org).await?.is_some(),
                    "organization {org} not found"
                );
                tx.rollback().await?;
            }
            let (unused, _) = payvy_server::new_api_key()?;
            let state = payvy_server::AppState::new(store, &unused);
            let out = payvy_server::commands::run(
                &state,
                &payvy_server::Actor::administrator(org, "admin"),
                "person.add",
                serde_json::json!({ "email": email, "name": name, "actor": actor, "roles": roles }),
                payvy_server::commands::Mode::Commit {
                    confirm_token: None,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&out["result"])?);
        }
        Command::Key {
            org,
            command: KeyCommand::Create { actor, kind },
        } => {
            let actor = actor.trim();
            anyhow::ensure!(!actor.is_empty(), "--actor can't be empty");
            let store = payvy_store::Store::connect(&database_url()?).await?;
            let (key, hash) = payvy_server::new_api_key()?;
            let kind = match kind {
                Kind::Person => ActorKind::Person,
                Kind::Agent => ActorKind::Agent,
            };
            {
                let mut tx = store.begin(org).await?;
                anyhow::ensure!(
                    payvy_store::organization(&mut tx, org).await?.is_some(),
                    "organization {org} not found"
                );
                if kind == ActorKind::Person {
                    anyhow::ensure!(
                        !payvy_store::actor_roles(&mut tx, org, actor)
                            .await?
                            .is_empty(),
                        "this person has no company roles in organization {org}; add them with person add --org {org} first"
                    );
                }
                tx.rollback().await?;
            }
            store.insert_api_key(org, actor, kind, &hash).await?;
            println!("{key}");
            eprintln!(
                "Key for {} {actor} in organization {org}. Shown once; store it now.",
                kind.as_str()
            );
        }
        Command::Sso {
            org,
            command: SsoCommand::Disable { reason },
        } => {
            let store = payvy_store::Store::connect(&database_url()?).await?;
            let (unused, _) = payvy_server::new_api_key()?;
            let state = payvy_server::AppState::new(store, &unused);
            let out = payvy_server::operator::run(
                &state,
                "sso.disable",
                serde_json::json!({ "org_id": org, "reason": reason }),
                payvy_server::commands::Mode::Commit {
                    confirm_token: None,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&out["result"])?);
        }
        Command::Suite {
            org,
            command: SuiteCommand::Disable { reason },
        } => {
            let store = payvy_store::Store::connect(&database_url()?).await?;
            let (unused, _) = payvy_server::new_api_key()?;
            let state = payvy_server::AppState::new(store, &unused);
            let out = payvy_server::operator::run(
                &state,
                "suite.disable",
                serde_json::json!({ "org_id": org, "reason": reason }),
                payvy_server::commands::Mode::Commit {
                    confirm_token: None,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&out["result"])?);
        }
    }
    Ok(())
}
