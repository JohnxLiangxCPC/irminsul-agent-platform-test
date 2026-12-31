use super::*;
const NESTED: &[u8] = include_bytes!("../../../../spec/fixtures/workflows/nested-guide.json");

async fn parent(c: &Case, limits: Value) -> Vec<u8> {
    let digest: String =
        sqlx::query_scalar("SELECT digest FROM irminsul.workflow_versions WHERE version_id=$1")
            .bind(c.version)
            .fetch_one(&c.owner)
            .await
            .unwrap();
    let field = json!({"draft":{"type":"text","maxBytes":4096}});
    json!({"apiVersion":"irminsul.celestia.dev/v1","kind":"Workflow","metadata":{"name":"parent"},
        "spec":{"limits":limits,"entry":"start","output":field,"nodes":{
            "start":{"kind":"input","fields":{"brief":{"type":"text","maxBytes":1024}},"next":"delegate"},
            "delegate":{"kind":"subWorkflow","version":c.version,"digest":digest,"input":{"brief":{"from":"start.brief"}},"fields":field,"next":"done"},
            "done":{"kind":"output","input":{"draft":{"from":"delegate.draft"}}}
        }}}).to_string().into_bytes()
}

async fn family(owner: &PgPool, limits: Value, scores: &[i32]) -> Case {
    let leaf = Case::new(owner, NESTED, &[]).await;
    let middle = Case::new(owner, &parent(&leaf, json!({})).await, &[]).await;
    Case::new(owner, &parent(&middle, limits).await, scores).await
}

async fn rows(c: &Case, id: Uuid) -> Vec<(i32, String, i32, i32, i64)> {
    sqlx::query_as("SELECT depth,state,attempts,tokens,cost FROM irminsul.workflow_runs WHERE run_id=$1 OR root_run=$1 ORDER BY depth")
        .bind(id).fetch_all(&c.owner).await.unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r08_child_restarts_and_returns_with_independent_loop_counters(owner: PgPool) {
    let c = family(&owner, json!({}), &[65, 95, 60, 70, 95, 97]).await;
    let id = c.start(guide()).await;
    for _ in 0..4 {
        c.step().await
    }
    assert_eq!(c.state(id).await, "waiting");
    let resumed = c.restart().await;
    for _ in 0..50 {
        if !resumed.tick().await.unwrap() {
            break;
        }
    }
    assert_eq!(c.state(id).await, "succeeded");
    let calls = c.gateway.calls();
    let writers: Vec<_> = calls.iter().filter(|r| r.node == "writer").collect();
    assert_eq!(
        writers.iter().map(|r| r.iteration).collect::<Vec<_>>(),
        [1, 2, 1, 2]
    );
    assert_eq!(writers[1].context["comments"], "private-feedback-65");
    assert!(writers[2].context.is_null());
    assert_eq!(writers[3].context["comments"], "private-feedback-70");
    assert_eq!(
        calls
            .iter()
            .find(|r| r.node == "research" && r.iteration == 2)
            .unwrap()
            .context["comments"],
        "private-feedback-60"
    );
    assert_eq!(calls.len(), 12);
    assert!(calls.iter().all(|r| r.run == calls[0].run && r.run != id));
    let totals = rows(&c, id).await;
    assert_eq!(
        totals,
        vec![
            (0, "succeeded".into(), 26, 246, 246),
            (1, "succeeded".into(), 23, 246, 246),
            (2, "succeeded".into(), 20, 246, 246)
        ]
    );
    let answer = c.rpc_ok("GetTask", json!(id)).await;
    let output: Value =
        serde_json::from_str(answer["artifacts"][0]["parts"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(output, json!({"draft":"Recovery guide 2"}));
    assert_eq!(c.start(guide()).await, id);
    assert_eq!(c.drain(id).await, "succeeded");
    assert_eq!(rows(&c, id).await, totals);
    let trace:(i64,i64,i64)=sqlx::query_as("SELECT count(*) FILTER (WHERE e.reason_code='return'),
        count(*) FILTER (WHERE e.workflow ? 'gatewayReceipt'),
        count(DISTINCT e.workflow->>'parentVisit') FROM irminsul.audit_events e JOIN irminsul.outbox o USING(event_id)
        WHERE e.event_type='workflow_transition' AND e.workflow->>'rootRun'=$1 AND e.workflow ? 'parentRun'").bind(id.to_string()).fetch_one(&owner).await.unwrap();
    assert_eq!(trace, (3, 12, 2));
    let resumed: Vec<(String, String, Uuid, Uuid)> = sqlx::query_as(
        "SELECT t.rule,s.node,s.operation_id,a.receipt FROM irminsul.workflow_transitions t
         JOIN irminsul.workflow_steps s ON s.run_id=t.run_id AND s.visit_id=t.next_visit
         JOIN irminsul.workflow_attempts a ON a.run_id=s.run_id AND a.visit_id=s.visit_id
         JOIN irminsul.audit_events e ON e.workflow->>'gatewayReceipt'=a.receipt::text
         JOIN irminsul.outbox o ON o.event_id=e.event_id
         WHERE t.run_id=$1 AND t.reason='return' AND e.event_type='workflow_transition'
         AND e.workflow->>'rootRun'=$2 AND e.operation_id=s.operation_id::text ORDER BY t.revision",
    )
    .bind(calls[0].run)
    .bind(id.to_string())
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(resumed.len(), 3);
    for ((rule, node, operation, receipt), expected) in
        resumed.iter().zip(["writer", "research", "writer"])
    {
        assert_eq!(node, expected);
        assert_eq!(
            rule,
            if expected == "writer" {
                "revise"
            } else {
                "revisit"
            }
        );
        assert!(
            calls
                .iter()
                .any(|r| r.node == *node && r.operation == *operation && r.attempt == *receipt)
        );
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r08_nested_cancellation_fences_leaf_and_preserves_unknown_charge(owner: PgPool) {
    let c = family(&owner, json!({}), &[]).await;
    let id = c.start(guide()).await;
    for _ in 0..5 {
        c.step().await
    }
    let task = c.spawn().await;
    let request = c.gateway.calls()[0].clone();
    assert_ne!(id, request.run);
    assert!(!c.restart().await.tick().await.unwrap());
    let result = c.rpc_ok("CancelTask", json!(id)).await;
    assert_eq!(result["status"]["state"], "TASK_STATE_CANCELED");
    c.gateway.resume.notify_one();
    assert!(task.await.unwrap().unwrap());
    assert_eq!(
        *c.gateway.cancellations.lock().unwrap(),
        [request.operation]
    );
    assert_eq!(c.drain(id).await, "cancelled");
    let states = rows(&c, id).await;
    assert_eq!(states.len(), 3);
    assert!(
        states
            .iter()
            .all(|(_, state, _, tokens, cost)| state == "cancelled"
                && *tokens == request.token_limit
                && *cost == request.cost_limit)
    );
    assert_eq!(states[0].2, 6);
    assert_eq!(c.gateway.calls().len(), 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r08_remaining_parent_limits_block_leaf_and_survive_restart(owner: PgPool) {
    for (limit, reason) in [
        (json!({"maxAttempts":5}), "attempt_limit"),
        (json!({"maxTokens":512}), "token_limit"),
        (json!({"maxCostUnits":2}), "cost_limit"),
    ] {
        let c = family(&owner, limit, &[]).await;
        let id = c.start(guide()).await;
        assert_eq!(c.drain(id).await, "review_required");
        let totals = rows(&c, id).await;
        assert_eq!(totals.len(), 3);
        assert_eq!(totals[0], (0, "review_required".into(), 5, 0, 0));
        let leaf: Uuid = sqlx::query_scalar(
            "SELECT run_id FROM irminsul.workflow_runs WHERE root_run=$1 AND depth=2",
        )
        .bind(id)
        .fetch_one(&owner)
        .await
        .unwrap();
        assert_eq!(c.last(leaf).await, reason);
        assert!(c.gateway.calls().is_empty());
        assert!(!c.restart().await.tick().await.unwrap());
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r08_lost_parent_checkpoint_does_not_repeat_child_or_charge(owner: PgPool) {
    let leaf = Case::new(&owner, NESTED, &[]).await;
    let c = Case::new(
        &owner,
        &parent(&leaf, json!({"maxSeconds":60})).await,
        &[95, 95],
    )
    .await;
    let id = c.start(guide()).await;
    for _ in 0..10 {
        c.step().await
    }
    let before = rows(&c, id).await;
    assert_eq!(
        before,
        vec![
            (0, "waiting".into(), 2, 0, 0),
            (1, "succeeded".into(), 8, 82, 82)
        ]
    );
    let deadlines: bool = sqlx::query_scalar(
        "SELECT c.deadline=p.deadline FROM irminsul.workflow_runs c
        JOIN irminsul.workflow_runs p ON p.run_id=c.parent_run WHERE p.run_id=$1",
    )
    .bind(id)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(deadlines);
    sqlx::raw_sql(
        "CREATE FUNCTION fail_join() RETURNS trigger LANGUAGE plpgsql AS
        $$BEGIN RAISE EXCEPTION 'unavailable'; END$$;
        CREATE TRIGGER unavailable BEFORE INSERT ON irminsul.workflow_transitions
        FOR EACH ROW WHEN (NEW.reason='child_completed') EXECUTE FUNCTION fail_join()",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(c.worker.tick().await.is_err());
    assert_eq!(rows(&c, id).await, before);
    sqlx::query("DROP TRIGGER unavailable ON irminsul.workflow_transitions")
        .execute(&owner)
        .await
        .unwrap();
    assert!(c.restart().await.tick().await.unwrap());
    assert_eq!(c.drain(id).await, "succeeded");
    assert_eq!(rows(&c, id).await[0], (0, "succeeded".into(), 11, 82, 82));
    assert_eq!(c.gateway.calls().len(), 4);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r08_inner_and_outer_limits_and_invalid_tree_do_not_advance(owner: PgPool) {
    for (scores, limit) in [
        (&[60, 70, 80][..], "route"),
        (&[95, 80, 95, 80][..], "release"),
    ] {
        let c = family(&owner, json!({}), scores).await;
        let id = c.start(guide()).await;
        assert_eq!(c.drain(id).await, "review_required");
        let leaf = c.gateway.calls()[0].run;
        assert_eq!(c.last(leaf).await, "iteration_limit");
        assert_eq!(c.active(leaf).await.0, limit);
        let source = parent(&c, json!({})).await;
        assert!(
            c.worker
                .register(Uuid::from_u128(77), &source)
                .await
                .is_err()
        );
        assert_eq!(rows(&c, id).await.len(), 3);
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r08_lease_loss_and_withdrawal_cannot_release_child_output(owner: PgPool) {
    for revoke in [false, true] {
        let c = family(&owner, json!({}), &[]).await;
        let id = c.start(guide()).await;
        for _ in 0..5 {
            c.step().await
        }
        let task = c.spawn().await;
        let call = c.gateway.calls()[0].clone();
        if revoke {
            c.gateway.drift.store(true, SeqCst);
        } else {
            c.expire(call.run).await;
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        );
        assert_eq!(
            c.drain(id).await,
            if revoke { "failed" } else { "review_required" }
        );
        assert_eq!(*c.gateway.cancellations.lock().unwrap(), [call.operation]);
        assert_eq!(rows(&c, id).await[0].3, call.token_limit);
        assert_eq!(c.gateway.calls().len(), 1);
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r08_reusing_a_version_spends_only_the_remaining_allowance(owner: PgPool) {
    let leaf = Case::new(&owner, NESTED, &[]).await;
    // Each invocation consumes eight attempts on the short path. The second
    // gets only one when the parent has already spent eleven of twelve.
    for (limit, state, total) in [(12, "review_required", 12), (20, "succeeded", 20)] {
        let source = change(&parent(&leaf, json!({"maxAttempts":limit})).await, |g| {
            let n = &mut g["nodes"];
            n["again"] = n["delegate"].clone();
            n["delegate"]["next"] = json!("again");
            n["done"]["input"]["draft"]["from"] = json!("again.draft");
        });
        let c = Case::new(&owner, &source, &[95, 95, 95, 95]).await;
        let id = c.start(guide()).await;
        assert_eq!(c.drain(id).await, state);
        let calls = c.gateway.calls();
        assert_eq!(calls.len(), if limit == 12 { 4 } else { 8 });
        assert!(calls.iter().all(|r| r.version == leaf.version));
        let visits: (i64, i64, i32) = sqlx::query_as(
            "SELECT count(DISTINCT run_id),count(DISTINCT parent_visit),min(attempt_cap)
            FROM irminsul.workflow_runs WHERE parent_run=$1",
        )
        .bind(id)
        .fetch_one(&owner)
        .await
        .unwrap();
        assert_eq!(visits, (2, 2, limit - 11));
        assert_eq!(rows(&c, id).await[0].2, total);
    }
}
