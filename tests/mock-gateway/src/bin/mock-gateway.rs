//! Four private fixture listeners. Do not expose world controls or enable
//! deployment outside the development profile.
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
    let world = Fixture::default();
    // The website uses the published directory schema. Keep the legacy
    // gateway-v1 routing and task control methods private to their harness.
    let directory=Router::new().route("/api/v1/agents",get(||async{
        ([("x-fixture-revision","agent-directory-v1")],Json(json!({"data":[{
            "name":"pr-summarizer","displayName":"PR Summarizer","description":"Review a synthetic change",
            "defaultInputModes":["text/plain"],"supportedInterfaces":[{
                "protocolVersion":"1.0","protocolBinding":"JSONRPC","url":"https://hidden.invalid"
            }]
        }]})))
    })).fallback_service(world.agent());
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
                    Ok(next.run(req).await)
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
