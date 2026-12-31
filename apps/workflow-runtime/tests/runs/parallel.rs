use super::*;

const SOURCE: &[u8] = include_bytes!("../../../../spec/fixtures/workflows/parallel-pr.json");

async fn paused(
    c: &Case,
    names: &[&str],
) -> (Uuid, tokio::task::JoinHandle<Result<bool, storage::Error>>) {
    c.gateway
        .paused_branches
        .lock()
        .unwrap()
        .extend(names.iter().map(|s| s.to_string()));
    let id = c.start(json!({"number":123})).await;
    c.step().await;
    let worker = c.worker.clone();
    let task = tokio::spawn(async move { worker.tick().await });
    tokio::time::timeout(Duration::from_secs(5),async {
        loop {
            let completed:i64=sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_branches WHERE run_id=$1 AND outcome='completed' AND receipt=attempt_id").bind(id).fetch_one(&c.owner).await.unwrap();
            if c.gateway.calls().len()==2 && completed as usize==2-names.len() { break }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("both branches must start and free siblings can settle");
    assert_eq!(c.active(id).await, ("gather".into(), 1));
    assert!(!c.restart().await.tick().await.unwrap());
    (id, task)
}

async fn usage(c: &Case, id: Uuid) -> (i32, i32, i64) {
    sqlx::query_as("SELECT attempts,tokens,cost FROM irminsul.workflow_runs WHERE run_id=$1")
        .bind(id)
        .fetch_one(&c.owner)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn opposite_completion_orders_have_the_same_single_join(owner: PgPool) {
    for last in ["research", "read"] {
        let c = Case::new(&owner, SOURCE, &[]).await;
        let (id, task) = paused(&c, &[last]).await;
        let calls = c.gateway.calls();
        assert_eq!(calls[0].visit, calls[1].visit);
        assert_ne!(calls[0].operation, calls[1].operation);
        assert_ne!(calls[0].attempt, calls[1].attempt);
        assert!(
            calls
                .iter()
                .all(|r| r.input == json!({"number":123}) && r.context.is_null())
        );
        let mut tx = c.pool.begin().await.unwrap();
        sqlx::raw_sql("SET LOCAL irminsul.tenant='other'; SET LOCAL irminsul.project='review'; SET LOCAL irminsul.actor='workflow-runtime'").execute(&mut *tx).await.unwrap();
        let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_branches")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(visible, 0);
        tx.rollback().await.unwrap();
        c.gateway.resume.notify_one();
        assert!(task.await.unwrap().unwrap());
        assert_eq!(c.drain(id).await, "succeeded");
        assert_eq!(c.gateway.names(), ["gather", "gather", "risk"]);
        assert_eq!(
            c.gateway.calls()[2].input,
            json!({"diff":"retry change","checks":"Check the previous deployment."})
        );
        let reply = c.rpc_ok("GetTask", json!(id)).await;
        let output: Value =
            serde_json::from_str(reply["artifacts"][0]["parts"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            output,
            json!({"report":"Synthetic PR report","notes":"Check the previous deployment."})
        );
        assert_eq!(usage(&c, id).await, (6, 64, 65));
        let rows:Vec<Value>=sqlx::query_scalar("SELECT e.workflow FROM irminsul.workflow_branches b
            JOIN irminsul.audit_events e ON e.workflow->>'attemptId'=b.attempt_id::text
            JOIN irminsul.outbox o ON o.event_id=e.event_id
            WHERE b.run_id=$1 AND b.outcome='completed' AND b.receipt=b.attempt_id AND e.event_type='workflow_branch'")
            .bind(id).fetch_all(&owner).await.unwrap();
        assert_eq!(rows.len(), 4);
        assert!(!json!(rows).to_string().contains("retry change"));
        let joins:i64=sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_transitions WHERE run_id=$1 AND reason='joined' AND strategy='all'").bind(id).fetch_one(&owner).await.unwrap();
        assert_eq!(joins, 1);
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn cancel_all_pending_operations_and_ignore_late_results(owner: PgPool) {
    let c = Case::new(&owner, SOURCE, &[]).await;
    let (id, task) = paused(&c, &["read", "research"]).await;
    let reserved = usage(&c, id).await;
    assert!(reserved.0 == 4 && reserved.1 > 32 && reserved.2 == i64::from(reserved.1) + 1);
    let reply = c.rpc_ok("CancelTask", json!(id)).await;
    assert_eq!(reply["status"]["state"], "TASK_STATE_CANCELED");
    c.gateway.resume.notify_waiters();
    assert!(task.await.unwrap().unwrap());
    assert_eq!(c.drain(id).await, "cancelled");
    assert_eq!(usage(&c, id).await, reserved);
    let cancelled = c.gateway.cancellations.lock().unwrap().clone();
    assert_eq!(cancelled.len(), 2);
    assert!(
        c.gateway
            .calls()
            .iter()
            .all(|r| cancelled.contains(&r.operation))
    );
    let stopped:i64=sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_branches WHERE run_id=$1 AND outcome='stopped' AND receipt IS NULL").bind(id).fetch_one(&owner).await.unwrap();
    assert_eq!(stopped, 2);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn settled_sibling_survives_crash_and_drift_without_replay(owner: PgPool) {
    for crash in [true, false] {
        let c = Case::new(&owner, SOURCE, &[]).await;
        let (id, task) = paused(&c, &["read"]).await;
        if crash {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            c.expire(id).await;
            assert!(c.restart().await.tick().await.unwrap());
            assert_eq!(c.last(id).await, "unresolved");
        } else {
            c.gateway.drift.store(true, SeqCst);
            c.gateway.resume.notify_one();
            assert!(task.await.unwrap().unwrap());
            assert_eq!(c.last(id).await, "authorization");
        }
        assert_eq!(usage(&c, id).await, (4, 32, 33));
        assert_eq!(c.gateway.calls().len(), 2);
        let read = c
            .gateway
            .calls()
            .into_iter()
            .find(|r| r.branch.as_deref() == Some("read"))
            .unwrap();
        assert_eq!(*c.gateway.cancellations.lock().unwrap(), [read.operation]);
        assert!(!c.worker.tick().await.unwrap());
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn whole_group_limits_and_atomic_intents_before_dispatch(owner: PgPool) {
    for (limits, reason) in [
        (json!({"maxAttempts":3}), "attempt_limit"),
        (json!({"maxCostUnits":1}), "cost_limit"),
        (json!({"maxTokens":512}), "token_limit"),
    ] {
        let source = change(SOURCE, |g| {
            g["limits"] = limits;
            let n = &mut g["nodes"]["gather"];
            n["branches"]["other"] = n["branches"]["research"].clone();
            n["merge"]["fields"]["other"] = json!("other.notes");
        });
        let c = Case::new(&owner, &source, &[]).await;
        let id = c.start(json!({"number":123})).await;
        assert_eq!(c.drain(id).await, "review_required");
        assert_eq!(c.last(id).await, reason);
        assert!(c.gateway.calls().is_empty());
        assert_eq!(usage(&c, id).await, (1, 0, 0));
    }
    let c = Case::new(&owner, SOURCE, &[]).await;
    let id = c.start(json!({"number":123})).await;
    c.step().await;
    sqlx::raw_sql("CREATE FUNCTION fail_branch() RETURNS trigger LANGUAGE plpgsql AS
        $$BEGIN RAISE EXCEPTION 'unavailable'; END$$;
        CREATE TRIGGER unavailable BEFORE INSERT ON irminsul.audit_events
        FOR EACH ROW WHEN (NEW.event_type='workflow_branch' AND NEW.workflow->>'branch'='research') EXECUTE FUNCTION fail_branch()").execute(&owner).await.unwrap();
    assert!(c.worker.tick().await.is_err());
    assert_eq!(usage(&c, id).await, (1, 0, 0));
    assert!(c.gateway.calls().is_empty());
    sqlx::query("DROP TRIGGER unavailable ON irminsul.audit_events")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(c.drain(id).await, "succeeded");
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn any_failure_stops_the_group_without_a_partial_join(owner: PgPool) {
    for (fault, reason) in [
        (Reply::Denied, "gateway_denied"),
        (Reply::Unknown, "unresolved"),
        (
            Reply::Result {
                bytes: vec![],
                receipt: Uuid::nil(),
                tokens: 0,
                cost: 0,
            },
            "unresolved",
        ),
    ] {
        let c = Case::new(&owner, SOURCE, &[]).await;
        let (id, task) = paused(&c, &["research", "read"]).await;
        c.gateway.inject(fault);
        c.gateway.resume.notify_one();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        );
        assert_eq!(c.last(id).await, reason);
        assert_eq!(c.gateway.calls().len(), 2);
        assert_eq!(
            c.gateway.cancellations.lock().unwrap().len(),
            if reason == "unresolved" { 2 } else { 1 }
        );
        assert!(!c.worker.tick().await.unwrap());
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn four_way_bound_and_shared_deadline(owner: PgPool) {
    let source = change(SOURCE, |g| {
        g["limits"] = json!({"maxAttempts":8});
        let n = &mut g["nodes"]["gather"];
        for id in ["second", "third"] {
            n["branches"][id] = n["branches"]["read"].clone();
            n["branches"][id]["input"]["number"] = json!({"value":124});
            n["merge"]["fields"][id] = json!(format!("{id}.text"));
        }
    });
    let c = Case::new(&owner, &source, &[]).await;
    let id = c.start(json!({"number":123})).await;
    assert_eq!(c.drain(id).await, "succeeded");
    assert_eq!(usage(&c, id).await, (8, 64, 67));
    let calls = c.gateway.calls();
    assert_eq!(calls.len(), 5);
    assert_eq!(
        calls
            .iter()
            .filter(|r| r.input == json!({"number":124}))
            .count(),
        2
    );
    assert_eq!(
        calls[4].input,
        json!({"diff":"retry change","checks":"Check the previous deployment."})
    );

    let c = Case::new(&owner, SOURCE, &[]).await;
    let (id, task) = paused(&c, &["research", "read"]).await;
    let reserved = usage(&c, id).await;
    sqlx::query(
        "UPDATE irminsul.workflow_runs SET deadline=now()-interval '1 second' WHERE run_id=$1",
    )
    .bind(id)
    .execute(&owner)
    .await
    .unwrap();
    // Both calls remain paused. The lease check must cancel them without replies.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    );
    assert_eq!(c.state(id).await, "timed_out");
    assert_eq!(usage(&c, id).await, reserved);
    assert_eq!(c.gateway.cancellations.lock().unwrap().len(), 2);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn usage_cannot_borrow_another_branch_reservation(owner: PgPool) {
    let c = Case::new(&owner, SOURCE, &[]).await;
    let (id, task) = paused(&c, &["read"]).await;
    let read = c
        .gateway
        .calls()
        .into_iter()
        .find(|r| r.branch.as_deref() == Some("read"))
        .unwrap();
    c.gateway.inject(Reply::Result {
        receipt: read.attempt,
        tokens: 1,
        cost: 1,
        bytes: br#"{"text":"extra"}"#.to_vec(),
    });
    c.gateway.resume.notify_one();
    assert!(task.await.unwrap().unwrap());
    assert_eq!(c.last(id).await, "usage_invalid");
    assert_eq!(c.state(id).await, "review_required");
    assert_eq!(usage(&c, id).await, (4, 32, 33));
    assert_eq!(*c.gateway.cancellations.lock().unwrap(), [read.operation]);
}
