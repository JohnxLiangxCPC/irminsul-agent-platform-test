use super::*;
use celestia_client::{Access, Error as ClientError, TaskState, UserClient};
use storage::runtime::{Execution, Lease};
use tokio::{
    sync::Notify,
    task::JoinHandle,
    time::{Duration, Instant, timeout},
};

struct Platform(Router);

impl Transport for Platform {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        mut req: Request<Vec<u8>>,
    ) -> Result<Reply, ClientError> {
        assert_eq!(grant.audience, Audience::User);
        assert_eq!(gateway, Gateway::Agent);
        req.headers_mut()
            .insert("x-fixture-actor", grant.access.actor.parse().unwrap());
        let reply = self.0.clone().oneshot(req.map(Body::from)).await.unwrap();
        let (parts, body) = reply.into_parts();
        assert_eq!(parts.headers["x-fixture-revision"], REVISION);
        Ok(Reply {
            revision: REVISION.into(),
            response: Response::from_parts(parts, to_bytes(body, 65536).await.unwrap().to_vec()),
        })
    }
}

fn client(s: &Setup, f: &Fixture, actor: &str) -> UserClient<Platform> {
    let grant = Grant {
        access: Access {
            scope: service().scope,
            actor: actor.into(),
            environment: "sandbox".into(),
            connection_ref: "sandbox".into(),
            revision: REVISION.into(),
        },
        audience: Audience::User,
        task_id: None,
        expires_at: Instant::now() + Duration::from_secs(90),
    };
    UserClient::fixture(
        grant,
        Platform(f.private_agent(s.router.clone(), s.version.to_string(), s.key)),
    )
    .unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v07_lost_ack_replays_one_admitted_run_and_rejects_input_conflict(owner: PgPool) {
    let s = setup(&owner).await;
    let f = Fixture::default();
    let alice = client(&s, &f, "alice");
    f.inject(SubmitTask, Fault::LostReply);
    assert_eq!(
        alice.submit(AGENT, PR, "op").await.err(),
        Some(ClientError::Timeout)
    );
    let original = f.runtime_id("task-1").unwrap();
    assert_eq!(counts(&owner).await, (1, 1, 1, 1, 1));
    let replay = alice.submit(AGENT, PR, "op").await.unwrap();
    assert_eq!(replay.id, "task-1");
    assert_eq!(
        alice.submit(AGENT, "changed", "op").await.err(),
        Some(ClientError::Conflict)
    );
    assert_eq!(f.runtime_id("task-1"), Some(original));
    assert_eq!(counts(&owner).await, (1, 1, 1, 1, 1));
    assert_eq!(
        alice.task(&replay.id).await.unwrap().status,
        TaskState::Submitted
    );
    let test = Scenario {
        s,
        probe: Probe { f, owner },
    };
    let answer = test
        .run(&Policy::default())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let done = alice.task(&replay.id).await.unwrap();
    assert_eq!(done.status, TaskState::Completed);
    assert_eq!(done.answer, Some(answer));
    assert_eq!(test.calls(), (2, 1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn lookup_requires_owner_current_delegation_and_both_task_ids(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let f = &test.probe.f;
    let s = &test.s;
    let bob = client(s, f, "bob");
    assert_eq!(bob.task("task-1").await.err(), Some(ClientError::NotFound));
    assert_eq!(
        bob.cancel("task-1").await.err(),
        Some(ClientError::NotFound)
    );
    let mut rpc = request(s.version);
    rpc["method"] = json!("CancelTask");
    let params = rpc["params"].as_object_mut().unwrap();
    params.remove("message");
    params.insert("id".into(), json!(f.runtime_id("task-1").unwrap()));
    for (field, value, status) in [
        ("/params/id", json!(Uuid::nil()), StatusCode::NOT_FOUND),
        (
            "/params/metadata/platformTaskId",
            json!("task-2"),
            StatusCode::NOT_FOUND,
        ),
        (
            "/params/metadata/expiresAt",
            json!(1),
            StatusCode::FORBIDDEN,
        ),
        (
            "/params/metadata/subject",
            json!("bob"),
            StatusCode::FORBIDDEN,
        ),
        ("/method", json!("SendMessage"), StatusCode::BAD_REQUEST),
    ] {
        let mut changed = rpc.clone();
        *changed.pointer_mut(field).unwrap() = value;
        assert_eq!(invoke(&s.router, signed(&s.key, &changed)).await.0, status);
    }
    let mut unsigned = signed(&s.key, &rpc);
    unsigned.headers_mut().remove("authorization");
    assert_eq!(
        invoke(&s.router, unsigned).await.0,
        StatusCode::UNAUTHORIZED
    );
    let alice = client(s, f, "alice");
    assert_eq!(
        alice.task("task-1").await.unwrap().status,
        TaskState::Submitted
    );
    test.run(&Policy::default())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    f.disable_delegation();
    assert_eq!(alice.task("task-1").await.err(), Some(ClientError::Denied));
    assert_eq!(
        alice.cancel("task-1").await.err(),
        Some(ClientError::Denied)
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn queued_cancel_is_idempotent_and_blocks_claim(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let alice = client(&test.s, &test.probe.f, "alice");
    test.probe.f.inject(CancelTask, Fault::LostReply);
    assert_eq!(
        alice.cancel("task-1").await.err(),
        Some(ClientError::Timeout)
    );
    assert_eq!(
        alice.task("task-1").await.unwrap().status,
        TaskState::Cancelled
    );
    assert_eq!(
        alice.cancel("task-1").await.unwrap().status,
        TaskState::Cancelled
    );
    assert_eq!(test.run(&Policy::default()).await.unwrap(), None);
    assert_eq!(test.calls(), (0, 0, 0));
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.audit_events WHERE event_type='run_cancelled'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(n, 1);
}

enum Pause {
    Revalidation,
    Tool,
    Answer,
}
struct Paused {
    inner: Probe,
    after: Pause,
    reached: Arc<Notify>,
    resume: Arc<Notify>,
}

impl Transport for Paused {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: Request<Vec<u8>>,
    ) -> Result<Reply, ClientError> {
        let body: Value = serde_json::from_slice(req.body()).unwrap_or_default();
        let stop = match self.after {
            Pause::Revalidation => {
                body["method"] == "tools/list" && self.inner.f.attempts(Chat) == 1
            }
            Pause::Tool => body["method"] == "tools/call",
            Pause::Answer => {
                req.uri() == "/v1/chat/completions" && self.inner.f.attempts(Chat) == 1
            }
        };
        let reply = self.inner.send(grant, gateway, req).await?;
        if stop {
            // The gateway committed its action, but the worker has no reply yet.
            self.reached.notify_one();
            self.resume.notified().await;
        }
        Ok(reply)
    }
}

impl Scenario {
    async fn pause(
        &self,
        after: Pause,
    ) -> (Arc<Notify>, JoinHandle<Result<Option<Outcome>, Error>>) {
        let reached = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let transport = Paused {
            inner: self.probe.clone(),
            after,
            reached: reached.clone(),
            resume: resume.clone(),
        };
        let runtime = Runtime {
            pool: self.s.app.clone(),
            security: |reason| panic!("unexpected alarm {reason:?}"),
        };
        let worker = tokio::spawn(async move {
            runtime
                .run_fixture(Uuid::from_u128(123), transport, &Policy::default())
                .await
        });
        timeout(Duration::from_secs(5), reached.notified())
            .await
            .unwrap();
        (resume, worker)
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn cancel_during_revalidation_prevents_tool_dispatch(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let alice = client(&test.s, &test.probe.f, "alice");
    let (resume, worker) = test.pause(Pause::Revalidation).await;
    assert_eq!(
        alice.cancel("task-1").await.unwrap().status,
        TaskState::CancelRequested
    );
    resume.notify_one();
    assert_eq!(worker.await.unwrap().unwrap(), Some(Err(Stop::Cancelled)));
    assert_eq!(
        alice.task("task-1").await.unwrap().status,
        TaskState::Cancelled
    );
    assert_eq!(test.calls(), (1, 0, 0));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v08_cancel_in_flight_waits_for_read_and_stops_next_turn(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let alice = client(&test.s, &test.probe.f, "alice");
    let (resume, worker) = test.pause(Pause::Tool).await;
    assert_eq!(
        alice.task("task-1").await.unwrap().status,
        TaskState::Working
    );
    assert_eq!(
        alice.cancel("task-1").await.unwrap().status,
        TaskState::CancelRequested
    );
    assert_eq!(
        alice.task("task-1").await.unwrap().status,
        TaskState::CancelRequested
    );
    resume.notify_one();
    assert_eq!(worker.await.unwrap().unwrap(), Some(Err(Stop::Cancelled)));
    let cancelled = alice.task("task-1").await.unwrap();
    assert_eq!(cancelled.status, TaskState::Cancelled);
    assert_eq!(cancelled.answer, None);
    assert_eq!(test.calls(), (1, 1, 1));
    let resolved: String =
        sqlx::query_scalar("SELECT state FROM irminsul.steps WHERE action='read'")
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(resolved, "completed");
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v08_confirmed_completion_wins_over_cancellation_and_stale_writes(owner: PgPool) {
    use executor::Journal;
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let alice = client(&test.s, &test.probe.f, "alice");
    let (resume, worker) = test.pause(Pause::Answer).await;
    let mut stale: Lease = sqlx::query_as(
        "SELECT r.id AS run_id,r.runtime_task_id,t.platform_task_id,t.subject_id AS subject,
         t.version_id,t.environment,t.deployment,'' AS input,r.state_version,r.lease_owner,
         r.lease_epoch,0::bigint AS remaining_ms,0::bigint AS queued_ms
         FROM irminsul.runs r JOIN irminsul.runtime_tasks t ON t.id=r.runtime_task_id",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(
        alice.cancel("task-1").await.unwrap().status,
        TaskState::CancelRequested
    );
    resume.notify_one();
    let answer = worker.await.unwrap().unwrap().unwrap().unwrap();
    assert!(answer.contains("src/retry.rs"));
    let q = Queue {
        pool: &test.s.app,
        service: &service(),
    };
    assert!(matches!(
        Execution::new(&q, &mut stale)
            .finish(&Err(Stop::Unconfirmed))
            .await,
        Err(Error::StaleRevision)
    ));
    assert_eq!(
        alice.cancel("task-1").await.unwrap().status,
        TaskState::Completed
    );
    assert_eq!(alice.task("task-1").await.unwrap().answer, Some(answer));
    assert_eq!(test.calls(), (2, 1, 1));
}

async fn expire_worker(owner: &PgPool) {
    sqlx::query("UPDATE irminsul.runs SET lease_until=clock_timestamp()-interval '1 second' WHERE state='running'")
        .execute(owner).await.unwrap();
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v08_killed_worker_leaves_one_unknown_read_and_a_durable_timeline(owner: PgPool) {
    use storage::delivery::{Delivery, Receipt, deliver_one};
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let alice = client(&test.s, &test.probe.f, "alice");
    let (_resume, worker) = test.pause(Pause::Tool).await;
    assert_eq!(test.calls(), (1, 1, 1));
    assert_eq!(
        alice.cancel("task-1").await.unwrap().status,
        TaskState::CancelRequested
    );
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    expire_worker(&owner).await;
    let q = Queue {
        pool: &test.s.app,
        service: &service(),
    };
    let (a, b) = tokio::join!(q.recover_one(), q.recover_one());
    let recovered: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
    assert_eq!(recovered.len(), 1);
    let run_id = recovered[0].to_string();
    assert_eq!(test.run(&Policy::default()).await.unwrap(), None);
    assert_eq!(
        alice.task("task-1").await.unwrap().status,
        TaskState::Unknown
    );
    assert_eq!(
        alice.cancel("task-1").await.unwrap().status,
        TaskState::Unknown
    );
    assert_eq!(test.calls(), (1, 1, 1));
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT action,state FROM irminsul.steps ORDER BY ordinal")
            .fetch_all(&owner)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            ("model".into(), "completed".into()),
            ("read".into(), "unknown".into())
        ]
    );

    // Reconstruct solely from the scoped delivery interface, without a trace client.
    sqlx::query(
        "INSERT INTO irminsul.project_roles VALUES ('demo','review','collector','delivery')",
    )
    .execute(&owner)
    .await
    .unwrap();
    let collector = Identity {
        actor: "collector".into(),
        ..service()
    };
    let mut events = Vec::new();
    loop {
        let delivered = deliver_one(&test.s.app, &collector, async |event| {
            let id = event.event_id;
            if event.service == "agent-runtime" {
                events.push(event);
            }
            Receipt::Durable(id)
        })
        .await
        .unwrap();
        if delivered == Delivery::Idle {
            break;
        }
        assert!(matches!(delivered, Delivery::Delivered(_)));
    }
    let names: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        names,
        [
            "task_admitted",
            "run_claimed",
            "model_intent",
            "step_resolved",
            "read_intent",
            "cancel_requested",
            "cancel_checked",
            "step_resolved",
            "run_unknown",
            "task_queried",
            "cancel_checked"
        ]
    );
    assert!(
        events
            .windows(2)
            .all(|pair| pair[0].source_sequence < pair[1].source_sequence)
    );
    assert_eq!(events[2].operation_id, events[3].operation_id);
    assert_eq!(events[4].operation_id, events[7].operation_id);
    assert_ne!(events[2].operation_id, events[4].operation_id);
    assert_eq!(events[7].outcome, "unknown");
    assert_eq!(events[7].reason_code, "worker_lost");
    for e in &events {
        assert_eq!(e.task_id.as_deref(), Some("task-1"));
        assert_eq!(e.run_id.as_deref(), Some(run_id.as_str()));
        assert_eq!(e.version_id, Some(test.s.version));
        assert_eq!(e.delegated_subject.as_deref(), Some("alice"));
        if e.step.is_some() {
            assert_eq!(e.attempt, Some(1));
            assert!(Uuid::parse_str(e.operation_id.as_ref().unwrap()).is_ok());
        }
        if std::env::var("OTEL_TRACES_EXPORTER").as_deref() == Ok("none") {
            println!(
                "audit {} +{}us {} {} {} step={}",
                e.source_sequence,
                e.recorded_at_micros - events[0].recorded_at_micros,
                e.event_type,
                e.reason_code,
                e.outcome,
                e.step.unwrap_or(0)
            );
        }
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn query_reconciles_expired_attempt_and_late_worker_cannot_return_answer(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let alice = client(&test.s, &test.probe.f, "alice");
    let (resume, worker) = test.pause(Pause::Answer).await;
    expire_worker(&owner).await;
    assert_eq!(
        alice.task("task-1").await.unwrap().status,
        TaskState::Unknown
    );
    resume.notify_one();
    assert!(matches!(worker.await.unwrap(), Err(Error::StaleRevision)));
    assert_eq!(test.run(&Policy::default()).await.unwrap(), None);
    assert_eq!(alice.task("task-1").await.unwrap().answer, None);
    assert_eq!(test.calls(), (2, 1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn interrupted_between_steps_never_replays_the_completed_model(owner: PgPool) {
    use executor::{Action, Journal};
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let q = Queue {
        pool: &test.s.app,
        service: &service(),
    };
    let mut lease = q.claim(Uuid::from_u128(99)).await.unwrap().unwrap();
    let mut journal = Execution::new(&q, &mut lease);
    journal.intent(1, Action::Model).await.unwrap();
    journal.completed().await.unwrap();
    expire_worker(&owner).await;
    assert_eq!(test.run(&Policy::default()).await.unwrap(), None);
    let alice = client(&test.s, &test.probe.f, "alice");
    assert_eq!(
        alice.task("task-1").await.unwrap().status,
        TaskState::Failed
    );
    assert_eq!(test.calls(), (0, 0, 0));
    let reason: String = sqlx::query_scalar(
        "SELECT reason_code FROM irminsul.audit_events WHERE event_type='run_failed'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(reason, "interrupted");
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn cancellation_and_result_query_fail_closed_on_audit_outage(owner: PgPool) {
    let test = Scenario::new(&owner, DRAFT, PR).await;
    let alice = client(&test.s, &test.probe.f, "alice");
    sqlx::query("REVOKE INSERT ON irminsul.audit_events FROM irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(
        alice.cancel("task-1").await.err(),
        Some(ClientError::Unavailable)
    );
    sqlx::query("GRANT INSERT ON irminsul.audit_events TO irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(
        alice.task("task-1").await.unwrap().status,
        TaskState::Submitted
    );
    test.run(&Policy::default())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    sqlx::query("REVOKE INSERT ON irminsul.audit_events FROM irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(
        alice.task("task-1").await.err(),
        Some(ClientError::Unavailable)
    );
    assert!(matches!(
        test.s.failures.lock().unwrap().as_slice(),
        [
            a2a::Failure::StorageUnavailable,
            a2a::Failure::StorageUnavailable
        ]
    ));
}
