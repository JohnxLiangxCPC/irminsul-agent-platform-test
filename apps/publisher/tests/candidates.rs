#[path = "candidates/rollout.rs"]
mod rollout;
use contracts::pr;
use definition::Policy;
use serde_json::{Value, json};
use sqlx::{ConnectOptions, PgPool, postgres::PgPoolOptions};
use std::time::{SystemTime, UNIX_EPOCH};
use storage::{
    Error, Identity,
    drafts::DraftStore,
    releases::{Receipt, ReleaseStore, Request},
};
use uuid::Uuid;

const YAML: &str = include_str!("../../../spec/fixtures/pr-summarizer.yaml");
const BIND: &str = "127.0.0.1:8300";

fn key(n: u128) -> Uuid {
    Uuid::from_u128(n)
}
fn expiry() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 300
}
fn actor(id: &str) -> Identity {
    Identity {
        scope: pr::fixture_catalog().scope,
        actor: id.into(),
    }
}

async fn app(owner: &PgPool) -> PgPool {
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_app")
        .password(&std::env::var("IRMINSUL_TEST_PASSWORD").unwrap());
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap()
}

async fn provision(owner: &PgPool) -> PgPool {
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES
          ('demo','review','author','author'),('demo','review','publisher','publisher'),
          ('demo','review','peer','publisher'),('demo','review','viewer','viewer'),
          ('other','review','publisher','publisher');
         INSERT INTO irminsul.connections VALUES
          ('demo','review','00000000-0000-0000-0000-000000000001','sandbox','secret://test/private'),
          ('other','review','00000000-0000-0000-0000-000000000002','sandbox','secret://other/private');
         INSERT INTO irminsul.connection_grants VALUES
          ('demo','review','author','00000000-0000-0000-0000-000000000001'),
          ('demo','review','publisher','00000000-0000-0000-0000-000000000001'),
          ('demo','review','peer','00000000-0000-0000-0000-000000000001'),
          ('other','review','publisher','00000000-0000-0000-0000-000000000002');"
    ).execute(owner).await.unwrap();
    app(owner).await
}

async fn setup(owner: &PgPool, yaml: &str) -> (PgPool, Uuid, Uuid) {
    let pool = provision(owner).await;
    let drafts = DraftStore {
        pool: &pool,
        identity: &actor("author"),
    };
    let catalog = pr::fixture_catalog();
    let head = drafts.create("create", yaml).await.unwrap();
    let first = drafts
        .freeze("first", head, &catalog, &Policy::default())
        .await
        .unwrap();
    let head = drafts
        .update(head, &yaml.replace("Summarize", "Review"))
        .await
        .unwrap();
    let second = drafts
        .freeze("second", head, &catalog, &Policy::default())
        .await
        .unwrap();
    (pool, first.version_id, second.version_id)
}

fn store<'a>(pool: &'a PgPool, identity: &'a Identity) -> ReleaseStore<'a> {
    ReleaseStore {
        pool,
        identity,
        runtime: BIND.parse().unwrap(),
    }
}

async fn review(store: &ReleaseStore<'_>, version: Uuid) -> (String, Value) {
    let Receipt::Review(review) = store.apply(version, Request::Review).await.unwrap() else {
        panic!()
    };
    (review.digest().to_owned(), review.manifest().clone())
}

async fn approve(store: &ReleaseStore<'_>, version: Uuid, n: u128) -> Uuid {
    let (digest, _) = review(store, version).await;
    let request = Request::Approve {
        key: key(n),
        review_digest: &digest,
        expires_at: expiry(),
    };
    let Receipt::Approved(id) = store.apply(version, request).await.unwrap() else {
        panic!()
    };
    id
}

fn queue(approval_id: Uuid, n: u128) -> Request<'static> {
    Request::Queue {
        key: key(n),
        approval_id,
    }
}

async fn counts(owner: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.approvals),
        (SELECT count(*) FROM irminsul.deployments),(SELECT count(*) FROM irminsul.release_jobs)",
    )
    .fetch_one(owner)
    .await
    .unwrap()
}

async fn cli(pool: &PgPool, bind: &str, args: &[&str]) -> Result<Value, ()> {
    invoke(pool, bind, args, "").await
}

async fn invoke(pool: &PgPool, bind: &str, args: &[&str], management: &str) -> Result<Value, ()> {
    let mut url = pool.connect_options().to_url_lossy();
    let password = std::env::var("IRMINSUL_TEST_PASSWORD").unwrap();
    url.set_password(Some(&password)).unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_publisher"))
        .env_clear()
        .args(args)
        .env("IRMINSUL_RUNTIME_BIND", bind)
        .env("IRMINSUL_MOCK_MANAGEMENT_BIND", management)
        .env("IRMINSUL_MOCK_AGENT_BIND", management)
        .env("IRMINSUL_TARGET_RUNTIME_BIND", "127.0.0.1:8390")
        .env("DATABASE_URL", url.as_str())
        .output()
        .await
        .unwrap();
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        for banned in [
            &password,
            "secret://",
            "github__",
            "fixture-pr-read",
            "review-fast",
            "Summarize the requested",
            "untrusted data",
        ] {
            assert!(!text.contains(banned));
        }
    }
    if !output.status.success() {
        assert!(output.stdout.is_empty());
        return Err(());
    }
    Ok(serde_json::from_slice(&output.stdout).unwrap())
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn binary_reviews_approves_and_queues_only_the_private_candidate(owner: PgPool) {
    let (app, v, _) = setup(&owner, YAML).await;
    let version = v.to_string();
    let args = ["review-fixture", &version];
    for bad in ["0.0.0.0:8300", "127.0.0.1:0", "https://example.invalid"] {
        assert!(cli(&app, bad, &args).await.is_err());
    }
    assert!(cli(&app, BIND, &["publish", &version]).await.is_err());
    let bundle = cli(&app, BIND, &args).await.unwrap();
    assert_eq!(cli(&app, BIND, &args).await.unwrap(), bundle);
    let manifest = &bundle["manifest"];
    assert_eq!(manifest["visibility"], "private");
    assert_eq!(
        manifest["agentCard"],
        pr::fixture_card(BIND.parse().unwrap(), v)
    );
    assert_eq!(
        manifest["registration"]["digest"],
        manifest["definitionDigest"]
    );
    assert_eq!(
        manifest["registration"]["name"],
        format!("pr-summarizer-preview-{v}")
    );
    assert_eq!(manifest["diff"]["baseline"], Value::Null);
    let digest = bundle["reviewDigest"].as_str().unwrap();
    assert_eq!(
        digest,
        definition::content_digest(&serde_json::to_vec(manifest).unwrap())
    );
    assert_eq!(counts(&owner).await, (0, 0, 0));
    let until = expiry().to_string();
    let op = key(1).to_string();
    let approve = ["approve-fixture", &version, digest, &until, &op];
    let granted = cli(&app, BIND, &approve).await.unwrap();
    assert_eq!(cli(&app, BIND, &approve).await.unwrap(), granted);
    let queue = [
        "queue-fixture",
        &version,
        granted["approvalId"].as_str().unwrap(),
        &op,
    ];
    let queued = cli(&app, BIND, &queue).await.unwrap();
    assert_eq!(queued["status"], "queued");
    assert_eq!(cli(&app, BIND, &queue).await.unwrap(), queued);
    assert_eq!(counts(&owner).await, (1, 1, 1));
    let job:(Uuid,String,String,Value)=sqlx::query_as(
        "SELECT j.id,j.state,d.state,d.manifest FROM irminsul.release_jobs j JOIN irminsul.deployments d
         ON (d.tenant_id,d.project_id,d.id)=(j.tenant_id,j.project_id,j.deployment_id)"
    ).fetch_one(&owner).await.unwrap();
    assert_eq!(
        job,
        (
            Uuid::parse_str(queued["jobId"].as_str().unwrap()).unwrap(),
            "queued".into(),
            "pending".into(),
            manifest.clone()
        )
    );
    let events:Vec<String>=sqlx::query_scalar(
        "SELECT event_type FROM irminsul.audit_events JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
         WHERE service='publisher' ORDER BY source_sequence"
    ).fetch_all(&owner).await.unwrap();
    assert_eq!(
        events,
        [
            "candidate_reviewed",
            "candidate_reviewed",
            "candidate_approved",
            "registration_queued"
        ]
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn changed_scope_expiration_and_replays_fail_closed(owner: PgPool) {
    let (pool, first, second) = setup(&owner, YAML).await;
    let publisher = actor("publisher");
    let s = store(&pool, &publisher);
    let (digest, _) = review(&s, first).await;
    let until = expiry();
    let request = |expires_at| Request::Approve {
        key: key(1),
        review_digest: &digest,
        expires_at,
    };
    assert!(matches!(
        s.apply(first, request(1)).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        s.apply(second, request(until)).await,
        Err(Error::Conflict)
    ));
    let Receipt::Approved(id) = s.apply(first, request(until)).await.unwrap() else {
        panic!()
    };
    assert!(matches!(
        s.apply(first, request(until + 1)).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        s.apply(second, queue(id, 2)).await,
        Err(Error::Forbidden)
    ));
    let mut moved = store(&pool, &publisher);
    moved.runtime = "127.0.0.1:8301".parse().unwrap();
    assert_ne!(review(&moved, first).await.0, digest);
    assert!(matches!(
        moved.apply(first, queue(id, 2)).await,
        Err(Error::Forbidden)
    ));
    let peer = actor("peer");
    assert!(matches!(
        store(&pool, &peer).apply(first, queue(id, 2)).await,
        Err(Error::Forbidden)
    ));
    sqlx::query(
        "UPDATE irminsul.approvals SET approved_at=now()-interval '2 minutes',
        expires_at=now()-interval '1 minute'",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(matches!(
        s.apply(first, queue(id, 2)).await,
        Err(Error::Forbidden)
    ));
    assert_eq!(counts(&owner).await, (1, 0, 0));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn concurrent_consumption_creates_one_job_and_no_orphan_deployment(owner: PgPool) {
    let (pool, v, _) = setup(&owner, YAML).await;
    let other = app(&owner).await;
    let publisher = actor("publisher");
    let a = store(&pool, &publisher);
    let b = store(&other, &publisher);
    let id = approve(&a, v, 1).await;
    let (one, two) = tokio::join!(a.apply(v, queue(id, 2)), b.apply(v, queue(id, 3)));
    let (job, n) = match (one, two) {
        (Ok(Receipt::Queued(job)), Err(Error::Conflict)) => (job, 2),
        (Err(Error::Conflict), Ok(Receipt::Queued(job))) => (job, 3),
        _ => panic!("expected one committed job"),
    };
    assert!(matches!(a.apply(v,queue(id,n)).await,Ok(Receipt::Queued(same)) if job==same));
    let repeat = approve(&a, v, 4).await;
    assert!(matches!(
        a.apply(v, queue(repeat, 5)).await,
        Err(Error::Conflict)
    ));
    assert_eq!(counts(&owner).await, (2, 1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn only_reviewed_skills_and_frozen_schemas_are_eligible(owner: PgPool) {
    let yaml = YAML.replace(pr::SKILL, "another-skill");
    let (pool, v, _) = setup(&owner, &yaml).await;
    let who = actor("publisher");
    let s = store(&pool, &who);
    assert!(matches!(
        s.apply(v, Request::Review).await,
        Err(Error::Definition(_))
    ));
    let drafts = DraftStore {
        pool: &pool,
        identity: &actor("author"),
    };
    let mut catalog = pr::fixture_catalog();
    catalog.tools[0].schema_digest = Some([1; 32]);
    let version = drafts.version(v).await.unwrap();
    let head = drafts.read(version.reference.agent_id).await.unwrap().head;
    let head = drafts.update(head, YAML).await.unwrap();
    let changed = drafts
        .freeze("schema", head, &catalog, &Policy::default())
        .await
        .unwrap();
    assert!(matches!(
        s.apply(changed.version_id, Request::Review).await,
        Err(Error::Definition(definition::CompileError::SchemaChanged))
    ));
    assert_eq!(counts(&owner).await, (0, 0, 0));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn reused_connection_rechecks_actor_project_and_current_grant(owner: PgPool) {
    let (pool, v, _) = setup(&owner, YAML).await;
    let who = actor("publisher");
    let s = store(&pool, &who);
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let id = approve(&s, v, 1).await;
    for other in [actor("author"), actor("viewer")] {
        let denied = store(&pool, &other);
        assert!(matches!(
            denied.apply(v, Request::Review).await,
            Err(Error::Forbidden)
        ));
        assert!(matches!(
            denied.apply(v, queue(id, 2)).await,
            Err(Error::Forbidden)
        ));
    }
    let mut foreign = actor("publisher");
    foreign.scope.tenant = "other".into();
    assert!(matches!(
        store(&pool, &foreign).apply(v, Request::Review).await,
        Err(Error::NotFound)
    ));
    sqlx::query(
        "DELETE FROM irminsul.connection_grants WHERE actor_id='publisher' AND tenant_id='demo'",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(matches!(
        s.apply(v, queue(id, 2)).await,
        Err(Error::Forbidden)
    ));
    let unscoped:(i32,i64,i64,i64)=sqlx::query_as(
        "SELECT pg_backend_pid(),(SELECT count(*) FROM irminsul.approvals),
           (SELECT count(*) FROM irminsul.deployments),(SELECT count(*) FROM irminsul.release_jobs)"
    ).fetch_one(&pool).await.unwrap();
    assert_eq!(unscoped, (pid, 0, 0, 0));
    assert_eq!(counts(&owner).await, (1, 0, 0));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn audit_outage_preserves_unused_approval_and_allows_a_retry(owner: PgPool) {
    let (pool, v, _) = setup(&owner, YAML).await;
    let who = actor("publisher");
    let s = store(&pool, &who);
    let id = approve(&s, v, 1).await;
    sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert!(matches!(
        s.apply(v, queue(id, 2)).await,
        Err(Error::Database(_))
    ));
    assert_eq!(counts(&owner).await, (1, 0, 0));
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert!(matches!(
        s.apply(v, queue(id, 2)).await,
        Ok(Receipt::Queued(_))
    ));
    assert_eq!(counts(&owner).await, (1, 1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn baseline_change_needs_new_review_and_one_active_alias_is_enforced(owner: PgPool) {
    let (pool, a, b) = setup(&owner, YAML).await;
    let who = actor("publisher");
    let s = store(&pool, &who);
    let first = approve(&s, a, 1).await;
    s.apply(a, queue(first, 2)).await.unwrap();
    let stale = approve(&s, b, 3).await;
    // Simulate a separately verified active binding as the migration owner.
    sqlx::query("UPDATE irminsul.deployments SET state='active'")
        .execute(&owner)
        .await
        .unwrap();
    assert!(matches!(
        s.apply(b, queue(stale, 4)).await,
        Err(Error::Forbidden)
    ));
    let (_, manifest) = review(&s, b).await;
    assert_eq!(manifest["diff"]["baseline"]["versionId"], a.to_string());
    assert_eq!(
        manifest["diff"]["changedDefinitionFields"],
        json!(["instructions"])
    );
    let second = approve(&s, b, 5).await;
    s.apply(b, queue(second, 6)).await.unwrap();
    let duplicate =
        sqlx::query("UPDATE irminsul.deployments SET state='active' WHERE version_id=$1")
            .bind(b)
            .execute(&owner)
            .await
            .unwrap_err();
    assert!(duplicate.as_database_error().unwrap().is_unique_violation());
    sqlx::query("UPDATE irminsul.deployments SET state='draining' WHERE version_id=$1")
        .bind(a)
        .execute(&owner)
        .await
        .unwrap();
    sqlx::query("UPDATE irminsul.deployments SET state='active' WHERE version_id=$1")
        .bind(b)
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(counts(&owner).await, (3, 2, 2));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn application_cannot_bypass_project_policies_or_rewrite_approval(owner: PgPool) {
    let (pool, v, _) = setup(&owner, YAML).await;
    let who = actor("publisher");
    let s = store(&pool, &who);
    let id = approve(&s, v, 1).await;
    s.apply(v, queue(id, 2)).await.unwrap();
    for (tenant, actor, expected) in [
        ("demo", "publisher", 1),
        ("demo", "author", 0),
        ("other", "publisher", 0),
    ] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "SELECT set_config('irminsul.tenant',$1,true),set_config('irminsul.project','review',true),
                    set_config('irminsul.actor',$2,true)"
        ).bind(tenant).bind(actor).execute(&mut *tx).await.unwrap();
        let visible:(i64,i64,i64)=sqlx::query_as(
            "SELECT (SELECT count(*) FROM irminsul.approvals),(SELECT count(*) FROM irminsul.deployments),
                    (SELECT count(*) FROM irminsul.release_jobs)"
        ).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(visible, (expected, expected, expected));
        let err = sqlx::query("UPDATE irminsul.approvals SET expires_at=now()+interval '1 year'")
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().code().as_deref(),
            Some("42501")
        );
        tx.rollback().await.unwrap();
    }
    assert_eq!(counts(&owner).await, (1, 1, 1));
}
