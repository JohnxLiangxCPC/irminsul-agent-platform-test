use agent_runtime::Runtime;
use sqlx::PgPool;
use std::{env, io::Write, net::SocketAddr, os::unix::fs::OpenOptionsExt};
use tokio::net::TcpListener;
use uuid::Uuid;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
    if env::args().skip(1).ne(["serve-fixture"]) {
        return Err("usage: agent-runtime serve-fixture");
    }
    let addr: SocketAddr = env::var("IRMINSUL_RUNTIME_BIND")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|a: &SocketAddr| a.ip().is_loopback())
        .ok_or("expected a loopback runtime binding")?;
    let version: Uuid = env::var("IRMINSUL_RUNTIME_VERSION")
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or("missing frozen version")?;
    let mut key = [0u8; 32];
    hex::decode_to_slice(
        env::var("IRMINSUL_RUNTIME_KEY").map_err(|_| "missing fixture key")?,
        &mut key,
    )
    .map_err(|_| "invalid fixture key")?;
    let log = std::fs::OpenOptions::new()
        .append(true)
        .create_new(true)
        .mode(0o600)
        .open(env::var("IRMINSUL_SECURITY_LOG").map_err(|_| "missing security log")?)
        .map_err(|_| "security log must be a new private file")?;
    let pool =
        PgPool::connect(&env::var("DATABASE_URL").map_err(|_| "missing application database")?)
            .await
            .map_err(|_| "database unavailable")?;
    let mut tx = storage::ScopedTx::begin(&pool, &agent_runtime::service())
        .await
        .map_err(|_| "unsafe runtime identity")?;
    tx.require_role(storage::Role::Runtime)
        .await
        .map_err(|_| "runtime membership required")?;
    tx.commit().await.map_err(|_| "database unavailable")?;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|_| "cannot bind runtime")?;
    let addr = listener.local_addr().map_err(|_| "missing local address")?;
    let runtime = Runtime {
        pool,
        security: move |reason| {
            if writeln!(&log, "{reason:?}").is_err() {
                eprintln!("runtime security log unavailable");
            }
        },
    };
    let app = a2a::fixture(addr, version, key, runtime);
    println!("fixture runtime listening on {addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|_| "runtime stopped unexpectedly")
}
