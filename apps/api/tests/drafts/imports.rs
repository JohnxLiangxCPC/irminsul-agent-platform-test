use super::*;
#[path = "../support/skill_git.rs"]
mod skill_git;
use skill_git::Repository;

const SAMPLE: &str = include_str!("../../../../spec/fixtures/skills/code-review.json");
const GIT: &str = "/api/v1/skills/imports/git";
const UPLOAD: &str = "/api/v1/skills/imports/api";
const EDIT: &str = "/api/v1/skills/code-review/imports/git";
const SOURCE: &str = r#"{"source":"review"}"#;
const ONE: Option<&str> = Some("00000000-0000-4000-8000-000000000001");
const TWO: Option<&str> = Some("00000000-0000-4000-8000-000000000002");
const THREE: Option<&str> = Some("00000000-0000-4000-8000-000000000003");
const FIRST: Option<&str> = Some("\"1\"");

async fn provision(repo: &Repository, owner: &PgPool) -> Router {
    sqlx::raw_sql(include_str!(
        "../../../../crates/storage/src/tests/identities.sql"
    ))
    .execute(owner)
    .await
    .unwrap();
    repo.register(owner).await;
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_app")
        .password(&std::env::var("IRMINSUL_TEST_PASSWORD").unwrap());
    router(PgPool::connect_with(options).await.unwrap())
}

fn actor(router: &Router, actor: &str, project: &str) -> Router {
    router.clone().layer(Extension(Identity {
        actor: actor.into(),
        scope: ProjectScope {
            tenant: "north".into(),
            project: project.into(),
        },
    }))
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn imports_bind_the_committed_blob_and_compare_verified_revisions(owner: PgPool) {
    let repo = Repository::new();
    let router = provision(&repo, &owner).await;
    let app = actor(&router, "alice", "review");
    let foreign = actor(&router, "alice", "other");
    let viewer = actor(&router, "bob", "review");
    let first = repo.commit(SAMPLE, "100644");
    repo.dirty();
    assert_eq!(call(&foreign, "POST", GIT, None, ONE, SOURCE).await.0, 404);
    assert_eq!(call(&viewer, "POST", GIT, None, ONE, SOURCE).await.0, 403);
    let saved = call(&app, "POST", GIT, None, ONE, SOURCE).await;
    assert_eq!(saved.0, 201);
    assert_eq!(saved.2["source"], format!("git:review@{first}"));
    assert_eq!(saved.2["validation"], "package-v1");
    assert_eq!(call(&app, "POST", UPLOAD, None, ONE, SOURCE).await.0, 409);
    let changed = SAMPLE.replace("Check the attempt limit.", "Count the attempts.");
    let second = repo.commit(&changed, "100644");
    assert_ne!(first, second);
    assert_eq!(call(&app, "POST", GIT, None, ONE, SOURCE).await, saved);
    assert_eq!(call(&app, "PUT", EDIT, None, TWO, SOURCE).await.0, 428);
    let update = call(&app, "PUT", EDIT, FIRST, TWO, SOURCE).await;
    assert_eq!(update.0, 200);
    assert_eq!(update.2["source"], format!("git:review@{second}"));
    assert_ne!(saved.2["digest"], update.2["digest"]);
    assert_eq!(call(&app, "PUT", EDIT, FIRST, THREE, SOURCE).await.0, 412);
    let diff = "/api/v1/skills/code-review/revisions/2/diff";
    assert_eq!(call(&foreign, "GET", diff, None, None, "").await.0, 404);
    assert_eq!(call(&viewer, "GET", diff, None, None, "").await.0, 403);
    for query in ["?base=0", "?base=2", "?base=1&base=1", "?project=other"] {
        assert_eq!(
            call(&app, "GET", &format!("{diff}{query}"), None, None, "")
                .await
                .0,
            400
        );
    }
    // Remove the source entirely. Replays and historical diffs need no Git access.
    drop(repo);
    assert_eq!(call(&app, "PUT", EDIT, FIRST, TWO, SOURCE).await, update);
    let comparison = call(&app, "GET", &format!("{diff}?base=1"), None, None, "")
        .await
        .2;
    assert_eq!(comparison["base"], saved.2);
    assert_eq!(comparison["target"], update.2);
    let files = comparison["changes"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "references/checklist.md");
    assert!(
        files[0]["before"]
            .as_str()
            .unwrap()
            .contains("attempt limit")
    );
    assert!(
        files[0]["after"]
            .as_str()
            .unwrap()
            .contains("Count the attempts.")
    );
    let initial = call(&app, "GET", diff, None, None, "").await.2;
    assert!(initial["base"].is_null());
    assert_eq!(initial["changes"]["files"].as_array().unwrap().len(), 2);
    let tag = update.1.as_deref();
    assert_eq!(call(&app, "PUT", EDIT, tag, THREE, SOURCE).await.0, 503);
    let tools = changed.replace("github__read_pr", "github__get_files");
    let result = call(
        &app,
        "PUT",
        "/api/v1/skills/code-review/imports/api",
        tag,
        THREE,
        &tools,
    )
    .await;
    assert_eq!(result.2["source"], "api");
    let delta = call(
        &app,
        "GET",
        "/api/v1/skills/code-review/revisions/3/diff?base=2",
        None,
        None,
        "",
    )
    .await
    .2;
    assert_eq!(
        delta["changes"]["toolsAdded"][0]["name"],
        "github__get_files"
    );
    assert_eq!(
        delta["changes"]["toolsRemoved"][0]["name"],
        "github__read_pr"
    );
    assert_eq!(delta["changes"]["files"], serde_json::json!([]));
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT skill_source FROM irminsul.audit_events a
        JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
        WHERE skill_revision IS NOT NULL ORDER BY skill_revision",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(
        events,
        [
            format!("git:review@{first}"),
            format!("git:review@{second}"),
            "api".into()
        ]
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn k01_rejects_invalid_imports_before_staging_at_each_entry(owner: PgPool) {
    let repo = Repository::new();
    let app = actor(&provision(&repo, &owner).await, "alice", "review");
    for invalid in [
        SAMPLE.replace("\"version\": \"1.2.0\",", ""),
        SAMPLE.replace("1.2.0", "latest"),
        SAMPLE.replace("\"version\":", "\"approved\":true,\"version\":"),
        SAMPLE.replace("\"version\":", "\"version\":\"2.0.0\",\"version\":"),
        SAMPLE.replace("references/checklist.md", "../outside.md"),
        SAMPLE.replace("Check the attempt limit.", "#!/bin/sh"),
    ] {
        repo.commit(&invalid, "100644");
        for (path, body) in [
            ("/api/v1/skills", invalid.as_str()),
            (UPLOAD, &invalid),
            (GIT, SOURCE),
        ] {
            let denied = call(&app, "POST", path, None, ONE, body).await;
            assert_eq!(denied.0, 422, "{path}");
            assert_eq!(denied.2, Value::Null);
        }
    }
    for mode in ["120000", "100755"] {
        repo.commit(SAMPLE, mode);
        assert_eq!(call(&app, "POST", GIT, None, ONE, SOURCE).await.0, 422);
    }
    repo.commit(&"a".repeat(131073), "100644");
    assert_eq!(call(&app, "POST", GIT, None, ONE, SOURCE).await.0, 422);
    for forged in [
        r#"{"source":"review","commit":"HEAD"}"#,
        r#"{"source":"review","approved":true}"#,
        r#"{"source":"review","source":"review"}"#,
        r#"["review"]"#,
        r#"{"source":"../review"}"#,
        r#"{"source":"review\u0000"}"#,
    ] {
        assert_eq!(call(&app, "POST", GIT, None, ONE, forged).await.0, 422);
    }
    let counts:(i64,i64,i64,i64,i64,i64,i64,i64,i64)=sqlx::query_as("SELECT
        (SELECT count(*) FROM irminsul.audit_events WHERE event_type='skill_loaded'),
        (SELECT count(*) FROM irminsul.skill_bindings),
        (SELECT count(*) FROM irminsul.skill_drafts),(SELECT count(*) FROM irminsul.skill_candidates),
        (SELECT count(*) FROM irminsul.idempotency_records),(SELECT count(*) FROM irminsul.versions),
        (SELECT count(*) FROM irminsul.runs), (SELECT count(*) FROM irminsul.skill_releases), count(*) FROM irminsul.audit_events e
        JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
        WHERE event_type='skill_draft_denied' AND reason_code='invalid_package'
          AND row_to_json(e)::text !~ 'checklist|github__|code-review|skill.json|SKILL.md'")
        .fetch_one(&owner).await.unwrap();
    assert_eq!(counts, (0, 0, 0, 0, 0, 0, 0, 0, 27));
    let accepted = call(&app, "POST", UPLOAD, None, ONE, SAMPLE).await;
    assert_eq!(accepted.0, 201);
    assert_eq!(accepted.2["source"], "api");
}
