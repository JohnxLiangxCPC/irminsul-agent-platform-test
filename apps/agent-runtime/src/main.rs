mod transport;
use agent_runtime::Runtime;
use sqlx::PgPool;
use std::{env, io::Write, net::SocketAddr, os::unix::fs::OpenOptionsExt};
use tokio::net::TcpListener;
use uuid::Uuid;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
    if env::args().skip(1).eq(["container"]) {
        return container().await;
    }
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

async fn container() -> Result<(), &'static str> {
    use axum::{
        extract::Request,
        http::StatusCode,
        middleware::{Next, from_fn},
        routing::get,
    };
    use storage::deployment::{connect, ready, secret};
    let pool = connect("runtime").await?;
    let mut tx = storage::ScopedTx::begin(&pool, &agent_runtime::service())
        .await
        .map_err(|_| "unsafe runtime login")?;
    tx.require_role(storage::Role::Runtime)
        .await
        .map_err(|_| "runtime role required")?;
    tx.commit().await.map_err(|_| "database unavailable")?;
    let mut key = [0u8; 32];
    hex::decode_to_slice(secret("ingress")?, &mut key).map_err(|_| "invalid ingress key")?;
    let listener = TcpListener::bind("0.0.0.0:8320")
        .await
        .map_err(|_| "cannot bind runtime")?;
    let runtime = Runtime {
        pool: pool.clone(),
        security: |reason| eprintln!("ingress rejection {reason:?}"),
    };
    let version = secret("version")?
        .parse()
        .map_err(|_| "invalid frozen version")?;
    let worker: Uuid = sqlx::query_scalar("SELECT gen_random_uuid()")
        .fetch_one(&pool)
        .await
        .map_err(|_| "worker identity unavailable")?;
    let token = secret("workload")?;
    let runner = Runtime {
        pool: pool.clone(),
        security: runtime.security,
    };
    let guard = pool.clone();
    let app = a2a::container_fixture(version, key, runtime)
        .layer(from_fn(move |request: Request, next: Next| {
            let pool = guard.clone();
            async move {
                if !ready(&pool).await {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                Ok(next.run(request).await)
            }
        }))
        .route("/livez", get(|| async { StatusCode::OK }))
        .route(
            "/readyz",
            get(move || async move {
                if ready(&pool).await {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        );
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| "shutdown signal")?;
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    let listen = async move {
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                term.recv().await;
                let _ = stop.send(());
            })
            .await;
        result.map_err(|_| "listener stopped")
    };
    let drain = async {
        let policy = definition::Policy::default();
        loop {
            tokio::select! {
                biased;
                _ = &mut stopped => break,
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
            }
            if ready(&runner.pool).await {
                let wire = transport::Workload {
                    pool: &runner.pool,
                    token: &token,
                };
                if runner.run_fixture(worker, wire, &policy).await.is_err() {
                    eprintln!("runtime worker storage unavailable");
                }
            }
        }
    };
    tokio::join!(listen, drain).0
}
