use api::agents::{FreezeContext, router};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use contracts::catalog::{Catalog, ModelCapability, ProjectScope};
use serde_json::Value;
use sqlx::PgPool;
use std::sync::Arc;
use storage::Identity;
use tower::ServiceExt;

const DRAFT: &str = r#"{
    "apiVersion":"irminsul.celestia.dev/v1", "kind":"Agent", "metadata":{"name":"review"},
    "spec":{"model":{"alias":"review-fast"}, "instructions":"Private draft content"}
}"#;

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    tag: Option<&str>,
    key: Option<&str>,
    body: &str,
) -> (StatusCode, Option<String>, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-fixture-actor", "alice")
        .header("content-type", "application/json");
    if let Some(value) = tag {
        request = request.header(header::IF_MATCH, value);
    }
    if let Some(value) = key {
        request = request.header("idempotency-key", value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let status = response.status();
    let tag = response
        .headers()
        .get(header::ETAG)
        .map(|h| h.to_str().unwrap().to_owned());
    let body = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    let value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    (status, tag, value)
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn conditional_draft_routes_and_frozen_lookup(owner: PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(include_str!(
        "../../../crates/storage/src/tests/identities.sql"
    ))
    .execute(&owner)
    .await?;
    let password = std::env::var("IRMINSUL_TEST_PASSWORD").unwrap();
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_app")
        .password(&password);
    let app = router(PgPool::connect_with(options).await?);
    let base = "/api/v1/agents";
    let key = Some("create");
    assert_eq!(
        call(&app, "POST", base, None, key, DRAFT).await.0,
        StatusCode::UNAUTHORIZED
    );
    let scope = ProjectScope {
        tenant: "north".into(),
        project: "review".into(),
    };
    let app = app.layer(Extension(Identity {
        actor: "alice".into(),
        scope: scope.clone(),
    }));
    assert_eq!(
        call(&app, "POST", base, None, None, DRAFT).await.0,
        StatusCode::BAD_REQUEST
    );
    let created = call(&app, "POST", base, None, key, DRAFT).await;
    assert_eq!(created.0, StatusCode::CREATED);
    assert_eq!(created.1.as_deref(), Some("\"1\""));
    assert_eq!(created, call(&app, "POST", base, None, key, DRAFT).await);
    let route = format!("{base}/{}", created.2["agent_id"].as_str().unwrap());
    let tag = created.1.as_deref();
    let changed = DRAFT.replace("Private", "Revised");
    assert_eq!(
        call(&app, "POST", base, None, key, &changed).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(call(&app, "GET", &route, None, None, "").await.1, created.1);
    assert_eq!(
        call(&app, "PATCH", &route, None, None, &changed).await.0,
        StatusCode::PRECONDITION_REQUIRED
    );
    assert_eq!(
        call(&app, "PATCH", &route, Some("W/\"1\""), None, &changed)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let edited = call(&app, "PATCH", &route, tag, None, &changed).await;
    assert_eq!(edited.1.as_deref(), Some("\"2\""));
    assert_eq!(
        call(&app, "PATCH", &route, tag, None, DRAFT).await.0,
        StatusCode::PRECONDITION_FAILED
    );
    let versions = format!("{route}/versions");
    let current = edited.1.as_deref();
    let key = Some("freeze");
    assert_eq!(
        call(&app, "POST", &versions, current, key, "").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let app = app.layer(Extension(Arc::new(FreezeContext {
        policy: Default::default(),
        catalog: Catalog {
            scope,
            connection_ref: "sandbox".into(),
            tools: vec![],
            models: vec![ModelCapability {
                alias: "review-fast".into(),
                max_output_tokens: 512,
                tool_calling: false,
            }],
        },
    })));
    assert_eq!(
        call(&app, "POST", &versions, current, key, DRAFT).await.0,
        StatusCode::BAD_REQUEST
    );
    let frozen = call(&app, "POST", &versions, current, key, "").await;
    assert_eq!(frozen.0, StatusCode::CREATED);
    let lookup = format!(
        "/api/v1/versions/{}",
        frozen.2["version_id"].as_str().unwrap()
    );
    assert_eq!(
        call(&app, "DELETE", &route, current, None, "").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, "GET", &route, None, None, "").await.0,
        StatusCode::NOT_FOUND
    );
    let version = call(&app, "GET", &lookup, None, None, "").await.2;
    assert_eq!(version["digest"], frozen.2["digest"]);
    assert_eq!(
        version["content"]["agent"]["spec"]["instructions"],
        "Revised draft content"
    );
    let history = call(&app, "GET", &format!("{route}/history"), None, None, "")
        .await
        .2;
    assert_eq!(history.as_array().unwrap().len(), 4);
    assert!(!history.to_string().contains("draft content"));
    Ok(())
}
