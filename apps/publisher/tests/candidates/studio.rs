//! Loopback composition stays in the fixture harness. The API receives no
//! management credentials or runtime client.
use super::*;
use axum::{
    extract::Request as BrowserRequest,
    middleware::{Next, from_fn},
    routing::get,
};
use celestia_client::catalog::CatalogClient;
use contracts::compatibility::{InferenceEvidence, Status::FixturePass};
use std::{process::Stdio, sync::OnceLock};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
};

fn editor(pool: &PgPool, f: &Fixture, who: Identity) -> Router {
    let mut grant = Test::grant(&actor("alice"));
    grant.expires_at = Instant::now() + Duration::from_secs(120);
    let mut client = CatalogClient::fixture(grant, Wire::Discovery(f.clone())).unwrap();
    client.set_evidence(
        "review-fast",
        &InferenceEvidence {
            delegated_access: FixturePass,
            text_inference: FixturePass,
            tool_calling: FixturePass,
        },
    );
    api::catalog::router::<Wire>(pool.clone())
        .layer(Extension(Arc::new(client)))
        .layer(Extension(who))
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn studio_discovery_checks_binding_and_refreshes_grants_before_freeze(owner: PgPool) {
    let t = Test::new(&owner).await;
    let api = editor(&t.pool, &t.f, actor("alice"));
    let path = "/api/v1/connections/test";
    let check = |app, body| post(app, path, 55, Some(body));
    let selection = json!({"connectionRef":"sandbox"});
    assert_eq!(
        check(
            api::catalog::router::<Wire>(t.pool.clone()),
            selection.clone()
        )
        .await
        .0,
        401
    );
    assert_eq!(
        check(editor(&t.pool, &t.f, actor("bob")), selection.clone())
            .await
            .0,
        403
    );
    assert_eq!(
        check(
            api.clone(),
            json!({"connectionRef":"https://example.invalid"})
        )
        .await
        .0,
        404
    );
    assert_eq!(
        check(
            api.clone(),
            json!({"connectionRef":"sandbox","project":"other"})
        )
        .await
        .0,
        422
    );
    assert_eq!(t.f.attempts(ListModels), 0);
    let (code, report) = check(api.clone(), selection.clone()).await;
    assert_eq!(code, 200);
    assert_eq!(report["toolCalling"], "compatible");
    assert_eq!(report["readTools"], "compatible");

    let mut draft: Value = serde_json::to_value(definition::parse_draft(YAML).unwrap()).unwrap();
    draft["metadata"]["name"] = json!("author-test");
    let response = api
        .clone()
        .oneshot(
            HttpRequest::post("/api/v1/agents")
                .header("idempotency-key", key(56).to_string())
                .body(Body::from(draft.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let head: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(t.f.attempts(ListModels), 1);
    t.f.revoke_read();
    let path = format!(
        "/api/v1/agents/{}/versions",
        head["agent_id"].as_str().unwrap()
    );
    let response = api
        .clone()
        .oneshot(
            HttpRequest::post(path)
                .header("idempotency-key", key(57).to_string())
                .header("if-match", "\"1\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 422);
    t.f.disable_tool_calling();
    let (_, report) = check(api.clone(), selection.clone()).await;
    assert_eq!(report["toolCalling"], "blocked");
    assert_eq!(report["readTools"], "blocked");
    t.f.inject(ListModels, Fault::Malformed);
    assert_eq!(check(api.clone(), selection.clone()).await.0, 502);
    let before = t.f.attempts(ListModels);
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id='alice'")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(check(api, selection).await.0, 403);
    assert_eq!(t.f.attempts(ListModels), before);
    assert_eq!(
        t.f.attempts(SubmitTask) + t.f.attempts(Chat) + t.f.upstream_reads(),
        0
    );
}

// Only the test operator can run this private approval sequence. The author
// has no publisher rights. Require the reviewed sample byte for byte.
async fn publish_sample(pool: &PgPool, version: Uuid, digest: &str) -> Uuid {
    let catalog = pr::fixture_catalog();
    let (sample, _) =
        definition::compile(YAML, &catalog.scope, &catalog, &Policy::default()).unwrap();
    assert_eq!(digest, sample.digest());
    let version = version.to_string();
    let review = cli(pool, BIND, &["review-fixture", &version])
        .await
        .unwrap();
    let manifest = &review["manifest"];
    assert_eq!(manifest["versionId"], version);
    assert_eq!(manifest["definitionDigest"], digest);
    assert_eq!(manifest["visibility"], "private");
    let approval = cli(
        pool,
        BIND,
        &[
            "approve-fixture",
            &version,
            review["reviewDigest"].as_str().unwrap(),
            &expiry().to_string(),
            &key(301).to_string(),
        ],
    )
    .await
    .unwrap();
    let job = cli(
        pool,
        BIND,
        &[
            "queue-fixture",
            &version,
            approval["approvalId"].as_str().unwrap(),
            &key(302).to_string(),
        ],
    )
    .await
    .unwrap();
    Uuid::parse_str(job["jobId"].as_str().unwrap()).unwrap()
}

pub(in crate::rollout) async fn browser_command(mut app: Router) -> Command {
    // This preauthenticated harness exercises the editor independently of V17.
    app = app.route(
        "/api/v1/me",
        get(|| async { axum::Json(json!({"displayName":"Test","csrfToken":"fixture-only"})) }),
    );
    let dashboard = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dashboard");
    for (path, file, mime) in [
        ("/", "index.html", "text/html"),
        ("/app.js", "app.js", "text/javascript"),
        ("/app.css", "app.css", "text/css"),
    ] {
        let bytes = std::fs::read(dashboard.join("dist").join(file)).unwrap();
        app = app.route(
            path,
            get(move || async move { ([("content-type", mime)], bytes) }),
        );
    }
    let addr = serve(app).await;
    let mut node = Command::new("node");
    node.current_dir(dashboard)
        .env_clear()
        .envs(
            ["HOME", "PATH", "LANG", "STUDIO_SCREENSHOTS"]
                .into_iter()
                .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
        )
        .args(["tests/studio.mjs", &format!("http://{addr}")])
        .stdout(Stdio::piped())
        .stdin(Stdio::piped())
        .kill_on_drop(true);

    node
}

async fn freeze_in_browser(app: Router) -> (Child, Uuid, String) {
    let mut browser = browser_command(app).await.spawn().unwrap();
    let mut lines = BufReader::new(browser.stdout.take().unwrap()).lines();
    let frozen = tokio::time::timeout(Duration::from_secs(45), lines.next_line())
        .await
        .expect("browser freeze timed out")
        .unwrap()
        .expect("browser exited before freeze");
    let (version, digest): (Uuid, String) = serde_json::from_str(&frozen).unwrap();
    (browser, version, digest)
}

async fn run_in_browser(t: &Test, mut browser: Child) {
    browser
        .stdin
        .take()
        .unwrap()
        .write_all(b"ready")
        .await
        .unwrap();

    // Drain the first two submissions independently of the HTTP listener.
    // The third stays queued so the browser can cancel it deterministically.
    let worker = Runtime {
        pool: t.pool.clone(),
        security: |_| {},
    };
    let gateway = t.f.clone();
    let drain = tokio::spawn(async move {
        for (n, task) in ["task-1", "task-2"].into_iter().enumerate() {
            while gateway.runtime_id(task).is_none() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            if n == 1 {
                gateway.request_merge();
            }
            let result = worker
                .run_fixture(
                    key(200 + n as u128),
                    Wire::Worker(gateway.clone()),
                    &Policy::default(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.is_ok(), n == 0);
            assert_eq!(gateway.attempts(Chat), 2 + n as u64);
            assert_eq!(gateway.attempts(CallTool), 1);
        }
    });
    let status = tokio::time::timeout(Duration::from_secs(60), browser.wait())
        .await
        .expect("browser run timed out")
        .unwrap();
    if status.success() {
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap()
            .unwrap();
    } else {
        drain.abort();
    }
    // The HTTP server holds a pool clone until the runtime shuts down.
    t.pool.close().await;
    assert!(status.success());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires the dashboard build and local Chromium"]
async fn studio_browser(owner: PgPool) {
    let pool = provision(&owner).await;
    Test::grant_access(&owner).await;
    let f = Fixture::default();
    let alice = actor("alice");
    let active = Arc::new(OnceLock::<Arc<UserClient<Wire>>>::new());
    let client = active.clone();
    let previews = api::previews::router::<Wire>(pool.clone())
        .layer(Extension(alice.clone()))
        .layer(from_fn(move |mut request: BrowserRequest, next: Next| {
            if let Some(client) = client.get() {
                request.extensions_mut().insert(client.clone());
            }
            next.run(request)
        }));
    // V09 starts without a preloaded draft, candidate, or provider key.
    let existing: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.agents")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(existing, 0);
    let releases = api::releases::fixture(pool.clone(), BIND.parse().unwrap(), promotion::target())
        .layer(Extension(alice.clone()));
    let app = editor(&pool, &f, alice.clone())
        .merge(previews)
        .merge(releases);
    let (browser, version, digest) = freeze_in_browser(app).await;
    assert_eq!(counts(&owner).await, (0, 0, 0));
    assert_eq!(f.attempts(SubmitTask), 0);
    let job = publish_sample(&pool, version, &digest).await;
    let t = Test::bind(pool, version, job, f).await;
    t.ready().await;
    public_listing(&t.f).await;
    assert!(active.set(Arc::new(t.client(&alice))).is_ok());
    run_in_browser(&t, browser).await;

    let saved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.agents a JOIN irminsul.versions v ON v.agent_id=a.id
         WHERE a.slug='browser-review' AND v.frozen_by='alice' AND v.version=1",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(saved, 1);
    assert_eq!(t.f.attempts(SubmitTask), 3);
    assert_eq!(t.f.attempts(CancelTask), 1);
    assert!(t.f.runtime_id("task-1").is_some());
    assert_eq!(t.f.attempts(Chat), 3);
    assert_eq!(t.f.attempts(CallTool), 1);
    assert_eq!(t.f.upstream_reads(), 1);
    assert_eq!(t.f.attempts(Register), 1);
    assert_eq!(counts(&owner).await, (1, 1, 1));
    let completed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.versions v
         JOIN irminsul.previews p ON (v.tenant_id,v.project_id,v.id,v.digest)=
                                      (p.tenant_id,p.project_id,p.version_id,p.definition_digest)
         JOIN irminsul.preview_tasks t ON (t.tenant_id,t.project_id,t.preview_id)=
                                           (p.tenant_id,p.project_id,p.id)
         JOIN irminsul.runtime_tasks r ON (r.tenant_id,r.project_id,r.platform_task_id)=
                                           (t.tenant_id,t.project_id,t.platform_task_id)
         JOIN irminsul.runs s ON (r.tenant_id,r.project_id,r.id)=
                                 (s.tenant_id,s.project_id,s.runtime_task_id)
         WHERE t.actor_id=p.subject_id AND p.subject_id=r.subject_id
           AND v.id=$1 AND v.digest=$2 AND p.job_id=$3 AND r.version_id=v.id
           AND v.frozen_by='alice' AND v.version=1 AND t.platform_task_id='task-1' AND s.state='completed'"
    ).bind(version).bind(&digest).bind(job).fetch_one(&owner).await.unwrap();
    assert_eq!(completed, 1);
    public_denied(&t.f, version).await;
    println!(
        "V09 passed on the browser-created sample. One private rollout and no public candidate."
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires the dashboard build and local Chromium"]
async fn studio_browser_session(owner: PgPool) {
    let t = sessions::sandbox(&owner).await;
    let alice = actor("alice");
    let studio = editor(&t.pool, &t.f, alice.clone())
        .merge(t.studio(alice.clone()))
        .merge(api::sessions::router(t.pool.clone()).layer(Extension(alice)))
        .layer(Extension(api::sessions::SandboxSessions));
    let mut browser = browser_command(studio)
        .await
        .arg(t.version.to_string())
        .spawn()
        .unwrap();
    let runtime = Runtime {
        pool: t.pool.clone(),
        security: |_| panic!("storage alarm"),
    };
    let secret = storage::memory::ContentKey::new(&[4; 32]);
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = browser.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < until, "browser timed out");
        let result = runtime
            .run_session_fixture(
                key(22),
                Wire::Worker(t.f.clone()),
                &sessions::policy(),
                &secret,
                sessions::approve_pair,
            )
            .await
            .unwrap();
        if let Some(outcome) = result {
            outcome.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(75)).await;
    }
    assert_eq!(t.f.attempts(Chat), 3);
    assert_eq!(t.f.attempts(CallTool), 1);
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.memory_turns),
        (SELECT count(*) FROM irminsul.checkpoints),
        (SELECT count(*) FROM irminsul.deletion_markers WHERE erased_at IS NOT NULL)",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 2));
    t.pool.close().await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires the dashboard build and local Chromium"]
async fn studio_browser_release(owner: PgPool) {
    let t = promotion::tested(&owner).await;
    let control = promotion::rollout::Control::new(&t).await;
    for mode in [
        "retest", "approve", "unknown", "pending", "active", "rollback", "blocked",
    ] {
        if mode == "rollback" {
            let b = promotion::rollout::second_version(&owner, &t).await;
            let api = promotion::routes(&b, actor("publisher"), promotion::target());
            let job = promotion::rollout::queue_target(&b, &api, 555).await;
            control.activate(&b, job, 2).await;
        }
        if mode == "blocked" {
            let job: Uuid = sqlx::query_scalar(
                "SELECT id FROM irminsul.release_jobs WHERE action='rollback_fixture'",
            )
            .fetch_one(&owner)
            .await
            .unwrap();
            control
                .f
                .observe_runtime_card(pr::fixture_card(promotion::target().address, t.version));
            assert_eq!(control.run(&t, job).await.unwrap(), "pending");
            control.f.report_node("target-3", "node-a", true);
            control.f.report_node("target-3", "node-b", false);
            assert_eq!(control.run(&t, job).await.unwrap(), "blocked");
            let active:Uuid=sqlx::query_scalar("SELECT version_id FROM irminsul.deployments WHERE state='active' AND environment='target-fixture'")
                .fetch_one(&owner).await.unwrap();
            assert_ne!(active, t.version);
        }
        if matches!(mode, "unknown" | "pending" | "active") {
            let job: Uuid = sqlx::query_scalar(
                "SELECT id FROM irminsul.release_jobs WHERE action='promote_fixture'",
            )
            .fetch_one(&owner)
            .await
            .unwrap();
            if mode == "unknown" {
                control.f.inject(Register, Fault::LostReply);
            }
            if mode == "active" {
                for node in contracts::rollout::NODES {
                    control.f.report_node("target-1", node, true);
                }
            }
            let expected = if mode == "active" { "completed" } else { mode };
            assert_eq!(control.run(&t, job).await.unwrap(), expected);
        }
        let mut target = promotion::target();
        if mode == "retest" {
            target.catalog.tools[0].schema_digest = Some([5; 32]);
        }
        release_browser(&t, target, mode).await;
        let count:i64=sqlx::query_scalar(
            "SELECT count(*) FROM irminsul.release_jobs WHERE action='promote_fixture' AND state='queued'")
          .fetch_one(&owner).await.unwrap();
        assert_eq!(count, i64::from(mode == "approve"));
    }
    assert_eq!(t.f.attempts(Chat), 4);
    assert_eq!(t.f.attempts(CallTool), 2);
    assert_eq!(control.f.attempts(Smoke), 2);
    public_denied(&t.f, t.version).await;
    t.pool.close().await;
}

pub(super) async fn release_browser(
    t: &Test,
    target: storage::releases::promotion::FixtureTarget,
    mode: &str,
) {
    let app = promotion::routes(t, actor("publisher"), target);
    let mut command = browser_command(app).await;
    let status = tokio::time::timeout(
        Duration::from_secs(50),
        command
            .args(["release", mode, &t.version.to_string()])
            .status(),
    )
    .await
    .expect("release browser timed out")
    .unwrap();
    assert!(status.success());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires the dashboard build and local Chromium"]
async fn studio_browser_skill_bindings(owner: PgPool) {
    use storage::skill_drafts::SkillStore;
    let pool = provision(&owner).await;
    Test::grant_access(&owner).await;
    sqlx::query(
        "INSERT INTO irminsul.project_roles VALUES ('demo','review','peer','skill_reviewer')",
    )
    .execute(&owner)
    .await
    .unwrap();
    let alice = actor("alice");
    let peer = actor("peer");
    let author = SkillStore {
        pool: &pool,
        identity: &alice,
    };
    let reviewer = SkillStore {
        pool: &pool,
        identity: &peer,
    };
    let sample = include_str!("../../../../spec/fixtures/skills/code-review.json");
    let mut releases = Vec::new();
    for (n, version) in ["1.2.0", "1.3.0", "1.4.0-rc.1+build.4"]
        .into_iter()
        .enumerate()
    {
        let body = sample.replace("1.2.0", version).replace(
            "Check the attempt limit.",
            &format!("Review for {version}."),
        );
        let k = 1000 + n as u128 * 3;
        let head = if n == 0 {
            author.create(key(k), body.as_bytes()).await
        } else {
            author
                .update("code-review", n as i64, key(k), body.as_bytes())
                .await
        }
        .unwrap();
        let mut input = json!({"revision":head.revision,"digest":head.digest});
        let submission = author
            .submit(&head.name, key(k + 1), input.to_string().as_bytes())
            .await
            .unwrap();
        input["decision"] = json!("approve");
        let receipt = reviewer
            .decide(
                submission.submission_id,
                key(k + 2),
                input.to_string().as_bytes(),
            )
            .await
            .unwrap();
        releases.push(receipt.release_id.unwrap());
    }
    let f = Fixture::default();
    let app = editor(&pool, &f, alice);
    let status = browser_command(app)
        .await
        .arg("bindings")
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let pins:Vec<(i64,Uuid,String)>=sqlx::query_as(
        "SELECT v.version,b.release_id,b.owner_id FROM irminsul.versions v
         JOIN irminsul.skill_bindings b ON v.id=b.agent_version_id
         WHERE b.consumer_name='pr-summarizer' AND v.digest='sha256:'||encode(sha256(convert_to(v.content::text,'UTF8')),'hex')
         ORDER BY v.version")
        .fetch_all(&owner).await.unwrap();
    assert_eq!(
        pins,
        [
            (1, releases[0], "alice".into()),
            (2, releases[2], "alice".into())
        ]
    );
    assert_eq!(f.attempts(SubmitTask), 0);
    assert_eq!(f.attempts(CallTool), 0);
    assert_eq!(f.attempts(Chat), 0);
    pool.close().await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn private_candidate_rechecks_the_manifest_and_publisher(owner: PgPool) {
    let (pool, version, second) = setup(&owner, YAML).await;
    let fixture = api::releases::fixture(pool.clone(), BIND.parse().unwrap(), promotion::target());
    let api = fixture.clone().layer(Extension(actor("publisher")));
    let path = format!("/api/v1/versions/{version}/private-review");
    let approve = path.replace("-review", "-approvals");
    let queue = path.replace("-review", "-jobs");
    promotion::get(&fixture, &path, 401).await;
    promotion::get(
        &fixture.clone().layer(Extension(actor("author"))),
        &path,
        403,
    )
    .await;
    let (digest, _) = review(&store(&pool, &actor("publisher")), version).await;
    let body = json!({"reviewDigest":digest,"expiresAt":expiry()});
    let mut forged = body.clone();
    forged["target"] = json!("other");
    assert_eq!(post(api.clone(), &approve, 90, Some(forged)).await.0, 422);
    let moved = api::releases::fixture(
        pool.clone(),
        "127.0.0.1:8311".parse().unwrap(),
        promotion::target(),
    )
    .layer(Extension(actor("publisher")));
    assert_eq!(
        post(moved.clone(), &approve, 90, Some(body.clone()))
            .await
            .0,
        409
    );
    let mut expired = body.clone();
    expired["expiresAt"] = json!(1);
    assert_eq!(post(api.clone(), &approve, 90, Some(expired)).await.0, 403);
    assert_eq!(
        post(api.clone(), &approve, 0, Some(body.clone())).await.0,
        400
    );
    assert_eq!(counts(&owner).await, (0, 0, 0));
    let (status, receipt) = post(api.clone(), &approve, 90, Some(body.clone())).await;
    assert_eq!(status, 200);
    assert_eq!(receipt["reviewDigest"], digest);
    let job = json!({"approvalId":receipt["approvalId"]});
    let peer = fixture.layer(Extension(actor("peer")));
    for (app, path) in [
        (peer, queue.clone()),
        (moved, queue.clone()),
        (
            api.clone(),
            queue.replace(&version.to_string(), &second.to_string()),
        ),
    ] {
        assert_eq!(post(app, &path, 91, Some(job.clone())).await.0, 403);
    }
    let mut forged = job.clone();
    forged["actor"] = json!("peer");
    assert_eq!(post(api.clone(), &queue, 91, Some(forged)).await.0, 422);
    assert_eq!(counts(&owner).await, (1, 0, 0));
    assert_eq!(
        post(api.clone(), &queue, 91, Some(job.clone())).await.0,
        202
    );
    assert_eq!(
        post(api.clone(), &queue, 92, Some(job.clone())).await.0,
        409
    );
    sqlx::query(
        "DELETE FROM irminsul.connection_grants WHERE actor_id='publisher' AND tenant_id='demo'",
    )
    .execute(&owner)
    .await
    .unwrap();
    promotion::get(&api, &path, 403).await;
    assert_eq!(post(api.clone(), &approve, 90, Some(body)).await.0, 403);
    assert_eq!(post(api, &queue, 91, Some(job)).await.0, 403);
    assert_eq!(counts(&owner).await, (1, 1, 1));
    pool.close().await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires the dashboard build and local Chromium"]
async fn studio_browser_private_candidate(owner: PgPool) {
    // Only the sandbox connection is granted. No target, editor or management client.
    let (pool, version, _) = setup(&owner, YAML).await;
    let api = api::releases::fixture(pool.clone(), BIND.parse().unwrap(), promotion::target())
        .layer(Extension(actor("publisher")));
    let mut command = browser_command(api).await;
    let status = tokio::time::timeout(
        Duration::from_secs(50),
        command
            .args(["release", "private", &version.to_string()])
            .status(),
    )
    .await
    .expect("private candidate browser timed out")
    .unwrap();
    assert!(status.success());
    assert_eq!(counts(&owner).await, (1, 1, 1));
    let states: (String, String) = sqlx::query_as(
        "SELECT j.state,d.state FROM irminsul.release_jobs j
        JOIN irminsul.deployments d ON d.id=j.deployment_id WHERE d.version_id=$1",
    )
    .bind(version)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(states, ("queued".into(), "pending".into()));
    pool.close().await;
}
