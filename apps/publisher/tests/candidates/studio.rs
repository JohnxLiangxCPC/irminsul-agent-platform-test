//! Loopback composition stays in the fixture harness. The API receives no
//! management credentials or runtime client.
use super::*;
use axum::routing::get;
use celestia_client::catalog::CatalogClient;
use contracts::compatibility::{InferenceEvidence, Status::FixturePass};

fn editor(t: &Test, who: Identity) -> Router {
    let alice = actor("alice");
    let mut client = CatalogClient::fixture(
        Grant {
            access: t.client(&alice).access().clone(),
            audience: Audience::User,
            task_id: None,
            expires_at: Instant::now() + Duration::from_secs(120),
        },
        Wire::Discovery(t.f.clone()),
    )
    .unwrap();
    client.set_evidence(
        "review-fast",
        &InferenceEvidence {
            delegated_access: FixturePass,
            text_inference: FixturePass,
            tool_calling: FixturePass,
        },
    );
    api::catalog::router::<Wire>(t.pool.clone())
        .layer(Extension(Arc::new(client)))
        .layer(Extension(who))
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn studio_discovery_checks_binding_and_refreshes_grants_before_freeze(owner: PgPool) {
    let t = Test::new(&owner).await;
    let api = editor(&t, actor("alice"));
    let path = "/api/v1/connections/test";
    let check = |app, body| post(app, path, 55, Some(body));
    let selection = json!({"connectionRef":"sandbox"});
    assert_eq!(
        check(
            api::catalog::router::<Wire>(t.pool.clone()),
            selection.clone()
        )
        .await
        .0,
        401
    );
    assert_eq!(
        check(editor(&t, actor("bob")), selection.clone()).await.0,
        403
    );
    assert_eq!(
        check(
            api.clone(),
            json!({"connectionRef":"https://example.invalid"})
        )
        .await
        .0,
        404
    );
    assert_eq!(
        check(
            api.clone(),
            json!({"connectionRef":"sandbox","project":"other"})
        )
        .await
        .0,
        422
    );
    assert_eq!(t.f.attempts(ListModels), 0);
    let (code, report) = check(api.clone(), selection.clone()).await;
    assert_eq!(code, 200);
    assert_eq!(report["toolCalling"], "compatible");
    assert_eq!(report["readTools"], "compatible");

    let mut draft: Value = serde_json::to_value(definition::parse_draft(YAML).unwrap()).unwrap();
    draft["metadata"]["name"] = json!("author-test");
    let response = api
        .clone()
        .oneshot(
            HttpRequest::post("/api/v1/agents")
                .header("idempotency-key", key(56).to_string())
                .body(Body::from(draft.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let head: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(t.f.attempts(ListModels), 1);
    t.f.revoke_read();
    let path = format!(
        "/api/v1/agents/{}/versions",
        head["agent_id"].as_str().unwrap()
    );
    let response = api
        .clone()
        .oneshot(
            HttpRequest::post(path)
                .header("idempotency-key", key(57).to_string())
                .header("if-match", "\"1\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 422);
    t.f.disable_tool_calling();
    let (_, report) = check(api.clone(), selection.clone()).await;
    assert_eq!(report["toolCalling"], "blocked");
    assert_eq!(report["readTools"], "blocked");
    t.f.inject(ListModels, Fault::Malformed);
    assert_eq!(check(api.clone(), selection.clone()).await.0, 502);
    let before = t.f.attempts(ListModels);
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id='alice'")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(check(api, selection).await.0, 403);
    assert_eq!(t.f.attempts(ListModels), before);
    assert_eq!(
        t.f.attempts(SubmitTask) + t.f.attempts(Chat) + t.f.upstream_reads(),
        0
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires the dashboard build and local Chromium"]
async fn studio_browser(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    let mut app = editor(&t, actor("alice")).merge(t.studio(actor("alice")));
    let dashboard = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dashboard");
    for (path, file, mime) in [
        ("/", "index.html", "text/html"),
        ("/app.js", "app.js", "text/javascript"),
        ("/app.css", "app.css", "text/css"),
    ] {
        let bytes = std::fs::read(dashboard.join("dist").join(file)).unwrap();
        app = app.route(
            path,
            get(move || async move { ([("content-type", mime)], bytes) }),
        );
    }
    let addr = serve(app).await;
    // Drain the first two submissions independently of the HTTP listener.
    // The third stays queued so the browser can cancel it deterministically.
    let worker = Runtime {
        pool: t.pool.clone(),
        security: |_| {},
    };
    let gateway = t.f.clone();
    let drain = tokio::spawn(async move {
        for (n, task) in ["task-1", "task-2"].into_iter().enumerate() {
            while gateway.runtime_id(task).is_none() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            if n == 1 {
                gateway.request_merge();
            }
            let result = worker
                .run_fixture(
                    key(200 + n as u128),
                    Wire::Worker(gateway.clone()),
                    &Policy::default(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.is_ok(), n == 0);
        }
    });
    let status = tokio::process::Command::new("node")
        .current_dir(dashboard)
        .env_remove("DATABASE_URL")
        .env_remove("IRMINSUL_TEST_PASSWORD")
        .args([
            "tests/studio.mjs",
            &format!("http://{addr}"),
            &t.version.to_string(),
        ])
        .status()
        .await
        .unwrap();
    if status.success() {
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap()
            .unwrap();
    } else {
        drain.abort();
    }
    // The HTTP server holds a pool clone until the runtime shuts down.
    t.pool.close().await;
    assert!(status.success());
    let saved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.agents a JOIN irminsul.versions v ON v.agent_id=a.id
         WHERE a.slug='browser-review' AND v.frozen_by='alice' AND v.version=1",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(saved, 1);
    assert_eq!(t.f.attempts(SubmitTask), 3);
    assert_eq!(t.f.attempts(CancelTask), 1);
    assert!(t.f.runtime_id("task-1").is_some());
    assert_eq!(t.f.attempts(Chat), 3);
    assert_eq!(t.f.attempts(CallTool), 1);
    assert_eq!(t.f.upstream_reads(), 1);
}
