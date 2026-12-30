//! Local V16 prerequisites. The gateway fixture cannot attest an external cost.
use super::*;
use std::{collections::HashSet, num::NonZeroU8};
use storage::audit::{RuntimePage, review_runtime};
use storage::delivery::{Delivery, Receipt, deliver_one, first_gap};

async fn reviewer(owner: &PgPool) -> Identity {
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES
         ('demo','review','reader','auditor'), ('other','review','reader','auditor'),
         ('demo','other','reader','auditor'), ('demo','review','worker','delivery')",
    )
    .execute(owner)
    .await
    .unwrap();
    Identity {
        actor: "reader".into(),
        ..service()
    }
}

async fn page(pool: &PgPool, who: &Identity, after: Option<i64>) -> Result<RuntimePage, Error> {
    review_runtime(
        pool,
        who,
        "sandbox",
        "task-1",
        after,
        NonZeroU8::new(4).unwrap(),
    )
    .await
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v16_reviewer_joins_three_attempts_without_checkpoint_access(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let reader = reviewer(&owner).await;
    let answer = test
        .run(&Policy::default())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let mut events = Vec::new();
    let mut after = None;
    for expected in [4, 4, 1] {
        let batch = page(&test.s.app, &reader, after).await.unwrap();
        assert_eq!(batch.events.len(), expected);
        after = batch.next_after;
        events.extend(batch.events);
    }
    assert!(after.is_none());
    assert!(
        events
            .windows(2)
            .all(|p| p[0].source_sequence < p[1].source_sequence)
    );
    let run = events[0].run_id.as_deref().unwrap();
    assert!(Uuid::parse_str(run).is_ok());
    let mut seen = HashSet::new();
    for event in &events {
        assert!(seen.insert(event.event_id));
        assert_eq!(event.tenant_id, "demo");
        assert_eq!(event.project_id, "review");
        assert_eq!(event.delegated_subject.as_deref(), Some("alice"));
        assert_eq!(event.actor_id, "agent-runtime");
        assert_eq!(event.task_id.as_deref(), Some("task-1"));
        assert_eq!(event.run_id.as_deref(), Some(run));
        assert_eq!(event.environment.as_deref(), Some("sandbox"));
        assert_eq!(event.release_id.as_deref(), Some("review-private"));
        assert_eq!(event.version_id, Some(test.s.version));
    }
    assert_eq!(events[0].event_type, "task_admitted");
    assert_eq!(events[1].event_type, "run_claimed");
    let mut operations = HashSet::new();
    for (index, kind) in ["model_intent", "read_intent", "model_intent"]
        .iter()
        .enumerate()
    {
        let intent = &events[2 + index * 2];
        let result = &events[3 + index * 2];
        assert_eq!(intent.event_type, *kind);
        assert_eq!(result.event_type, "step_resolved");
        assert_eq!(intent.outcome, "intent");
        assert_eq!(result.outcome, "completed");
        assert!(
            operations.insert(Uuid::parse_str(intent.operation_id.as_deref().unwrap()).unwrap())
        );
        assert_eq!(intent.operation_id, result.operation_id);
        for e in [intent, result] {
            assert_eq!(e.step, Some(index as i32 + 1));
            assert_eq!(e.attempt, Some(1));
        }
    }
    assert_eq!(events[8].event_type, "run_completed");
    let text = serde_json::to_string(&events).unwrap();
    for marker in [
        PR,
        "src/retry.rs",
        &answer,
        "secret://",
        "Fixture-HMAC",
        "github__read_pr",
    ] {
        assert!(
            !text.contains(marker),
            "content leaked into runtime evidence"
        );
    }
    let worker = Identity {
        actor: "worker".into(),
        ..service()
    };
    assert!(first_gap(&test.s.app, &worker).await.unwrap().is_none());
    let mut collected = Vec::new();
    let mut reads = HashSet::new();
    loop {
        let result = deliver_one(&test.s.app, &worker, async |event| {
            let id = event.event_id;
            if event.event_type == "runtime_evidence_read" {
                assert!(reads.insert(id));
                assert_eq!(event.actor_id, reader.actor);
                assert_eq!(event.outcome, "read");
                assert_eq!(event.environment.as_deref(), Some("sandbox"));
                assert_eq!(event.task_id.as_deref(), Some("task-1"));
                assert_eq!(event.run_id.as_deref(), Some(run));
            } else if event.service == "agent-runtime" {
                collected.push(event);
            }
            Receipt::Durable(id)
        })
        .await
        .unwrap();
        if result == Delivery::Idle {
            break;
        }
        assert!(matches!(result, Delivery::Delivered(_)));
    }
    assert_eq!(reads.len(), 3);
    assert!(
        serde_json::to_string(&collected).unwrap() == text,
        "runtime evidence gap or drift"
    );
    assert_eq!(test.calls(), (2, 1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v16_reviewer_sees_local_refusal_and_no_tool_attempt(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let reader = reviewer(&owner).await;
    test.probe.f.request_merge();
    test.refused(&Policy::default(), Stop::ToolDenied, (1, 0, 0))
        .await;
    let batch = review_runtime(
        &test.s.app,
        &reader,
        "sandbox",
        "task-1",
        None,
        NonZeroU8::MAX,
    )
    .await
    .unwrap();
    let events = batch.events;
    assert_eq!(
        events
            .iter()
            .map(|e| e.event_type.as_str())
            .collect::<Vec<_>>(),
        [
            "task_admitted",
            "run_claimed",
            "model_intent",
            "step_resolved",
            "run_failed"
        ]
    );
    assert_eq!(events[2].operation_id, events[3].operation_id);
    assert_eq!(events[4].reason_code, Stop::ToolDenied.code());
    assert_eq!(test.calls(), (1, 0, 0));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v16_lost_read_retains_unknown_attempt_without_redispatch(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let reader = reviewer(&owner).await;
    test.probe.f.inject(CallTool, Fault::LostReply);
    test.refused(&Policy::default(), Stop::Unconfirmed, (1, 1, 1))
        .await;
    let events = review_runtime(
        &test.s.app,
        &reader,
        "sandbox",
        "task-1",
        None,
        NonZeroU8::MAX,
    )
    .await
    .unwrap()
    .events;
    assert_eq!(events.len(), 7);
    assert_eq!(events[4].event_type, "read_intent");
    assert_eq!(events[5].event_type, "step_resolved");
    assert!(events[4].operation_id.is_some());
    assert_eq!(events[4].operation_id, events[5].operation_id);
    assert_eq!(events[5].outcome, "unknown");
    assert_eq!(events[6].event_type, "run_unknown");
    assert_eq!(test.calls(), (1, 1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v16_each_page_needs_current_project_authority(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let reader = reviewer(&owner).await;
    test.run(&Policy::default())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let pool = &test.s.app;
    for who in ["author", "worker"] {
        let id = Identity {
            actor: who.into(),
            ..service()
        };
        assert!(matches!(page(pool, &id, None).await, Err(Error::Forbidden)));
    }
    let mut foreign = reader.clone();
    foreign.scope.tenant = "other".into();
    assert!(page(pool, &foreign, None).await.unwrap().events.is_empty());
    foreign = reader.clone();
    foreign.scope.project = "other".into();
    assert!(page(pool, &foreign, None).await.unwrap().events.is_empty());
    for (env, task) in [("other", "task-1"), ("sandbox", "untrusted-marker")] {
        assert!(
            review_runtime(pool, &reader, env, task, None, NonZeroU8::MAX)
                .await
                .unwrap()
                .events
                .is_empty()
        );
    }
    let next = page(pool, &reader, None).await.unwrap().next_after.unwrap();
    sqlx::query(
        "UPDATE irminsul.project_roles SET role='viewer' WHERE tenant_id='demo'
                 AND project_id='review' AND actor_id='reader'",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(matches!(
        page(pool, &reader, Some(next)).await,
        Err(Error::Forbidden)
    ));
    let decisions: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE outcome='denied'), count(*) FILTER (WHERE outcome='empty'),
         count(*) FILTER (WHERE task_id IS NOT NULL OR run_id IS NOT NULL OR environment IS NOT NULL
          OR to_jsonb(e)::text LIKE '%untrusted-marker%')
         FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
         WHERE e.event_type='runtime_evidence_read' AND e.outcome!='read'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(decisions, (3, 4, 0));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v16_missing_read_outbox_withholds_the_page(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let reader = reviewer(&owner).await;
    sqlx::raw_sql(
        "CREATE FUNCTION suppress_delivery() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RETURN NULL; END $$;
         CREATE TRIGGER reject BEFORE INSERT ON irminsul.outbox
           FOR EACH ROW EXECUTE FUNCTION suppress_delivery()",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(matches!(
        page(&test.s.app, &reader, None).await,
        Err(Error::IncompleteWrite)
    ));
    let reads: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.audit_events WHERE event_type='runtime_evidence_read'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(reads, 0);
    assert_eq!(test.calls(), (0, 0, 0));
}
