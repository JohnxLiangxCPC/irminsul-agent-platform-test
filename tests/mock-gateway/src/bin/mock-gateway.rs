//! Four private fixture listeners. Do not expose world controls or enable
//! deployment outside the development profile.
#[path = "mock-gateway/tasks.rs"]
mod tasks;
use axum::{
    Json, Router,
    extract::Request,
    http::{StatusCode, header},
    middleware::{Next, from_fn},
    routing::get,
};
use mock_gateway::Fixture;
use serde_json::json;
use tokio::net::TcpListener;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
    if std::env::var("BOUNDARY").as_deref() != Ok("fixture")
        || std::env::var("IRMINSUL_MODE").as_deref() != Ok("development")
    {
        return Err("development only");
    }
    use ring::rand::{SecureRandom, SystemRandom};
    let mut instance = [0; 16];
    SystemRandom::new()
        .fill(&mut instance)
        .map_err(|_| "instance identifier unavailable")?;
    let world = Fixture::isolated(instance);
    let directory=Router::new().route("/api/v1/agents",get(||async{
        Json(json!({"data":[{
            "name":"pr-summarizer","displayName":"PR Summarizer","description":"Review a synthetic change",
            "defaultInputModes":["text/plain"],"supportedInterfaces":[{
                "protocolVersion":"1.0","protocolBinding":"JSONRPC","url":"https://hidden.invalid"
            }]
        }]}))
    })).merge(tasks::routes(&world)?);
    let mut listeners = tokio::task::JoinSet::new();
    for (port, scope, app) in [
        (8401, "agent", directory),
        (8402, "workload", world.llm()),
        (8403, "workload", world.mcp()),
        (8404, "management", world.management()),
    ] {
        let token = std::fs::read_to_string(format!("/run/secrets/{scope}"))
            .map_err(|_| "missing credential")?;
        if token.trim().len() != 64 {
            return Err("invalid credential");
        }
        let bearer = format!("Bearer {}", token.trim());
        let app = app
            .layer(from_fn(move |mut req: Request, next: Next| {
                let valid = req
                    .headers()
                    .get(header::AUTHORIZATION)
                    .is_some_and(|v| v == bearer.as_str());
                async move {
                    if !valid {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    req.headers_mut().remove(header::AUTHORIZATION);
                    req.headers_mut().insert(
                        "x-fixture-actor",
                        if port == 8404 { "publisher" } else { "alice" }
                            .parse()
                            .unwrap(),
                    );
                    let mut reply = next.run(req).await;
                    if port == 8401 {
                        reply
                            .headers_mut()
                            .insert("x-fixture-revision", tasks::REVISION.parse().unwrap());
                    }
                    Ok(reply)
                }
            }))
            .route("/readyz", get(|| async { StatusCode::OK }));
        let listener = TcpListener::bind(("0.0.0.0", port))
            .await
            .map_err(|_| "cannot bind fixture")?;
        listeners.spawn(async move { axum::serve(listener, app).await });
    }
    listeners.join_next().await;
    Err("fixture listener stopped")
}
