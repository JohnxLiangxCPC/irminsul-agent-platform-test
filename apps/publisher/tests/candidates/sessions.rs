#[path = "latency.rs"]
mod latency;
#[path = "privacy.rs"]
mod privacy;

use super::*;
use api::sessions::SandboxSessions;
use memory::Pair;
use storage::memory::ContentKey;

const QUESTION: &str = "What was the previous retry limit?";
const ANSWER: &str = "PR 123 changes src/retry.rs to reduce the retry limit from five to three.";

pub(super) fn policy() -> Policy {
    Policy {
        allow_session: true,
        ..Policy::default()
    }
}

pub(super) async fn sandbox(owner: &PgPool) -> Test {
    let pool = provision(owner).await;
    Test::grant_access(owner).await;
    let drafts = DraftStore {
        pool: &pool,
        identity: &actor("alice"),
    };
    let draft = drafts
        .create("make", &YAML.replace("mode: task", "mode: session"))
        .await
        .unwrap();
    let v = drafts
        .freeze("freeze", draft, &pr::fixture_catalog(), &policy())
        .await
        .unwrap()
        .version_id;
    let who = actor("publisher");
    let s = store(&pool, &who);
    let approval = approve(&s, v, 1).await;
    let Receipt::Queued(job) = s.apply(v, queue(approval, 2)).await.unwrap() else {
        panic!()
    };
    let test = Test::bind(pool, v, job, Fixture::default()).await;
    test.ready().await;
    test
}

fn routes(t: &Test, who: &str) -> Router {
    let identity = actor(who);
    t.studio(identity.clone())
        .merge(api::sessions::router(t.pool.clone()).layer(Extension(identity)))
        .layer(Extension(SandboxSessions))
}

struct Inspect<'a> {
    t: &'a Test,
    expect_history: bool,
}
impl Transport for Inspect<'_> {
    async fn send(
        &self,
        g: &Grant,
        gateway: Gateway,
        req: HttpRequest<Vec<u8>>,
    ) -> Result<Reply, ClientError> {
        if req.uri().path() == "/v1/chat/completions" && g.task_id.as_deref() != Some("task-1") {
            let body: Value = serde_json::from_slice(req.body()).unwrap();
            let instructions = definition::parse_draft(YAML).unwrap().spec.instructions;
            let mut messages = vec![json!({"role":"system","content":instructions})];
            if self.expect_history {
                messages.push(json!({"role":"user","content":PR}));
                messages.push(json!({"role":"assistant","content":ANSWER}));
            }
            messages.push(json!({"role":"user","content":QUESTION}));
            assert_eq!(
                body,
                json!({"model":"review-fast","max_tokens":512,"messages":messages,
                "tools":[{"type":"function","function":{"name":"github__read_pr","parameters":{
                    "type":"object","additionalProperties":false,"required":["number"],
                    "properties":{"number":{"type":"integer","minimum":1}}}}}]})
            );
        }
        Wire::Worker(self.t.f.clone()).send(g, gateway, req).await
    }
}

pub(super) fn approve_pair(p: &Pair) -> Option<Pair> {
    (p.user == PR && p.answer == ANSWER).then(|| p.clone())
}

async fn run(t: &Test, key_material: &ContentKey, expect_history: bool) -> String {
    Runtime {
        pool: t.pool.clone(),
        security: |_| panic!("unexpected runtime alarm"),
    }
    .run_session_fixture(
        key(101),
        Inspect { t, expect_history },
        &policy(),
        key_material,
        approve_pair,
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn v10_authorized_follow_up_checks_exact_model_request_and_answer(owner: PgPool) {
    let t = sandbox(&owner).await;
    let api = routes(&t, "alice");
    let (id, _) = t.open().await;
    let path = format!("/api/v1/previews/{id}/tasks");
    let start = json!({"versionId":t.version,"optIn":true});
    let denied = api::sessions::router(t.pool.clone()).layer(Extension(actor("alice")));
    assert_eq!(
        post(denied, "/api/v1/sessions", 30, Some(start.clone()))
            .await
            .0,
        403
    );
    assert_eq!(
        post(
            api.clone(),
            "/api/v1/sessions",
            30,
            Some(json!({"versionId":t.version,"optIn":false}))
        )
        .await
        .0,
        403
    );
    let (code, session) = post(api.clone(), "/api/v1/sessions", 30, Some(start.clone())).await;
    assert_eq!(code, 201);
    assert_eq!(
        post(api.clone(), "/api/v1/sessions", 30, Some(start.clone()))
            .await
            .1,
        session
    );
    let (_, foreign) = post(routes(&t, "bob"), "/api/v1/sessions", 30, Some(start)).await;
    assert_ne!(foreign, session);
    assert_eq!(
        post(
            api.clone(),
            &path,
            31,
            Some(json!({"input":PR,"session":foreign}))
        )
        .await
        .0,
        404
    );
    assert_eq!(t.f.attempts(SubmitTask), 0);
    let first = json!({"input":PR,"session":session});
    let accepted = post(api.clone(), &path, 31, Some(first.clone())).await;
    assert_eq!(accepted.0, 202);
    assert_eq!(post(api.clone(), &path, 31, Some(first)).await, accepted);
    assert_eq!(
        post(api.clone(), &path, 31, Some(json!({"input":PR})))
            .await
            .0,
        409
    );
    let key_material = ContentKey::new(&[8; 32]);
    assert_eq!(run(&t, &key_material, false).await, ANSWER);
    let follow = json!({"input":QUESTION,"session":session});
    assert_eq!(
        post(api.clone(), &path, 32, Some(follow.clone())).await.0,
        202
    );
    assert_eq!(run(&t, &key_material, true).await, "five");
    assert_eq!(
        post(api.clone(), &path, 33, Some(json!({"input":QUESTION})))
            .await
            .0,
        202
    );
    assert_eq!(run(&t, &key_material, false).await, "No previous context.");
    let reset = format!(
        "/api/v1/sessions/{}/reset",
        session["sessionId"].as_str().unwrap()
    );
    let request = json!({"generation":1});
    assert_eq!(
        post(routes(&t, "bob"), &reset, 34, Some(request.clone()))
            .await
            .0,
        404
    );
    let (code, receipt) = post(api.clone(), &reset, 34, Some(request.clone())).await;
    assert_eq!(code, 202);
    assert_eq!(receipt["generation"], 2);
    let status_path = format!(
        "/api/v1/sessions/{}/deletions/{}",
        session["sessionId"].as_str().unwrap(),
        receipt["receipt"].as_str().unwrap()
    );
    assert_eq!(promotion::get(&api, &status_path, 200).await, receipt);
    promotion::get(&routes(&t, "bob"), &status_path, 404).await;
    let wrong_session = status_path.replace(
        session["sessionId"].as_str().unwrap(),
        foreign["sessionId"].as_str().unwrap(),
    );
    promotion::get(&api, &wrong_session, 404).await;
    assert_eq!(
        post(api.clone(), &reset, 34, Some(request)).await.1,
        receipt
    );
    assert_eq!(post(api.clone(), &path, 35, Some(follow)).await.0, 404);
    let fresh = json!({"sessionId":session["sessionId"],"generation":2});
    assert_eq!(
        post(
            api,
            &path,
            36,
            Some(json!({"input":QUESTION,"session":fresh}))
        )
        .await
        .0,
        202
    );
    assert_eq!(run(&t, &key_material, false).await, "No previous context.");
    assert_eq!(t.f.attempts(CallTool), 1);
    assert_eq!(t.f.attempts(Chat), 5);
}
