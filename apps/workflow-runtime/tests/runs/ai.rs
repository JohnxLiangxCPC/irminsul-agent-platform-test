use super::*;

const AI: &[u8] = include_bytes!("../../../../spec/fixtures/workflows/ai-guide.json");

fn answer(label: &str, score: i32) -> Value {
    json!({"decision":label,"score":score,"reason":"private rationale","feedback":"private revision"})
}

async fn review(c: &Case, id: Uuid, raw: &str) {
    while c.active(id).await.0 != "review" {
        c.step().await
    }
    c.gateway.inject(Reply::Result {
        bytes: raw.as_bytes().to_vec(),
        receipt: c.version,
        tokens: 19,
        cost: 19,
    });
    c.step().await;
    let req = c.gateway.calls().pop().unwrap();
    assert_eq!(req.node, "review");
    let Call::Model { fields, alias, .. } = req.call else {
        panic!("review did not use LLM gateway")
    };
    assert_eq!(alias, "review-fast");
    assert_eq!(fields.as_object().unwrap().len(), 4);
    assert_eq!(fields["decision"]["type"], "choice");
    assert_eq!(fields["feedback"]["maxBytes"], 512);
}

async fn held(c: &Case, id: Uuid, reason: &str) {
    assert_eq!(c.drain(id).await, "review_required");
    assert_eq!(c.last(id).await, reason);
    assert!(!c.restart().await.tick().await.unwrap());
    let task = c.rpc_ok("GetTask", json!(id)).await;
    assert!(task.get("artifacts").is_none());
    let evidence: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(e) FROM irminsul.audit_events e
         JOIN irminsul.outbox USING(tenant_id,project_id,event_id) WHERE run_id=$1",
    )
    .bind(id.to_string())
    .fetch_all(&c.owner)
    .await
    .unwrap();
    assert!(evidence.iter().any(|e| e["reason_code"] == reason));
    let public = json!([task, evidence]).to_string();
    for secret in [
        "private revision",
        "private rationale",
        "Recovery guide",
        "forged-target",
    ] {
        assert!(!public.contains(secret))
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r06_ai_returns_then_requires_human_review_even_after_restart(owner: PgPool) {
    let c = Case::new(&owner, AI, &[]).await;
    let id = c.start(guide()).await;
    for (label, score, destination, n) in [
        ("research", 59, "research", 2),
        ("revise", 60, "writer", 3),
        ("approve", 90, "approval", 1),
    ] {
        review(&c, id, &answer(label, score).to_string()).await;
        assert_eq!(c.active(id).await.0, "route");
        assert!(c.restart().await.tick().await.unwrap());
        assert_eq!(c.active(id).await, (destination.into(), n));
        let rule:String=sqlx::query_scalar("SELECT rule FROM irminsul.workflow_transitions WHERE run_id=$1 ORDER BY revision DESC LIMIT 1").bind(id).fetch_one(&owner).await.unwrap();
        assert_eq!(rule, label);
    }
    held(&c, id, "human_review").await;
    assert_eq!(
        c.gateway.names(),
        [
            "research", "writer", "review", "research", "writer", "review", "writer", "review"
        ]
    );
    for index in [3, 6] {
        let call = &c.gateway.calls()[index];
        assert_eq!(call.context["comments"], "private revision");
        assert!(!call.context.to_string().contains("private rationale"));
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r06_invalid_model_replies_never_schedule_a_successor(owner: PgPool) {
    let mut forged = answer("approve", 99);
    forged["next"] = json!("forged-target");
    let mut approved = answer("approve", 99);
    approved["approved"] = json!(true);
    for raw in [
        "{".into(),
        forged.to_string(),
        approved.to_string(),
        answer("approve", 89).to_string(),
        answer("publish", 99).to_string(),
    ] {
        let c = Case::new(&owner, AI, &[]).await;
        let id = c.start(guide()).await;
        review(&c, id, &raw).await;
        held(&c, id, "invalid_result").await;
        assert_eq!(c.active(id).await.0, "review");
        let clean:bool=sqlx::query_scalar("SELECT s.output IS NULL AND t.next_visit IS NULL AND t.rule IS NULL
           FROM irminsul.workflow_steps s JOIN irminsul.workflow_transitions t USING(run_id,visit_id)
           WHERE s.run_id=$1 AND s.node='review'").bind(id).fetch_one(&owner).await.unwrap();
        assert!(clean);
        assert_eq!(c.gateway.names(), ["research", "writer", "review"]);
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r06_can_escalate_or_exhaust_a_shared_limit_without_approval(owner: PgPool) {
    let c = Case::new(&owner, AI, &[]).await;
    let id = c.start(guide()).await;
    review(&c, id, &answer("escalate", 100).to_string()).await;
    held(&c, id, "ai_escalation").await;
    assert_eq!(c.active(id).await.0, "route");
    let bounded = change(AI, |g| {
        g["loops"]["revise_guide"]["maxIterations"] = json!(2)
    });
    let c = Case::new(&owner, &bounded, &[]).await;
    let id = c.start(guide()).await;
    for (label, score) in [("research", 50), ("revise", 70)] {
        review(&c, id, &answer(label, score).to_string()).await;
        c.step().await;
    }
    held(&c, id, "iteration_limit").await;
    assert_eq!(c.active(id).await, ("route".into(), 2));
}
