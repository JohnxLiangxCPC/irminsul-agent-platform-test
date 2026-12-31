use axum::{
    extract::Request,
    http::StatusCode,
    middleware::{Next, from_fn},
    routing::get,
};
use std::{sync::Arc, time::Duration};
use storage::deployment::{connect, ready, secret};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    time::sleep,
};
use workflow_runtime::{Runtime, gateway::Sandbox};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
    if std::env::args().skip(1).eq(["serve-portal-fixture"]) {
        return portal_fixture().await;
    }
    let pool = connect("workflow").await?;
    let worker = Arc::new(
        Runtime::new(pool.clone(), Arc::new(Sandbox::new(pool.clone())))
            .await
            .map_err(|_| "workflow membership unavailable")?,
    );
    let version = secret("version")?
        .parse()
        .map_err(|_| "invalid workflow fixture version")?;
    let mut key = [0; 32];
    hex::decode_to_slice(secret("ingress")?, &mut key).map_err(|_| "invalid workflow signer")?;
    let graph: &[u8] = match std::env::var("WORKFLOW_EXAMPLE").as_deref() {
        Ok("pr-risk") => include_bytes!("../../../spec/fixtures/workflows/pr-risk.json"),
        Ok("revise-guide") => include_bytes!("../../../spec/fixtures/workflows/revise-guide.json"),
        _ => return Err("unknown fixture"),
    };
    worker
        .register(version, graph)
        .await
        .map_err(|_| "private registration refused")?;
    let guard = pool.clone();
    let app = worker
        .clone()
        .private(version, key)
        .await
        .map_err(|_| "private binding unavailable")?
        .route("/readyz", get(|| async { StatusCode::OK }))
        .layer(from_fn(move |req: Request, next: Next| {
            let pool = guard.clone();
            async move {
                if !ready(&pool).await {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                Ok(next.run(req).await)
            }
        }))
        .route("/livez", get(|| async { StatusCode::OK }));
    let listener = TcpListener::bind("0.0.0.0:8330")
        .await
        .map_err(|_| "workflow bind failed")?;
    let mut term = signal(SignalKind::terminate()).map_err(|_| "shutdown unavailable")?;
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        term.recv().await;
        let _ = stop.send(());
    });
    let drain = async {
        while stopped.try_recv() == Err(tokio::sync::oneshot::error::TryRecvError::Empty) {
            if ready(&pool).await {
                if worker.studio(key).await.is_err() {
                    eprintln!("workflow preview unavailable")
                }
                let _ = worker.tick().await;
            }
            sleep(Duration::from_millis(125)).await;
        }
    };
    let (result, _) = tokio::join!(async { server.await }, drain);
    result.map_err(|_| "workflow listener stopped")
}

/// Local, opt-in companion to api serve --mode portal. Neither the private
/// container entrypoint nor this listener can select an external provider.
async fn portal_fixture() -> Result<(), &'static str> {
    use sqlx::{PgPool, postgres::PgConnectOptions};
    use std::{env, net::IpAddr};
    use workflow_runtime::portal::Settings;
    const BAD: &str = "invalid isolated workflow fixture configuration";
    if env::var("BOUNDARY").as_deref() != Ok("fixture") {
        return Err(BAD);
    }
    let opts = env::var("IRMINSUL_WORKFLOW_DATABASE_URL")
        .map_err(|_| BAD)?
        .parse::<PgConnectOptions>()
        .map_err(|_| BAD)?;
    if opts.get_username() != "irminsul_workflow"
        || !opts
            .get_host()
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return Err(BAD);
    }
    let target = env::var("IRMINSUL_TARGET_RUNTIME_BIND")
        .map_err(|_| BAD)?
        .parse()
        .map_err(|_| BAD)?;
    let config: Settings =
        serde_json::from_str(&env::var("IRMINSUL_TEST_AGENT_GATEWAY").map_err(|_| BAD)?)
            .map_err(|_| BAD)?;
    let address = config.address;
    let pool = PgPool::connect_with(opts).await.map_err(|_| BAD)?;
    let worker = Arc::new(
        Runtime::new(pool.clone(), Arc::new(Sandbox::new(pool)))
            .await
            .and_then(|w| w.published(target))
            .map_err(|_| BAD)?,
    );
    let app = config.router(worker.clone()).map_err(|_| BAD)?;
    let listener = TcpListener::bind(address)
        .await
        .map_err(|_| "fixture bind failed")?;
    let drain = async {
        loop {
            if !matches!(worker.tick().await, Ok(true)) {
                sleep(Duration::from_millis(125)).await;
            }
        }
    };
    tokio::select! {
        result=axum::serve(listener,app)=>result.map_err(|_|"fixture listener stopped"),
        _=drain=>Err("worker stopped"),
    }
}
