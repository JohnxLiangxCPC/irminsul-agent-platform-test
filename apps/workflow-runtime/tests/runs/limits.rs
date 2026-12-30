use super::*;

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r05_independent_budgets_and_late_results(owner: PgPool) {
    for (limits, reason) in [
        (json!({"maxAttempts":1}), "attempt_limit"),
        (json!({"maxCostUnits":1}), "cost_limit"),
        (json!({"maxTokens":512}), "token_limit"),
        (json!({"maxSeconds":1}), "deadline"),
    ] {
        let c = Case::new(
            &owner,
            &change(GUIDE, |g| g["limits"] = limits.clone()),
            &[],
        )
        .await;
        let id = c.start(guide()).await;
        c.step().await;
        let state = if reason == "deadline" {
            tokio::time::sleep(Duration::from_millis(1010)).await;
            "timed_out"
        } else {
            "review_required"
        };
        assert_eq!(c.drain(id).await, state);
        assert_eq!(c.last(id).await, reason);
        assert!(c.gateway.calls().is_empty());
    }
    let c = Case::new(&owner, PR, &[]).await;
    let id = c.start(pr(123)).await;
    c.step().await;
    let t = c.spawn().await;
    sqlx::query(
        "UPDATE irminsul.workflow_runs SET deadline=now()-interval '1 second' WHERE run_id=$1",
    )
    .bind(id)
    .execute(&owner)
    .await
    .unwrap();
    c.gateway.resume.notify_one();
    t.await.unwrap().unwrap();
    assert_eq!(c.state(id).await, "timed_out");
    assert_eq!(c.gateway.names(), ["read"]);
    assert_eq!(c.gateway.cancellations.lock().unwrap().len(), 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r05_gateways_malformed_output_and_no_fallback(owner: PgPool) {
    for (source, input, expected) in [(PR, pr(123), "read"), (GUIDE, guide(), "research")] {
        for (fault, reason) in [
            (Reply::Unavailable, "gateway_unavailable"),
            (Reply::Denied, "gateway_denied"),
            (
                Reply::Result {
                    bytes: b"{}".to_vec(),
                    receipt: Uuid::from_u128(1),
                    tokens: 0,
                    cost: 1,
                },
                "invalid_result",
            ),
            (
                Reply::Result {
                    bytes: b"{}".to_vec(),
                    receipt: Uuid::from_u128(1),
                    tokens: 100001,
                    cost: 1,
                },
                "usage_invalid",
            ),
        ] {
            let c = Case::new(&owner, source, &[]).await;
            c.gateway.inject(fault);
            let id = c.start(input.clone()).await;
            let state = c.drain(id).await;
            assert!(matches!(state.as_str(), "failed" | "review_required"));
            assert_eq!(c.last(id).await, reason);
            assert_eq!(c.gateway.names(), [expected]);
            c.pool.close().await;
        }
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r05_missing_evidence_blocks_admission_intent_and_replay(owner: PgPool) {
    let c = Case::new(&owner, PR, &[]).await;
    let block = "CREATE TRIGGER unavailable BEFORE INSERT ON irminsul.outbox
        FOR EACH ROW EXECUTE FUNCTION suppress_evidence()";
    let restore = "DROP TRIGGER unavailable ON irminsul.outbox";
    sqlx::query(
        "CREATE FUNCTION suppress_evidence() RETURNS trigger LANGUAGE plpgsql AS
        $$BEGIN RETURN NULL; END$$",
    )
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query(block).execute(&owner).await.unwrap();
    assert_eq!(c.signed(c.rpc("SendMessage", pr(123)), &KEY).await.0, 503);
    sqlx::query(restore).execute(&owner).await.unwrap();
    let id = c.start(pr(123)).await;
    c.step().await;
    sqlx::query(block).execute(&owner).await.unwrap();
    assert!(c.worker.tick().await.is_err());
    assert_eq!(c.state(id).await, "ready");
    assert!(c.gateway.calls().is_empty());
    sqlx::query(restore).execute(&owner).await.unwrap();
    let t = c.spawn().await;
    sqlx::query("REVOKE INSERT ON irminsul.audit_events FROM irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    c.gateway.resume.notify_one();
    assert!(t.await.unwrap().is_err());
    assert_eq!(c.state(id).await, "running");
    assert_eq!(c.gateway.alarms.load(SeqCst), 3);
    sqlx::query("GRANT INSERT ON irminsul.audit_events TO irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    c.expire(id).await;
    assert_eq!(c.drain(id).await, "review_required");
    assert_eq!(c.gateway.names(), ["read"]);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn registration_scope_revocation_and_pin_checks(owner: PgPool) {
    let c = Case::new(&owner, PR, &[]).await;
    assert!(
        c.worker
            .clone()
            .private(Uuid::from_u128(1), KEY)
            .await
            .is_err()
    );
    assert!(c.worker.register(c.version, GUIDE).await.is_err());
    let id = c.start(pr(123)).await;
    c.step().await;
    c.gateway.revoked.store(true, SeqCst);
    assert_eq!(c.drain(id).await, "failed");
    assert_eq!(c.last(id).await, "authorization");
    assert!(c.gateway.calls().is_empty());
    let hidden: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_runs")
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(hidden, 0);
    let mut tx = c.pool.begin().await.unwrap();
    sqlx::raw_sql(
        "SET LOCAL irminsul.tenant='demo'; SET LOCAL irminsul.project='other';
        SET LOCAL irminsul.actor='workflow-runtime'",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let hidden: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_versions")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(hidden, 0);
    tx.rollback().await.unwrap();
    let c = Case::new(&owner, GUIDE, &[]).await;
    let id = c.start(guide()).await;
    c.step().await;
    c.gateway.drift.store(true, SeqCst);
    assert_eq!(c.drain(id).await, "failed");
    assert!(c.gateway.calls().is_empty());
    let c = Case::new(&owner, GUIDE, &[65]).await;
    let id = c.start(guide()).await;
    for _ in 0..5 {
        c.step().await
    }
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id='alice'")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(c.signed(c.rpc("GetTask", json!(id)), &KEY).await.0, 403);
    assert_eq!(c.drain(id).await, "failed");
    assert_eq!(c.gateway.names(), ["research", "writer", "review"]);
}
