//! Real approval, sandbox smoke, target cutover and signed tasks on the
//! fixture gateways. Neither staged bytes nor raw files enter a public card.
use super::*;
use definition::Snapshot;
use storage::skill_drafts::SkillStore;

const PACKAGE: &str = include_str!("../../../../spec/fixtures/skills/code-review.json");
const NAME: &str = "code-review";
const A: &str = "1.2.0";
const B: &str = "1.3.0";

async fn admit(pool: &PgPool, version: &str, n: u128) {
    let author = SkillStore {
        pool,
        identity: &actor("alice"),
    };
    let peer = SkillStore {
        pool,
        identity: &actor("peer"),
    };
    let body = PACKAGE.replace(A, version).replace(
        "Check the attempt limit.",
        &format!("Guidance for {version}."),
    );
    let head = if version == A {
        author.create(key(n), body.as_bytes()).await
    } else {
        author.update(NAME, 1, key(n), body.as_bytes()).await
    }
    .unwrap();
    let mut input = json!({"digest":head.digest,"revision":head.revision});
    let s = author
        .submit(NAME, key(n + 1), input.to_string().as_bytes())
        .await
        .unwrap();
    input["decision"] = json!("approve");
    peer.decide(s.submission_id, key(n + 2), input.to_string().as_bytes())
        .await
        .unwrap();
}

async fn withdraw(pool: &PgPool, version: &str) {
    let maint = SkillStore {
        pool,
        identity: &actor("maint"),
    };
    let release = maint.release(NAME, version, true).await.unwrap().release;
    let request = json!({"releaseId":release.id,"digest":release.head.digest,"reason":"Withdraw this package"});
    maint
        .revoke(NAME, version, key(998), request.to_string().as_bytes())
        .await
        .unwrap();
}

fn doc(version: &str) -> String {
    let mut agent = serde_json::to_value(definition::parse_draft(YAML).unwrap()).unwrap();
    agent["apiVersion"] = json!("irminsul.celestia.dev/v1.1");
    agent["spec"]["skillBindings"] = json!([{"name":NAME,"version":version}]);
    agent.to_string()
}

async fn prepared(owner: &PgPool) -> Test {
    let pool = provision(owner).await;
    Test::grant_access(owner).await;
    grants(owner).await;
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES ('demo','review','maint','skill_maintainer'),
        ('demo','review','peer','skill_reviewer')",
    )
    .execute(owner)
    .await
    .unwrap();
    admit(&pool, A, 800).await;
    let drafts = DraftStore {
        pool: &pool,
        identity: &actor("alice"),
    };
    let head = drafts.create("agent-a", &doc(A)).await.unwrap();
    let v = drafts
        .freeze("first", head, &pr::fixture_catalog(), &Policy::default())
        .await
        .unwrap()
        .version_id;
    let who = actor("publisher");
    let s = store(&pool, &who);
    let (_, manifest) = review(&s, v).await;
    assert!(
        manifest["diff"]["changedDefinitionFields"]
            .as_array()
            .unwrap()
            .contains(&json!("skillBindings"))
    );
    let text = manifest.to_string();
    for private in [NAME, "SKILL.md", "Guidance for"] {
        assert!(!text.contains(private));
    }
    let approval = approve(&s, v, 1).await;
    let Receipt::Queued(job) = s.apply(v, queue(approval, 2)).await.unwrap() else {
        panic!()
    };
    let t = Test::bind(pool, v, job, Fixture::default()).await;
    t.ready().await;
    t
}

async fn tested_a(owner: &PgPool) -> Test {
    let t = prepared(owner).await;
    let (id, _) = t.open().await;
    assert_eq!(t.submit(id, 90).await.0, 202);
    runs::execute(&t, true).await;
    t
}

fn probe(f: &Fixture) -> Probe {
    Probe {
        fixture: f.clone(),
        pause: Pause::default(),
        inputs: Default::default(),
    }
}

async fn observe(pool: &PgPool, f: &Fixture, version: &str, id: u128) -> Value {
    let captured = probe(f);
    captured.pause.resume.notify_one();
    assert!(
        execute(pool.clone(), captured.clone(), id)
            .await
            .contains("from five to three")
    );
    let inputs = captured.inputs.lock().unwrap();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].1[0], inputs[1].1[0]);
    let system = &inputs[0].1[0];
    let text = system["content"].as_str().unwrap();
    assert!(text.contains(&format!("Guidance for {version}.")));
    assert!(text.contains("SKILL.md") && text.contains("references/checklist.md"));
    assert!(!text.contains(if version == A { B } else { A }));
    system.clone()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k06_active_pins_survive_upgrade_and_approved_rollback(owner: PgPool) {
    let a = tested_a(&owner).await;
    let api = routes(&a, actor("publisher"), target());
    let control = Control::new(&a).await;
    let client = user(&gateway(&a.pool, &control.f), "alice");
    let first = queue_target(&a, &api, 401).await;
    control.activate(&a, first, 1).await;
    admit(&a.pool, B, 804).await;
    let author = SkillStore {
        pool: &a.pool,
        identity: &actor("alice"),
    };
    assert!(matches!(
        author.update(NAME, 2, key(820), PACKAGE.as_bytes()).await,
        Err(Error::VersionReserved)
    ));
    client.submit(pr::AGENT, PR, "original").await.unwrap();
    let original = observe(&a.pool, &control.f, A, 501).await;

    let b = upgrade(&a).await;
    let second = queue_target(&b, &api, 402).await;
    control.activate(&b, second, 2).await;
    client.submit(pr::AGENT, PR, "upgraded").await.unwrap();
    observe(&a.pool, &control.f, B, 502).await;
    withdraw(&a.pool, B).await;
    assert!(current(&a.pool).await.is_none());
    assert!(client.submit(pr::AGENT, PR, "no-fallback").await.is_err());
    let restored = restore(&a, &api, first).await;
    control.activate(&a, restored, 3).await;
    assert_eq!(current(&a.pool).await.unwrap().version_id, a.version);
    client.submit(pr::AGENT, PR, "restored").await.unwrap();
    assert_eq!(original, observe(&a.pool, &control.f, A, 503).await);
    let events:i64=sqlx::query_scalar("SELECT count(*) FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
        WHERE event_type='skill_rollback' AND version_id=$1 AND operation_id=$2 AND skill_version='1.2.0'")
        .bind(a.version).bind(restored.to_string()).fetch_one(&owner).await.unwrap();
    assert_eq!(events, 1);
}

// A task-local cache cannot authorize another claim, including a fresh
// lease on exactly the same run. Only pre-intent work may be reclaimed.
#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k07_old_cache_reclaim_and_revocation_fail_closed(owner: PgPool) {
    let t = prepared(&owner).await;
    let (preview, _) = t.open().await;
    assert_eq!(t.submit(preview, 91).await.0, 202);
    let q = Queue {
        pool: &t.pool,
        service: &agent_runtime::service(),
    };
    let first = q.claim(key(300)).await.unwrap().unwrap();
    let version = DraftStore {
        pool: &t.pool,
        identity: q.service,
    }
    .version(first.version_id)
    .await
    .unwrap();
    let snapshot = Snapshot::restore(
        &q.service.scope,
        version.content.get(),
        &version.reference.digest,
    )
    .unwrap();
    let cache = q.load_skills(&first, &snapshot).await.unwrap().unwrap();
    assert!(
        !q.active(first.run_id, first.lease_owner, first.lease_epoch)
            .await
            .unwrap()
    );
    assert!(
        q.active_with_skills(
            first.run_id,
            first.lease_owner,
            first.lease_epoch,
            Some(&cache)
        )
        .await
        .unwrap()
    );
    sqlx::query(
        "UPDATE irminsul.runs SET lease_until=clock_timestamp()-interval '1 second' WHERE id=$1",
    )
    .bind(first.run_id)
    .execute(&owner)
    .await
    .unwrap();
    let next = q.claim(key(300)).await.unwrap().unwrap();
    assert_eq!(first.run_id, next.run_id);
    assert_ne!(first.lease_epoch, next.lease_epoch);
    assert!(
        !q.active_with_skills(
            next.run_id,
            next.lease_owner,
            next.lease_epoch,
            Some(&cache)
        )
        .await
        .unwrap()
    );
    assert!(q.load_skills(&first, &snapshot).await.is_err());
    let fresh = q.load_skills(&next, &snapshot).await.unwrap().unwrap();
    assert_eq!(t.submit(preview, 92).await.0, 202);
    withdraw(&t.pool, A).await;
    assert!(q.load_skills(&next, &snapshot).await.is_err());
    assert!(matches!(
        fresh.instructions(&q, &snapshot).await,
        Err(Error::Forbidden)
    ));
    assert!(
        !q.active_with_skills(
            next.run_id,
            next.lease_owner,
            next.lease_epoch,
            Some(&fresh)
        )
        .await
        .unwrap()
    );
    assert!(q.claim(key(301)).await.unwrap().is_none());
    assert_ne!(t.submit(preview, 93).await.0, 202);
    let author = SkillStore {
        pool: &t.pool,
        identity: &actor("alice"),
    };
    assert!(matches!(
        author.update(NAME, 1, key(851), PACKAGE.as_bytes()).await,
        Err(Error::VersionReserved)
    ));
    let maint = SkillStore {
        pool: &t.pool,
        identity: &actor("maint"),
    };
    let impact = maint.impact(NAME, A, None).await.unwrap();
    assert_eq!(impact.bindings[0].consumer_version_id, t.version);
    assert_eq!(impact.bindings[0].deployment_ids, [preview]);
    assert!(matches!(
        store(&t.pool, &actor("publisher"))
            .apply(t.version, Request::Review)
            .await,
        Err(Error::Forbidden)
    ));
    let counts:(i64,i64,i64,i64,i64)=sqlx::query_as(
        "SELECT count(*) FILTER (WHERE event_type='skill_loaded'),
         count(*) FILTER (WHERE event_type='skill_dispatch_denied'),
         count(*) FILTER (WHERE event_type='skill_load_denied'),
         count(*) FILTER (WHERE event_type='run_cancelled' AND reason_code='skill_revoked'),
         count(*) FILTER (WHERE row_to_json(e)::text ~ 'SKILL.md|Guidance for|checklist.md')
         FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
         WHERE version_id=$1 AND skill_name='code-review' AND skill_version='1.2.0' AND run_id IS NOT NULL")
        .bind(t.version).fetch_one(&owner).await.unwrap();
    assert_eq!(counts, (2, 3, 2, 2, 0));
    assert_eq!(t.f.attempts(Chat) + t.f.attempts(CallTool), 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k07_revoke_during_read_stops_cached_next_turn(owner: PgPool) {
    let a = tested_a(&owner).await;
    let api = routes(&a, actor("publisher"), target());
    let control = Control::new(&a).await;
    let client = user(&gateway(&a.pool, &control.f), "alice");
    let job = queue_target(&a, &api, 404).await;
    control.activate(&a, job, 1).await;
    let id = client.submit(pr::AGENT, PR, "held-read").await.unwrap().id;
    let capture = probe(&control.f);
    let worker = Runtime {
        pool: a.pool.clone(),
        security: |reason| panic!("alarm {reason:?}"),
    };
    let wire = capture.clone();
    let pending = tokio::spawn(async move {
        worker
            .run_target_fixture(key(420), wire, &Policy::default())
            .await
            .unwrap()
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(6), capture.pause.reached.notified())
        .await
        .unwrap();
    withdraw(&a.pool, A).await;
    assert_eq!(
        client.task(&id).await.unwrap().status,
        TaskState::CancelRequested
    );
    assert!(current(&a.pool).await.is_none());
    let impacted = SkillStore {
        pool: &a.pool,
        identity: &actor("maint"),
    }
    .impact(NAME, A, None)
    .await
    .unwrap();
    assert_eq!(impacted.bindings[0].deployment_ids.len(), 2);
    capture.pause.resume.notify_one();
    assert!(pending.await.unwrap().is_err());
    assert_eq!(client.task(&id).await.unwrap().status, TaskState::Cancelled);
    assert_eq!(control.f.attempts(Chat), 1);
    assert_eq!(control.f.upstream_reads(), 1);
    assert!(client.submit(pr::AGENT, PR, "missing").await.is_err());
    let attempted:(i64,i64)=sqlx::query_as("SELECT count(*),count(*) FILTER(WHERE s.state='completed')
        FROM irminsul.steps s JOIN irminsul.runs r ON r.id=s.run_id
        JOIN irminsul.runtime_tasks t ON t.id=r.runtime_task_id WHERE t.environment='target-fixture'")
        .fetch_one(&owner).await.unwrap();
    assert_eq!(attempted, (2, 2));
}

#[derive(Clone, Copy)]
enum Boundary {
    BeforeRead,
    ReadSent,
    FinalAnswer,
}

struct HoldReply {
    fixture: Fixture,
    boundary: Boundary,
    pause: Pause,
}

impl Transport for HoldReply {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: HttpRequest<Vec<u8>>,
    ) -> Result<Reply, ClientError> {
        let rpc: Value = serde_json::from_slice(req.body()).unwrap_or_default();
        let hold = match self.boundary {
            Boundary::BeforeRead => {
                rpc["method"] == "tools/list" && self.fixture.attempts(Chat) == 1
            }
            Boundary::ReadSent => rpc["method"] == "tools/call",
            Boundary::FinalAnswer => {
                req.uri() == "/v1/chat/completions" && self.fixture.attempts(Chat) == 1
            }
        };
        let reply = Wire::Worker(self.fixture.clone())
            .send(grant, gateway, req)
            .await?;
        if hold {
            self.pause.reached.notify_one();
            self.pause.resume.notified().await;
        }
        Ok(reply)
    }
}

async fn interrupt(t: &Test, boundary: Boundary) {
    let (id, _) = t.open().await;
    assert_eq!(t.submit(id, 93).await.0, 202);
    let pause = Pause::default();
    let wire = HoldReply {
        fixture: t.f.clone(),
        boundary,
        pause: pause.clone(),
    };
    let worker = Runtime {
        pool: t.pool.clone(),
        security: |reason| panic!("alarm {reason:?}"),
    };
    let pending = tokio::spawn(async move {
        worker
            .run_fixture(key(789), wire, &Policy::default())
            .await
            .unwrap()
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(6), pause.reached.notified())
        .await
        .unwrap();
    withdraw(&t.pool, A).await;
    if matches!(boundary, Boundary::ReadSent) {
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
    } else {
        pause.resume.notify_one();
        assert!(pending.await.unwrap().is_err());
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k07_recheck_between_catalog_and_tool_send(owner: PgPool) {
    let t = prepared(&owner).await;
    interrupt(&t, Boundary::BeforeRead).await;
    assert_eq!((t.f.attempts(Chat), t.f.attempts(CallTool)), (1, 0));
    let row:(String,i64)=sqlx::query_as(
        "SELECT state,(SELECT count(*) FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
        WHERE event_type='skill_dispatch_denied' AND e.run_id=r.id::text) FROM irminsul.runs r")
        .fetch_one(&owner).await.unwrap();
    assert_eq!(row, ("cancelled".into(), 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k07_withdrawal_withholds_late_answer(owner: PgPool) {
    let t = prepared(&owner).await;
    interrupt(&t, Boundary::FinalAnswer).await;
    assert_eq!((t.f.attempts(Chat), t.f.attempts(CallTool)), (2, 1));
    let row:(String,i64,i64)=sqlx::query_as(
        "SELECT state,(SELECT count(*) FROM irminsul.checkpoints WHERE ordinal>0),
         (SELECT count(*) FROM irminsul.audit_events WHERE event_type='skill_result_denied') FROM irminsul.runs")
        .fetch_one(&owner).await.unwrap();
    assert_eq!(row, ("cancelled".into(), 0, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k07_reconcile_lost_read_once_after_revocation(owner: PgPool) {
    let t = prepared(&owner).await;
    interrupt(&t, Boundary::ReadSent).await;
    let run: Uuid = sqlx::query_scalar(
        "UPDATE irminsul.runs SET lease_until=clock_timestamp()-interval '1 second'
         WHERE cancel_requested AND state='running' RETURNING id",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    let q = Queue {
        pool: &t.pool,
        service: &agent_runtime::service(),
    };
    assert_eq!(q.recover_one().await.unwrap(), Some(run));
    assert_eq!(q.recover_one().await.unwrap(), None);
    assert!(q.claim(key(790)).await.unwrap().is_none());
    let row:(String,String,i64)=sqlx::query_as(
        "SELECT r.state,s.state,(SELECT count(*) FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
        WHERE event_type='step_resolved' AND operation_id=s.operation_id::text AND e.outcome='unknown')
        FROM irminsul.runs r JOIN irminsul.steps s ON s.run_id=r.id WHERE s.action='read'")
        .fetch_one(&owner).await.unwrap();
    assert_eq!(row, ("unknown".into(), "unknown".into(), 1));
    assert_eq!((t.f.attempts(Chat), t.f.upstream_reads()), (1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn skill_loader_rechecks_subject_access_and_release_bytes(owner: PgPool) {
    let t = prepared(&owner).await;
    let (preview, _) = t.open().await;
    assert_eq!(t.submit(preview, 94).await.0, 202);
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE tenant_id='demo' AND actor_id='alice' AND connection_id='00000000-0000-0000-0000-000000000001'").execute(&owner).await.unwrap();
    runs::execute(&t, false).await;
    sqlx::query("INSERT INTO irminsul.connection_grants VALUES('demo','review','alice','00000000-0000-0000-0000-000000000001')").execute(&owner).await.unwrap();
    assert_eq!(t.submit(preview, 95).await.0, 202);
    sqlx::query(
        "UPDATE irminsul.skill_releases SET content=decode('7b7d','hex'),
        digest='sha256:'||encode(sha256(decode('7b7d','hex')),'hex')",
    )
    .execute(&owner)
    .await
    .unwrap();
    runs::execute(&t, false).await;
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM irminsul.audit_events WHERE event_type='skill_load_denied' AND run_id IS NOT NULL")
        .fetch_one(&owner).await.unwrap();
    assert_eq!(count, 2);
    assert_eq!(t.f.attempts(Chat) + t.f.attempts(CallTool), 0);
}

async fn upgrade(a: &Test) -> Test {
    let d = DraftStore {
        pool: &a.pool,
        identity: &actor("alice"),
    };
    let agent = d.version(a.version).await.unwrap().reference.agent_id;
    let head = d
        .update(
            storage::drafts::Revision {
                agent_id: agent,
                revision: 1,
            },
            &doc(B),
        )
        .await
        .unwrap();
    let v = d
        .freeze("second", head, &pr::fixture_catalog(), &Policy::default())
        .await
        .unwrap()
        .version_id;
    tested_version(a, v, 2).await
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k06_no_rollback_to_withdrawn_pins_after_approval(owner: PgPool) {
    let a = tested_a(&owner).await;
    let api = routes(&a, actor("publisher"), target());
    let control = Control::new(&a).await;
    let first = queue_target(&a, &api, 401).await;
    control.activate(&a, first, 1).await;
    admit(&a.pool, B, 804).await;
    let b = upgrade(&a).await;
    let next = queue_target(&b, &api, 402).await;
    control.activate(&b, next, 2).await;
    let job = restore(&a, &api, first).await;
    withdraw(&a.pool, A).await;
    assert!(control.run(&a, job).await.is_err());
    assert_eq!(control.f.attempts(Register), 2);
    assert_eq!(current(&a.pool).await.unwrap().job_id, next);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn skill_tool_denial_stops_before_model_or_read(owner: PgPool) {
    let t = prepared(&owner).await;
    let (preview, _) = t.open().await;
    assert_eq!(t.submit(preview, 96).await.0, 202);
    let worker = Runtime {
        pool: t.pool.clone(),
        security: |reason| panic!("alarm {reason:?}"),
    };
    let mut policy = Policy::default();
    policy.limits.max_tool_calls = 0;
    assert!(
        worker
            .run_fixture(key(710), Wire::Worker(t.f.clone()), &policy)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(t.submit(preview, 97).await.0, 202);
    t.f.revoke_read();
    runs::execute(&t, false).await;
    assert_eq!(t.f.attempts(Chat) + t.f.attempts(CallTool), 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k07_withdrawal_rolls_back_if_cancellation_evidence_fails(owner: PgPool) {
    let t = prepared(&owner).await;
    let (preview, _) = t.open().await;
    assert_eq!(t.submit(preview, 98).await.0, 202);
    let maint = SkillStore {
        pool: &t.pool,
        identity: &actor("maint"),
    };
    let release = maint.release(NAME, A, true).await.unwrap().release;
    let input=json!({"releaseId":release.id,"digest":release.head.digest,"reason":"Withdraw this package"}).to_string();
    sqlx::raw_sql(
        "CREATE FUNCTION fail_cancel() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'no cancellation evidence'; END $$;
        CREATE TRIGGER fail_cancel BEFORE INSERT ON irminsul.audit_events
        FOR EACH ROW WHEN (NEW.reason_code='skill_revoked') EXECUTE FUNCTION fail_cancel()",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(
        maint
            .revoke(NAME, A, key(998), input.as_bytes())
            .await
            .is_err()
    );
    assert!(maint.release(NAME, A, true).await.is_ok());
    let state: String = sqlx::query_scalar("SELECT state FROM irminsul.runs")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(state, "queued");
    sqlx::query("DROP TRIGGER fail_cancel ON irminsul.audit_events")
        .execute(&owner)
        .await
        .unwrap();
    withdraw(&t.pool, A).await;
    let state: String = sqlx::query_scalar("SELECT state FROM irminsul.runs")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(state, "cancelled");
}
