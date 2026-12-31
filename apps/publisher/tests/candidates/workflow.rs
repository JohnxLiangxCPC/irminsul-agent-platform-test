//! Studio and Publisher run under separate logins. All control-plane calls
//! use the real publisher binary and two isolated loopback fixture clients.
#[path = "workflow_portal.rs"]
mod portal;
use super::*;
use std::{sync::Arc, time::Duration};
use storage::releases::rollout::Progress;
use workflow_runtime::{Runtime, gateway::Sandbox};

const GUIDE: &str = include_str!("../../../../spec/fixtures/workflows/revise-guide.json");
const PR: &str = include_str!("../../../../spec/fixtures/workflows/pr-specialist.json");
const TARGET: &str = "127.0.0.1:8390";
fn target() -> publication::workflow::Target {
    publisher::workflow_target(TARGET.parse().unwrap())
}

struct Lab {
    worker_pool: PgPool,
    app: PgPool,
    worker: Arc<Runtime<Sandbox>>,
    management: String,
    f: Fixture,
}
impl Lab {
    async fn new(owner: &PgPool) -> Self {
        let app = provision(owner).await;
        sqlx::raw_sql("INSERT INTO irminsul.project_roles VALUES
            ('demo','review','workflow-runtime','workflow'),('demo','review','author','workflow_delegate');
            INSERT INTO irminsul.connections VALUES
            ('demo','review','00000000-0000-0000-0000-000000000003','target-fixture','secret://test/target');
            INSERT INTO irminsul.connection_grants VALUES
            ('demo','review','publisher','00000000-0000-0000-0000-000000000003')").execute(owner).await.unwrap();
        let worker = PgPool::connect_with(
            owner
                .connect_options()
                .as_ref()
                .clone()
                .username("irminsul_workflow")
                .password(&std::env::var("IRMINSUL_WORKFLOW_PASSWORD").unwrap()),
        )
        .await
        .unwrap();
        let f = Fixture::default();
        Self {
            app,
            worker_pool: worker.clone(),
            worker: Arc::new(
                Runtime::new(worker.clone(), Arc::new(Sandbox::new(worker)))
                    .await
                    .unwrap(),
            ),
            management: serve(f.management().merge(f.agent())).await,
            f,
        }
    }

    async fn api(&self, method: &str, path: &str, value: Value, n: u128, revision: i64) -> Value {
        let res = api::agents::router(self.app.clone())
            .layer(axum::Extension(actor("author")))
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/v1/workflows/{path}"))
                    .method(method)
                    .header("idempotency-key", key(n).to_string())
                    .header("if-match", format!("\"{revision}\""))
                    .header("content-type", "application/json")
                    .body(Body::from(value.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{path}");
        serde_json::from_slice(&to_bytes(res.into_body(), 524288).await.unwrap()).unwrap()
    }

    async fn freeze(&self, doc: &str, revision: i64) -> Uuid {
        let mut d: Value = serde_json::from_str(doc).unwrap();
        if revision > 1 {
            d["spec"]["nodes"]["writer"]["instructions"] =
                json!(format!("Private replacement {revision}."));
        }
        let path = format!("drafts/{}", d["metadata"]["name"].as_str().unwrap());
        let n = revision as u128;
        self.api("PUT", &path, d, n, revision - 1).await;
        let result = self
            .api(
                "POST",
                &format!("{path}/register"),
                Value::Null,
                n,
                revision,
            )
            .await;
        assert!(self.worker.studio([52; 32]).await.unwrap());
        serde_json::from_value(result["candidate"].clone()).unwrap()
    }

    async fn test(&self, id: Uuid, n: u128, pr: bool) -> Value {
        let input = if pr {
            json!({"number":123,"repository":"demo/review"})
        } else {
            json!({"brief":"private-test-input"})
        };
        self.preview(id, n, input).await
    }

    async fn preview(&self, id: Uuid, n: u128, input: Value) -> Value {
        let task = self
            .api(
                "POST",
                &format!("candidates/{id}/tests"),
                json!({"input":input,"scenario":"default"}),
                n,
                0,
            )
            .await;
        let path = format!("tests/{}", task["task_id"].as_str().unwrap());
        for _ in 0..60 {
            self.worker.studio([52; 32]).await.unwrap();
            self.worker.tick().await.unwrap();
            let view = self.api("GET", &path, Value::Null, 1, 0).await;
            if view["phase"] == "succeeded" {
                return view;
            }
            assert!(
                matches!(view["phase"].as_str(), Some("working" | "queued")),
                "{}",
                view["phase"]
            );
            tokio::time::sleep(Duration::from_millis(38)).await;
        }
        panic!("test did not complete")
    }

    async fn queue(&self, v: Uuid, n: u128) -> Uuid {
        let s = actor("publisher");
        let store = store(&self.app, &s);
        let review = store.review_workflow(v, &target()).await.unwrap();
        store
            .approve_workflow(v, &target(), review.digest(), expiry(), key(n))
            .await
            .unwrap()
    }
    async fn run(&self, job: Uuid) -> Result<String, ()> {
        let out = invoke(
            &self.app,
            BIND,
            &["dispatch-workflow-fixture", &job.to_string()],
            &self.management,
        )
        .await?;
        Ok(out["status"].as_str().unwrap().to_owned())
    }
    async fn verify(&self, job: Uuid) -> Result<Value, ()> {
        invoke(
            &self.app,
            BIND,
            &["verify-workflow-fixture", &job.to_string()],
            &self.management,
        )
        .await
    }
    fn card(&self, v: Uuid) {
        self.f
            .observe_runtime_card(contracts::rollout::workflow_card(target().address, v));
    }
    fn ack(&self, id: &str) {
        for node in contracts::rollout::NODES {
            self.f.report_node(id, node, true)
        }
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w04_publish_and_read_back_the_exact_tested_loop(owner: PgPool) {
    let h = Lab::new(&owner).await;
    let id = h.freeze(GUIDE, 1).await;
    let version = id.to_string();
    let review = ["review-workflow-fixture", &version];
    assert!(cli(&h.app, BIND, &review).await.is_err());
    let result = h.test(id, 10, false).await;
    assert_eq!(result["activity"]["visits"].as_array().unwrap().len(), 12);
    let bundle = store(&h.app, &actor("publisher"))
        .review_workflow(id, &target())
        .await
        .unwrap();
    let read = cli(&h.app, BIND, &review).await.unwrap();
    assert_eq!(read["manifest"], *bundle.manifest());
    assert_eq!(read["reviewDigest"], bundle.digest());
    for forbidden in [
        "private-test-input",
        "Recovery guide",
        "127.0.0.1",
        "instructions",
        "writer",
    ] {
        assert!(!read.to_string().contains(forbidden))
    }
    let digest = read["reviewDigest"].as_str().unwrap();
    let expires = expiry().to_string();
    let key = key(21).to_string();
    let cmd = ["approve-workflow-fixture", &version, digest, &expires, &key];
    let (one, two) = tokio::join!(cli(&h.app, BIND, &cmd), cli(&h.app, BIND, &cmd));
    let queued = one.unwrap();
    assert_eq!(queued, two.unwrap());
    let job = serde_json::from_value(queued["jobId"].clone()).unwrap();
    // A subsequent editor revision cannot change the approved version.
    h.freeze(GUIDE, 2).await;
    h.card(id);
    assert!(h.verify(job).await.is_err());
    assert_eq!(h.run(job).await.unwrap(), "pending");
    h.f.report_node("target-1", "node-a", true);
    assert_eq!(h.run(job).await.unwrap(), "pending");
    assert_eq!(h.f.attempts(Smoke), 0);
    h.f.report_node("target-1", "node-b", true);
    assert_eq!(h.run(job).await.unwrap(), "completed");
    let active = h.verify(job).await.unwrap();
    assert_eq!(active["status"], "active");
    assert_eq!(
        active["pin"],
        json!({"jobId":job,"versionId":id,"revision":1,
        "registrationId":"target-1","digest":read["manifest"]["definitionDigest"]})
    );
    assert_eq!(cli(&h.app, BIND, &cmd).await.unwrap(), queued);
    assert_eq!(h.f.attempts(LookupSmoke), 1);
    let counts:(i64,i64,i64)=sqlx::query_as("SELECT count(*),count(o.event_id),count(*) FILTER(WHERE event_type='workflow_approval')
        FROM irminsul.audit_events a LEFT JOIN irminsul.outbox o USING(tenant_id,project_id,event_id)
        WHERE a.release_id=$1 AND a.workflow->>'version'=$2").bind(job.to_string()).bind(version).fetch_one(&owner).await.unwrap();
    assert_eq!(counts, (15, 15, 1));
    for (phase, n) in [
        ("register", 2),
        ("validate", 2),
        ("publish", 2),
        ("status", 6),
        ("smoke", 2),
    ] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM irminsul.audit_events
            WHERE release_id=$1 AND reason_code=$2"
            )
            .bind(job.to_string())
            .bind(phase)
            .fetch_one(&owner)
            .await
            .unwrap(),
            n
        )
    }
    h.f.inject(Status, Fault::Timeout);
    assert!(h.verify(job).await.is_err());
    assert_eq!(h.verify(job).await.unwrap(), active);
    h.f.report_node("target-1", "node-a", true);
    assert!(h.verify(job).await.is_err());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w04_specialist_and_lost_writes_reconcile_by_lookup_only(owner: PgPool) {
    let h = Lab::new(&owner).await;
    let v = h.freeze(PR, 1).await;
    let direct = h
        .preview(v, 9, json!({"number":124,"repository":"demo/review"}))
        .await;
    assert_eq!(direct["activity"]["result"]["status"], "reviewed");
    let who = actor("publisher");
    let s = store(&h.app, &who);
    assert!(s.review_workflow(v, &target()).await.is_err());
    sqlx::query("INSERT INTO irminsul.project_roles VALUES('demo','review','publisher','workflow_delegate')")
        .execute(&owner).await.unwrap();
    assert!(s.review_workflow(v, &target()).await.is_err());
    let result = h.test(v, 10, true).await;
    assert_eq!(
        result["activity"]["result"]["status"],
        "specialist reviewed"
    );
    let job = h.queue(v, 51).await;
    h.card(v);
    for op in [Register, Validate, Publish] {
        h.f.inject(op, Fault::LostReply);
        assert_eq!(h.run(job).await.unwrap(), "unknown");
        assert!(h.verify(job).await.is_err());
    }
    assert_eq!(h.run(job).await.unwrap(), "pending");
    h.ack("target-1");
    h.f.inject(Smoke, Fault::LostReply);
    assert_eq!(h.run(job).await.unwrap(), "unknown");
    assert!(h.verify(job).await.is_err());
    assert_eq!(h.run(job).await.unwrap(), "completed");
    assert_eq!(h.run(job).await.unwrap(), "completed");
    for op in [
        Register,
        Validate,
        Publish,
        Smoke,
        LookupSmoke,
        LookupRegistration,
    ] {
        assert_eq!(h.f.attempts(op), 1)
    }
    assert_eq!(
        h.verify(job).await.unwrap()["pin"]["versionId"],
        v.to_string()
    );
    sqlx::query(
        "DELETE FROM irminsul.project_roles WHERE actor_id='author' AND role='workflow_delegate'",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(h.verify(job).await.is_err());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w04_permission_scope_expiry_and_frozen_evidence(owner: PgPool) {
    let h = Lab::new(&owner).await;
    let v = h.freeze(GUIDE, 1).await;
    h.test(v, 10, false).await;
    let who = actor("publisher");
    let s = store(&h.app, &who);
    for user in ["author", "peer", "viewer"] {
        assert!(
            store(&h.app, &actor(user))
                .review_workflow(v, &target())
                .await
                .is_err()
        )
    }
    let mut foreign = actor("publisher");
    foreign.scope.tenant = "other".into();
    assert!(
        store(&h.app, &foreign)
            .review_workflow(v, &target())
            .await
            .is_err()
    );
    let mut conn = h.app.begin().await.unwrap();
    sqlx::query("SELECT set_config('irminsul.tenant','demo',true),set_config('irminsul.project','review',true),set_config('irminsul.actor','publisher',true)")
        .execute(&mut *conn).await.unwrap();
    let visible:i64=sqlx::query_scalar("SELECT (SELECT count(*) FROM irminsul.workflow_checks)
        +(SELECT count(*) FROM irminsul.workflow_versions)+(SELECT count(*) FROM irminsul.workflow_runs)
        +(SELECT count(*) FROM irminsul.workflow_previews)+(SELECT count(*) FROM irminsul.audit_events)
        +(SELECT count(*) FROM irminsul.outbox)").fetch_one(&mut *conn).await.unwrap();
    assert_eq!(visible, 0);
    conn.rollback().await.unwrap();
    let review = s.review_workflow(v, &target()).await.unwrap();
    let digest = review.digest();
    for field in ["model", "schema", "limits", "image", "tool"] {
        let mut auth = ::workflow::fixture::Authority::fixture();
        let mut image = ::workflow::fixture::IMAGE;
        match field {
            "model" => auth.catalog.models[0].max_output_tokens += 1,
            "schema" => {
                auth.schemas.values_mut().next().unwrap()["additionalProperties"] = json!(true)
            }
            "limits" => auth.policy.limits.max_seconds -= 1,
            "tool" => auth.catalog.tools[0].target_id.push('x'),
            _ => image = "new",
        }
        let mut t = target();
        t.profile = auth.read_profile(image).unwrap();
        assert!(s.review_workflow(v, &t).await.is_err(), "{field}")
    }
    let mut moved = target();
    moved.address = "127.0.0.1:8430".parse().unwrap();
    assert!(
        s.approve_workflow(v, &moved, digest, expiry(), key(10))
            .await
            .is_err()
    );
    assert!(
        s.approve_workflow(v, &target(), digest, 1, key(10))
            .await
            .is_err()
    );
    assert!(
        s.approve_workflow(v, &target(), "changed", expiry(), key(10))
            .await
            .is_err()
    );
    let job = h.queue(v, 10).await;
    assert!(
        s.approve_workflow(v, &target(), digest, expiry() + 60, key(10))
            .await
            .is_err()
    );
    assert!(s.claim_workflow(job, &moved).await.is_err());
    let Claim::Send(a) = s.claim_workflow(job, &target()).await.unwrap() else {
        panic!()
    };
    assert!(s.claim_workflow(job, &target()).await.is_err());
    sqlx::query(
        "DELETE FROM irminsul.connection_grants WHERE actor_id='publisher' AND connection_id=$1",
    )
    .bind(key(3))
    .execute(&owner)
    .await
    .unwrap();
    assert!(
        s.record_workflow(*a, Observation::Unavailable, &target())
            .await
            .is_err()
    );
    sqlx::raw_sql("INSERT INTO irminsul.connection_grants VALUES ('demo','review','publisher','00000000-0000-0000-0000-000000000003');
        UPDATE irminsul.workflow_publications SET expires_at=1,lease_until=now()-interval '1 minute'").execute(&owner).await.unwrap();
    assert!(h.run(job).await.is_err());
    assert_eq!(h.f.attempts(Register), 0);
    sqlx::query("UPDATE irminsul.workflow_checks SET nodes=nodes-1")
        .execute(&owner)
        .await
        .unwrap();
    assert!(s.review_workflow(v, &target()).await.is_err());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w04_replace_only_after_atomic_activation_and_reject_stale_review(owner: PgPool) {
    let h = Lab::new(&owner).await;
    let first = h.freeze(GUIDE, 1).await;
    h.test(first, 10, false).await;
    let a = h.queue(first, 1).await;
    h.card(first);
    assert_eq!(h.run(a).await.unwrap(), "pending");
    h.ack("target-1");
    assert_eq!(h.run(a).await.unwrap(), "completed");
    let second = h.freeze(GUIDE, 2).await;
    h.test(second, 20, false).await;
    let b = h.queue(second, 2).await;
    h.card(second);
    assert_eq!(h.run(b).await.unwrap(), "pending");
    h.f.report_node("target-2", "node-a", true);
    h.f.report_node("target-2", "node-b", false);
    assert_eq!(h.run(b).await.unwrap(), "blocked");
    assert_eq!(h.run(b).await.unwrap(), "blocked");
    assert_eq!(h.verify(a).await.unwrap()["status"], "active");
    let c = h.queue(second, 3).await;
    let stale = h.queue(second, 4).await;
    assert_eq!(h.run(c).await.unwrap(), "pending");
    h.ack("target-3");
    sqlx::raw_sql("CREATE FUNCTION refuse_active() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
        BEGIN IF EXISTS (SELECT FROM irminsul.audit_events WHERE event_id=NEW.event_id AND event_type='rollout_result'
            AND reason_code='smoke' AND outcome='active') THEN RAISE EXCEPTION 'offline'; END IF;
        RETURN NEW; END $$;
        CREATE TRIGGER missing_outbox BEFORE INSERT ON irminsul.outbox FOR EACH ROW EXECUTE FUNCTION refuse_active()")
        .execute(&owner).await.unwrap();
    assert!(h.run(c).await.is_err());
    assert!(h.run(c).await.is_err());
    assert_eq!(h.verify(a).await.unwrap()["status"], "active");
    assert!(h.verify(c).await.is_err());
    sqlx::raw_sql("DROP TRIGGER missing_outbox ON irminsul.outbox;
        UPDATE irminsul.workflow_publications SET lease_until=now()-interval '1 minute' WHERE state='running'")
        .execute(&owner).await.unwrap();
    assert_eq!(h.run(c).await.unwrap(), "completed");
    assert_eq!(h.f.attempts(Smoke), 2);
    assert_eq!(h.verify(c).await.unwrap()["pin"]["revision"], 3);
    assert!(h.verify(a).await.is_err());
    assert!(
        store(&h.app, &actor("publisher"))
            .review_workflow(first, &target())
            .await
            .is_err()
    );
    assert!(h.run(stale).await.is_err());
    assert_eq!(h.f.attempts(Register), 3);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM irminsul.workflow_publications WHERE id=$1"
        )
        .bind(a)
        .fetch_one(&owner)
        .await
        .unwrap(),
        "draining"
    );
    sqlx::query("UPDATE irminsul.workflow_publications SET receipts=jsonb_set(receipts,'{1,digest}','\"wrong\"') WHERE id=$1")
        .bind(c).execute(&owner).await.unwrap();
    assert!(h.verify(c).await.is_err());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w04_wrong_card_and_attempt_fence_cannot_promote(owner: PgPool) {
    let h = Lab::new(&owner).await;
    let v = h.freeze(GUIDE, 1).await;
    h.test(v, 10, false).await;
    let job = h.queue(v, 31).await;
    h.f.observe_runtime_card(pr::fixture_card(target().address, v));
    assert_eq!(h.run(job).await.unwrap(), "blocked");
    assert_eq!(h.f.attempts(Publish), 0);
    let job = h.queue(v, 32).await;
    let who = actor("publisher");
    let s = store(&h.app, &who);
    let Claim::Send(old) = s.claim_workflow(job, &target()).await.unwrap() else {
        panic!()
    };
    sqlx::query("UPDATE irminsul.workflow_publications SET lease_until=now()-interval '1 minute' WHERE id=$1")
        .bind(job).execute(&owner).await.unwrap();
    let Claim::Send(new) = s.claim_workflow(job, &target()).await.unwrap() else {
        panic!()
    };
    assert!(new.reconcile());
    assert!(
        s.record_workflow(*old, Observation::Unavailable, &target())
            .await
            .is_err()
    );
    assert_eq!(
        s.record_workflow(*new, Observation::Unavailable, &target())
            .await
            .unwrap(),
        Progress::Unknown
    );
    assert_eq!(h.run(job).await.unwrap(), "unknown");
    assert_eq!(h.f.attempts(Register), 1);
    assert_eq!(h.f.attempts(LookupRegistration), 1);
    sqlx::query("UPDATE irminsul.workflow_versions SET graph=graph||'x'::bytea")
        .execute(&owner)
        .await
        .unwrap();
    assert!(s.review_workflow(v, &target()).await.is_err());
}
