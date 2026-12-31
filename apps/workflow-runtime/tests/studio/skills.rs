//! K08 exercises independently approved packages through the Studio routes,
//! signed Agent Gateway harness and real workflow journal.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use storage::skill_drafts::{SkillStore, governance::Search};
use tokio::sync::Notify;
use workflow_runtime::gateway::{Authority, Call, Gateways, Reply, Request as CallRequest};

const PACKAGE: &str = include_str!("../../../../spec/fixtures/skills/code-review.json");
fn actor(name: &str) -> Identity {
    Identity {
        scope: pr::fixture_catalog().scope,
        actor: name.into(),
    }
}
fn registry<'a>(h: &'a Harness, identity: &'a Identity) -> SkillStore<'a> {
    SkillStore {
        pool: &h.app,
        identity,
    }
}

pub(super) async fn release(h: &Harness, version: &str, read: bool, prior: i64) -> (Uuid, String) {
    let mut package: Value = serde_json::from_str(PACKAGE).unwrap();
    package["metadata"]["version"] = json!(version);
    if !read {
        package["spec"]["tools"] = json!([])
    }
    let raw = package.to_string().replace(
        "Check the attempt limit",
        &format!("Check the attempt limit for {version}"),
    );
    let author = actor("author");
    let writer = registry(h, &author);
    let key = Uuid::from_u128(1000 + prior as u128);
    let draft = if prior == 0 {
        writer.create(key, raw.as_bytes()).await
    } else {
        writer
            .update("code-review", prior, key, raw.as_bytes())
            .await
    }
    .unwrap();
    let mut body = json!({"revision":draft.revision,"digest":draft.digest});
    let submitted = writer
        .submit("code-review", key, body.to_string().as_bytes())
        .await
        .unwrap();
    body["decision"] = json!("approve");
    let receipt = registry(h, &actor("peer"))
        .decide(submitted.submission_id, key, body.to_string().as_bytes())
        .await
        .unwrap();
    (receipt.release_id.unwrap(), draft.digest)
}
pub(super) async fn revoke(h: &Harness, pin: &(Uuid, String)) {
    let note = json!({"releaseId":pin.0,"digest":pin.1,"reason":"Retire private test fixture."});
    registry(h, &actor("maint"))
        .revoke(
            "code-review",
            "1.2.0",
            Uuid::from_u128(81),
            note.to_string().as_bytes(),
        )
        .await
        .unwrap();
}

fn graph(pr: bool) -> Value {
    let mut doc: Value = serde_json::from_str(if pr { PR } else { GUIDE }).unwrap();
    let node = &mut doc["spec"]["nodes"][if pr { "risk" } else { "writer" }];
    node["kind"] = json!("skill");
    node.as_object_mut().unwrap().remove("instructions");
    node["binding"] = json!({"name":"code-review","version":"1.2.0"});
    node["retry"] = json!({"maxAttempts":2,"backoffMs":60000});
    doc
}

#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    cancelled: AtomicUsize,
    delay: bool,
    retry: bool,
    entered: Notify,
    released: Notify,
}
impl Gateways for Probe {
    fn authority(&self) -> Authority {
        Authority::fixture()
    }
    fn cancel(&self, _: Uuid) {
        self.cancelled.fetch_add(1, SeqCst);
    }
    async fn dispatch(&self, r: CallRequest) -> Reply {
        if r.node == "writer" {
            let Call::Model { instructions, .. } = &r.call else {
                panic!("Skill bypassed the model gateway")
            };
            assert!(
                instructions.contains("SKILL.md")
                    && instructions.contains("references/checklist.md")
            );
            assert!(instructions.contains("Check the attempt limit for 1.2.0"));
            assert!(!instructions.contains("changeSummary"));
            assert!(r.token_limit > instructions.len() as i32 + 512);
            self.calls.fetch_add(1, SeqCst);
            if self.retry {
                return Reply::NotStarted;
            }
            if self.delay {
                self.entered.notify_one();
                self.released.notified().await
            }
        }
        Sandbox::default().dispatch(r).await
    }
}

async fn running(h: &Harness, probe: &Arc<Probe>) -> (Arc<Runtime<Probe>>, Uuid, Uuid) {
    let version = h.freeze("revise-guide", &graph(false).to_string()).await;
    let task = h
        .start(
            version,
            json!({"brief":"Do not put this in audit."}),
            "default",
            9,
        )
        .await;
    assert!(h.worker.studio(KEY).await.unwrap());
    let id =
        serde_json::from_value(h.call("GET", &task, Value::Null, 0, 0).await["run_id"].clone())
            .unwrap();
    let worker = Arc::new(
        Runtime::new(h.worker_pool.clone(), probe.clone())
            .await
            .unwrap(),
    );
    // Stop at the first writer checkpoint.
    for _ in 0..2 {
        assert!(worker.tick().await.unwrap())
    }
    (worker, version, id)
}
async fn denied(
    owner: &PgPool,
    h: &Harness,
    v: Uuid,
    run: Uuid,
    pin: &(Uuid, String),
    iteration: i32,
) {
    let (visit,step,n):(Uuid,String,i32)=sqlx::query_as(
        "SELECT s.visit_id,s.node,s.iteration FROM irminsul.workflow_runs r JOIN irminsul.workflow_steps s
            USING(tenant_id,project_id,run_id,visit_id) WHERE r.run_id=$1 AND r.state IN ('failed','review_required')
            AND s.output IS NULL AND r.fence IS NULL")
        .bind(run).fetch_one(owner).await.unwrap();
    assert_eq!((step.as_str(), n), ("writer", iteration));
    let events = registry(h, &actor("audit"))
        .audit(&Search {
            event_type: Some("skill_load_denied".into()),
            ..Search::default()
        })
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    let e = &events[0];
    assert_eq!(e.release_id, Some(pin.0.to_string()));
    assert_eq!(e.skill_digest.as_ref(), Some(&pin.1));
    assert_eq!(e.skill_version.as_deref(), Some("1.2.0"));
    assert_eq!(e.workflow_version_id, Some(v.to_string()));
    assert_eq!(e.run_id, Some(run.to_string()));
    assert_eq!(e.visit_id, Some(visit.to_string()));
    assert_eq!(e.reason_code, "skill_revoked");
    let clean: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM irminsul.audit_events a
        LEFT JOIN irminsul.outbox o USING(tenant_id,project_id,event_id)
        WHERE o.event_id IS NULL OR to_jsonb(a)::text LIKE '%Check the attempt limit%'
        OR to_jsonb(a)::text LIKE '%Do not put this in audit%')",
    )
    .fetch_one(owner)
    .await
    .unwrap();
    assert!(clean);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k08_revoke_at_return_restart_and_check_exact_visit(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let pin = release(&h, "1.2.0", false, 0).await;
    let probe = Arc::new(Probe::default());
    let (worker, v, run) = running(&h, &probe).await;
    let _new = release(&h, "1.3.0", false, 1).await;
    // The active run stays pinned while a newer release exists.
    for _ in 0..3 {
        assert!(worker.tick().await.unwrap())
    }
    assert_eq!(probe.calls.load(SeqCst), 1);
    let notices = registry(&h, &actor("author"))
        .impact("code-review", "1.2.0", None)
        .await
        .unwrap();
    assert_eq!(notices.bindings[0].kind, "workflow");
    assert_eq!(notices.bindings[0].consumer_version_id, v);
    revoke(&h, &pin).await;
    let next = Runtime::new(h.worker_pool.clone(), probe.clone())
        .await
        .unwrap();
    assert!(next.tick().await.unwrap());
    assert!(!next.tick().await.unwrap());
    assert_eq!(probe.calls.load(SeqCst), 1);
    denied(&owner, &h, v, run, &pin, 2).await;
    let task = format!("/candidates/{v}/tests");
    assert_eq!(
        request(
            h.router("author"),
            "POST",
            &task,
            json!({"input":{"brief":"test"},"scenario":"default"}),
            18,
            0
        )
        .await
        .0,
        422
    );
    assert_eq!(
        h.call("POST", "/check", graph(false), 0, 0).await["valid"],
        false
    );
    let notices = registry(&h, &actor("author")).notices(None).await.unwrap();
    assert_eq!(notices[0].consumer_version_id, v);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k08_revoke_during_retry_wait_wakes_without_resending(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let pin = release(&h, "1.2.0", false, 0).await;
    let probe = Arc::new(Probe {
        retry: true,
        ..Probe::default()
    });
    let (worker, v, run) = running(&h, &probe).await;
    assert!(worker.tick().await.unwrap());
    assert!(!worker.tick().await.unwrap());
    revoke(&h, &pin).await;
    assert!(worker.tick().await.unwrap());
    assert_eq!(probe.calls.load(SeqCst), 1);
    denied(&owner, &h, v, run, &pin, 1).await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k08_revoke_in_flight_requests_cancel_and_fences_late_answer(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let pin = release(&h, "1.2.0", false, 0).await;
    let probe = Arc::new(Probe {
        delay: true,
        ..Probe::default()
    });
    let (worker, v, run) = running(&h, &probe).await;
    let pending = tokio::spawn(async move { worker.tick().await.unwrap() });
    tokio::time::timeout(Duration::from_secs(8), probe.entered.notified())
        .await
        .unwrap();
    revoke(&h, &pin).await;
    let other = Runtime::new(h.worker_pool.clone(), probe.clone())
        .await
        .unwrap();
    assert!(other.tick().await.unwrap());
    probe.released.notify_one();
    assert!(pending.await.unwrap());
    assert_eq!(probe.calls.load(SeqCst), 1);
    assert_eq!(probe.cancelled.load(SeqCst), 1);
    denied(&owner, &h, v, run, &pin, 1).await;
    let state: String =
        sqlx::query_scalar("SELECT state FROM irminsul.workflow_runs WHERE run_id=$1")
            .bind(run)
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(state, "review_required");
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn freeze_requires_active_exact_read_and_fresh_admission(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let doc = graph(true);
    assert_eq!(
        h.call("POST", "/check", doc.clone(), 0, 0).await["valid"],
        false
    );
    let pin = release(&h, "1.2.0", true, 0).await;
    let mut denied = doc.clone();
    denied["spec"]["nodes"]["risk"]["input"]["diff"]["from"] = json!("start.repository");
    assert_eq!(
        h.call("POST", "/check", denied, 0, 0).await["reason"],
        "Skill requires a mapped read tool"
    );
    let v = h.freeze("pr-risk", &doc.to_string()).await;
    let path = h
        .start(
            v,
            json!({"repository":"demo/review","number":123}),
            "default",
            18,
        )
        .await;
    let result = h.drain(&path).await;
    assert_eq!(result["phase"], "succeeded");
    assert_eq!(
        result["activity"]["result"]["status"],
        "manual review required"
    );
    let saved = h.call("PUT", "/drafts/pr-risk", doc, 55, 1).await;
    assert_eq!(saved["revision"], 2);
    revoke(&h, &pin).await;
    assert_eq!(
        request(
            h.router("author"),
            "POST",
            "/drafts/pr-risk/register",
            Value::Null,
            0,
            2
        )
        .await
        .0,
        422
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn missing_load_delivery_rolls_back_before_dispatch(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let pin = release(&h, "1.2.0", false, 0).await;
    let probe = Arc::new(Probe::default());
    let (worker, v, run) = running(&h, &probe).await;
    sqlx::raw_sql("CREATE FUNCTION suppress_load() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF EXISTS(SELECT FROM irminsul.audit_events WHERE event_id=NEW.event_id
            AND event_type='skill_loaded') THEN RETURN NULL; END IF; RETURN NEW; END $$;
        ALTER FUNCTION suppress_load() SECURITY DEFINER;
        CREATE TRIGGER skip_load BEFORE INSERT ON irminsul.outbox FOR EACH ROW EXECUTE FUNCTION suppress_load();")
        .execute(&owner).await.unwrap();
    assert!(matches!(
        worker.tick().await,
        Err(storage::Error::IncompleteWrite)
    ));
    assert_eq!(probe.calls.load(SeqCst), 0);
    let untouched: bool = sqlx::query_scalar(
        "SELECT fence IS NULL AND state='ready'
        AND NOT EXISTS (SELECT FROM irminsul.audit_events WHERE event_type='skill_loaded')
        FROM irminsul.workflow_runs WHERE run_id=$1",
    )
    .bind(run)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(untouched);
    revoke(&h, &pin).await;
    assert!(worker.tick().await.unwrap());
    denied(&owner, &h, v, run, &pin, 1).await;
}
