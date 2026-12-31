use super::*;
const DOC: &str = include_str!("../../../../spec/fixtures/workflows/pr-specialist.json");

fn input(n: i32) -> Value {
    json!({"number":n,"repository":"demo/review"})
}
async fn count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_specialist_receipts")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn specialist_signed_high_branch_and_direct_low_report(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let id = h.freeze("pr-specialist", DOC).await;
    let path = h.start(id, input(124), "default", 11).await;
    let low = h.drain(&path).await;
    assert_eq!(low["activity"]["result"]["status"], "reviewed", "{low}");
    assert_eq!(count(&owner).await, 0);
    let path = h.start(id, input(123), "default", 12).await;
    let view = h.drain(&path).await;
    assert_eq!(view["phase"], "succeeded", "{view}");
    let a = &view["activity"];
    assert_eq!(a["result"]["status"], "specialist reviewed");
    assert!(a["result"]["report"].as_str().unwrap().contains("PR 123"));
    let visits = a["visits"].as_array().unwrap();
    assert_eq!(
        visits
            .iter()
            .filter_map(|v| v["gateway"].as_str())
            .collect::<Vec<_>>(),
        ["mcp", "llm", "agent"]
    );
    let v = visits.iter().find(|v| v["gateway"] == "agent").unwrap();
    assert_eq!(
        v["childVersion"],
        json!(workflow::fixture::SPECIALIST_VERSION)
    );
    for name in ["childTask", "receipt"] {
        assert!(v[name].is_string());
        assert_ne!(v[name], view["task_id"]);
        assert_ne!(v[name], view["run_id"]);
    }
    assert_ne!(v["childTask"], v["receipt"]);
    let stats:(i32,i64,i32,i64)=sqlx::query_as("SELECT a.reserved_tokens,a.reserved_cost,a.tokens,a.cost
        FROM irminsul.workflow_attempts a JOIN irminsul.workflow_specialist_receipts c USING(child_task)
        WHERE c.runtime_task=a.receipt").fetch_one(&owner).await.unwrap();
    assert_eq!(stats, (4096, 4096, 48, 48));
    let proof: Value = sqlx::query_scalar(
        "SELECT to_jsonb(a) FROM irminsul.audit_events a JOIN irminsul.outbox o
        USING(tenant_id,project_id,event_id) WHERE a.event_type='workflow_specialist'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(proof["workflow"]["childTask"], v["childTask"]);
    assert_eq!(proof["workflow"]["childRuntimeTask"], v["receipt"]);
    assert_eq!(proof["workflow"]["attemptId"], v["attemptId"]);
    assert_eq!(proof["task_id"], view["task_id"]);
    assert_eq!(proof["run_id"], view["run_id"]);
    assert_eq!(proof["delegated_subject"], "author");
    for forbidden in [
        "Synthetic PR report",
        "retry change",
        "Check retry safety",
        "demo/review",
    ] {
        assert!(!proof.to_string().contains(forbidden));
    }
    assert_eq!(h.start(id, input(123), "default", 12).await, path);
    assert_eq!(count(&owner).await, 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn specialist_denied_malformed_and_lost_answers_stop(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let id = h.freeze("pr-specialist", DOC).await;
    for (key, scenario, phase, reason, receipts) in [
        (20, "specialist-denied", "failed", "gateway_denied", 0),
        (
            21,
            "specialist-invalid",
            "review_required",
            "invalid_result",
            1,
        ),
        (22, "specialist-unknown", "review_required", "unresolved", 2),
    ] {
        let path = h.start(id, input(123), scenario, key).await;
        let view = h.drain(&path).await;
        assert_eq!(view["phase"], phase, "{view}");
        assert!(view["activity"]["result"].is_null());
        assert_eq!(
            view["activity"]["visits"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["reason"],
            reason
        );
        assert!(!h.worker.tick().await.unwrap());
        assert_eq!(count(&owner).await, receipts);
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn specialist_budget_and_live_grant(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let mut doc: Value = serde_json::from_str(DOC).unwrap();
    doc["spec"]["limits"] = json!({"maxCostUnits":4096});
    let id = h.freeze("pr-specialist", &doc.to_string()).await;
    let path = h.start(id, input(123), "default", 30).await;
    let view = h.drain(&path).await;
    assert_eq!(view["phase"], "review_required");
    assert_eq!(
        view["activity"]["visits"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["reason"],
        "cost_limit"
    );
    assert_eq!(count(&owner).await, 0);
    sqlx::query("DELETE FROM irminsul.project_roles WHERE role='workflow_delegate'")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(
        request(h.router("author"), "GET", &path, Value::Null, 0, 0)
            .await
            .0,
        403
    );
    assert_eq!(h.call("POST", "/check", doc, 0, 0).await["valid"], false);
    assert_eq!(
        request(
            h.router("author"),
            "POST",
            &format!("/candidates/{id}/tests"),
            json!({"input":input(123),"scenario":"default"}),
            31,
            0
        )
        .await
        .0,
        422
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn specialist_cancel_or_revoke_before_dispatch(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let id = h.freeze("pr-specialist", DOC).await;
    for key in [40, 41] {
        let path = h.start(id, input(123), "default", key).await;
        for _ in 0..4 {
            h.pump().await;
        }
        let node:String=sqlx::query_scalar("SELECT node FROM irminsul.workflow_runs JOIN irminsul.workflow_steps USING(run_id,visit_id) WHERE state='ready'").fetch_one(&owner).await.unwrap();
        assert_eq!(node, "specialist");
        if key == 40 {
            h.call("DELETE", &path, Value::Null, 0, 0).await;
            assert_eq!(h.drain(&path).await["phase"], "cancelled");
        } else {
            sqlx::query("DELETE FROM irminsul.project_roles WHERE role='workflow_delegate'")
                .execute(&owner)
                .await
                .unwrap();
            assert!(h.worker.tick().await.unwrap());
            let failed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM irminsul.workflow_runs WHERE state='failed'",
            )
            .fetch_one(&owner)
            .await
            .unwrap();
            assert_eq!(failed, 1);
        }
        assert_eq!(count(&owner).await, 0);
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn specialist_durable_receipt_survives_interrupted_parent_checkpoint(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let id = h.freeze("pr-specialist", DOC).await;
    let path = h.start(id, input(123), "default", 51).await;
    for _ in 0..4 {
        h.pump().await;
    }
    sqlx::raw_sql("CREATE FUNCTION unavailable() RETURNS trigger LANGUAGE plpgsql AS
        $$ BEGIN RAISE EXCEPTION 'checkpoint unavailable'; END $$;
        CREATE TRIGGER fail_commit BEFORE INSERT ON irminsul.workflow_checkpoints FOR EACH ROW EXECUTE FUNCTION unavailable()")
        .execute(&owner).await.unwrap();
    assert!(h.worker.tick().await.is_err());
    assert_eq!(count(&owner).await, 1);
    sqlx::raw_sql(
        "DROP TRIGGER fail_commit ON irminsul.workflow_checkpoints;
        UPDATE irminsul.workflow_runs SET due=now()-interval '1 second' WHERE state='running'",
    )
    .execute(&owner)
    .await
    .unwrap();
    let fresh = Runtime::new(
        h.worker_pool.clone(),
        Arc::new(Sandbox::new(h.worker_pool.clone())),
    )
    .await
    .unwrap();
    assert!(fresh.tick().await.unwrap());
    assert!(!fresh.tick().await.unwrap());
    let view = h.drain(&path).await;
    assert_eq!(view["phase"], "review_required");
    assert!(view["activity"]["result"].is_null());
    assert_eq!(count(&owner).await, 1);
    let stats:(i64,i64)=sqlx::query_as("SELECT count(*),sum(reserved_tokens) FROM irminsul.workflow_attempts WHERE gateway='agent' AND outcome='unresolved' AND tokens IS NULL")
        .fetch_one(&owner).await.unwrap();
    assert_eq!(stats, (1, 4096));
}
