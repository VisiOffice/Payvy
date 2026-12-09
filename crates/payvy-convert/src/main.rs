//! `payvy-converter`: converts and scans Word and Excel files in a
//! separate service that holds nothing of Payvy's. See
//! `docs/converter.md`. All settings come from the environment.

use std::sync::Arc;

use payvy_convert::convert::LibreOffice;
use payvy_convert::scan::Scanner;
use payvy_convert::service::{
    Service, allow_network_from_env, bind_from_env, program_from_env, router, settings_from_env,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "payvy_converter=info,payvy_convert=info".into()),
        )
        .init();
    let settings = settings_from_env()?;
    let bind = bind_from_env()?;
    let program = program_from_env();
    let allow_network = allow_network_from_env();
    // Network isolation for the LibreOffice child is required unless the
    // operator explicitly allowed running without it.
    let converter = LibreOffice::strict(program, settings.concurrency, allow_network)?;
    if allow_network && !converter.isolation().network {
        tracing::warn!(
            "PAYVY_CONVERTER_ALLOW_NETWORK=true: the LibreOffice child runs without network isolation"
        );
    }
    let scanner = match Scanner::from_env_var("PAYVY_CONVERTER_CLAMD_ADDR")? {
        Some(s) => Some(s),
        None => Scanner::from_env()?,
    };
    if scanner.is_some() {
        tracing::info!("converted files are scanned by clamd");
    }
    let service = Arc::new(Service::new(settings, Arc::new(converter), scanner));
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, "payvy-converter listening");
    axum::serve(listener, router(service)).await?;
    Ok(())
}
