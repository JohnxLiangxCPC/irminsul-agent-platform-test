use super::*;
const DOC: &str = include_str!("../../../../spec/fixtures/workflows/approval-guide.json");

async fn pending(h: &Harness, task: &str) -> Value {
    for _ in 0..100 {
        h.pump().await;
        let view = h.call("GET", task, Value::Null, 0, 0).await;
        assert!(
            matches!(view["phase"].as_str(), Some("queued" | "working")),
            "{view}"
        );
        assert!(view["activity"]["result"].is_null());
        if let Some(a) = view.get("approval") {
            return a.clone();
        }
        tokio::time::sleep(Duration::from_millis(22)).await;
    }
    panic!("no pending approval")
}

fn decision(a: &Value, action: &str) -> Value {
    let mut body = a.clone();
    let fields = body.as_object_mut().unwrap();
    fields.remove("draft");
    fields.remove("expires_at");
    body["decision"] = json!(action);
    if action == "return" {
        body["feedback"] = json!("Private rollback feedback")
    }
    body
}
async fn reply(h: &Harness, path: &str, d: Value, key: u128) -> u16 {
    request(
        h.router("author"),
        "POST",
        &format!("{path}/decision"),
        d,
        key,
        0,
    )
    .await
    .0
}
async fn effects(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT draft FROM irminsul.workflow_sandbox_guides")
        .fetch_all(db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r07_return_replay_concurrent_approval_and_restart(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let v = h.freeze("approval-guide", DOC).await;
    let t = h.start(v, json!({"brief":"Guide"}), "pass", 4).await;
    h.pump().await;
    assert!(h.worker.tick().await.unwrap());
    assert!(!h.worker.tick().await.unwrap());
    let first = pending(&h, &t).await;
    assert_eq!(first["draft"], "Recovery guide 1");
    assert!(effects(&owner).await.is_empty());
    let mut bad = decision(&first, "return");
    bad["feedback"] = json!(" ");
    assert_eq!(reply(&h, &t, bad, 6).await, 409);
    assert_eq!(reply(&h, &t, decision(&first, "return"), 7).await, 200);
    let next = pending(&h, &t).await;
    assert_eq!(next["draft"], "Recovery guide 2");
    assert_ne!(first["action_digest"], next["action_digest"]);
    assert_ne!(first["visit_id"], next["visit_id"]);
    assert_eq!(first["run_id"], next["run_id"]);
    for key in [
        "version_id",
        "visit_id",
        "run_id",
        "revision",
        "action_digest",
    ] {
        let mut altered = decision(&next, "approve");
        altered[key] = match key {
            "revision" | "action_digest" => first[key].clone(),
            _ => json!(Uuid::from_u128(111)),
        };
        assert_eq!(reply(&h, &t, altered, 8).await, 409);
    }
    assert_eq!(reply(&h, &t, decision(&first, "approve"), 8).await, 409);
    assert_eq!(reply(&h, &t, decision(&first, "return"), 9).await, 409);
    let (a, b) = tokio::join!(
        reply(&h, &t, decision(&next, "approve"), 10),
        reply(&h, &t, decision(&next, "approve"), 11)
    );
    assert!(matches!((a, b), (200, 409) | (409, 200)), "{a} {b}");
    let restarted = Runtime::new(
        h.worker_pool.clone(),
        Arc::new(Sandbox::new(h.worker_pool.clone())),
    )
    .await
    .unwrap();
    assert!(restarted.tick().await.unwrap());
    assert!(effects(&owner).await.is_empty());
    let (left, right) = tokio::join!(restarted.tick(), h.worker.tick());
    assert!(left.unwrap() | right.unwrap());
    let result = h.drain(&t).await;
    assert_eq!(result["phase"], "succeeded", "{result}");
    assert_eq!(result["activity"]["result"], json!({"status":"recorded"}));
    assert_eq!(effects(&owner).await, ["Recovery guide 2"]);
    let writes:i64=sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_attempts a JOIN irminsul.workflow_steps s
        USING(tenant_id,project_id,run_id,visit_id) WHERE a.gateway='mcp' AND s.operation_id=s.run_id AND a.receipt IS NOT NULL")
        .fetch_one(&owner).await.unwrap();
    assert_eq!(writes, 1);
    let feedback:String=sqlx::query_scalar("SELECT cursor->'working'->>'feedback' FROM irminsul.workflow_checkpoints WHERE cursor->'working' ? 'feedback'").fetch_one(&owner).await.unwrap();
    assert_eq!(feedback, "Private rollback feedback");
    let evidence: String =
        sqlx::query_scalar("SELECT jsonb_agg(a)::text FROM irminsul.audit_events a")
            .fetch_one(&owner)
            .await
            .unwrap();
    for content in ["Private rollback feedback", "Recovery guide"] {
        assert!(!evidence.contains(content) && !result.to_string().contains(content));
    }
}

async fn quick(h: &Harness, version: Uuid, key: u128, scene: &str) -> (String, Value) {
    let t = h.start(version, json!({"brief":"test"}), scene, key).await;
    let a = pending(h, &t).await;
    (t, a)
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r07_reject_expire_or_cancel_never_records(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let v = h.freeze("approval-guide", DOC).await;
    let (t, a) = quick(&h, v, 10, "pass").await;
    let endpoint = format!("{t}/decision");
    let d = decision(&a, "approve");
    assert_eq!(
        request(h.router("alice"), "POST", &endpoint, d.clone(), 11, 0)
            .await
            .0,
        403
    );
    sqlx::query(
        "INSERT INTO irminsul.project_roles VALUES('demo','review','alice','workflow_approver')",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(
        request(h.router("alice"), "POST", &endpoint, d.clone(), 11, 0)
            .await
            .0,
        409
    );
    assert_eq!(
        request(h.router("alice"), "GET", &t, Value::Null, 11, 0)
            .await
            .0,
        404
    );
    assert_eq!(reply(&h, &t, decision(&a, "reject"), 12).await, 200);
    assert_eq!(h.drain(&t).await["phase"], "rejected");
    assert_eq!(reply(&h, &t, d, 13).await, 409);
    let (t, a) = quick(&h, v, 20, "pass").await;
    sqlx::raw_sql(
        "UPDATE irminsul.workflow_approvals SET expires_at=clock_timestamp() WHERE NOT closed;
        UPDATE irminsul.workflow_runs SET due=clock_timestamp() WHERE state='waiting'",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(reply(&h, &t, decision(&a, "approve"), 21).await, 409);
    let expired = h.drain(&t).await;
    assert_eq!(expired["phase"], "timed_out");
    assert!(expired.to_string().contains("approval_expired"));
    let (t, a) = quick(&h, v, 30, "pass").await;
    assert_eq!(reply(&h, &t, decision(&a, "approve"), 31).await, 200);
    h.call("DELETE", &t, Value::Null, 32, 0).await;
    assert_eq!(h.drain(&t).await["phase"], "cancelled");
    assert_eq!(reply(&h, &t, decision(&a, "approve"), 33).await, 409);
    assert!(effects(&owner).await.is_empty());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r07_check_permissions_again_after_response_and_before_dispatch(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let v = h.freeze("approval-guide", DOC).await;
    for (index, mode) in ["resume", "dispatch", "expired"].iter().enumerate() {
        let (t, a) = quick(&h, v, 40 + index as u128, "pass").await;
        assert_eq!(
            reply(&h, &t, decision(&a, "approve"), 50 + index as u128).await,
            200
        );
        if *mode != "resume" {
            assert!(h.worker.tick().await.unwrap())
        }
        if *mode == "expired" {
            sqlx::query("UPDATE irminsul.workflow_approvals SET expires_at=clock_timestamp()")
                .execute(&owner)
                .await
                .unwrap();
        } else {
            sqlx::query("DELETE FROM irminsul.project_roles WHERE role='workflow_approver'")
                .execute(&owner)
                .await
                .unwrap();
        }
        let result = h.drain(&t).await;
        assert_eq!(result["phase"], "failed");
        assert!(result.to_string().contains("authorization"));
        sqlx::query("INSERT INTO irminsul.project_roles VALUES ('demo','review','author','workflow_approver') ON CONFLICT DO NOTHING").execute(&owner).await.unwrap();
    }
    assert!(effects(&owner).await.is_empty());
    let calls: i64 =
        sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_attempts WHERE gateway='mcp'")
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(calls, 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r07_gateway_policy_and_lost_reply_are_never_retried(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let v = h.freeze("approval-guide", DOC).await;
    let (t, a) = quick(&h, v, 61, "write-denied").await;
    assert_eq!(reply(&h, &t, decision(&a, "approve"), 62).await, 200);
    let denied = h.drain(&t).await;
    assert_eq!(denied["phase"], "failed");
    assert!(denied.to_string().contains("gateway_denied"));
    assert!(effects(&owner).await.is_empty());
    let (t, a) = quick(&h, v, 63, "write-unknown").await;
    assert_eq!(reply(&h, &t, decision(&a, "approve"), 64).await, 200);
    let unknown = h.drain(&t).await;
    assert_eq!(unknown["phase"], "review_required", "{unknown}");
    let last = unknown["activity"]["visits"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(last["reason"], "unresolved");
    assert_eq!(last["operation"], a["run_id"]);
    assert!(last["receipt"].is_null() && unknown["activity"]["result"].is_null());
    assert_eq!(reply(&h, &t, decision(&a, "approve"), 65).await, 409);
    let reboot = Runtime::new(
        h.worker_pool.clone(),
        Arc::new(Sandbox::new(h.worker_pool.clone())),
    )
    .await
    .unwrap();
    assert!(!reboot.tick().await.unwrap());
    assert_eq!(effects(&owner).await, ["Recovery guide 3"]);
    let attempts:i64=sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_attempts WHERE gateway='mcp' AND outcome='unresolved'").fetch_one(&owner).await.unwrap();
    assert_eq!(attempts, 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k08_revoke_while_waiting_fences_the_skill_before_any_return(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let pin = skills::release(&h, "1.2.0", false, 0).await;
    let mut doc: Value = serde_json::from_str(DOC).unwrap();
    let writer = &mut doc["spec"]["nodes"]["writer"];
    writer["kind"] = json!("skill");
    writer.as_object_mut().unwrap().remove("instructions");
    writer["binding"] = json!({"name":"code-review","version":"1.2.0"});
    let v = h.freeze("approval-guide", &doc.to_string()).await;
    let (t, a) = quick(&h, v, 71, "pass").await;
    assert_eq!(reply(&h, &t, decision(&a, "return"), 72).await, 200);
    skills::revoke(&h, &pin).await;
    assert!(h.worker.tick().await.unwrap());
    assert!(!h.worker.tick().await.unwrap());
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM irminsul.audit_events
        WHERE event_type='skill_load_denied' AND reason_code='skill_revoked'
        AND skill_version='1.2.0' AND workflow->>'visit'=$1 AND workflow->>'version'=$2)",
    )
    .bind(a["visit_id"].as_str().unwrap())
    .bind(v.to_string())
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(blocked);
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.workflow_attempts WHERE gateway IS NOT NULL",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(n, 3);
    assert!(effects(&owner).await.is_empty());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r07_crash_after_recording_preserves_the_committed_intent(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let v = h.freeze("approval-guide", DOC).await;
    let (t, a) = quick(&h, v, 81, "pass").await;
    assert_eq!(reply(&h, &t, decision(&a, "approve"), 82).await, 200);
    assert!(h.worker.tick().await.unwrap());
    // The synthetic gateway commits independently. Lose the caller's
    // checkpoint, then let a replacement worker recover the expired lease.
    sqlx::raw_sql(
        "CREATE FUNCTION lose_result() RETURNS trigger LANGUAGE plpgsql AS
        $$BEGIN RETURN NULL; END$$;
        CREATE TRIGGER lost BEFORE INSERT ON irminsul.workflow_transitions
        FOR EACH ROW WHEN (NEW.reason='next') EXECUTE FUNCTION lose_result()",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(h.worker.tick().await.is_err());
    assert_eq!(effects(&owner).await, ["Recovery guide 1"]);
    let lost: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM irminsul.workflow_runs r
        JOIN irminsul.workflow_approvals a USING(tenant_id,project_id,run_id)
        WHERE r.state='running' AND r.fence=a.write_attempt)",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(lost);
    sqlx::query("UPDATE irminsul.workflow_runs SET due=clock_timestamp() WHERE state='running'")
        .execute(&owner)
        .await
        .unwrap();
    let reboot = Runtime::new(
        h.worker_pool.clone(),
        Arc::new(Sandbox::new(h.worker_pool.clone())),
    )
    .await
    .unwrap();
    assert!(reboot.tick().await.unwrap());
    assert!(!reboot.tick().await.unwrap());
    let held = h.drain(&t).await;
    assert_eq!(held["phase"], "review_required");
    assert!(held.to_string().contains("unresolved"));
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_attempts WHERE gateway='mcp'")
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(effects(&owner).await, ["Recovery guide 1"]);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r07_human_return_shares_the_model_iteration_limit(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let mut doc: Value = serde_json::from_str(DOC).unwrap();
    doc["spec"]["loops"]["revise_guide"]["maxIterations"] = json!(3);
    let v = h.freeze("approval-guide", &doc.to_string()).await;
    let (t, a) = quick(&h, v, 91, "default").await;
    assert_eq!(a["draft"], "Recovery guide 3");
    assert_eq!(reply(&h, &t, decision(&a, "return"), 92).await, 200);
    let held = h.drain(&t).await;
    assert_eq!(held["phase"], "review_required");
    assert!(held.to_string().contains("iteration_limit"));
    assert!(effects(&owner).await.is_empty());
}
