use super::super::runs::get;
use super::*;
use storage::delivery::{Delivery, Receipt as Ack, deliver_one};

async fn seeded(owner: &PgPool) -> (Test, Router, String, Value, ContentKey) {
    let t = sandbox(owner).await;
    let api = routes(&t, "alice");
    let (id, _) = t.open().await;
    let path = format!("/api/v1/previews/{id}/tasks");
    let (code, session) = post(
        api.clone(),
        "/api/v1/sessions",
        30,
        Some(json!({"versionId":t.version,"optIn":true})),
    )
    .await;
    assert_eq!(code, 201);
    assert_eq!(
        post(
            api.clone(),
            &path,
            31,
            Some(json!({"input":PR,"session":session}))
        )
        .await
        .0,
        202
    );
    let secret = ContentKey::new(&[8; 32]);
    assert_eq!(run(&t, &secret, false).await, ANSWER);
    (t, api, path, session, secret)
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn connection_lost_while_queued_stops_recall(owner: PgPool) {
    let (t, api, path, session, secret) = seeded(&owner).await;
    let follow = json!({"input":QUESTION,"session":session});
    assert_eq!(
        post(api.clone(), &path, 32, Some(follow.clone())).await.0,
        202
    );
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE tenant_id='demo' AND project_id='review' AND actor_id='alice'")
        .execute(&owner).await.unwrap();
    sqlx::query("INSERT INTO irminsul.connection_grants VALUES ('demo','review','alice','00000000-0000-0000-0000-000000000001')")
        .execute(&owner).await.unwrap();
    assert_blocked(&t, &secret).await;
    assert_eq!(get(api.clone(), "task-1").await.0, 404);
    assert_eq!(post(api.clone(), &path, 33, Some(follow)).await.0, 404);
    assert_eq!(t.f.attempts(SubmitTask), 2);
    fresh_opt_in(&t, api, &path, session, &secret).await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn revoked_project_read_tool_blocks_follow_up_before_inference(owner: PgPool) {
    let (t, api, path, session, secret) = seeded(&owner).await;
    assert_eq!(
        post(
            api,
            &path,
            32,
            Some(json!({"input":QUESTION,"session":session}))
        )
        .await
        .0,
        202
    );
    t.f.revoke_read();
    assert_blocked(&t, &secret).await;
}

async fn assert_blocked(t: &Test, secret: &ContentKey) {
    let outcome = Runtime {
        pool: t.pool.clone(),
        security: |_| panic!("unexpected runtime alarm"),
    }
    .run_session_fixture(
        key(101),
        Wire::Worker(t.f.clone()),
        &policy(),
        secret,
        approve_pair,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(outcome.is_err());
    assert_eq!(t.f.attempts(Chat), 2);
    assert_eq!(t.f.attempts(CallTool), 1);
}

async fn fresh_opt_in(t: &Test, api: Router, path: &str, session: Value, secret: &ContentKey) {
    let start = json!({"versionId":t.version,"optIn":true});
    assert_eq!(
        post(api.clone(), "/api/v1/sessions", 30, Some(start.clone()))
            .await
            .0,
        404
    );
    let (code, fresh) = post(api.clone(), "/api/v1/sessions", 34, Some(start)).await;
    assert_eq!(code, 201);
    assert_ne!(fresh, session);
    assert_eq!(
        post(
            api,
            path,
            35,
            Some(json!({"input":QUESTION,"session":fresh}))
        )
        .await
        .0,
        202
    );
    assert_eq!(run(t, secret, false).await, "No previous context.");
}

async fn revoke_source(owner: &PgPool) {
    let changed = sqlx::query(
        "UPDATE irminsul.memory_bindings b SET revoked_at=clock_timestamp()
        FROM irminsul.runs r JOIN irminsul.runtime_tasks t ON t.id=r.runtime_task_id
        WHERE b.run_id=r.id AND t.platform_task_id='task-1'",
    )
    .execute(owner)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn revoked_source_hides_derived_answer_and_leaves_next_request_empty(owner: PgPool) {
    let (t, api, path, session, secret) = seeded(&owner).await;
    let follow = json!({"input":QUESTION,"session":session});
    assert_eq!(
        post(api.clone(), &path, 32, Some(follow.clone())).await.0,
        202
    );
    assert_eq!(run(&t, &secret, true).await, "five");
    assert_eq!(get(api.clone(), "task-2").await.1["answer"], "five");
    let who = actor("alice");
    let previews = storage::previews::PreviewStore {
        pool: &t.pool,
        identity: &who,
    };
    let pending = previews.authorize_run("task-2", None, true).await.unwrap();
    revoke_source(&owner).await;
    assert!(matches!(
        previews.finish_run(&pending, true).await,
        Err(Error::NotFound)
    ));
    for id in ["task-1", "task-2"] {
        assert_eq!(get(api.clone(), id).await.0, 404);
    }
    assert_eq!(t.f.attempts(GetTask), 1);
    assert_eq!(post(api, &path, 33, Some(follow)).await.0, 202);
    assert_eq!(run(&t, &secret, false).await, "No previous context.");
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn different_environment_or_absent_fixture_authority_never_dispatches(owner: PgPool) {
    let (t, api, path, session, _) = seeded(&owner).await;
    let who = actor("alice");
    let mut g = Test::grant(&who);
    g.access.environment = "production".into();
    let client = UserClient::fixture(g, Wire::Studio(t.gateway.clone())).unwrap();
    let foreign = api::previews::router::<Wire>(t.pool.clone())
        .layer(Extension(Arc::new(client)))
        .layer(Extension(who.clone()))
        .layer(Extension(SandboxSessions));
    let disabled = api::sessions::router(t.pool.clone()).layer(Extension(who.clone()));
    let reset = format!(
        "/api/v1/sessions/{}/reset",
        session["sessionId"].as_str().unwrap()
    );
    assert_eq!(
        post(disabled, &reset, 34, Some(json!({"generation":1})))
            .await
            .0,
        403
    );
    for app in [foreign, t.studio(who)] {
        assert_eq!(get(app.clone(), "task-1").await.0, 403);
        assert_eq!(
            post(app.clone(), "/api/v1/runs/task-1/cancel", 35, None)
                .await
                .0,
            403
        );
        assert_eq!(
            post(
                app,
                &path,
                32,
                Some(json!({"input":QUESTION,"session":session}))
            )
            .await
            .0,
            403
        );
    }
    assert_eq!(
        post(
            api,
            "/api/v1/sessions",
            33,
            Some(json!({"versionId":t.version,"optIn":true,"environment":"production"}))
        )
        .await
        .0,
        422
    );
    assert_eq!(t.f.attempts(GetTask), 0);
    assert_eq!(t.f.attempts(SubmitTask), 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn audit_outbox_timeline_and_collector_exclude_transcript(owner: PgPool) {
    let (t, api, path, session, secret) = seeded(&owner).await;
    assert_eq!(
        post(
            api.clone(),
            &path,
            32,
            Some(json!({"input":QUESTION,"session":session}))
        )
        .await
        .0,
        202
    );
    assert_eq!(run(&t, &secret, true).await, "five");
    let reset = format!(
        "/api/v1/sessions/{}/reset",
        session["sessionId"].as_str().unwrap()
    );
    for (app, code) in [(routes(&t, "bob"), 404), (api, 202)] {
        assert_eq!(
            post(app, &reset, 33, Some(json!({"generation":1}))).await.0,
            code
        );
    }
    let instructions = definition::parse_draft(YAML).unwrap().spec.instructions;
    let check = |text: &str| {
        for marker in [
            PR,
            QUESTION,
            "src/retry.rs",
            "five",
            "github__read_pr",
            "arguments",
            &instructions,
            session["sessionId"].as_str().unwrap(),
            "secret://",
            "Fixture-HMAC",
        ] {
            assert!(!text.contains(marker), "sensitive data reached evidence");
        }
    };
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(e)::text FROM irminsul.audit_events e
         UNION ALL SELECT row_to_json(o)::text FROM irminsul.outbox o
         UNION ALL SELECT row_to_json(a)::text FROM irminsul.preview_activity a",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    for row in rows {
        check(&row);
    }
    sqlx::query(
        "INSERT INTO irminsul.project_roles VALUES ('demo','review','collector','delivery')",
    )
    .execute(&owner)
    .await
    .unwrap();
    let expected:Vec<Uuid>=sqlx::query_scalar(
        "SELECT event_id FROM irminsul.audit_events WHERE tenant_id='demo' AND project_id='review' ORDER BY source_sequence")
        .fetch_all(&owner).await.unwrap();
    let collector = actor("collector");
    let mut decisions = Vec::new();
    for id in expected {
        let status = deliver_one(&t.pool, &collector, async |event| {
            check(&serde_json::to_string(&event).unwrap());
            if event.event_type.starts_with("memory_") {
                assert_eq!(event.memory_policy.as_deref(), Some("sandbox-v1"));
                assert_eq!(event.memory_ref.is_some(), event.outcome != "denied");
                decisions.push((event.event_type, event.outcome, event.turn_count.unwrap()));
            }
            Ack::Durable(event.event_id)
        })
        .await
        .unwrap();
        assert_eq!(status, Delivery::Delivered(id));
    }
    assert_eq!(
        deliver_one(&t.pool, &collector, async |_| panic!("unexpected event"))
            .await
            .unwrap(),
        Delivery::Idle
    );
    for (action, outcome, count) in [
        ("memory_start", "enabled", 0),
        ("memory_bind", "bound", 0),
        ("memory_read", "allowed", 1),
        ("memory_append", "stored", 1),
        ("memory_append", "skipped", 0),
        ("memory_reset", "denied", 0),
        ("memory_reset", "invalidated", 0),
    ] {
        assert!(
            decisions.contains(&(action.to_owned(), outcome.to_owned(), count)),
            "{decisions:?}"
        );
    }
}
