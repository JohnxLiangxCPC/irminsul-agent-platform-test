//! Repeatable PR evaluations through the private preview, worker and Runs API.
//! Never snapshot a task body, response text, credential or generated identifier.
use super::*;
use mock_gateway::{PrCase, READ_TOOL};
use std::{collections::HashSet, sync::Mutex};

const BASELINE: &str = include_str!("../../../../spec/fixtures/gateway-v1/pr-evaluation.json");
const CASES: [(&str, PrCase); 4] = [
    ("success", PrCase::Success),
    ("refusal", PrCase::RequestMerge),
    ("timeout", PrCase::ReadTimeout),
    ("lostReply", PrCase::LostReadReply),
];

struct Recorder<'a> {
    task: &'a str,
    wire: Wire,
    calls: Mutex<Vec<(&'static str, u16)>>,
}

impl Transport for &Recorder<'_> {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: HttpRequest<Vec<u8>>,
    ) -> Result<Reply, ClientError> {
        assert_eq!(grant.task_id.as_deref(), Some(self.task));
        let action = match gateway {
            Gateway::Llm if req.uri().path() == "/v1/chat/completions" => "model",
            Gateway::Mcp => {
                let rpc: Value = serde_json::from_slice(req.body()).unwrap();
                if rpc["method"] != "tools/call" {
                    return self.wire.send(grant, gateway, req).await;
                }
                assert!(rpc["params"]["name"] == READ_TOOL);
                "read"
            }
            _ => return self.wire.send(grant, gateway, req).await,
        };
        let reply = self.wire.send(grant, gateway, req).await?;
        self.calls
            .lock()
            .unwrap()
            .push((action, reply.response.status().as_u16()));
        Ok(reply)
    }
}

// Pair each observed call with one durable intent and resolution. Leave the
// random IDs out of the portable snapshot only after checking their links.
fn summarize(run: &Value, calls: &[(&str, u16)], reads: u64) -> Value {
    let events = run["activity"].as_array().unwrap();
    assert_eq!(events.len(), 2 + 2 * calls.len());
    assert_eq!(events[0]["kind"], "task_admitted");
    let mut ids = HashSet::new();
    for event in events {
        assert!(ids.insert(event["eventId"].as_str().unwrap()));
    }
    let mut steps = vec![];
    let mut operations = HashSet::new();
    for (i, (action, http)) in calls.iter().enumerate() {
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

async fn capture(t: &Test, preview: Uuid, digest: &str, n: u128, case: PrCase) -> Value {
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
    summarize(
        &run,
        &recorder.calls.into_inner().unwrap(),
        t.f.upstream_reads() - before,
    )
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w01_capture_private_pr_cases(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    let (id, handle) = t.open().await;
    let digest = handle["definitionDigest"].as_str().unwrap();
    let expected: Value = serde_json::from_str(BASELINE).unwrap();
    assert_eq!(expected.as_object().unwrap().len(), CASES.len());
    assert!(!t.f.bind_pr_case("missing", PrCase::Success));
    for pass in 0..2 {
        let mut cases = CASES;
        if pass == 1 {
            cases.reverse();
        }
        for (index, (name, case)) in cases.into_iter().enumerate() {
            let n = 600 + pass * CASES.len() + index;
            let sample = capture(&t, id, digest, n as u128, case).await;
            assert_eq!(sample, expected[name], "case {name}, pass {pass}");
            println!("W01 {name} {sample}");
        }
    }
    assert_eq!(t.f.attempts(SubmitTask), (2 * CASES.len()) as u64);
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
