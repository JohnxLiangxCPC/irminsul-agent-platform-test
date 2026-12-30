//! A single gateway and user client span publication, rollback and drain.
#[path = "skill_runtime.rs"]
mod skill_runtime;
use super::*;
use contracts::rollout::ReleasePin;
use std::sync::Mutex;
use storage::runtime::Queue;
use tokio::sync::Notify;

const FOLLOW_UP: &str = "What was the previous retry limit?";

async fn current(pool: &PgPool) -> Option<ReleasePin> {
    Queue {
        pool,
        service: &agent_runtime::service(),
    }
    .active_fixture()
    .await
    .unwrap()
}

fn gateway(pool: &PgPool, f: &Fixture) -> Router {
    let mut secret = [0; 32];
    SystemRandom::new().fill(&mut secret).unwrap();
    let db = pool.clone();
    let pool = pool.clone();
    f.target_agent(
        move || {
            let db = db.clone();
            async move { current(&db).await }
        },
        move |pin| {
            let runtime = Runtime {
                pool: pool.clone(),
                security: |_| {},
            };
            Some((
                a2a::target_fixture(target().address, pin.clone(), secret, runtime),
                secret,
            ))
        },
    )
}

fn user(router: &Router, name: &str) -> UserClient<Wire> {
    let mut grant = Test::grant(&actor(name));
    grant.access.environment = pr::TARGET_ENV.into();
    grant.access.connection_ref = pr::TARGET_ENV.into();
    UserClient::fixture(grant, Wire::Studio(router.clone())).unwrap()
}

#[derive(Clone, Default)]
struct Pause {
    reached: Arc<Notify>,
    resume: Arc<Notify>,
}

#[derive(Clone)]
struct Probe {
    fixture: Fixture,
    pause: Pause,
    inputs: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Transport for Probe {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: HttpRequest<Vec<u8>>,
    ) -> Result<Reply, ClientError> {
        assert_eq!(grant.audience, Audience::Runtime);
        assert_eq!(grant.access.environment, pr::TARGET_ENV);
        assert_eq!(grant.access.connection_ref, pr::TARGET_ENV);
        let body: Value = serde_json::from_slice(req.body()).unwrap_or_default();
        if req.uri() == "/v1/chat/completions" {
            self.inputs
                .lock()
                .unwrap()
                .push((grant.task_id.clone().unwrap(), body["messages"].clone()));
        }
        let reply = Wire::Worker(self.fixture.clone())
            .send(grant, gateway, req)
            .await?;
        if body["method"] == "tools/call" {
            // The upstream read has completed. Keep the B worker waiting for
            // the reply until the new revision has received a fresh task.
            self.pause.reached.notify_one();
            self.pause.resume.notified().await;
        }
        Ok(reply)
    }
}

async fn execute(pool: PgPool, probe: Probe, id: u128) -> String {
    Runtime {
        pool,
        security: |reason| panic!("unexpected alarm {reason:?}"),
    }
    .run_target_fixture(key(id), probe, &Policy::default())
    .await
    .unwrap()
    .unwrap()
    .unwrap()
}

async fn restore(a: &Test, api: &Router, job: Uuid) -> Uuid {
    let review = get(api, &comparison(a), 200).await;
    assert_eq!(review["manifest"]["rollbackOf"], job.to_string());
    let mut body = request(&review);
    body["versionId"] = json!(a.version);
    let (code, value) = post(
        api.clone(),
        &format!("{LIST}/{job}/rollback"),
        501,
        Some(body),
    )
    .await;
    assert_eq!(code, 202);
    value["releaseId"].as_str().unwrap().parse().unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v13_restored_alias_routes_new_work_and_drains_the_pinned_run(owner: PgPool) {
    let a = tested(&owner).await;
    let api = routes(&a, actor("publisher"), target());
    let control = Control::new(&a).await;
    let router = gateway(&a.pool, &control.f);
    let client = user(&router, "alice");
    let first = queue_target(&a, &api, 401).await;
    assert!(current(&a.pool).await.is_none());
    assert!(matches!(
        client.submit(pr::AGENT, PR, "before").await,
        Err(ClientError::NotFound)
    ));
    control.activate(&a, first, 1).await;
    assert_eq!(current(&a.pool).await.unwrap().job_id, first);
    let b = second_version(&owner, &a).await;
    let second = queue_target(&b, &api, 402).await;
    control.activate(&b, second, 2).await;
    let before = current(&a.pool).await.unwrap();
    assert_eq!(
        (before.job_id, before.version_id, before.revision),
        (second, b.version, 2)
    );

    let old = client.submit(pr::AGENT, PR, "held").await.unwrap().id;
    let probe = Probe {
        fixture: control.f.clone(),
        pause: Pause::default(),
        inputs: Default::default(),
    };
    let queue = Queue {
        pool: &b.pool,
        service: &agent_runtime::service(),
    };
    assert!(queue.claim(key(510)).await.unwrap().is_none());
    let worker = tokio::spawn(execute(b.pool.clone(), probe.clone(), 511));
    tokio::time::timeout(Duration::from_secs(6), probe.pause.reached.notified())
        .await
        .unwrap();
    assert_eq!(client.task(&old).await.unwrap().status, TaskState::Working);

    let rollback = restore(&a, &api, first).await;
    assert_eq!(current(&a.pool).await.unwrap(), before);
    control.activate(&a, rollback, 3).await;
    let after = current(&a.pool).await.unwrap();
    assert_eq!(
        (after.job_id, after.version_id, after.revision),
        (rollback, a.version, 3)
    );
    assert_ne!(after.digest, before.digest);
    assert_eq!(client.task(&old).await.unwrap().status, TaskState::Working);
    // A replay, including a retry by operation key after cutover, stays on B.
    assert_eq!(client.submit(pr::AGENT, PR, "held").await.unwrap().id, old);
    assert!(matches!(
        client.submit(pr::AGENT, FOLLOW_UP, "held").await,
        Err(ClientError::Conflict)
    ));
    let new = client
        .submit(pr::AGENT, FOLLOW_UP, "fresh")
        .await
        .unwrap()
        .id;
    assert_ne!(new, old);
    assert_eq!(
        client.task(&new).await.unwrap().status,
        TaskState::Submitted
    );
    probe.pause.resume.notify_one();
    let answer = worker.await.unwrap();
    assert!(answer.contains("from five to three"));
    assert_eq!(
        client.task(&old).await.unwrap().answer,
        Some(answer.clone())
    );
    assert_eq!(
        execute(a.pool.clone(), probe.clone(), 512).await,
        "No previous context."
    );
    assert_eq!(
        client.task(&new).await.unwrap().answer.as_deref(),
        Some("No previous context.")
    );
    assert_eq!(client.task(&old).await.unwrap().answer, Some(answer));
    assert_eq!(control.f.upstream_reads(), 1);
    assert_eq!(control.f.attempts(Chat), 3);
    assert_eq!(control.f.attempts(Register), 3);
    assert_eq!(control.f.attempts(Smoke), 3);
    {
        let captured = probe.inputs.lock().unwrap();
        let [(b1, first), (b2, last), (a1, fresh)] = captured.as_slice() else {
            panic!("expected three model requests")
        };
        assert_eq!((b1, b2, a1), (&old, &old, &new));
        assert_eq!(first.as_array().unwrap().len(), 2);
        assert_eq!(first[1], json!({"role":"user","content":PR}));
        assert_eq!(first[0], last[0]);
        assert!(
            first[0]["content"]
                .as_str()
                .unwrap()
                .starts_with("Review the requested")
        );
        let instructions = definition::parse_draft(YAML).unwrap().spec.instructions;
        assert_eq!(
            *fresh,
            json!([{"role":"system","content":instructions},{"role":"user","content":FOLLOW_UP}])
        );
    }
    let proof = archive(&owner).await;
    let tasks = proof["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    for (task, job, version, id) in [
        (&tasks[0], second, b.version, &old),
        (&tasks[1], rollback, a.version, &new),
    ] {
        assert_eq!(task["release"], job.to_string());
        assert_eq!(task["version"], version.to_string());
        assert_eq!(task["platform"], *id);
        assert_eq!(task["runtime"], control.f.runtime_id(id).unwrap());
        assert_eq!(task["state"], "completed");
        assert_eq!(task["memoryBindings"], 0);
        assert_eq!(task["previewEvents"], 0);
    }
    let releases = proof["releases"].as_array().unwrap();
    assert_eq!(releases.len(), 3);
    for (i, job) in [first, second, rollback].iter().enumerate() {
        assert_eq!(releases[i]["release"], job.to_string());
        assert_eq!(releases[i]["verified"], true);
        assert_eq!(releases[i]["active"], i == 2);
        assert_eq!(releases[i]["revision"], (i + 1) as u64);
    }
    let switch = releases[2]["activation"].as_i64().unwrap();
    assert!(tasks[0]["readIntent"].as_i64().unwrap() < switch);
    assert!(switch < tasks[1]["admitted"].as_i64().unwrap());
    assert!(tasks[1]["admitted"].as_i64().unwrap() < tasks[0]["completed"].as_i64().unwrap());
    if std::env::var_os("IRMINSUL_V13_EVIDENCE").is_some() {
        println!("V13 {proof}");
    }
}

// Collect only identifiers, event sequence numbers and evidence fields. The
// owner connection is used solely for post-run assertions in this test.
async fn archive(owner: &PgPool) -> Value {
    let releases:Vec<Value>=sqlx::query_scalar(
        "SELECT jsonb_build_object('release',j.id,'deployment',d.id,'version',d.version_id,
            'definitionDigest',d.definition_digest,'action',j.action,'revision',j.revision,
            'registration',j.registration_id,'nodes',j.receipts,'active',f.active,
            'smokeTask',j.smoke_receipt->>'taskId','verified',irminsul.fixture_evidence(j,d),
            'activation',e.source_sequence)
         FROM irminsul.fixture_routes f JOIN irminsul.release_jobs j
           ON (j.tenant_id,j.project_id,j.id)=(f.tenant_id,f.project_id,f.job_id)
         JOIN irminsul.deployments d ON (d.tenant_id,d.project_id,d.id)=(f.tenant_id,f.project_id,f.deployment_id)
         JOIN irminsul.audit_events e ON (e.tenant_id,e.project_id,e.release_id)=(j.tenant_id,j.project_id,j.id::text)
         JOIN irminsul.outbox o ON (o.tenant_id,o.project_id,o.event_id)=(e.tenant_id,e.project_id,e.event_id)
         WHERE e.event_type='rollout_result' AND e.reason_code='smoke' AND e.outcome='completed'
         ORDER BY j.revision").fetch_all(owner).await.unwrap();
    let tasks:Vec<Value>=sqlx::query_scalar(
        "SELECT jsonb_build_object('release',t.deployment,'version',t.version_id,'platform',t.platform_task_id,
            'runtime',t.id,'run',r.id,'state',r.state,
            'admitted',min(e.source_sequence) FILTER(WHERE e.event_type='task_admitted'),
            'readIntent',min(e.source_sequence) FILTER(WHERE e.event_type='read_intent'),
            'completed',max(e.source_sequence) FILTER(WHERE e.event_type='run_completed'),
            'memoryBindings',(SELECT count(*) FROM irminsul.memory_bindings b WHERE b.run_id=r.id),
            'previewEvents',(SELECT count(*) FROM irminsul.preview_activity p WHERE p.run_id=r.id))
         FROM irminsul.runtime_tasks t JOIN irminsul.runs r
           ON (t.tenant_id,t.project_id,t.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
         JOIN irminsul.audit_events e ON (e.tenant_id,e.project_id,e.run_id,e.version_id,e.release_id,e.environment)=
              (r.tenant_id,r.project_id,r.id::text,t.version_id,t.deployment,t.environment)
         JOIN irminsul.outbox o ON (o.tenant_id,o.project_id,o.event_id)=(e.tenant_id,e.project_id,e.event_id)
         WHERE t.environment='target-fixture'
         GROUP BY t.tenant_id,t.project_id,t.id,r.tenant_id,r.project_id,r.id
         ORDER BY min(e.source_sequence)").fetch_all(owner).await.unwrap();
    json!({"scenario":"V13","environment":"target-fixture","liveApproval":false,
        "releases":releases,"tasks":tasks})
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v13_stale_route_cannot_admit_or_retarget_a_task(owner: PgPool) {
    let a = tested(&owner).await;
    let api = routes(&a, actor("publisher"), target());
    let c = Control::new(&a).await;
    let first = queue_target(&a, &api, 601).await;
    c.activate(&a, first, 1).await;
    let snapshot = current(&a.pool).await.unwrap();
    let pool = a.pool.clone();
    let mut secret = [0; 32];
    SystemRandom::new().fill(&mut secret).unwrap();
    // Simulate a previously valid resolution held across an alias change.
    let cached = c.f.target_agent(
        move || std::future::ready(Some(snapshot.clone())),
        move |pin| {
            let runtime = Runtime {
                pool: pool.clone(),
                security: |_| {},
            };
            Some((
                a2a::target_fixture(target().address, pin.clone(), secret, runtime),
                secret,
            ))
        },
    );
    let router = gateway(&a.pool, &c.f);
    let client = user(&router, "alice");
    let foreign = user(&router, "bob");
    let sandbox =
        UserClient::fixture(Test::grant(&actor("alice")), Wire::Studio(router.clone())).unwrap();
    for unauthorized in [&foreign, &sandbox] {
        assert!(matches!(
            unauthorized.submit(pr::AGENT, PR, "wrong").await,
            Err(ClientError::Denied)
        ));
    }
    let with_session = router
        .clone()
        .oneshot(
            HttpRequest::post("/api/v1/tasks")
                .header("content-type", "application/json")
                .header("x-fixture-actor", "alice")
                .header("x-fixture-environment", pr::TARGET_ENV)
                .header("idempotency-key", "session")
                .body(Body::from(
                    json!({"agent":pr::AGENT,"input":PR,"sessionId":key(555)}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(with_session.status().is_client_error());
    assert_eq!(c.f.attempts(SubmitTask), 0);

    c.f.inject(SubmitTask, Fault::LostReply);
    assert!(matches!(
        client.submit(pr::AGENT, PR, "retry").await,
        Err(ClientError::Timeout)
    ));
    let b = second_version(&owner, &a).await;
    let second = queue_target(&b, &api, 602).await;
    c.activate(&b, second, 2).await;
    assert!(matches!(
        user(&cached, "alice").submit(pr::AGENT, PR, "stale").await,
        Err(ClientError::Conflict)
    ));
    let replay = client.submit(pr::AGENT, PR, "retry").await.unwrap();
    assert_eq!(replay.id, "target-task-1");
    assert!(matches!(
        foreign.task(&replay.id).await,
        Err(ClientError::Denied)
    ));
    assert!(matches!(
        foreign.cancel(&replay.id).await,
        Err(ClientError::Denied)
    ));
    assert_eq!(
        client.cancel(&replay.id).await.unwrap().status,
        TaskState::Cancelled
    );
    let rows:Vec<(String,Uuid,String)>=sqlx::query_as(
        "SELECT t.deployment,t.version_id,r.state FROM irminsul.runtime_tasks t JOIN irminsul.runs r
         ON (t.tenant_id,t.project_id,t.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
         WHERE t.environment='target-fixture'").fetch_all(&owner).await.unwrap();
    assert_eq!(
        rows,
        vec![(first.to_string(), a.version, "cancelled".to_string())]
    );
    assert_eq!(c.f.attempts(Chat) + c.f.attempts(CallTool), 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn f12_failed_replacement_keeps_verified_route_until_fresh_approval(owner: PgPool) {
    let a = tested(&owner).await;
    let api = routes(&a, actor("publisher"), target());
    let control = Control::new(&a).await;
    let first = queue_target(&a, &api, 701).await;
    control.activate(&a, first, 1).await;
    let original = current(&a.pool).await.unwrap();

    let b = second_version(&owner, &a).await;
    let failed = queue_target(&b, &api, 702).await;
    control
        .f
        .observe_runtime_card(pr::fixture_card(target().address, b.version));
    assert_eq!(control.run(&b, failed).await.unwrap(), "pending");
    for node in contracts::rollout::NODES {
        control.f.report_node("target-2", node, true);
    }
    control.f.inject(Smoke, Fault::Denied);
    for _ in 0..2 {
        assert_eq!(control.run(&b, failed).await.unwrap(), "blocked");
        assert_eq!(current(&a.pool).await.unwrap(), original);
    }
    assert_eq!(control.f.attempts(Smoke), 2);

    // A must serve a new request while the failed B job remains fenced.
    let client = user(&gateway(&a.pool, &control.f), "alice");
    let submit = |id| client.submit(pr::AGENT, PR, id);
    let run = || async {
        Runtime {
            pool: a.pool.clone(),
            security: |_| panic!("runtime alarm"),
        }
        .run_target_fixture(
            key(705),
            Wire::Worker(control.f.clone()),
            &Policy::default(),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    };
    let old = submit("during-failure").await.unwrap().id;
    let result = run().await;
    assert!(result.contains("src/retry.rs") && result.contains("five to three"));
    assert_eq!(client.task(&old).await.unwrap().answer, Some(result));

    let review = get(&api, &comparison(&b), 200).await;
    assert_eq!(
        post(api.clone(), &release(&b), 703, Some(request(&review)))
            .await
            .0,
        409
    );
    let drafts = DraftStore {
        pool: &a.pool,
        identity: &actor("author"),
    };
    let version = drafts.version(b.version).await.unwrap();
    let head = drafts.read(version.reference.agent_id).await.unwrap().head;
    let head = drafts
        .update(head, &YAML.replace("Summarize", "Describe"))
        .await
        .unwrap();
    let fixed = drafts
        .freeze("third", head, &pr::fixture_catalog(), &Policy::default())
        .await
        .unwrap();
    let c = tested_version(&a, fixed.version_id, 3).await;
    let replacement = queue_target(&c, &api, 704).await;
    assert_eq!(current(&a.pool).await.unwrap(), original);
    control.activate(&c, replacement, 3).await;
    assert_eq!(current(&c.pool).await.unwrap().job_id, replacement);
    assert_eq!(state(&api, failed).await["deployment"], "blocked");
    let new = submit("after-recovery").await.unwrap().id;
    let recovered = run().await;
    assert!(recovered.contains("src/retry.rs") && recovered.contains("five to three"));
    assert_eq!(client.task(&new).await.unwrap().answer, Some(recovered));
    let proof = archive(&owner).await;
    let tasks = proof["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    for (task, id, release) in [(&tasks[0], old, first), (&tasks[1], new, replacement)] {
        assert_eq!(task["platform"], id);
        assert_eq!(task["release"], release.to_string());
        assert_eq!(task["state"], "completed");
    }
    assert_eq!(control.f.upstream_reads(), 2);
    assert_eq!(control.f.attempts(Smoke), 3);
    assert_eq!(control.f.attempts(Register), 3);
}
