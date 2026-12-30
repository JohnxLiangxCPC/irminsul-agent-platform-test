#[path = "control.rs"]
mod control;
#[path = "evidence.rs"]
mod evidence;

use super::*;
use axum::http::Response;
use celestia_client::{Audience, Gateway, Grant, Reply, Transport};
use definition::Policy;
use executor::{Outcome, Stop};
use mock_gateway::{Fault, Operation::*, READ_TOOL, REVISION};

const PR: &str = "Summarize PR 123.";

#[derive(Clone)]
struct Probe {
    f: Fixture,
    owner: PgPool,
}

impl Transport for Probe {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        mut request: Request<Vec<u8>>,
    ) -> Result<Reply, celestia_client::Error> {
        assert_eq!(grant.audience, Audience::Runtime);
        assert_eq!(grant.access.actor, "alice");
        assert!(grant.access.scope == service().scope);
        assert_eq!(grant.access.environment, "sandbox");
        assert_eq!(grant.access.connection_ref, "sandbox");
        assert_eq!(grant.task_id.as_deref(), Some("task-1"));
        let body: Value = serde_json::from_slice(request.body()).unwrap_or(Value::Null);
        let action = if request.uri() == "/v1/chat/completions" {
            assert_eq!(body["messages"][1]["content"], PR);
            Some("model")
        } else if body["method"] == "tools/call" {
            // Every call is observed, including requests the gateway might deny.
            assert_eq!(body["params"]["name"], READ_TOOL);
            assert_eq!(body["id"], "call-task-1-1");
            Some("read")
        } else {
            None
        };
        if let Some(action) = action {
            // This independent connection can see only committed intents.
            let ready: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM irminsul.steps s
                 JOIN irminsul.audit_events e ON s.run_id::text=e.run_id AND s.ordinal=e.step
                    AND e.operation_id=s.operation_id::text AND e.attempt=1
                 JOIN irminsul.outbox o USING (event_id)
                 WHERE s.action=$1 AND s.state='intent' AND e.outcome='intent'
                    AND e.task_id='task-1' AND e.delegated_subject='alice'",
            )
            .bind(action)
            .fetch_one(&self.owner)
            .await
            .unwrap();
            assert_eq!(ready, 1);
        }
        let router = match gateway {
            Gateway::Llm => self.f.llm(),
            Gateway::Mcp => self.f.mcp(),
            _ => panic!("unexpected gateway"),
        };
        request
            .headers_mut()
            .insert("x-fixture-actor", grant.access.actor.parse().unwrap());
        request.headers_mut().insert(
            "x-fixture-task",
            grant.task_id.as_ref().unwrap().parse().unwrap(),
        );
        let response = router.oneshot(request.map(Body::from)).await.unwrap();
        let (parts, body) = response.into_parts();
        assert_eq!(parts.headers["x-fixture-revision"], REVISION);
        Ok(Reply {
            revision: REVISION.into(),
            response: Response::from_parts(parts, to_bytes(body, 262144).await.unwrap().to_vec()),
        })
    }
}

struct Scenario {
    s: Setup,
    probe: Probe,
}

impl Scenario {
    async fn new(owner: &PgPool, draft: &str, input: &str) -> Self {
        let s = setup_draft(owner, draft).await;
        let f = Fixture::default();
        let gateway = f.private_agent(s.router.clone(), s.version.to_string(), s.key);
        let (status, task) = invoke(&gateway, submit_input("alice", input)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(task["id"], "task-1");
        assert!(f.runtime_id("task-1").is_some());
        Self {
            s,
            probe: Probe {
                f,
                owner: owner.clone(),
            },
        }
    }

    async fn run(&self, policy: &Policy) -> Result<Option<Outcome>, Error> {
        Runtime {
            pool: self.s.app.clone(),
            security: |reason| self.s.failures.lock().unwrap().push(reason),
        }
        .run_fixture(Uuid::from_u128(90), self.probe.clone(), policy)
        .await
    }

    fn calls(&self) -> (u64, u64, u64) {
        let f = &self.probe.f;
        (f.attempts(Chat), f.attempts(CallTool), f.upstream_reads())
    }

    async fn refused(&self, policy: &Policy, reason: Stop, calls: (u64, u64, u64)) {
        assert_eq!(self.run(policy).await.unwrap(), Some(Err(reason)));
        assert_eq!(self.run(policy).await.unwrap(), None);
        assert_eq!(self.calls(), calls);
        let last: (String, String, String, i64) = sqlx::query_as(
            "SELECT event_type,reason_code,outcome,(SELECT count(*) FROM irminsul.checkpoints)
             FROM irminsul.audit_events JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
             WHERE service='agent-runtime' ORDER BY source_sequence DESC LIMIT 1",
        )
        .fetch_one(&self.probe.owner)
        .await
        .unwrap();
        let state = if reason == Stop::Unconfirmed {
            "unknown"
        } else {
            "failed"
        };
        assert_eq!(
            last,
            (
                format!("run_{state}"),
                reason.code().into(),
                state.into(),
                1
            )
        );
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v04_private_pr_123_commits_correlated_answer_and_three_intents(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let answer = test
        .run(&Policy::default())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(answer.contains("src/retry.rs") && answer.contains("five to three"));
    assert_eq!(test.run(&Policy::default()).await.unwrap(), None);
    assert_eq!(test.calls(), (2, 1, 1));
    assert_eq!(counts(&owner).await, (1, 1, 2, 9, 9));
    let saved: String = sqlx::query_scalar(
        "SELECT payload FROM irminsul.checkpoints c JOIN irminsul.runs r ON c.run_id=r.id
         WHERE c.ordinal=3 AND r.state='completed' AND r.lease_owner IS NULL",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(saved, answer);
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM irminsul.audit_events WHERE service='agent-runtime'
         AND to_jsonb(audit_events)::text NOT LIKE '%retry.rs%'
         AND to_jsonb(audit_events)::text NOT LIKE '%PR 123%' ORDER BY source_sequence",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(
        events,
        [
            "task_admitted",
            "run_claimed",
            "model_intent",
            "step_resolved",
            "read_intent",
            "step_resolved",
            "model_intent",
            "step_resolved",
            "run_completed"
        ]
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v05_model_requested_merge_never_reaches_mcp(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    test.probe.f.request_merge();
    test.refused(&Policy::default(), Stop::ToolDenied, (1, 0, 0))
        .await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v05_frozen_model_limit_stops_second_inference(owner: PgPool) {
    let draft = DRAFT.replace("maxModelCalls: 3", "maxModelCalls: 1");
    let test = Scenario::new(&owner, &draft, PR).await;
    test.refused(&Policy::default(), Stop::ModelLimit, (1, 1, 1))
        .await;
    assert_eq!(counts(&owner).await, (1, 1, 1, 7, 7));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v05_project_can_withhold_tool_budget(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let mut policy = Policy::default();
    policy.limits.max_tool_calls = 0;
    test.refused(&policy, Stop::ToolLimit, (1, 0, 0)).await;
    assert_eq!(counts(&owner).await, (1, 1, 1, 5, 5));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v05_project_wall_deadline_includes_queue_time(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    sqlx::query("UPDATE irminsul.runs SET queued_at=queued_at-interval '2 seconds'")
        .execute(&owner)
        .await
        .unwrap();
    let mut policy = Policy::default();
    policy.limits.max_wall_seconds = 1;
    test.refused(&policy, Stop::Deadline, (0, 0, 0)).await;
    assert_eq!(test.probe.f.attempts(ListModels), 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn oversized_context_does_not_dispatch(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, &"x".repeat(62000)).await;
    test.refused(&Policy::default(), Stop::ContextLimit, (0, 0, 0))
        .await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn oversized_tool_payload_stops_before_next_model(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let mut policy = Policy::default();
    policy.limits.max_tool_result_bytes = 8;
    test.refused(&policy, Stop::PayloadLimit, (1, 1, 1)).await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn changed_frozen_schema_blocks_dispatch(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    test.probe.f.change_read_schema();
    test.refused(&Policy::default(), Stop::BindingChanged, (0, 0, 0))
        .await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn malformed_model_attempt_is_counted_once(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    test.probe.f.inject(Chat, Fault::Malformed);
    test.refused(&Policy::default(), Stop::MalformedReply, (1, 0, 0))
        .await;
    let failed: Vec<String> =
        sqlx::query_scalar("SELECT action FROM irminsul.steps WHERE state='failed'")
            .fetch_all(&owner)
            .await
            .unwrap();
    assert_eq!(failed, ["model"]);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn lost_read_reply_is_unknown_and_never_replayed(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    test.probe.f.inject(CallTool, Fault::LostReply);
    test.refused(&Policy::default(), Stop::Unconfirmed, (1, 1, 1))
        .await;
    let unknown: Vec<String> =
        sqlx::query_scalar("SELECT action FROM irminsul.steps WHERE state='unknown'")
            .fetch_all(&owner)
            .await
            .unwrap();
    assert_eq!(unknown, ["read"]);
}

// Fail a specific audit insert while leaving admission and other events intact.
async fn break_audit(owner: &PgPool, event: &str) {
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_event() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF NEW.event_type=TG_ARGV[0] THEN RETURN NULL; END IF; RETURN NEW; END
         $$;",
    )
    .execute(owner)
    .await
    .unwrap();
    let trigger = match event {
        "read_intent" => {
            "CREATE TRIGGER reject BEFORE INSERT ON irminsul.audit_events
            FOR EACH ROW EXECUTE FUNCTION refuse_event('read_intent')"
        }
        "run_completed" => {
            "CREATE TRIGGER reject BEFORE INSERT ON irminsul.audit_events
            FOR EACH ROW EXECUTE FUNCTION refuse_event('run_completed')"
        }
        _ => unreachable!(),
    };
    sqlx::query(trigger).execute(owner).await.unwrap();
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn audit_outage_blocks_next_read_and_alarms(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    break_audit(&owner, "read_intent").await;
    assert!(matches!(
        test.run(&Policy::default()).await,
        Err(Error::IncompleteWrite)
    ));
    assert_eq!(test.calls(), (1, 0, 0));
    assert!(matches!(
        test.s.failures.lock().unwrap().as_slice(),
        [a2a::Failure::StorageUnavailable]
    ));
    assert_eq!(counts(&owner).await, (1, 1, 1, 4, 4));
    let steps: Vec<String> = sqlx::query_scalar("SELECT action FROM irminsul.steps")
        .fetch_all(&owner)
        .await
        .unwrap();
    assert_eq!(steps, ["model"]);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn terminal_audit_failure_withholds_answer_and_preserves_last_intent(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    break_audit(&owner, "run_completed").await;
    assert!(matches!(
        test.run(&Policy::default()).await,
        Err(Error::IncompleteWrite)
    ));
    assert_eq!(test.calls(), (2, 1, 1));
    assert_eq!(counts(&owner).await, (1, 1, 1, 7, 7));
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.runs r JOIN irminsul.steps s ON s.run_id=r.id
         WHERE r.state='running' AND s.ordinal=3 AND s.state='intent'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(open, 1);
    assert!(matches!(
        test.s.failures.lock().unwrap().as_slice(),
        [a2a::Failure::StorageUnavailable]
    ));
}
