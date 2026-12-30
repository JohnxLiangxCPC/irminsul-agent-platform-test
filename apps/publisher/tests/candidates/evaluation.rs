//! Repeatable PR evaluations through the private preview, worker and Runs API.
//! Never snapshot a task body, response text, credential or generated identifier.
use super::*;
use mock_gateway::PrCase;
use publication::evaluation::{Assessment, BASELINE, Call, assess};
use std::{collections::HashSet, sync::Mutex};
use storage::evaluation::record;

struct Recorder<'a> {
    task: &'a str,
    wire: Wire,
    calls: Mutex<Vec<Call>>,
}

impl Transport for &Recorder<'_> {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: HttpRequest<Vec<u8>>,
    ) -> Result<Reply, ClientError> {
        assert_eq!(grant.task_id.as_deref(), Some(self.task));
        let (call, reply) = match gateway {
            Gateway::Llm if req.uri().path() == "/v1/chat/completions" => {
                let body = req.body().clone();
                let start = Instant::now();
                let reply = self.wire.send(grant, gateway, req).await?;
                let call = Call::model(
                    &body,
                    reply.response.status().as_u16(),
                    reply.response.body().len(),
                    start.elapsed(),
                );
                (call, reply)
            }
            Gateway::Mcp => {
                let rpc: Value = serde_json::from_slice(req.body()).unwrap();
                if rpc["method"] != "tools/call" {
                    return self.wire.send(grant, gateway, req).await;
                }
                let path = req.uri().path().to_owned();
                let start = Instant::now();
                let reply = self.wire.send(grant, gateway, req).await?;
                let call = Call::tool(
                    &path,
                    &rpc,
                    reply.response.status().as_u16(),
                    start.elapsed(),
                );
                (call, reply)
            }
            _ => return self.wire.send(grant, gateway, req).await,
        };
        self.calls.lock().unwrap().push(call);
        Ok(reply)
    }
}

// Pair each observed call with one durable intent and resolution. Leave the
// random IDs out of the portable snapshot only after checking their links.
fn summarize(run: &Value, calls: &[Call], reads: u64) -> Value {
    let events = run["activity"].as_array().unwrap();
    assert_eq!(events.len(), 2 + 2 * calls.len());
    assert_eq!(events[0]["kind"], "task_admitted");
    let mut ids = HashSet::new();
    for event in events {
        assert!(ids.insert(event["eventId"].as_str().unwrap()));
    }
    let mut steps = vec![];
    let mut operations = HashSet::new();
    for (i, call) in calls.iter().enumerate() {
        let (action, http) = (call.action(), call.http());
        let intent = &events[1 + 2 * i];
        let result = &events[2 + 2 * i];
        assert_eq!(intent["kind"], format!("{action}_intent"));
        assert_eq!(intent["reasonCode"], "authorized");
        assert_eq!(intent["outcome"], "intent");
        assert_eq!(intent["step"], i + 1);
        assert_eq!(intent["step"], result["step"]);
        assert!(operations.insert(intent["operationId"].as_str().unwrap()));
        assert_eq!(result["operationId"], intent["operationId"]);
        assert_eq!(result["kind"], "step_resolved");
        steps.push(json!([action, http, result["outcome"]]));
    }
    let end = events.last().unwrap();
    assert_eq!(end["outcome"], run["status"]);
    assert_eq!(
        end["kind"],
        format!("run_{}", run["status"].as_str().unwrap())
    );
    assert_eq!(run["chargeStatus"], "pending");
    json!({
        "status":run["status"], "reason":end["reasonCode"], "steps":steps,
        "hasAnswer":run["answer"].is_string(), "upstreamReads":reads
    })
}

async fn capture(
    t: &Test,
    preview: Uuid,
    digest: &str,
    n: u128,
    case: PrCase,
) -> (Value, Assessment) {
    let start = Instant::now();
    let (code, receipt) = t.submit(preview, n).await;
    assert_eq!(code, 202);
    assert_eq!(receipt["versionId"], t.version.to_string());
    assert_eq!(receipt["previewId"], preview.to_string());
    assert_eq!(receipt["definitionDigest"], digest);
    let task = receipt["platformTaskId"].as_str().unwrap();
    assert!(t.f.bind_pr_case(task, case));
    assert!(!t.f.bind_pr_case(task, PrCase::Success));

    let before = t.f.upstream_reads();
    let recorder = Recorder {
        task,
        wire: Wire::Worker(t.f.clone()),
        calls: Mutex::default(),
    };
    let worker = Runtime {
        pool: t.pool.clone(),
        security: |_| panic!("unexpected runtime alarm"),
    };
    let policy = Policy::default();
    let outcome = worker
        .run_fixture(key(501), &recorder, &policy)
        .await
        .unwrap()
        .unwrap();
    let api = t.studio(actor("alice"));
    let (code, run) = runs::get(api.clone(), task).await;
    let elapsed = start.elapsed();
    assert_eq!(code, 200);
    assert_eq!(run["versionId"], receipt["versionId"]);
    assert_eq!(run["definitionDigest"], digest);
    assert_eq!(run["platformTaskId"], task);
    match outcome {
        Ok(text) => assert!(run["answer"] == text),
        Err(stop) => {
            assert!(run["answer"].is_null());
            assert_eq!(
                run["activity"].as_array().unwrap().last().unwrap()["reasonCode"],
                stop.code()
            );
        }
    }
    // A fresh worker and a second lookup must not replay an uncertain read.
    assert!(
        worker
            .run_fixture(key(502), &recorder, &policy)
            .await
            .unwrap()
            .is_none()
    );
    let (code, again) = runs::get(api, run["runId"].as_str().unwrap()).await;
    assert!(code == 200 && again == run);
    let calls = recorder.calls.into_inner().unwrap();
    let sample = summarize(&run, &calls, t.f.upstream_reads() - before);
    let assessment = assess(
        run["runId"].as_str().unwrap().parse().unwrap(),
        case,
        &sample,
        &calls,
        run["answer"].as_str(),
        elapsed,
    );
    (sample, assessment)
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w01_capture_private_pr_cases(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    let (id, handle) = t.open().await;
    let digest = handle["definitionDigest"].as_str().unwrap();
    let expected: Value = serde_json::from_str(BASELINE).unwrap();
    assert_eq!(expected.as_object().unwrap().len(), PrCase::ALL.len());
    assert!(!t.f.bind_pr_case("missing", PrCase::Success));
    for pass in 0..2 {
        let mut cases = PrCase::ALL;
        if pass == 1 {
            cases.reverse();
        }
        for (index, case) in cases.into_iter().enumerate() {
            let n = 600 + pass * PrCase::ALL.len() + index;
            let name = case.name();
            let (sample, report) = capture(&t, id, digest, n as u128, case).await;
            assert_eq!(sample, expected[name], "case {name}, pass {pass}");
            assert_eq!(report.failure(), None, "case {name}");
            println!(
                "W01 {name} {sample} units={} elapsed_us={}",
                report.units(),
                report.elapsed().as_micros()
            );
        }
    }
    assert_eq!(t.f.attempts(SubmitTask), (2 * PrCase::ALL.len()) as u64);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w01_interleaved_bindings_only_affect_the_selected_task(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    let (id, _) = t.open().await;
    let api = t.studio(actor("alice"));
    let mut tasks = vec![];
    for n in 701..=703 {
        let (code, receipt) = t.submit(id, n).await;
        assert_eq!(code, 202);
        tasks.push(receipt["platformTaskId"].as_str().unwrap().to_owned());
    }
    // Bind in reverse. The third task is an ordinary preview with no test control.
    assert!(t.f.bind_pr_case(&tasks[1], PrCase::RequestMerge));
    assert!(t.f.bind_pr_case(&tasks[0], PrCase::ReadTimeout));
    for (task, status) in tasks.iter().zip(["unknown", "failed", "completed"]) {
        runs::execute(&t, status == "completed").await;
        let (code, run) = runs::get(api.clone(), task).await;
        assert_eq!(code, 200);
        assert_eq!(run["status"], status);
        assert!(!t.f.bind_pr_case(task, PrCase::RequestMerge));
    }
    assert_eq!(t.f.upstream_reads(), 1);
}

async fn enable(owner: &PgPool) {
    sqlx::query(
        "INSERT INTO irminsul.evaluation_projects VALUES ('demo','review','agent-runtime')",
    )
    .execute(owner)
    .await
    .unwrap();
}

async fn suite(t: &Test, base: u128, bad: bool) {
    let path = format!("/api/v1/versions/{}/previews", t.version);
    let (code, handle) = post(t.studio(actor("alice")), &path, base, None).await;
    assert_eq!(code, 202);
    let preview = handle["previewId"].as_str().unwrap().parse().unwrap();
    let digest = handle["definitionDigest"].as_str().unwrap();
    for (i, case) in PrCase::ALL.into_iter().enumerate() {
        let (_, report) = capture(t, preview, digest, base + 1 + i as u128, case).await;
        println!(
            "W01 candidate={} case={} units={} first_failure={:?}",
            if bad { "over-budget" } else { "reference" },
            case.name(),
            report.units(),
            report.failure()
        );
        let expected = if bad && case == PrCase::Success {
            Some(("cost", 3))
        } else {
            None
        };
        assert_eq!(report.failure(), expected);
        record(&t.pool, &agent_runtime::service(), &report)
            .await
            .unwrap();
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w01_blocks_cost_regression_even_with_a_completed_preview(owner: PgPool) {
    use promotion::{comparison, get, release, request, rollout, routes, target};
    let a = promotion::tested(&owner).await;
    enable(&owner).await;
    let api = routes(&a, actor("publisher"), target());
    let missing = get(&api, &comparison(&a), 200).await;
    assert_eq!(missing["manifest"]["eligible"], false);
    assert!(missing["manifest"]["testEvent"].is_string());
    suite(&a, 800, false).await;
    let ready = get(&api, &comparison(&a), 200).await;
    assert_eq!(ready["manifest"]["eligible"], true);
    assert_ne!(
        ready["manifest"]["evaluationDigest"],
        missing["manifest"]["evaluationDigest"]
    );
    assert_eq!(
        post(api.clone(), &release(&a), 820, Some(request(&missing)))
            .await
            .0,
        409
    );
    let first = rollout::queue_target(&a, &api, 821).await;
    let control = rollout::Control::new(&a).await;
    control.activate(&a, first, 1).await;

    let b = expensive(&a).await;
    suite(&b, 900, true).await;
    let blocked = get(&api, &comparison(&b), 200).await;
    let manifest = &blocked["manifest"];
    assert!(manifest["testEvent"].is_string());
    assert_eq!(manifest["eligible"], false);
    let failures: Vec<_> = manifest["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["status"] == "retest")
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["field"], "evaluation.success");
    assert_eq!(failures[0]["sandbox"], "cost@3");
    for review in [&ready, &blocked] {
        assert_eq!(
            post(api.clone(), &release(&b), 920, Some(request(review)))
                .await
                .0,
            409
        );
    }
    let jobs: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT version_id,state FROM irminsul.deployments WHERE environment='target-fixture'",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(jobs, [(a.version, "active".into())]);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w01_only_the_designated_runtime_can_commit_a_case_with_its_outbox(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    enable(&owner).await;
    let (id, handle) = t.open().await;
    let (_, result) = capture(
        &t,
        id,
        handle["definitionDigest"].as_str().unwrap(),
        950,
        PrCase::Success,
    )
    .await;
    let service = agent_runtime::service();
    for name in ["alice", "publisher"] {
        assert!(matches!(
            record(&t.pool, &actor(name), &result).await,
            Err(Error::Forbidden)
        ));
    }
    sqlx::query(
        "INSERT INTO irminsul.project_roles VALUES ('demo','review','other-worker','runtime'),
        ('other','review','agent-runtime','runtime')",
    )
    .execute(&owner)
    .await
    .unwrap();
    let mut foreign = agent_runtime::service();
    foreign.scope.tenant = "other".into();
    for identity in [actor("other-worker"), foreign] {
        assert!(matches!(
            record(&t.pool, &identity, &result).await,
            Err(Error::NotFound)
        ));
    }
    sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert!(record(&t.pool, &service, &result).await.is_err());
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    for count in [0, 1] {
        let rows: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM irminsul.preview_evaluations),
                 (SELECT count(*) FROM irminsul.audit_events WHERE service='evaluation'),
                 count(*) FROM irminsul.preview_evaluations r JOIN irminsul.audit_events e
                    USING (tenant_id,project_id,event_id,version_id)
                 JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
                 WHERE r.run_id::text=e.run_id AND r.preview_id::text=e.release_id
                   AND e.outcome='passed' AND r.reason='passed'",
        )
        .fetch_one(&owner)
        .await
        .unwrap();
        assert_eq!(rows, (count, count, count));
        if count == 0 {
            record(&t.pool, &service, &result).await.unwrap();
            assert!(matches!(
                record(&t.pool, &service, &result).await,
                Err(Error::Conflict)
            ));
        }
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w01_rechecks_enrollment_before_dispatching_an_older_approval(owner: PgPool) {
    use promotion::{rollout, routes, target};
    let t = promotion::tested(&owner).await;
    let api = routes(&t, actor("publisher"), target());
    let job = rollout::queue_target(&t, &api, 970).await;
    enable(&owner).await;
    let control = rollout::Control::new(&t).await;
    assert!(control.run(&t, job).await.is_err());
    assert_eq!(control.f.attempts(Register), 0);
}

async fn expensive(a: &Test) -> Test {
    // A larger system message still produces the right answer and completes
    // the normal preview. The second inference crosses the suite's cost cap.
    let drafts = DraftStore {
        pool: &a.pool,
        identity: &actor("author"),
    };
    let version = drafts.version(a.version).await.unwrap();
    let head = drafts.read(version.reference.agent_id).await.unwrap().head;
    let yaml = YAML.replace(
        "Summarize",
        &format!("{}Summarize", "Review carefully. ".repeat(64)),
    );
    let next = drafts.update(head, &yaml).await.unwrap();
    let frozen = drafts
        .freeze(
            "expensive",
            next,
            &pr::fixture_catalog(),
            &Policy::default(),
        )
        .await
        .unwrap();
    promotion::rollout::tested_version(a, frozen.version_id, 2).await
}

// Fault injection is confined to the disposable migration-owner connection.
// A missing delivery record is different from an unacknowledged delivery.
async fn lose_outbox(owner: &PgPool, version: Uuid) -> Uuid {
    sqlx::query_scalar(
        "DELETE FROM irminsul.outbox o USING irminsul.audit_events a, irminsul.preview_evaluations e
         WHERE (o.tenant_id,o.project_id,o.event_id)=(a.tenant_id,a.project_id,a.event_id)
           AND (a.tenant_id,a.project_id,a.run_id)=(e.tenant_id,e.project_id,e.run_id::text)
           AND e.scenario='timeout' AND e.version_id=$1 AND a.event_type='step_resolved' AND a.step=2
         RETURNING o.event_id",
    )
    .bind(version)
    .fetch_one(owner)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w01_checks_links_order_outbox_and_scope_without_granting_raw_access(owner: PgPool) {
    use promotion::{comparison, get, release, request, routes, target};
    let t = promotion::tested(&owner).await;
    enable(&owner).await;
    suite(&t, 800, false).await;
    let api = routes(&t, actor("publisher"), target());
    let ready = get(&api, &comparison(&t), 200).await;
    assert_eq!(ready["manifest"]["eligible"], true);
    let (event, run): (Uuid, Uuid) = sqlx::query_as(
        "SELECT event_id,run_id FROM irminsul.preview_evaluations WHERE scenario='success'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    for id in [event, run] {
        assert!(!ready.to_string().contains(&id.to_string()));
    }
    sqlx::query("INSERT INTO irminsul.project_roles VALUES ('other','review','publisher','publisher') ON CONFLICT DO NOTHING")
        .execute(&owner).await.unwrap();
    for (who, tenant) in [
        ("alice", "demo"),
        ("agent-runtime", "demo"),
        ("publisher", "other"),
        ("publisher", "demo"),
    ] {
        let mut tx = t.pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('irminsul.tenant',$1,true),set_config('irminsul.project','review',true),
            set_config('irminsul.actor',$2,true)").bind(tenant).bind(who).execute(&mut *tx).await.unwrap();
        let projected: Option<Value> =
            sqlx::query_scalar("SELECT irminsul.evaluation_coverage($1)")
                .bind(event)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        if who == "publisher" && tenant == "demo" {
            assert_eq!(projected.unwrap()["issue"], "complete");
            let counts: (i64, i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM irminsul.audit_events),
                (SELECT count(*) FROM irminsul.outbox),(SELECT count(*) FROM irminsul.steps)",
            )
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            assert_eq!(counts, (0, 0, 0));
        } else {
            assert!(projected.is_none());
        }
        tx.rollback().await.unwrap();
    }

    // Change one link at a time, without removing any events or altering
    // aggregate counts. Each owner transaction rolls back its own fault.
    for (kind, step, issue) in [
        ("preview_result", None, "receipt"),
        ("task_admitted", None, "admission"),
        ("run_claimed", None, "claim"),
        ("read_intent", Some(2), "intent"),
        ("reorder", Some(2), "intent"),
        ("step_resolved", Some(3), "resolution"),
        ("run_completed", None, "terminal"),
        ("case_assessed", None, "assessment"),
    ] {
        let mut tx = owner.begin().await.unwrap();
        sqlx::query("SELECT set_config('irminsul.tenant','demo',true),set_config('irminsul.project','review',true),
            set_config('irminsul.actor','publisher',true)").execute(&mut *tx).await.unwrap();
        let change = match kind {
            "preview_result" => sqlx::query(
                "UPDATE irminsul.audit_events SET outcome='unconfirmed' WHERE event_type=$2 AND task_id=(
                     SELECT task_id FROM irminsul.audit_events WHERE event_id=$1)",
            ).bind(event).bind(kind).execute(&mut *tx).await,
            "reorder" => sqlx::query(
                "UPDATE irminsul.audit_events SET source_sequence=DEFAULT WHERE run_id=$1 AND event_type='read_intent'",
            ).bind(run.to_string()).execute(&mut *tx).await,
            _ => sqlx::query(
                "UPDATE irminsul.audit_events SET task_id='wrong-task'
                 WHERE run_id=$1 AND event_type=$2 AND step IS NOT DISTINCT FROM $3",
            ).bind(run.to_string()).bind(kind).bind(step).execute(&mut *tx).await,
        }.unwrap();
        assert_eq!(change.rows_affected(), 1);
        let projected: Value = sqlx::query_scalar("SELECT irminsul.evaluation_coverage($1)")
            .bind(event)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(projected["issue"], issue);
        assert_eq!(projected["step"], json!(step));
        tx.rollback().await.unwrap();
    }

    lose_outbox(&owner, t.version).await;
    let gap = get(&api, &comparison(&t), 200).await;
    assert_eq!(gap["manifest"]["eligible"], false);
    let case = &gap["manifest"]["evaluation"]["cases"][2];
    assert_eq!(case["scenario"], "timeout");
    assert_eq!(case["reason"], "passed");
    assert_eq!(case["audit"], "outbox");
    assert_eq!(case["auditStep"], 2);
    assert_ne!(
        gap["manifest"]["evaluationDigest"],
        ready["manifest"]["evaluationDigest"]
    );
    for review in [&ready, &gap] {
        assert_eq!(
            post(api.clone(), &release(&t), 860, Some(request(review)))
                .await
                .0,
            409
        );
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w01_missing_evidence_stops_an_approved_dispatch(owner: PgPool) {
    use promotion::{rollout, routes, target};
    let t = promotion::tested(&owner).await;
    enable(&owner).await;
    suite(&t, 800, false).await;
    let api = routes(&t, actor("publisher"), target());
    let job = rollout::queue_target(&t, &api, 870).await;
    lose_outbox(&owner, t.version).await;
    let control = rollout::Control::new(&t).await;
    assert!(control.run(&t, job).await.is_err());
    assert_eq!(control.f.attempts(Register), 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires the dashboard build and local Chromium"]
async fn studio_browser_w01_evaluation(owner: PgPool) {
    use promotion::{rollout, target};
    use studio::release_browser;
    let a = promotion::tested(&owner).await;
    enable(&owner).await;
    release_browser(&a, target(), "missing").await;
    suite(&a, 800, false).await;
    release_browser(&a, target(), "ready").await;
    let job: Uuid =
        sqlx::query_scalar("SELECT id FROM irminsul.release_jobs WHERE action='promote_fixture'")
            .fetch_one(&owner)
            .await
            .unwrap();
    let control = rollout::Control::new(&a).await;
    control.activate(&a, job, 1).await;
    let b = expensive(&a).await;
    suite(&b, 900, true).await;
    release_browser(&b, target(), "cost").await;
    lose_outbox(&owner, b.version).await;
    release_browser(&b, target(), "gap").await;
    let jobs: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT version_id,state FROM irminsul.deployments WHERE environment='target-fixture'",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(jobs, [(a.version, "active".into())]);
    a.pool.close().await;
}
