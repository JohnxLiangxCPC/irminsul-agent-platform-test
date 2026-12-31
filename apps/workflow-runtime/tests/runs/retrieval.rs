//! W05-C evaluation only. Exercise the signed PR workflow with governed
//! review notes through the MCP double and the existing one-hop specialist.
//! Every database call on the dispatch path uses the restricted worker login.
use super::*;

const GRAPH: &[u8] = include_bytes!("../../../../spec/fixtures/workflows/pr-specialist.json");

async fn setup(owner: &PgPool) {
    sqlx::raw_sql(include_str!("retrieval.sql"))
        .execute(owner)
        .await
        .unwrap();
}

async fn review(owner: &PgPool, limits: Value) -> Case {
    let c = Case::new(owner, &change(GRAPH, |s| s["limits"] = limits), &[]).await;
    c.gateway.reviews.set(c.pool.clone()).unwrap();
    c
}

#[derive(sqlx::FromRow)]
struct Access {
    number: i32,
    reference: Option<Uuid>,
    body: Option<String>,
    reviewer: Option<Uuid>,
}

async fn scoped(pool: &PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT set_config('irminsul.actor','workflow-runtime',true),
        set_config('irminsul.tenant','demo',true),set_config('irminsul.project','review',true)",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx
}

// Check the current fenced operation, including the expected gateway. A
// stale dispatch cannot consume a later attempt's permission.
async fn access(pool: &PgPool, r: &Request) -> Option<Access> {
    let gateway = match r.call {
        Call::Read { .. } => "mcp",
        Call::Model { .. } => "llm",
        Call::Specialist { .. } => "agent",
        _ => return None,
    };
    let mut tx = scoped(pool).await;
    let row: Access = sqlx::query_as(
        "SELECT v.number,v.reference,v.body,v.reviewer
        FROM permitted_reviews v JOIN irminsul.workflow_steps s
        USING(tenant_id,project_id,run_id,visit_id)
        WHERE v.run_id=$1 AND v.subject=$2 AND v.task_id=$3 AND v.version_id=$4 AND v.visit_id=$5
          AND v.fence=$6 AND v.gateway=$7 AND s.operation_id=$8 AND v.state='running'",
    )
    .bind(r.run)
    .bind(&r.subject)
    .bind(&r.task)
    .bind(r.version)
    .bind(r.visit)
    .bind(r.attempt)
    .bind(gateway)
    .bind(r.operation)
    .fetch_optional(&mut *tx)
    .await
    .unwrap()?;
    if let Call::Read {
        ref target,
        max_bytes,
        ..
    } = r.call
    {
        if target != "fixture-pr-read" || r.input != json!({"number":row.number}) || max_bytes < 36
        {
            return None;
        }
        let saved = sqlx::query(
            "INSERT INTO review_pins
            SELECT tenant_id,project_id,run_id,fence,permission FROM permitted_reviews
            WHERE run_id=$1 AND fence=$2 AND gateway='mcp' ON CONFLICT DO NOTHING",
        )
        .bind(r.run)
        .bind(r.attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
        if saved.rows_affected() != 1 {
            return None;
        }
    }
    tx.commit().await.unwrap();
    Some(row)
}

pub(super) async fn dispatch(pool: &PgPool, mut r: Request) -> Reply {
    let Some(grant) = access(pool, &r).await else {
        return Reply::Denied;
    };
    match r.call {
        // Only an opaque per-attempt reference may enter workflow history.
        Call::Read { .. } => Reply::Result {
            bytes: json!({"text":r.attempt}).to_string().into_bytes(),
            receipt: r.attempt,
            tokens: 0,
            cost: 1,
        },
        Call::Model { .. } => {
            let (Some(reference), Some(body)) = (grant.reference, grant.body) else {
                return Reply::Denied;
            };
            if r.input != json!({"repository":"demo/review","diff":reference}) {
                return Reply::Denied;
            }
            // Never grow the serialized input beyond the reserved token bound.
            assert!(json!(body).to_string().len() <= json!(reference).to_string().len());
            r.input["diff"] = json!(body);
            Sandbox::default().dispatch(r).await
        }
        Call::Specialist { version }
            if grant.reference.is_some()
                && grant.reviewer == Some(version)
                && r.input == json!({"number":grant.number,"report":"Synthetic PR report"})
                && r.context.is_null() =>
        {
            Sandbox::new(pool.clone()).dispatch(r).await
        }
        _ => Reply::Denied,
    }
}

async fn receipts(owner: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_specialist_receipts")
        .fetch_one(owner)
        .await
        .unwrap()
}

async fn totals(c: &Case, id: Uuid) -> (i32, i32, i64) {
    sqlx::query_as("SELECT attempts,tokens,cost FROM irminsul.workflow_runs WHERE run_id=$1")
        .bind(id)
        .fetch_one(&c.owner)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn signed_review_uses_one_budget_and_keeps_source_out_of_history(owner: PgPool) {
    setup(&owner).await;
    let c = review(
        &owner,
        json!({"maxAttempts":6,"maxCostUnits":4129,"maxTokens":4128}),
    )
    .await;
    let id = c.start(pr(123)).await;
    assert_eq!(c.drain(id).await, "succeeded");
    assert_eq!(c.gateway.names(), ["read", "risk", "specialist"]);
    assert_eq!(totals(&c, id).await, (6, 80, 81));
    let answer = c.rpc_ok("GetTask", json!(id)).await;
    assert!(
        answer["artifacts"][0]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Specialist reviewed PR 123")
    );
    let calls = c.gateway.calls();
    assert_eq!(calls[1].input["diff"], json!(calls[0].attempt));
    assert_eq!(
        calls[2].input,
        json!({"number":123,"report":"Synthetic PR report"})
    );
    assert!(calls[2].context.is_null());
    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.workflow_attempts a
        JOIN irminsul.audit_events e ON e.workflow->>'gatewayReceipt'=a.receipt::text
        JOIN irminsul.outbox o USING(event_id)
        WHERE a.run_id=$1 AND e.run_id=$1::uuid::text AND e.event_type='workflow_transition'",
    )
    .bind(id)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(linked, 3);
    assert_eq!(c.start(pr(123)).await, id);
    assert!(!c.worker.tick().await.unwrap());
    assert_eq!(receipts(&owner).await, 1);
    for table in [
        "workflow_steps",
        "workflow_checkpoints",
        "workflow_attempts",
        "workflow_runs",
        "workflow_specialist_receipts",
        "audit_events",
        "outbox",
    ] {
        let query = format!(
            "SELECT EXISTS(SELECT FROM irminsul.{table} t WHERE to_jsonb(t)::text LIKE '%retry change%')"
        );
        let leak: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
            .fetch_one(&owner)
            .await
            .unwrap();
        assert!(!leak, "{table}");
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn approval_reader_tenant_project_and_report_grants_are_independent(owner: PgPool) {
    setup(&owner).await;
    // Unapproved, other reader, other tenant, other project, nonexistent.
    for n in [125, 126, 127, 128, 999] {
        let c = review(&owner, json!({})).await;
        let id = c.start(pr(n)).await;
        assert_eq!(c.drain(id).await, "failed");
        assert_eq!(c.last(id).await, "gateway_denied");
        assert_eq!(c.gateway.names(), ["read"]);
        assert!(c.rpc_ok("GetTask", json!(id)).await["artifacts"].is_null());
        c.pool.close().await;
    }
    let c = review(&owner, json!({})).await;
    let low = c.start(pr(124)).await;
    assert_eq!(c.drain(low).await, "succeeded");
    assert_eq!(c.gateway.names(), ["read", "risk"]);
    for (n, last) in [(129, "specialist"), (130, "risk")] {
        let c = review(&owner, json!({})).await;
        let id = c.start(pr(n)).await;
        assert_eq!(c.drain(id).await, "failed");
        assert_eq!(c.last(id).await, "gateway_denied");
        assert_eq!(c.gateway.names().last().unwrap(), last);
    }
    assert_eq!(receipts(&owner).await, 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn revoked_reader_cannot_resume_or_reuse_a_pin_after_regrant(owner: PgPool) {
    setup(&owner).await;
    let c = review(&owner, json!({})).await;
    let id = c.start(pr(123)).await;
    c.step().await;
    c.step().await;
    assert_eq!(c.active(id).await.0, "risk");
    sqlx::raw_sql(
        "DELETE FROM review_readers WHERE note IN (SELECT note FROM review_notes WHERE number=123);
        INSERT INTO review_readers(note,subject)
        SELECT note,'alice' FROM review_notes WHERE number=123",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(c.restart().await.tick().await.unwrap());
    assert_eq!(c.state(id).await, "failed");
    assert_eq!(c.last(id).await, "binding_unavailable");
    assert_eq!(c.gateway.names(), ["read"]);
    assert_eq!(receipts(&owner).await, 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn deletion_hides_finished_artifacts_and_replacement_only_serves_fresh_tasks(owner: PgPool) {
    setup(&owner).await;
    let c = review(&owner, json!({})).await;
    let id = c.start(pr(123)).await;
    assert_eq!(c.drain(id).await, "succeeded");
    assert!(c.rpc_ok("GetTask", json!(id)).await["artifacts"].is_array());
    sqlx::query("DELETE FROM review_notes WHERE number=123")
        .execute(&owner)
        .await
        .unwrap();
    let remaining: (i64, i64, i64) = sqlx::query_as(
        "SELECT
        (SELECT count(*) FROM review_notes WHERE number=123),
        (SELECT count(*) FROM review_readers WHERE NOT EXISTS
          (SELECT FROM review_notes n WHERE n.note=review_readers.note)),
        (SELECT count(*) FROM review_pins)",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(remaining, (0, 0, 0));
    for reissue in [false, true] {
        if reissue {
            sqlx::raw_sql("INSERT INTO review_notes(tenant_id,project_id,number,approved,body)
                VALUES ('demo','review',123,true,'release note');
                INSERT INTO review_readers(note,subject) SELECT note,'alice' FROM review_notes WHERE number=123")
                .execute(&owner).await.unwrap();
        }
        for method in ["GetTask", "CancelTask"] {
            let (code, body) = c.signed(c.rpc(method, json!(id)), &KEY).await;
            assert_eq!(code, 404);
            assert!(body.get("result").is_none());
        }
        assert_eq!(c.start(pr(123)).await, id);
        assert!(!c.worker.tick().await.unwrap());
        assert_eq!(totals(&c, id).await, (6, 80, 81));
    }
    let fresh = review(&owner, json!({})).await;
    let next = fresh.start(pr(123)).await;
    assert_eq!(fresh.drain(next).await, "succeeded");
    assert_eq!(fresh.gateway.names(), ["read", "risk"]);
    assert_eq!(receipts(&owner).await, 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn deletion_during_delegation_blocks_acceptance(owner: PgPool) {
    setup(&owner).await;
    let c = review(&owner, json!({})).await;
    let id = c.start(pr(123)).await;
    for _ in 0..4 {
        c.step().await;
    }
    let pending = c.spawn().await;
    let request = c.gateway.calls().pop().unwrap();
    assert_eq!(request.node, "specialist");
    sqlx::query("DELETE FROM review_notes WHERE number=123")
        .execute(&owner)
        .await
        .unwrap();
    c.gateway.resume.notify_one();
    assert!(pending.await.unwrap().unwrap());
    assert_eq!(c.drain(id).await, "failed");
    assert_eq!(c.last(id).await, "gateway_denied");
    assert_eq!(receipts(&owner).await, 0);
    assert_eq!(totals(&c, id).await, (5, 32, 33));
    assert!(c.rpc_ok("GetTask", json!(id)).await["artifacts"].is_null());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn cancellation_fences_read_model_and_specialist(owner: PgPool) {
    setup(&owner).await;
    for (steps, node) in [(1, "read"), (2, "risk"), (4, "specialist")] {
        let c = review(&owner, json!({})).await;
        let id = c.start(pr(123)).await;
        for _ in 0..steps {
            c.step().await;
        }
        let pending = c.spawn().await;
        let request = c.gateway.calls().pop().unwrap();
        assert_eq!(request.node, node);
        let reserved = totals(&c, id).await;
        if node == "specialist" {
            assert_eq!(reserved, (5, 4128, 4129));
        }
        let reply = c.rpc_ok("CancelTask", json!(id)).await;
        assert_eq!(reply["status"]["state"], "TASK_STATE_CANCELED");
        assert_eq!(
            *c.gateway.cancellations.lock().unwrap(),
            [request.operation]
        );
        c.gateway.resume.notify_one();
        assert!(pending.await.unwrap().unwrap());
        assert_eq!(c.drain(id).await, "cancelled");
        assert_eq!(totals(&c, id).await, reserved);
        assert!(access(&c.pool, &request).await.is_none());
        assert_eq!(receipts(&owner).await, 0);
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn exhaustion_stops_before_delegation(owner: PgPool) {
    setup(&owner).await;
    for (limits, reason) in [
        (json!({"maxCostUnits":4128}), "cost_limit"),
        (json!({"maxTokens":4127}), "token_limit"),
        (json!({"maxAttempts":4}), "attempt_limit"),
    ] {
        let c = review(&owner, limits).await;
        let id = c.start(pr(123)).await;
        assert_eq!(c.drain(id).await, "review_required");
        assert_eq!(c.last(id).await, reason);
        assert_eq!(c.gateway.names(), ["read", "risk"]);
        assert_eq!(totals(&c, id).await, (4, 32, 33));
        assert_eq!(receipts(&owner).await, 0);
    }
}
#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn restricted_login_cannot_read_the_source_or_admit_an_unapproved_reviewer(owner: PgPool) {
    setup(&owner).await;
    let c = review(&owner, json!({})).await;
    let id = c.start(pr(129)).await;
    for _ in 0..4 {
        c.step().await;
    }
    let pending = c.spawn().await;
    let request = c.gateway.calls().pop().unwrap();
    let permission = access(&c.pool, &request).await.unwrap();
    assert!(permission.reference.is_some());
    assert!(permission.body.is_none() && permission.reviewer.is_none());
    let mut wrong = request.clone();
    wrong.subject = "bob".into();
    assert!(access(&c.pool, &wrong).await.is_none());
    wrong = request.clone();
    wrong.attempt = c.gateway.calls()[0].attempt;
    assert!(access(&c.pool, &wrong).await.is_none());

    // Exercise database enforcement independently of the gateway's refusal.
    let mut tx = scoped(&c.pool).await;
    let direct: bool = sqlx::query_scalar(
        "SELECT has_table_privilege('review_notes','SELECT')
        OR has_table_privilege('review_readers','SELECT')",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert!(!direct);
    let error =
        sqlx::query("INSERT INTO irminsul.workflow_specialist_receipts(child_task) VALUES ($1)")
            .bind(request.child_task.unwrap())
            .execute(&mut *tx)
            .await
            .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    tx.rollback().await.unwrap();
    c.gateway.resume.notify_one();
    assert!(pending.await.unwrap().unwrap());
    assert_eq!(c.drain(id).await, "failed");
    assert_eq!(receipts(&owner).await, 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn revoked_after_child_receipt_preserves_spend_but_withholds_answer(owner: PgPool) {
    setup(&owner).await;
    let c = review(&owner, json!({})).await;
    let id = c.start(pr(123)).await;
    for _ in 0..5 {
        c.step().await;
    }
    assert_eq!(c.active(id).await.0, "reviewed");
    assert_eq!(receipts(&owner).await, 1);
    sqlx::query("DELETE FROM review_readers WHERE subject='alice'")
        .execute(&owner)
        .await
        .unwrap();
    assert!(c.restart().await.tick().await.unwrap());
    assert_eq!(c.state(id).await, "failed");
    assert_eq!(c.last(id).await, "binding_unavailable");
    assert!(c.rpc_ok("GetTask", json!(id)).await["artifacts"].is_null());
    assert_eq!(totals(&c, id).await, (5, 80, 81));
    assert_eq!(receipts(&owner).await, 1);
}
