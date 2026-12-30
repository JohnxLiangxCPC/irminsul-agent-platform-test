use super::*;

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r04_restart_before_and_after_commit_and_cancel_return(owner: PgPool) {
    let c = Case::new(&owner, GUIDE, &[65]).await;
    let id = c.start(guide()).await;
    for _ in 0..4 {
        c.step().await
    }
    assert_eq!(c.active(id).await, ("route".into(), 1));
    // Interrupt local return after successor insertion, before checkpoint commit.
    sqlx::raw_sql(
        "CREATE FUNCTION fail_checkpoint() RETURNS trigger LANGUAGE plpgsql AS
        $$BEGIN RAISE EXCEPTION 'unavailable'; END$$;
        CREATE TRIGGER unavailable BEFORE INSERT ON irminsul.workflow_checkpoints
        FOR EACH ROW EXECUTE FUNCTION fail_checkpoint()",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(c.worker.tick().await.is_err());
    assert_eq!(c.active(id).await, ("route".into(), 1));
    assert_eq!(c.gateway.alarms.load(SeqCst), 1);
    sqlx::query("DROP TRIGGER unavailable ON irminsul.workflow_checkpoints")
        .execute(&owner)
        .await
        .unwrap();
    assert!(c.restart().await.tick().await.unwrap());
    assert_eq!(c.active(id).await, ("writer".into(), 2));
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.workflow_steps
        WHERE run_id=$1 AND node='writer' AND iteration=2",
    )
    .bind(id)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(count, 1);
    let restarted = c.restart().await;
    c.gateway.pause.store(true, SeqCst);
    let t = tokio::spawn(async move { restarted.tick().await });
    tokio::time::timeout(Duration::from_secs(5), c.gateway.entered.notified())
        .await
        .unwrap();
    let calls = c.gateway.calls();
    assert_eq!(calls[3].iteration, 2);
    assert_ne!(calls[3].visit, calls[1].visit);
    assert_ne!(calls[3].operation, calls[1].operation);
    assert_eq!(
        calls[3].context,
        json!({"comments":"private-feedback-65","candidate":"Recovery guide 1"})
    );
    let reply = c.rpc_ok("CancelTask", json!(id)).await;
    assert_eq!(reply["status"]["state"], "TASK_STATE_CANCELED");
    assert_eq!(
        *c.gateway.cancellations.lock().unwrap(),
        [calls[3].operation]
    );
    c.gateway.resume.notify_one();
    t.await.unwrap().unwrap();
    assert_eq!(c.drain(id).await, "cancelled");
    assert_eq!(
        c.gateway.names(),
        ["research", "writer", "review", "writer"]
    );
    assert_eq!(c.last(id).await, "cancel");
    let transitions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_transitions WHERE run_id=$1")
            .bind(id)
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(transitions, 6);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r04_race_fence_lost_reply_and_interrupted_worker(owner: PgPool) {
    for interrupted in [false, true] {
        let c = Case::new(&owner, PR, &[]).await;
        let id = c.start(pr(123)).await;
        c.step().await;
        let competitor = c.restart().await;
        let t = c.spawn().await;
        assert!(!competitor.tick().await.unwrap());
        let confirmed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM irminsul.workflow_runs r
            JOIN irminsul.workflow_attempts a USING(run_id)
            JOIN irminsul.audit_events e ON e.workflow->>'attemptId'=a.attempt_id::text
            JOIN irminsul.outbox o ON o.event_id=e.event_id
            WHERE r.run_id=$1 AND r.fence=a.attempt_id AND a.gateway='mcp' AND r.cost=1
            AND a.outcome IS NULL AND e.event_type='workflow_intent')",
        )
        .bind(id)
        .fetch_one(&owner)
        .await
        .unwrap();
        assert!(confirmed);
        if interrupted {
            t.abort()
        }
        c.expire(id).await;
        assert!(competitor.tick().await.unwrap());
        c.gateway.resume.notify_one();
        if interrupted {
            assert!(t.await.unwrap_err().is_cancelled())
        } else {
            t.await.unwrap().unwrap();
        }
        assert_eq!(c.drain(id).await, "review_required");
        assert_eq!(c.last(id).await, "unresolved");
        assert_eq!(c.gateway.names(), ["read"]);
        let transitions: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM irminsul.workflow_transitions WHERE run_id=$1",
        )
        .bind(id)
        .fetch_one(&owner)
        .await
        .unwrap();
        assert_eq!(transitions, 2);
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r04_only_confirmed_no_effect_retries(owner: PgPool) {
    for finish in ["success", "retry_limit", "unresolved"] {
        let c = Case::new(&owner, PR, &[]).await;
        let id = c.start(pr(123)).await;
        c.step().await;
        if finish == "unresolved" {
            c.gateway.inject(Reply::Unknown);
            assert_eq!(c.drain(id).await, "review_required");
            assert_eq!(c.last(id).await, finish);
            assert_eq!(c.gateway.names(), ["read"]);
            continue;
        }
        c.gateway.inject(Reply::NotStarted);
        c.step().await;
        assert_eq!(c.state(id).await, "retry_wait");
        assert!(!c.restart().await.tick().await.unwrap());
        if finish == "retry_limit" {
            c.gateway.inject(Reply::NotStarted)
        }
        tokio::time::sleep(Duration::from_millis(510)).await;
        if finish == "retry_limit" {
            assert_eq!(c.drain(id).await, "failed");
            assert_eq!(c.last(id).await, finish);
            assert_eq!(c.gateway.names(), ["read", "read"]);
        } else {
            assert_eq!(c.drain(id).await, "succeeded");
            assert_eq!(c.gateway.names(), ["read", "read", "risk"]);
        }
        let calls = c.gateway.calls();
        let (a, b) = (&calls[0], &calls[1]);
        assert_ne!(a.attempt, b.attempt);
        assert_eq!(a.visit, b.visit);
        assert_eq!(a.operation, b.operation);
        assert_eq!(a.input, b.input);
        assert_eq!(a.context, b.context);
        assert_eq!(a.iteration, b.iteration);
        assert_eq!(a.call, b.call);
    }
}

async fn wait_for_lock(owner: &PgPool, kind: &str) {
    tokio::time::timeout(Duration::from_secs(10),async{
        loop{
            let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_stat_activity
                WHERE datname=current_database() AND usename='irminsul_workflow' AND wait_event=$1)")
                .bind(kind).fetch_one(owner).await.unwrap();
            if blocked{break}
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("concurrent request did not reach the lock");
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r04_lookup_waiting_on_transition_sees_the_new_checkpoint(owner: PgPool) {
    let c = Arc::new(Case::new(&owner, PR, &[]).await);
    let id = c.start(pr(123)).await;
    let mut barrier = owner.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(8330)")
        .execute(&mut *barrier)
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE FUNCTION pause_transition() RETURNS trigger LANGUAGE plpgsql AS
        $$BEGIN PERFORM pg_advisory_xact_lock(8330); RETURN NEW; END$$;
        CREATE TRIGGER pause BEFORE INSERT ON irminsul.workflow_checkpoints
        FOR EACH ROW EXECUTE FUNCTION pause_transition()",
    )
    .execute(&owner)
    .await
    .unwrap();
    let first = c.clone();
    let step = tokio::spawn(async move { first.step().await });
    wait_for_lock(&owner, "advisory").await;
    let reader = c.clone();
    let get = tokio::spawn(async move { reader.rpc_ok("GetTask", json!(id)).await });
    wait_for_lock(&owner, "transactionid").await;
    barrier.commit().await.unwrap();
    step.await.unwrap();
    assert_eq!(get.await.unwrap()["status"]["state"], "TASK_STATE_WORKING");
    assert_eq!(c.active(id).await, ("read".into(), 1));
    assert!(c.gateway.calls().is_empty());
}
