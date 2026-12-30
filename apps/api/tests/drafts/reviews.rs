use super::*;
use serde_json::json;

const SAMPLE: &str = include_str!("../../../../spec/fixtures/skills/code-review.json");
const QUEUE: &str = "/api/v1/skill-submissions";
const HISTORY: &str = "/api/v1/skills/code-review/submissions";
const KEY: Option<&str> = Some("00000000-0000-4000-8000-000000000001");
const RETRY: Option<&str> = Some("00000000-0000-4000-8000-000000000002");

async fn setup(owner: &PgPool) -> Result<Router, sqlx::Error> {
    sqlx::raw_sql(include_str!(
        "../../../../crates/storage/src/tests/identities.sql"
    ))
    .execute(owner)
    .await?;
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES
        ('north','review','alice','skill_reviewer'), ('north','review','peer','skill_reviewer'),
        ('north','other','peer','skill_reviewer')",
    )
    .execute(owner)
    .await?;
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_app")
        .password(&std::env::var("IRMINSUL_TEST_PASSWORD").unwrap());
    Ok(router(PgPool::connect_with(options).await?))
}

fn actor(routes: &Router, name: &str, project: &str) -> Router {
    routes.clone().layer(Extension(Identity {
        actor: name.into(),
        scope: ProjectScope {
            tenant: "north".into(),
            project: project.into(),
        },
    }))
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn review_routes_enforce_project_identity_and_exact_snapshot(
    owner: PgPool,
) -> Result<(), sqlx::Error> {
    let routes = setup(&owner).await?;
    let author = actor(&routes, "alice", "review");
    let peer = actor(&routes, "peer", "review");
    let viewer = actor(&routes, "bob", "review");
    let foreign = actor(&routes, "peer", "other");
    let saved = call(&author, "POST", "/api/v1/skills", None, KEY, SAMPLE).await;
    assert_eq!(saved.0, 201);
    let digest = &saved.2["digest"];
    let pin = json!({"revision":1,"digest":digest}).to_string();
    assert_eq!(call(&routes, "GET", QUEUE, None, None, "").await.0, 401);
    assert_eq!(call(&viewer, "GET", QUEUE, None, None, "").await.0, 403);
    assert_eq!(call(&peer, "POST", HISTORY, None, KEY, &pin).await.0, 403);
    assert_eq!(
        call(&author, "POST", HISTORY, None, None, &pin).await.0,
        400
    );
    let stale = json!({"revision":1,"digest":"other"}).to_string();
    assert_eq!(
        call(&author, "POST", HISTORY, None, KEY, &stale).await.0,
        412
    );
    let forged = json!({"revision":1,"digest":digest,"approved":true}).to_string();
    assert_eq!(
        call(&author, "POST", HISTORY, None, KEY, &forged).await.0,
        422
    );
    let submitted = call(&author, "POST", HISTORY, None, KEY, &pin).await;
    assert_eq!(submitted.0, 201);
    assert_eq!(
        submitted,
        call(&author, "POST", HISTORY, None, KEY, &pin).await
    );
    assert_eq!(
        call(&author, "POST", HISTORY, None, KEY, &stale).await.0,
        409
    );
    assert_eq!(
        call(&author, "POST", HISTORY, None, RETRY, &pin).await.0,
        409
    );

    let id = submitted.2["submissionId"].as_str().unwrap();
    let detail = format!("{QUEUE}/{id}");
    let path = format!("{detail}/decisions");
    let list = call(&peer, "GET", QUEUE, None, None, "").await.2;
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["eligible"], true);
    assert_eq!(list[0]["status"], "pending");
    assert_eq!(
        call(&author, "GET", HISTORY, None, None, "").await.2[0]["eligible"],
        false
    );
    let page = format!("{QUEUE}?before={}", list[0]["ordinal"]);
    assert_eq!(call(&peer, "GET", &page, None, None, "").await.2, json!([]));
    assert_eq!(
        call(&foreign, "GET", QUEUE, None, None, "").await.2,
        json!([])
    );
    assert_eq!(call(&foreign, "GET", &detail, None, None, "").await.0, 404);
    assert_eq!(call(&viewer, "GET", &detail, None, None, "").await.0, 403);
    assert_eq!(
        call(
            &peer,
            "GET",
            &format!("{detail}?project=other"),
            None,
            None,
            ""
        )
        .await
        .0,
        400
    );
    let snapshot = call(&peer, "GET", &detail, None, None, "").await.2;
    assert_eq!(snapshot["submission"], list[0]);
    assert_eq!(snapshot["comparison"]["target"], saved.2);

    let mut input = json!({"revision":1,"digest":digest,"decision":"approve"});
    for app in [&author, &viewer] {
        assert_eq!(
            call(app, "POST", &path, None, KEY, &input.to_string())
                .await
                .0,
            403
        );
    }
    assert_eq!(
        call(&foreign, "POST", &path, None, KEY, &input.to_string())
            .await
            .0,
        404
    );
    for (method, uri) in [
        ("POST", "/api/v1/skills/code-review/versions"),
        ("PUT", "/api/v1/skills/code-review/versions/1.2.0"),
    ] {
        assert_eq!(call(&author, method, uri, None, None, SAMPLE).await.0, 403);
    }
    input["decision"] = json!("request_changes");
    input["reason"] = json!("  ");
    assert_eq!(
        call(&peer, "POST", &path, None, KEY, &input.to_string())
            .await
            .0,
        422
    );
    input["reason"] = json!("Private reviewer note");
    input["reviewer"] = json!("alice");
    assert_eq!(
        call(&peer, "POST", &path, None, KEY, &input.to_string())
            .await
            .0,
        422
    );
    input.as_object_mut().unwrap().remove("reviewer");
    let body = input.to_string();
    let decided = call(&peer, "POST", &path, None, KEY, &body).await;
    assert_eq!(decided.0, 200);
    assert_eq!(decided.2["submissionId"], id);
    assert_ne!(decided.2["eventId"], id);
    assert_eq!(decided, call(&peer, "POST", &path, None, KEY, &body).await);
    assert_eq!(call(&peer, "POST", &path, None, RETRY, &body).await.0, 412);
    assert_eq!(call(&peer, "GET", QUEUE, None, None, "").await.2, json!([]));
    let history = call(&author, "GET", HISTORY, None, None, "").await.2;
    assert_eq!(history[0]["reviewer"], "peer");
    assert_eq!(history[0]["reason"], input["reason"]);
    assert_eq!(history[0]["status"], input["decision"]);

    let reasons:Vec<String>=sqlx::query_scalar("SELECT reason_code FROM irminsul.audit_events a
        JOIN irminsul.outbox USING(tenant_id,project_id,event_id) WHERE a.event_type='skill_review_denied'")
        .fetch_all(&owner).await?;
    for denial in [
        "independence_required",
        "direct_release_denied",
        "unknown_submission",
        "invalid_review",
        "role_denied",
        "stale_review",
    ] {
        assert!(reasons.iter().any(|r| r == denial));
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.audit_events a
        JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
        WHERE operation_id=$1 AND skill_validation='package-v1' AND to_jsonb(a)::text NOT LIKE '%Private reviewer note%'",
    )
    .bind(id)
    .fetch_one(&owner)
    .await?;
    assert_eq!(count, 2);
    Ok(())
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn admission_returns_stable_release_and_only_exact_versions(
    owner: PgPool,
) -> Result<(), sqlx::Error> {
    let routes = setup(&owner).await?;
    let author = actor(&routes, "alice", "review");
    let peer = actor(&routes, "peer", "review");
    let other = actor(&routes, "peer", "other");
    let viewer = actor(&routes, "bob", "review");
    let versions = "/api/v1/skills/code-review/versions";
    let draft = "/api/v1/skills/code-review/draft";
    let path = format!("{versions}/1.2.0");
    let saved = call(
        &author,
        "POST",
        "/api/v1/skills/imports/api",
        None,
        KEY,
        SAMPLE,
    )
    .await;
    assert_eq!(saved.0, 201);
    let mut input = json!({"revision":1,"digest":saved.2["digest"]});
    let sent = call(&author, "POST", HISTORY, None, KEY, &input.to_string()).await;
    let detail = format!("{QUEUE}/{}", sent.2["submissionId"].as_str().unwrap());
    let decide = format!("{detail}/decisions");
    input["decision"] = json!("approve");
    let body = input.to_string();
    for (caller, code) in [(&author, 403), (&other, 404), (&viewer, 403)] {
        assert_eq!(
            call(caller, "POST", &decide, None, KEY, &body).await.0,
            code
        );
    }
    assert_eq!(
        call(&peer, "GET", versions, None, None, "").await.2,
        json!([])
    );
    let approved = call(&peer, "POST", &decide, None, KEY, &body).await;
    assert_eq!(approved.0, 200);
    assert!(approved.2["releaseId"].is_string());
    assert_ne!(approved.2["releaseId"], approved.2["eventId"]);
    assert_eq!(
        approved,
        call(&peer, "POST", &decide, None, KEY, &body).await
    );
    assert_eq!(
        call(&peer, "POST", &decide, None, RETRY, &body).await.0,
        412
    );
    assert_eq!(call(&viewer, "GET", versions, None, None, "").await.0, 403);
    assert_eq!(
        call(&other, "GET", versions, None, None, "").await.2,
        json!([])
    );
    assert_eq!(call(&other, "GET", &path, None, None, "").await.0, 404);
    assert_eq!(
        call(
            &author,
            "GET",
            &format!("{versions}/latest"),
            None,
            None,
            ""
        )
        .await
        .0,
        404
    );
    assert_eq!(
        call(
            &author,
            "GET",
            &format!("{versions}?before=1"),
            None,
            None,
            ""
        )
        .await
        .2,
        json!([])
    );
    let list = call(&author, "GET", versions, None, None, "").await.2;
    assert_eq!(list[0]["id"], approved.2["releaseId"]);
    assert_eq!(list[0]["approvalEventId"], approved.2["eventId"]);
    assert_eq!(list[0]["submissionId"], sent.2["submissionId"]);
    assert_eq!(list[0]["reviewer"], "peer");
    assert_eq!(list[0]["source"], "api");
    assert_eq!(
        list[0]["changeSummary"],
        serde_json::from_str::<Value>(SAMPLE).unwrap()["metadata"]["changeSummary"]
    );
    assert!(!list.to_string().contains("SKILL.md"));
    let release = call(&peer, "GET", &path, None, None, "").await;
    assert_eq!(release.2["release"], list[0]);
    assert_eq!(release.2["comparison"]["target"], saved.2);
    assert_eq!(
        release.2["comparison"]["changes"]["files"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        call(&author, "PUT", &path, None, RETRY, SAMPLE).await.0,
        403
    );
    let first = Some("\"1\"");
    assert_eq!(
        call(&author, "PUT", draft, first, RETRY, SAMPLE).await.0,
        409
    );
    let next = SAMPLE.replace("1.2.0", "1.3.0-rc.1+build.1");
    assert_eq!(
        call(&author, "PUT", draft, first, RETRY, &next).await.0,
        200
    );
    assert_eq!(release, call(&peer, "GET", &path, None, None, "").await);
    assert_eq!(
        call(&peer, "GET", &detail, None, None, "").await.2["submission"]["status"],
        "approve"
    );
    Ok(())
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn revocation_requires_exact_pin_reason_and_current_grant(
    owner: PgPool,
) -> Result<(), sqlx::Error> {
    let routes = setup(&owner).await?;
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES
        ('north','review','maint','skill_maintainer'),('north','review','audit','auditor'),
        ('north','other','maint','skill_maintainer')",
    )
    .execute(&owner)
    .await?;
    let author = actor(&routes, "alice", "review");
    let peer = actor(&routes, "peer", "review");
    let maint = actor(&routes, "maint", "review");
    let audit = actor(&routes, "audit", "review");
    let other = actor(&routes, "maint", "other");
    let saved = call(&author, "POST", "/api/v1/skills", None, KEY, SAMPLE).await;
    let digest = &saved.2["digest"];
    let pin = json!({"revision":1,"digest":digest}).to_string();
    let submit = call(&author, "POST", HISTORY, None, KEY, &pin).await;
    let path = format!(
        "{QUEUE}/{}/decisions",
        submit.2["submissionId"].as_str().unwrap()
    );
    let vote = json!({"revision":1,"digest":digest,"decision":"approve"}).to_string();
    let receipt = call(&peer, "POST", &path, None, KEY, &vote).await;
    let id = &receipt.2["releaseId"];
    let release = "/api/v1/skills/code-review/versions/1.2.0";
    let impact = &format!("{release}/impact");
    let revoke = &format!("{release}/revoke");
    let search = "/api/v1/skills/audit?name=code-review&version=1.2.0&actor=maint&eventType=skill_release_revoked";
    let note = "Remove for private review";
    let mut body = json!({"releaseId":id,"digest":digest,"reason":note});
    let valid = body.to_string();
    for (who, expected) in [
        (&routes, 401),
        (&author, 403),
        (&peer, 403),
        (&audit, 403),
        (&other, 404),
    ] {
        assert_eq!(
            call(who, "POST", revoke, None, KEY, &valid).await.0,
            expected
        );
    }
    assert_eq!(
        call(&maint, "POST", revoke, None, None, &valid).await.0,
        400
    );
    for reason in ["", "   ", "secret://private/review", &"a".repeat(1025)] {
        body["reason"] = json!(reason);
        assert_eq!(
            call(&maint, "POST", revoke, None, KEY, &body.to_string())
                .await
                .0,
            422
        );
    }
    body["reason"] = json!(note);
    body["maintainer"] = json!("alice");
    assert_eq!(
        call(&maint, "POST", revoke, None, KEY, &body.to_string())
            .await
            .0,
        422
    );
    body.as_object_mut().unwrap().remove("maintainer");
    body["digest"] = json!("stale");
    assert_eq!(
        call(&maint, "POST", revoke, None, KEY, &body.to_string())
            .await
            .0,
        412
    );
    assert_eq!(
        call(&maint, "GET", impact, None, None, "").await.2["canRevoke"],
        true
    );
    assert_eq!(
        call(&peer, "GET", impact, None, None, "").await.2["canRevoke"],
        false
    );
    assert_eq!(call(&maint, "GET", search, None, None, "").await.0, 403);
    assert_eq!(call(&audit, "GET", release, None, None, "").await.0, 403);
    let revoked = call(&maint, "POST", revoke, None, KEY, &valid).await;
    assert_eq!(revoked.0, 200);
    assert_eq!(revoked.2["releaseId"], *id);
    assert_eq!(
        call(&maint, "POST", revoke, None, KEY, &valid).await,
        revoked
    );
    assert_eq!(
        call(&maint, "POST", revoke, None, RETRY, &valid).await.0,
        409
    );
    assert_eq!(
        call(&maint, "POST", revoke, None, KEY, &body.to_string())
            .await
            .0,
        409
    );
    assert_eq!(call(&maint, "GET", release, None, None, "").await.0, 404);
    assert_eq!(call(&peer, "GET", impact, None, None, "").await.0, 404);
    let history = call(&audit, "GET", impact, None, None, "").await;
    assert_eq!(history.2["revocationId"], revoked.2["eventId"]);
    let found = call(&audit, "GET", search, None, None, "").await;
    assert_eq!(found.2.as_array().unwrap().len(), 1);
    assert_eq!(found.2[0]["eventId"], revoked.2["eventId"]);
    assert!(!found.2.to_string().contains(note));
    for route in [
        "/api/v1/skills/audit?before=0",
        "/api/v1/skills/audit?scope=other",
        "/api/v1/skills/audit?name=a&name=b",
        "/api/v1/skills/notices?before=2",
    ] {
        assert_eq!(call(&audit, "GET", route, None, None, "").await.0, 400);
    }
    assert_eq!(
        call(&author, "GET", "/api/v1/skills/notices", None, None, "")
            .await
            .2,
        json!([])
    );
    Ok(())
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn private_agent_freeze_resolves_authorized_pins_and_exposes_scoped_impact(
    owner: PgPool,
) -> Result<(), sqlx::Error> {
    let routes = setup(&owner).await?;
    let mut catalog = contracts::pr::fixture_catalog();
    catalog.scope.tenant = "north".into();
    let author = actor(&routes, "alice", "review").layer(Extension(Arc::new(FreezeContext {
        catalog,
        policy: definition::Policy::default(),
    })));
    let peer = actor(&routes, "peer", "review");
    let agents = "/api/v1/agents";
    let agent = json!({
        "apiVersion":"irminsul.celestia.dev/v1.1","kind":"Agent","metadata":{"name":"pr-summarizer"},
        "spec":{"model":{"alias":"review-fast"},"instructions":"Review the request.",
        "skills":["summarize-pull-request"],"tools":[{"namespace":"engineering","name":"github__read_pr","effect":"read"}],
        "skillBindings":[{"name":"code-review","version":"1.2.0"}]}
    });
    let body = agent.to_string();
    let saved = call(&author, "POST", "/api/v1/skills", None, KEY, SAMPLE).await;
    let digest = &saved.2["digest"];
    let submitted = call(
        &author,
        "POST",
        HISTORY,
        None,
        KEY,
        &json!({"revision":1,"digest":digest}).to_string(),
    )
    .await;
    assert_eq!(call(&author, "POST", agents, None, KEY, &body).await.0, 422);
    let path = format!(
        "{QUEUE}/{}/decisions",
        submitted.2["submissionId"].as_str().unwrap()
    );
    let approved = call(
        &peer,
        "POST",
        &path,
        None,
        KEY,
        &json!({"revision":1,"digest":digest,"decision":"approve"}).to_string(),
    )
    .await;
    let rid = &approved.2["releaseId"];
    let release = "/api/v1/skills/code-review/versions/1.2.0";
    for (query, status) in [
        ("?base=1.0.0", 404),
        ("?base=1.0.0&full=true", 400),
        ("?base=1.2.0&base=1.2.0", 400),
    ] {
        assert_eq!(
            call(&author, "GET", &format!("{release}{query}"), None, None, "")
                .await
                .0,
            status
        );
    }
    for field in ["releaseId", "digest", "source", "approved"] {
        let mut forged = agent.clone();
        forged["spec"]["skillBindings"][0][field] = rid.clone();
        assert_eq!(
            call(&author, "POST", agents, None, KEY, &forged.to_string())
                .await
                .0,
            422
        );
    }
    assert_eq!(
        call(
            &actor(&routes, "alice", "other"),
            "POST",
            agents,
            None,
            KEY,
            &body
        )
        .await
        .0,
        422
    );
    assert_eq!(call(&peer, "POST", agents, None, KEY, &body).await.0, 403);
    let created = call(&author, "POST", agents, None, KEY, &body).await;
    assert_eq!(created.0, 201);
    let freeze = format!(
        "{agents}/{}/versions",
        created.2["agent_id"].as_str().unwrap()
    );
    assert_eq!(
        call(&author, "POST", &freeze, created.1.as_deref(), KEY, "{}")
            .await
            .0,
        400
    );
    let version = call(&author, "POST", &freeze, created.1.as_deref(), KEY, "").await;
    assert_eq!(version.0, 201);
    let id = &version.2["version_id"];
    let frozen = call(
        &author,
        "GET",
        &format!("/api/v1/versions/{}", id.as_str().unwrap()),
        None,
        None,
        "",
    )
    .await;
    let content = &frozen.2["content"];
    assert_eq!(
        content["skillPins"],
        json!([{"name":"code-review","version":"1.2.0","releaseId":rid,"digest":digest}])
    );
    assert_eq!(content["agent"]["spec"]["skills"], agent["spec"]["skills"]);
    assert!(!content.to_string().contains("SKILL.md"));
    let impact = call(&peer, "GET", &format!("{release}/impact"), None, None, "").await;
    assert_eq!(impact.2["bindings"][0]["consumerVersionId"], *id);
    assert_eq!(impact.2["bindings"][0]["ownerId"], "alice");
    Ok(())
}
