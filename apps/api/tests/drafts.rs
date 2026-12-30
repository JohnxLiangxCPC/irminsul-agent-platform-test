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

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn s01_studio_skill_revisions(owner: PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(include_str!(
        "../../../crates/storage/src/tests/identities.sql"
    ))
    .execute(&owner)
    .await?;
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_app")
        .password(&std::env::var("IRMINSUL_TEST_PASSWORD").unwrap());
    let router = router(PgPool::connect_with(options).await?);
    let as_actor = |actor: &str, project: &str| {
        router.clone().layer(Extension(Identity {
            actor: actor.into(),
            scope: ProjectScope {
                tenant: "north".into(),
                project: project.into(),
            },
        }))
    };
    let app = as_actor("alice", "review");
    let viewer = as_actor("bob", "review");
    let other = as_actor("alice", "other");
    let base = "/api/v1/skills";
    let current = "/api/v1/skills/code-review/draft";
    let history = "/api/v1/skills/code-review/revisions";
    let first = "/api/v1/skills/code-review/revisions/1";
    let sample = include_str!("../../../spec/fixtures/skills/code-review.json");
    let create = Some("00000000-0000-4000-8000-000000000001");
    let edit = Some("00000000-0000-4000-8000-000000000002");
    let next = Some("00000000-0000-4000-8000-000000000003");
    assert_eq!(
        call(&router, "POST", base, None, create, sample).await.0,
        401
    );
    assert_eq!(
        call(&viewer, "POST", base, None, create, sample).await.0,
        403
    );
    for bad in [
        None,
        Some("bad-key"),
        Some("00000000-0000-0000-0000-000000000000"),
    ] {
        assert_eq!(call(&app, "POST", base, None, bad, sample).await.0, 400);
    }
    for bad in [
        sample.replace("1.2.0", "latest"),
        sample.replace("\"version\":", "\"approved\":true,\"version\":"),
        sample.replace("\"version\":", "\"version\":\"0.0.1\",\"version\":"),
    ] {
        let result = call(&app, "POST", base, None, create, &bad).await;
        assert_eq!(
            result,
            (StatusCode::UNPROCESSABLE_ENTITY, None, Value::Null)
        );
    }
    assert_eq!(call(&app, "GET", current, None, None, "").await.0, 404);
    let saved = call(&app, "POST", base, None, create, sample).await;
    assert_eq!(saved.0, 201);
    assert_eq!(saved.1.as_deref(), Some("\"1\""));
    assert_eq!(saved.2["author"], "alice");
    assert_eq!(saved.2["version"], "1.2.0");
    assert!(saved.2.get("package").is_none());
    let tag = saved.1.as_deref();
    let changed = sample.replace("Check the attempt limit.", "Check the revised limit.");
    assert_eq!(
        call(&app, "POST", base, None, create, &changed).await.0,
        409
    );
    assert_eq!(call(&app, "POST", base, None, next, sample).await.0, 409);
    for (header, status) in [
        (None, 428),
        (Some("W/\"1\""), 400),
        (Some("*"), 400),
        (Some("\"01\""), 400),
    ] {
        assert_eq!(
            call(&app, "PUT", current, header, edit, &changed).await.0,
            status
        );
    }
    assert_eq!(call(&app, "PUT", current, tag, None, &changed).await.0, 400);
    assert_eq!(
        call(&viewer, "PUT", current, tag, edit, &changed).await.0,
        403
    );
    assert_eq!(
        call(&other, "PUT", current, tag, edit, &changed).await.0,
        404
    );
    let revised = call(&app, "PUT", current, tag, edit, &changed).await;
    assert_eq!(revised.0, 200);
    assert_eq!(revised.1.as_deref(), Some("\"2\""));
    assert_eq!(revised.2["revision"], 2);
    assert_ne!(saved.2["digest"], revised.2["digest"]);
    assert_eq!(call(&app, "PUT", current, tag, next, sample).await.0, 412);
    assert_eq!(
        call(&app, "PUT", current, tag, edit, &changed).await,
        revised
    );
    assert_eq!(call(&app, "POST", base, None, create, sample).await, saved);
    for path in [current, history, first] {
        assert_eq!(call(&other, "GET", path, None, None, "").await.0, 404);
        assert_eq!(call(&viewer, "GET", path, None, None, "").await.0, 403);
    }
    let latest = call(&app, "GET", current, None, None, "").await;
    assert_eq!(latest.1, revised.1);
    assert_eq!(
        latest.2["package"],
        serde_json::from_str::<Value>(&changed).unwrap()
    );
    let original = call(&app, "GET", first, None, None, "").await;
    assert_eq!(original.1, saved.1);
    assert_eq!(
        original.2["package"],
        serde_json::from_str::<Value>(sample).unwrap()
    );
    let rows = call(&app, "GET", history, None, None, "").await.2;
    assert_eq!(rows, serde_json::json!([revised.2, saved.2]));
    let older = call(&app, "GET", &format!("{history}?before=2"), None, None, "")
        .await
        .2;
    assert_eq!(older, serde_json::json!([saved.2]));
    assert_eq!(
        call(&app, "GET", &format!("{history}?before=0"), None, None, "")
            .await
            .0,
        400
    );
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("{history}?project=other"),
            None,
            None,
            ""
        )
        .await
        .0,
        400
    );
    Ok(())
}

#[path = "drafts/imports.rs"]
mod imports;
#[path = "drafts/reviews.rs"]
mod reviews;
