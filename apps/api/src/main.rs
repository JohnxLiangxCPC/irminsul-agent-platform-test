use std::{io, net::SocketAddr};

use axum::{Router, http::StatusCode, routing::get};
use clap::{Parser, ValueEnum};
use storage::portal::Site;

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    Probes,
    Portal,
    Studio,
}
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(name = "api")]
enum Command {
    /// Serve the Irminsul HTTP API.
    Serve {
        /// Numeric listen address. Use port 0 for an available port.
        #[arg(long, default_value = "127.0.0.1:8311")]
        bind: SocketAddr,
        /// Opt in to a test-provider site on loopback. Probes need no credentials.
        #[arg(long, value_enum, default_value = "probes")]
        mode: Mode,
    },
}

fn routes() -> Router {
    Router::new()
        .route("/livez", get(|| async { StatusCode::OK }))
        // Stay closed until required configuration and storage are available.
        .route("/readyz", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
}

#[cfg(unix)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    Ok(async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("cannot listen for Ctrl-C: {error}");
        }
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let Command::Serve { bind, mode } = Command::parse();
    let app = match mode {
        Mode::Probes => routes(),
        Mode::Portal | Mode::Studio => {
            let invalid =
                || io::Error::other("invalid test website configuration or database role");
            if !bind.ip().is_loopback() {
                return Err(invalid());
            }
            let (site, variable) = match mode {
                Mode::Portal => (Site::Portal, "IRMINSUL_PORTAL_DATABASE_URL"),
                _ => (Site::Studio, "IRMINSUL_STUDIO_DATABASE_URL"),
            };
            let cfg =
                serde_json::from_str(&std::env::var("IRMINSUL_TEST_OIDC").map_err(|_| invalid())?)
                    .map_err(|_| invalid())?;
            let pool = sqlx::PgPool::connect(&std::env::var(variable).map_err(|_| invalid())?)
                .await
                .map_err(|_| invalid())?;
            let gateway = match std::env::var("IRMINSUL_TEST_AGENT_GATEWAY") {
                Ok(raw) => Some(serde_json::from_str(&raw).map_err(|_| invalid())?),
                Err(std::env::VarError::NotPresent) => None,
                Err(_) => return Err(invalid()),
            };
            api::portal::fixture_router(site, pool, cfg, gateway)
                .await
                .ok_or_else(invalid)?
        }
    };
    let shutdown = shutdown_signal()?;
    let listener = TcpListener::bind(bind).await?;
    println!("Listening on {}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_defaults_to_loopback() {
        let Command::Serve { bind, .. } = Command::try_parse_from(["api", "serve"]).unwrap();
        assert_eq!(bind, SocketAddr::from(([127, 0, 0, 1], 8311)));
    }

    #[test]
    fn rejects_hostnames_and_invalid_ports_without_resolution() {
        for value in ["example.invalid:8311", "127.0.0.1:65536", "127.0.0.1"] {
            assert!(Command::try_parse_from(["api", "serve", "--bind", value]).is_err());
        }
    }
}
