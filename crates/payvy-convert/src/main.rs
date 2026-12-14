//! `payvy-converter`: converts and scans Word and Excel files in a
//! separate service that holds nothing of Payvy's. See
//! `docs/converter.md`. All settings come from the environment.

use std::sync::Arc;

use payvy_convert::convert::{ByKind, LibreOffice, Vwrite, decide_isolation_service};
use payvy_convert::scan::Scanner;
use payvy_convert::service::{
    Service, allow_network_from_env, bind_from_env, program_from_env, router, settings_from_env,
    vwrite_program_from_env,
};

/// `payvy-converter health`: asks the running service on its bind
/// address and exits 0 only when it answers healthy. The port comes
/// from the same `PAYVY_CONVERTER_BIND` setting the service uses.
fn health_check() -> anyhow::Result<()> {
    use std::io::{Read, Write};
    let bind = bind_from_env()?;
    let probe = if bind.ip().is_unspecified() {
        std::net::SocketAddr::new(std::net::IpAddr::from([127, 0, 0, 1]), bind.port())
    } else {
        bind
    };
    let mut stream =
        std::net::TcpStream::connect_timeout(&probe, std::time::Duration::from_secs(3))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    stream.write_all(b"GET /health HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    anyhow::ensure!(
        response.starts_with("HTTP/1.1 200"),
        "the converter service is not healthy"
    );
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("health") {
        return health_check();
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "payvy_converter=info,payvy_convert=info".into()),
        )
        .init();
    let settings = settings_from_env()?;
    let bind = bind_from_env()?;
    let vwrite_program = vwrite_program_from_env();
    let soffice_program = program_from_env();
    let allow_network = allow_network_from_env();
    // Network isolation for converter children is required unless the
    // operator explicitly allowed running without it.
    let isolation = decide_isolation_service();
    anyhow::ensure!(
        isolation.network || allow_network,
        "converter children have no network isolation on this host; \
         install util-linux (unshare) with permission to create a network namespace, \
         or set PAYVY_CONVERTER_ALLOW_NETWORK=true to run without it"
    );
    if allow_network && !isolation.network {
        tracing::warn!(
            "PAYVY_CONVERTER_ALLOW_NETWORK=true: converter children run without network isolation"
        );
    }
    let docx = Arc::new(Vwrite::with_isolation(
        vwrite_program,
        settings.concurrency,
        isolation.clone(),
    ));
    let xlsx = Arc::new(LibreOffice::with_isolation(
        soffice_program,
        settings.concurrency,
        isolation,
    ));
    let converter = ByKind::new(docx, xlsx);
    let scanner = match Scanner::from_env_var("PAYVY_CONVERTER_CLAMD_ADDR")? {
        Some(s) => Some(s),
        None => Scanner::from_env()?,
    };
    if scanner.is_some() {
        tracing::info!("converted files are scanned by clamd");
    }
    let service = Arc::new(Service::new(settings, Arc::new(converter), scanner)?);
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, "payvy-converter listening");
    serve(listener, router(service)).await
}

/// Serves with a header-read timeout (10 seconds to finish sending
/// request headers) as well as the router's whole-request ceiling,
/// so a connection that never finishes its headers cannot be held
/// open indefinitely.
async fn serve(listener: tokio::net::TcpListener, app: axum::Router) -> anyhow::Result<()> {
    use http_body_util::BodyExt;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioIo, TokioTimer};
    use tower::util::ServiceExt;
    loop {
        let (stream, _) = listener.accept().await?;
        let app = app.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                let app = app.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let bytes = body
                        .collect()
                        .await
                        .map(|c| c.to_bytes())
                        .unwrap_or_default();
                    let request = hyper::Request::from_parts(parts, axum::body::Body::from(bytes));
                    let response = app
                        .oneshot(request)
                        .await
                        .unwrap_or_else(|_| hyper::Response::new(axum::body::Body::empty()));
                    let (parts, body) = response.into_parts();
                    let bytes = body
                        .collect()
                        .await
                        .map(|c| c.to_bytes())
                        .unwrap_or_default();
                    Ok::<_, std::convert::Infallible>(hyper::Response::from_parts(
                        parts,
                        http_body_util::Full::new(bytes),
                    ))
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .header_read_timeout(std::time::Duration::from_secs(10))
                .timer(TokioTimer::new())
                .serve_connection(io, service)
                .await;
        });
    }
}
