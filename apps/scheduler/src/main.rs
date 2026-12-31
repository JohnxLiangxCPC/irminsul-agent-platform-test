//! The fixture scheduler has database access only. No gateway credentials,
//! runtime client, author session or public scheduling endpoint.
use axum::{Router, http::StatusCode, routing::get};
use std::time::Duration;
use storage::{
    deployment::{connect, ready},
    workflows::Intake,
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    time::sleep,
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
    let pool = connect("scheduler").await?;
    let probe = pool.clone();
    let app = Router::new().route(
        "/readyz",
        get(move || async move {
            if Intake::ready(&probe, "scheduler").await {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:8331")
        .await
        .map_err(|_| "scheduler probe unavailable")?;
    let mut term = signal(SignalKind::terminate()).map_err(|_| "scheduler shutdown unavailable")?;
    let run = async {
        loop {
            if ready(&pool).await {
                match Intake::tick(&pool).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(_) => eprintln!("workflow schedule unavailable"),
                }
            }
            sleep(Duration::from_secs(1)).await;
        }
    };
    tokio::select! {
        _=term.recv()=>Ok(()),
        _=run=>Err("scheduler stopped"),
        result=axum::serve(listener,app)=>result.map_err(|_|"scheduler probe stopped"),
    }
}
