#[path = "ingress/execution.rs"]
mod execution;

use agent_runtime::{Runtime, service};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use contracts::catalog::{Catalog, CatalogTool, Effect, ModelCapability};
use mock_gateway::{AGENT, Fixture};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use storage::{Error, Identity, drafts::DraftStore, runtime::Queue};
use tower::ServiceExt;
use uuid::Uuid;

const INPUT: &str = "Private task content";
const DRAFT: &str = include_str!("../../../spec/fixtures/pr-summarizer.yaml");

struct Setup {
    app: PgPool,
    version: Uuid,
    key: [u8; 32],
    router: Router,
    failures: Arc<Mutex<Vec<a2a::Failure>>>,
}

async fn setup(owner: &PgPool) -> Setup {
    setup_draft(owner, DRAFT).await
}

async fn setup_draft(owner: &PgPool, draft: &str) -> Setup {
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES
            ('demo','review','author','author'), ('demo','review','agent-runtime','runtime'),
            ('other','review','agent-runtime','runtime');
         INSERT INTO irminsul.connections VALUES
            ('demo','review','00000000-0000-0000-0000-000000000001','sandbox','secret://demo/test');
         INSERT INTO irminsul.connection_grants VALUES
            ('demo','review','author','00000000-0000-0000-0000-000000000001');",
    )
    .execute(owner)
    .await
    .unwrap();
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_app")
        .password(&std::env::var("IRMINSUL_TEST_PASSWORD").unwrap());
    let app = PgPool::connect_with(options).await.unwrap();
    let author = Identity {
        actor: "author".into(),
        ..service()
    };
    let store = DraftStore {
        pool: &app,
        identity: &author,
    };
    let head = store.create("draft", draft).await.unwrap();
    let catalog = Catalog {
        scope: service().scope,
        connection_ref: "sandbox".into(),
        models: vec![ModelCapability {
            alias: "review-fast".into(),
            tool_calling: true,
            max_output_tokens: 1024,
        }],
        tools: vec![CatalogTool {
            namespace: "engineering".into(),
            name: "github__read_pr".into(),
            target_id: "fixture-pr-read".into(),
            effect: Some(Effect::Read),
            // Pinned by the gateway-v1 discovery test.
            schema_digest: Some(
                hex::decode("5c719e13950aeb0277a31677935c7158d6f964a7ed10c79e29ac51938ed26d08")
                    .unwrap()
                    .try_into()
                    .unwrap(),
            ),
        }],
    };
    let version = store
        .freeze("freeze", head, &catalog, &definition::Policy::default())
        .await
        .unwrap()
        .version_id;
    let mut key = [0; 32];
    SystemRandom::new().fill(&mut key).unwrap();
    let failures = Arc::new(Mutex::new(vec![]));
    let sink = failures.clone();
    let router = a2a::fixture(
        "127.0.0.1:8300".parse().unwrap(),
        version,
        key,
        Runtime {
            pool: app.clone(),
            security: move |event| sink.lock().unwrap().push(event),
        },
    );
    Setup {
        app,
        version,
        key,
        router,
        failures,
    }
}

async fn invoke(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn request(version: Uuid) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    json!({"jsonrpc":"2.0","id":"rpc-1","method":"SendMessage","params":{
        "metadata":{"tenant":"demo","project":"review","environment":"sandbox",
            "deployment":"review-private","versionId":version,"caller":"agent-gateway",
            "audience":"agent-runtime","subject":"alice","platformTaskId":"task-1","expiresAt":now+120},
        "message":{"messageId":"message-1","role":"ROLE_USER","parts":[{"text":INPUT}]}
    }})
}

fn signed(key: &[u8], rpc: &Value) -> Request<Body> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let bytes = format!("POST /a2a/pr-summarizer\nA2A-Version: 1.0\n{rpc}");
    let mac = hex::encode(hmac::sign(&key, bytes.as_bytes()).as_ref());
    Request::post(a2a::PATH)
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .header("authorization", format!("Fixture-HMAC {mac}"))
        .body(Body::from(rpc.to_string()))
        .unwrap()
}

fn submit(actor: &str) -> Request<Body> {
    submit_input(actor, INPUT)
}

fn submit_input(actor: &str, input: &str) -> Request<Body> {
    Request::post("/api/v1/tasks")
        .header("x-fixture-actor", actor)
        .header("content-type", "application/json")
        .header("idempotency-key", "submit-1")
        .body(Body::from(json!({"agent":AGENT,"input":input}).to_string()))
        .unwrap()
}

async fn counts(owner: &PgPool) -> (i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.runtime_tasks),
        (SELECT count(*) FROM irminsul.runs),(SELECT count(*) FROM irminsul.checkpoints),
        (SELECT count(*) FROM irminsul.audit_events WHERE service='agent-runtime'),
        (SELECT count(*) FROM irminsul.outbox JOIN irminsul.audit_events
           USING (tenant_id,project_id,event_id) WHERE service='agent-runtime')",
    )
    .fetch_one(owner)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn private_route_maps_ids_and_fences_competing_workers(owner: PgPool) -> Result<(), Error> {
    let s = setup(&owner).await;
    let f = Fixture::default();
    let gateway = f.private_agent(s.router.clone(), s.version.to_string(), s.key);
    let (_, card) = invoke(
        &s.router,
        Request::get("/.well-known/agent-card.json")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        card["supportedInterfaces"][0],
        json!({"url":"http://127.0.0.1:8300/a2a/pr-summarizer","protocolBinding":"JSONRPC","protocolVersion":"1.0"})
    );
    assert_eq!(card["version"], s.version.to_string());
    assert_eq!(card["skills"][0]["id"], "summarize-pull-request");
    for hidden in ["github__", "instructions", "review-fast", "secret://"] {
        assert!(!card.to_string().contains(hidden));
    }
    let (_, list) = invoke(
        &gateway,
        Request::get("/api/v1/agents").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(list["agents"], json!([]));
    assert_eq!(
        invoke(&gateway, submit("bob")).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(counts(&owner).await, (0, 0, 0, 0, 0));
    let (status, task) = invoke(&gateway, submit("alice")).await;
    assert_eq!(status, StatusCode::OK);
    let platform = task["id"].as_str().unwrap();
    let upstream = Uuid::parse_str(&f.runtime_id(platform).unwrap()).unwrap();
    assert_ne!(platform, upstream.to_string());
    assert_eq!(invoke(&gateway, submit("alice")).await.1, task);
    assert_eq!(counts(&owner).await, (1, 1, 1, 1, 1));
    let mut other = service();
    other.scope.tenant = "other".into();
    let worker = Uuid::from_u128(101);
    assert!(
        Queue {
            pool: &s.app,
            service: &other
        }
        .claim(worker)
        .await?
        .is_none()
    );
    let author = Identity {
        actor: "author".into(),
        ..service()
    };
    assert!(matches!(
        Queue {
            pool: &s.app,
            service: &author
        }
        .claim(worker)
        .await,
        Err(Error::Forbidden)
    ));
    let q = Queue {
        pool: &s.app,
        service: &service(),
    };
    let (a, b) = tokio::join!(q.claim(worker), q.claim(Uuid::from_u128(102)));
    let mut first = match (a?, b?) {
        (Some(lease), None) | (None, Some(lease)) => lease,
        _ => panic!("expected one claim"),
    };
    assert_eq!(first.platform_task_id, platform);
    assert_eq!(first.runtime_task_id, upstream);
    assert_ne!(first.run_id, upstream);
    assert_eq!(first.version_id, s.version);
    assert_eq!(first.subject, "alice");
    assert_eq!(first.input, INPUT);
    assert_eq!((first.state_version, first.lease_epoch), (2, 1));
    q.renew(&mut first).await?;
    assert_eq!(first.state_version, 3);
    sqlx::query("UPDATE irminsul.runs SET lease_until=clock_timestamp()-interval '1 second'")
        .execute(&owner)
        .await?;
    let mut next = q.claim(first.lease_owner).await?.unwrap();
    assert_eq!(next.run_id, first.run_id);
    assert_eq!((next.lease_epoch, next.state_version), (2, 4));
    assert!(matches!(
        q.renew(&mut first).await,
        Err(Error::StaleRevision)
    ));
    q.renew(&mut next).await?;
    // A potentially dispatched step requires reconciliation before recovery.
    sqlx::raw_sql(
        "INSERT INTO irminsul.steps
            SELECT tenant_id, project_id, id, 1, gen_random_uuid(), 'intent', lease_epoch, 'model'
            FROM irminsul.runs;
         UPDATE irminsul.runs SET lease_until=clock_timestamp()-interval '1 second';",
    )
    .execute(&owner)
    .await?;
    assert!(q.claim(worker).await?.is_none());
    assert_eq!(counts(&owner).await, (1, 1, 1, 3, 3));
    let evidence: Vec<String> = sqlx::query_scalar(
        "SELECT to_json(e)::text FROM irminsul.audit_events e WHERE service='agent-runtime'",
    )
    .fetch_all(&owner)
    .await?;
    for event in evidence {
        assert!(!event.contains(INPUT));
        assert!(
            event.contains(platform)
                && event.contains("alice")
                && event.contains(&first.run_id.to_string())
        );
    }
    assert_eq!(f.upstream_reads(), 0);
    assert!(s.failures.lock().unwrap().is_empty());
    Ok(())
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn bad_signatures_and_invalid_bindings_never_enqueue(owner: PgPool) {
    let s = setup(&owner).await;
    let original = request(s.version);
    let mut missing = signed(&s.key, &original);
    missing.headers_mut().remove("authorization");
    let mut changed = signed(&s.key, &original);
    *changed.body_mut() = Body::from("{}");
    for req in [missing, changed, signed(&[0; 32], &original)] {
        assert_eq!(invoke(&s.router, req).await.0, StatusCode::UNAUTHORIZED);
    }
    for (field, value) in [
        ("tenant", json!("other")),
        ("project", json!("other")),
        ("deployment", json!("other")),
        ("environment", json!("live")),
        ("versionId", json!(Uuid::nil())),
        ("subject", json!("bob")),
        ("caller", json!("user")),
        ("audience", json!("publisher")),
        ("platformTaskId", json!("")),
        ("expiresAt", json!(1)),
    ] {
        let mut rpc = original.clone();
        rpc["params"]["metadata"][field] = value;
        assert_eq!(
            invoke(&s.router, signed(&s.key, &rpc)).await.0,
            StatusCode::FORBIDDEN
        );
    }
    let mut version = signed(&s.key, &original);
    version
        .headers_mut()
        .insert("a2a-version", "0.3".parse().unwrap());
    assert_eq!(invoke(&s.router, version).await.0, StatusCode::BAD_REQUEST);
    for path in [
        "/method",
        "/params/message/role",
        "/params/message/messageId",
        "/params/message/parts/0/text",
    ] {
        let mut rpc = original.clone();
        *rpc.pointer_mut(path).unwrap() = json!("");
        assert_eq!(
            invoke(&s.router, signed(&s.key, &rpc)).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let mut huge = signed(&s.key, &original);
    *huge.body_mut() = Body::from(vec![0; 100 * 1024]);
    assert_eq!(
        invoke(&s.router, huge).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(s.failures.lock().unwrap().len(), 19);
    assert_eq!(counts(&owner).await, (0, 0, 0, 0, 0));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn concurrent_replays_return_one_task_and_changed_requests_conflict(owner: PgPool) {
    let s = setup(&owner).await;
    let original = request(s.version);
    let mut retry = original.clone();
    retry["id"] = json!("rpc-2");
    let (a, b) = tokio::join!(
        invoke(&s.router, signed(&s.key, &original)),
        invoke(&s.router, signed(&s.key, &retry))
    );
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK));
    assert_eq!(a.1["id"], "rpc-1");
    assert_eq!(b.1["id"], "rpc-2");
    assert_eq!(a.1["result"], b.1["result"]);
    assert!(a.1["result"]["task"]["id"].is_string());
    for path in [
        "/params/message/parts/0/text",
        "/params/message/messageId",
        "/params/metadata/platformTaskId",
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(path).unwrap() = json!("replacement");
        assert_eq!(
            invoke(&s.router, signed(&s.key, &changed)).await.0,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(counts(&owner).await, (1, 1, 1, 1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn missing_outbox_rolls_back_mapping_and_claim(owner: PgPool) -> Result<(), Error> {
    let s = setup(&owner).await;
    let deny = "REVOKE INSERT (tenant_id,project_id,event_id) ON irminsul.outbox FROM irminsul_app";
    sqlx::query(deny).execute(&owner).await?;
    let submit = || invoke(&s.router, signed(&s.key, &request(s.version)));
    assert_eq!(submit().await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert!(matches!(
        s.failures.lock().unwrap().as_slice(),
        [a2a::Failure::StorageUnavailable]
    ));
    assert_eq!(counts(&owner).await, (0, 0, 0, 0, 0));
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await?;
    assert_eq!(submit().await.0, StatusCode::OK);
    sqlx::query(deny).execute(&owner).await?;
    let q = Queue {
        pool: &s.app,
        service: &service(),
    };
    assert!(q.claim(Uuid::from_u128(1)).await.is_err());
    let state: (String, i64) = sqlx::query_as("SELECT state,lease_epoch FROM irminsul.runs")
        .fetch_one(&owner)
        .await?;
    assert_eq!(state, ("queued".into(), 0));
    assert_eq!(counts(&owner).await, (1, 1, 1, 1, 1));
    Ok(())
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn fixture_binary_rejects_unsigned_tcp_and_keeps_a_private_security_log(owner: PgPool) {
    use sqlx::ConnectOptions;
    use std::{fs, os::unix::fs::PermissionsExt, process::Stdio, time::Duration};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpStream,
        process::Command,
        time::timeout,
    };
    let s = setup(&owner).await;
    let log = std::env::temp_dir().join(format!("irminsul-test-{}.log", s.version));
    let mut url = s.app.connect_options().to_url_lossy();
    url.set_password(Some(&std::env::var("IRMINSUL_TEST_PASSWORD").unwrap()))
        .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-runtime"))
        .arg("serve-fixture")
        .env_clear()
        .env("IRMINSUL_RUNTIME_BIND", "127.0.0.1:0")
        .env("IRMINSUL_RUNTIME_VERSION", s.version.to_string())
        .env("IRMINSUL_RUNTIME_KEY", hex::encode(s.key))
        .env("IRMINSUL_SECURITY_LOG", &log)
        .env("DATABASE_URL", url.as_str())
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    timeout(Duration::from_secs(15),async {
        let line=out.next_line().await.unwrap().unwrap();
        let address:std::net::SocketAddr=line.strip_prefix("fixture runtime listening on ").unwrap().parse().unwrap();
        assert!(address.ip().is_loopback());
        let rpc=request(s.version);
        let signed=signed(&s.key,&rpc);
        let auth=signed.headers()["authorization"].to_str().unwrap();
        for (header, code) in [(String::new(),"401"),(format!("Authorization: {auth}\r\n"),"200")] {
            let mut socket=TcpStream::connect(address).await.unwrap();
            let wire=format!("POST {} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{header}A2A-Version: 1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{rpc}",a2a::PATH,rpc.to_string().len());
            socket.write_all(wire.as_bytes()).await.unwrap();
            let mut response=String::new();
            socket.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with(&format!("HTTP/1.1 {code} ")));
            if code=="200" {
                assert!(response.contains("TASK_STATE_SUBMITTED"));
            }
        }
        assert!(Command::new("kill").arg("-INT").arg(child.id().unwrap().to_string()).status().await.unwrap().success());
        assert!(child.wait().await.unwrap().success());
    }).await.expect("runtime did not respond or shut down");
    assert_eq!(
        fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), "Unauthenticated\n");
    fs::remove_file(log).unwrap();
    assert_eq!(counts(&owner).await, (1, 1, 1, 1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn leased_work_uses_frozen_content_and_discards_late_results(
    owner: PgPool,
) -> Result<(), Error> {
    use agent_runtime::execute_one;
    let s = setup(&owner).await;
    let worker = Uuid::from_u128(42);
    let empty = execute_one(&s.app, worker, async |_, _| panic!("no task")).await?;
    assert!(empty.is_none());
    assert_eq!(
        invoke(&s.router, signed(&s.key, &request(s.version)))
            .await
            .0,
        StatusCode::OK
    );
    let delayed = execute_one(&s.app, worker, async |lease, version| {
        assert_eq!(version.reference.version_id, lease.version_id);
        assert_eq!(version.reference.version_id, s.version);
        assert!(version.content.get().contains("review-fast"));
        assert_eq!(lease.input, INPUT);
        sqlx::query("UPDATE irminsul.runs SET lease_until=clock_timestamp()-interval '1 second'")
            .execute(&owner)
            .await
            .unwrap();
        "late"
    })
    .await;
    assert!(matches!(delayed, Err(Error::StaleRevision)));
    let (lease, result) = execute_one(&s.app, worker, async |lease, _| {
        lease.platform_task_id.clone()
    })
    .await?
    .unwrap();
    assert_eq!(lease.lease_epoch, 2);
    assert_eq!(result, "task-1");
    Ok(())
}
