#[path = "routing.rs"]
mod routing;
use super::*;

pub(in super::super) struct Control {
    pub(in super::super) f: Fixture,
    addr: String,
}

impl Control {
    pub(in super::super) async fn new(t: &Test) -> Self {
        let f = Fixture::default();
        f.observe_runtime_card(pr::fixture_card(target().address, t.version));
        let addr = serve(f.management().merge(f.agent())).await;
        Self { f, addr }
    }

    pub(in super::super) async fn run(&self, t: &Test, job: Uuid) -> Result<String, ()> {
        let result = invoke(
            &t.pool,
            BIND,
            &["dispatch-target-fixture", &job.to_string()],
            &self.addr,
        )
        .await?;
        assert_eq!(result["jobId"], job.to_string());
        Ok(result["status"].as_str().unwrap().to_owned())
    }

    pub(in super::super) async fn activate(&self, t: &Test, job: Uuid, n: u32) {
        self.f
            .observe_runtime_card(pr::fixture_card(target().address, t.version));
        assert_eq!(self.run(t, job).await.unwrap(), "pending");
        for node in contracts::rollout::NODES {
            self.f.report_node(&format!("target-{n}"), node, true);
        }
        assert_eq!(self.run(t, job).await.unwrap(), "completed");
    }
}

pub(in super::super) async fn queue_target(t: &Test, api: &Router, n: u128) -> Uuid {
    let review = get(api, &comparison(t), 200).await;
    let (code, job) = post(api.clone(), &release(t), n, Some(request(&review))).await;
    assert_eq!(code, 202);
    job["releaseId"].as_str().unwrap().parse().unwrap()
}

async fn state(api: &Router, job: Uuid) -> Value {
    get(api, &format!("{LIST}/{job}"), 200).await
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v12_reconcile_every_lost_write_and_observe_matching_smoke(owner: PgPool) {
    let t = tested(&owner).await;
    let api = routes(&t, actor("publisher"), target());
    let job = queue_target(&t, &api, 100).await;
    let c = Control::new(&t).await;
    assert!(dispatch(&t.pool, job, &c.addr).await.is_err());
    for (op, phase) in [
        (Register, "register"),
        (LookupRegistration, "register"),
        (Validate, "validate"),
        (Publish, "publish"),
    ] {
        c.f.inject(
            op,
            if op == LookupRegistration {
                Fault::Timeout
            } else {
                Fault::LostReply
            },
        );
        assert_eq!(c.run(&t, job).await.unwrap(), "unknown");
        let status = state(&api, job).await;
        assert_eq!(status["phase"], phase);
        assert_eq!(status["deployment"], "pending");
    }
    assert_eq!(c.run(&t, job).await.unwrap(), "pending");
    c.f.report_node("target-1", "node-a", true);
    assert_eq!(c.run(&t, job).await.unwrap(), "pending");
    c.f.report_node("target-1", "node-b", true);
    c.f.inject(Status, Fault::Timeout);
    assert_eq!(c.run(&t, job).await.unwrap(), "pending");
    assert_eq!(state(&api, job).await["nodes"], json!(["node-a"]));
    assert_eq!(c.f.attempts(Smoke), 0);
    c.f.inject(Smoke, Fault::LostReply);
    assert_eq!(c.run(&t, job).await.unwrap(), "unknown");
    let status = state(&api, job).await;
    assert_eq!(status["nodes"], json!(contracts::rollout::NODES));
    assert_eq!(status["deployment"], "pending");
    assert!(status["smokeTask"].is_null());
    for _ in 0..2 {
        assert_eq!(c.run(&t, job).await.unwrap(), "completed");
    }
    for op in [Register, Validate, Publish, Smoke, LookupSmoke] {
        assert_eq!(c.f.attempts(op), 1);
    }
    assert_eq!(c.f.attempts(LookupRegistration), 2);
    let active = state(&api, job).await;
    assert_eq!(active["deployment"], "active");
    assert_eq!(active["smokeTask"], format!("smoke-{job}"));
    assert_eq!(active["registrationId"], "target-1");
    assert_eq!(active["revision"], 1);
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM irminsul.audit_events JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
      WHERE environment='target-fixture' AND event_type='rollout_reconcile' AND release_id=$1")
      .bind(job.to_string()).fetch_one(&owner).await.unwrap();
    assert_eq!(count, 5);
    sqlx::query("UPDATE irminsul.release_jobs SET registration_id='another-target' WHERE id=$1")
        .bind(job)
        .execute(&owner)
        .await
        .unwrap();
    get(&api, &format!("{LIST}/{job}"), 409).await;
    sqlx::query("UPDATE irminsul.release_jobs SET registration_id='target-1',receipts=jsonb_set(receipts,'{1,digest}','\"wrong\"') WHERE id=$1")
        .bind(job).execute(&owner).await.unwrap();
    get(&api, &format!("{LIST}/{job}"), 409).await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v12_nack_blocks_permanently_before_smoke(owner: PgPool) {
    let t = tested(&owner).await;
    let api = routes(&t, actor("publisher"), target());
    let job = queue_target(&t, &api, 100).await;
    let c = Control::new(&t).await;
    assert_eq!(c.run(&t, job).await.unwrap(), "pending");
    c.f.report_node("target-1", "node-a", true);
    c.f.report_node("target-1", "node-b", false);
    for _ in 0..2 {
        assert_eq!(c.run(&t, job).await.unwrap(), "blocked");
    }
    let blocked = state(&api, job).await;
    assert_eq!(blocked["deployment"], "blocked");
    assert_eq!(blocked["rejectedNodes"], json!(["node-b"]));
    assert_eq!(blocked["nodes"], json!(["node-a"]));
    assert_eq!(c.f.attempts(Smoke), 0);
    assert_eq!(c.f.attempts(Register), 1);
}

pub(in super::super) async fn second_version(owner: &PgPool, first: &Test) -> Test {
    let v: Uuid = sqlx::query_scalar("SELECT id FROM irminsul.versions WHERE version=2")
        .fetch_one(owner)
        .await
        .unwrap();
    tested_version(first, v, 2).await
}

pub(in super::super) async fn tested_version(first: &Test, v: Uuid, registration: u128) -> Test {
    let who = actor("publisher");
    let s = store(&first.pool, &who);
    let base = 100 * (registration + 1);
    let approval = approve(&s, v, base + 1).await;
    let Receipt::Queued(job) = s.apply(v, queue(approval, base + 2)).await.unwrap() else {
        panic!()
    };
    let t = Test::bind(first.pool.clone(), v, job, first.f.clone()).await;
    assert_eq!(dispatch(&t.pool, job, &t.admin).await.unwrap(), "pending");
    for node in contracts::rollout::NODES {
        t.f.report_node(&format!("registration-{registration}"), node, true);
    }
    assert_eq!(dispatch(&t.pool, job, &t.admin).await.unwrap(), "preview");
    let (code, handle) = post(
        t.studio(actor("alice")),
        &format!("/api/v1/versions/{v}/previews"),
        base + 3,
        None,
    )
    .await;
    assert_eq!(code, 202);
    let id = handle["previewId"].as_str().unwrap().parse().unwrap();
    assert_eq!(t.submit(id, base + 4).await.0, 202);
    runs::execute(&t, true).await;
    t
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn rollback_needs_prior_release_and_fresh_approval_then_drains_previous(owner: PgPool) {
    let a = tested(&owner).await;
    let api = routes(&a, actor("publisher"), target());
    let first = queue_target(&a, &api, 100).await;
    let c = Control::new(&a).await;
    c.activate(&a, first, 1).await;
    let path = format!("{LIST}/{first}/rollback");
    let body = |review: &Value| {
        let mut body = request(review);
        body["versionId"] = json!(a.version);
        body
    };
    let stale = body(&get(&api, &comparison(&a), 200).await);
    assert_eq!(
        post(api.clone(), &path, 110, Some(stale.clone())).await.0,
        409
    );
    let b = second_version(&owner, &a).await;
    let second = queue_target(&b, &api, 101).await;
    c.activate(&b, second, 2).await;
    assert_eq!(state(&api, first).await["deployment"], "draining");
    let review = get(&api, &comparison(&a), 200).await;
    assert_eq!(review["manifest"]["action"], "rollback_fixture");
    assert_eq!(review["manifest"]["rollbackOf"], first.to_string());
    assert_eq!(
        review["manifest"]["baseline"]["versionId"],
        b.version.to_string()
    );
    assert_eq!(post(api.clone(), &path, 111, Some(stale)).await.0, 409);
    assert_eq!(
        post(api.clone(), &release(&a), 112, Some(request(&review)))
            .await
            .0,
        409
    );
    let prior = body(&review);
    assert_eq!(
        post(
            api.clone(),
            &format!("{LIST}/{second}/rollback"),
            113,
            Some(prior.clone())
        )
        .await
        .0,
        409
    );
    let (code, job) = post(api.clone(), &path, 114, Some(prior.clone())).await;
    assert_eq!(code, 202);
    let rollback = job["releaseId"].as_str().unwrap().parse().unwrap();
    assert_ne!(rollback, first);
    assert_eq!(job["action"], "rollback_fixture");
    assert_eq!(state(&api, second).await["deployment"], "active");
    c.activate(&a, rollback, 3).await;
    assert_eq!(state(&api, second).await["deployment"], "draining");
    assert_eq!(state(&api, first).await["revision"], 1);
    let restored = state(&api, rollback).await;
    assert_eq!(restored["deployment"], "active");
    assert_eq!(restored["revision"], 3);
    assert_eq!(restored["versionId"], a.version.to_string());
    assert_eq!(post(api, &path, 114, Some(prior)).await, (202, restored));
    assert_eq!(c.f.attempts(Register), 3);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v12_recheck_target_actor_grants_and_expiry_before_dispatch(owner: PgPool) {
    let t = tested(&owner).await;
    let api = routes(&t, actor("publisher"), target());
    let job = queue_target(&t, &api, 100).await;
    let c = Control::new(&t).await;
    let who = actor("publisher");
    let peer = actor("peer");
    let mut changed = target();
    changed.image.push_str("-changed");
    assert!(
        store(&t.pool, &who)
            .claim_for(job, Some(&changed))
            .await
            .is_err()
    );
    assert!(
        store(&t.pool, &peer)
            .claim_for(job, Some(&target()))
            .await
            .is_err()
    );
    let revoke = "DELETE FROM irminsul.connection_grants WHERE connection_id='00000000-0000-0000-0000-000000000003' AND actor_id='publisher'";
    sqlx::query(revoke).execute(&owner).await.unwrap();
    assert!(c.run(&t, job).await.is_err());
    sqlx::raw_sql("INSERT INTO irminsul.connection_grants VALUES ('demo','review','publisher','00000000-0000-0000-0000-000000000003');
      UPDATE irminsul.approvals SET approved_at=now()-interval '2 minutes',expires_at=now()-interval '1 minute' WHERE action='promote_fixture'")
      .execute(&owner).await.unwrap();
    assert!(c.run(&t, job).await.is_err());
    assert_eq!(c.f.attempts(Register), 0);
    assert_eq!(state(&api, job).await["state"], "queued");
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v12_reject_failed_smoke_after_matching_nodes(owner: PgPool) {
    let t = tested(&owner).await;
    let api = routes(&t, actor("publisher"), target());
    let job = queue_target(&t, &api, 100).await;
    let c = Control::new(&t).await;
    assert_eq!(c.run(&t, job).await.unwrap(), "pending");
    for node in contracts::rollout::NODES {
        c.f.report_node("target-1", node, true);
    }
    c.f.inject(Smoke, Fault::Denied);
    assert_eq!(c.run(&t, job).await.unwrap(), "blocked");
    let result = state(&api, job).await;
    assert_eq!(result["nodes"], json!(contracts::rollout::NODES));
    assert_eq!(result["deployment"], "blocked");
    assert!(result["smokeTask"].is_null());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v12_smoke_outbox_failure_rolls_back_activation_and_recovers_by_lookup(owner: PgPool) {
    let t = tested(&owner).await;
    let api = routes(&t, actor("publisher"), target());
    let job = queue_target(&t, &api, 100).await;
    let c = Control::new(&t).await;
    assert_eq!(c.run(&t, job).await.unwrap(), "pending");
    for node in contracts::rollout::NODES {
        c.f.report_node("target-1", node, true);
    }
    sqlx::raw_sql("CREATE FUNCTION break_smoke() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
        BEGIN
          IF EXISTS (SELECT FROM irminsul.audit_events e WHERE e.event_id=NEW.event_id
              AND e.environment='target-fixture' AND e.event_type='rollout_result'
              AND e.reason_code='smoke' AND e.outcome='completed') THEN
              RAISE EXCEPTION 'simulated outage';
          END IF;
          RETURN NEW;
        END $$;
        CREATE TRIGGER break_smoke BEFORE INSERT ON irminsul.outbox FOR EACH ROW EXECUTE FUNCTION break_smoke()")
        .execute(&owner).await.unwrap();
    assert!(c.run(&t, job).await.is_err());
    let status = state(&api, job).await;
    assert_eq!(status["state"], "running");
    assert_eq!(status["deployment"], "pending");
    assert!(status["smokeTask"].is_null());
    assert!(c.run(&t, job).await.is_err());
    sqlx::query("DROP TRIGGER break_smoke ON irminsul.outbox")
        .execute(&owner)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE irminsul.release_jobs SET lease_until=now()-interval '1 minute' WHERE id=$1",
    )
    .bind(job)
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(c.run(&t, job).await.unwrap(), "completed");
    assert_eq!(state(&api, job).await["deployment"], "active");
    assert_eq!(c.f.attempts(Smoke), 1);
    assert_eq!(c.f.attempts(LookupSmoke), 1);
}
