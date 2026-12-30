use super::*;
use crate::{drafts::DraftStore, tests::drafts::catalog};
use definition::{CompileError, Policy, Snapshot};
use serde_json::Value;

fn agent(version: &str) -> Value {
    json!({"apiVersion":"irminsul.celestia.dev/v1.1","kind":"Agent","metadata":{"name":"review-runner"},
        "spec":{"model":{"alias":"review-fast"},"instructions":"Review the requested change.",
            "tools":[{"name":"github__read_pr","namespace":"engineering","effect":"read"}],
            "skills":["public-review"],"skillBindings":[{"name":NAME,"version":version}]}})
}

async fn admit(app: &PgPool, r: &Revision, n: u128) -> Result<Uuid, Error> {
    let id = store(app, &user("alice"))
        .submit(&r.name, key(n), &pin(r))
        .await?
        .submission_id;
    Ok(store(app, &user("peer"))
        .decide(id, key(n + 1), &approve(r))
        .await?
        .release_id
        .unwrap())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn only_exact_active_scoped_releases_with_explicit_tools_can_be_frozen(
    owner: PgPool,
) -> Result<(), Error> {
    let app = setup(&owner).await;
    let alice = user("alice");
    let a = store(&app, &alice);
    let d = DraftStore {
        pool: &app,
        identity: &alice,
    };
    let v1 = a.create(key(1), DOC.as_bytes()).await?;
    let request = agent("1.2.0");
    let text = request.to_string();
    // A valid package in staging confers no registry access.
    assert!(matches!(
        d.create("initial", &text).await,
        Err(Error::Definition(CompileError::SkillUnavailable))
    ));
    let rid = admit(&app, &v1, 2).await?;
    let other = principal("north", "other", "alice");
    let foreign = DraftStore {
        pool: &app,
        identity: &other,
    };
    assert!(matches!(
        foreign.create("initial", &text).await,
        Err(Error::Definition(CompileError::SkillUnavailable))
    ));
    let mut missing = request.clone();
    missing["spec"]["tools"] = json!([]);
    assert!(matches!(
        d.create("initial", &missing.to_string()).await,
        Err(Error::Definition(CompileError::ToolUnavailable))
    ));
    let head = d.create("initial", &text).await?;
    let mut denied = catalog();
    denied.tools.clear();
    assert!(matches!(
        d.freeze("freeze", head, &denied, &Policy::default()).await,
        Err(Error::Definition(CompileError::ToolUnavailable))
    ));
    let newer = a
        .update(NAME, 1, key(4), DOC.replace("1.2.0", "1.4.0").as_bytes())
        .await?;
    let second = admit(&app, &newer, 5).await?;
    // Admission after draft save must never move the pin.
    let first = d
        .freeze("freeze", head, &catalog(), &Policy::default())
        .await?;
    assert_eq!(
        first,
        d.freeze("freeze", head, &catalog(), &Policy::default())
            .await?
    );
    let frozen = d.version(first.version_id).await?;
    let restored = Snapshot::restore(&alice.scope, frozen.content.get(), &first.digest)?;
    assert_eq!(restored.definition().skill_pins[0].release_id, rid);
    assert_eq!(restored.definition().skill_pins[0].digest, v1.digest);
    assert_eq!(restored.definition().agent.spec.skills, ["public-review"]);
    assert!(!frozen.content.get().contains("SKILL.md"));
    assert!(matches!(
        restored.rebind(&alice.scope, &catalog(), &Policy::default()),
        Err(CompileError::SkillUnavailable)
    ));
    let page = a.impact(NAME, "1.2.0", None).await?;
    assert_eq!(page.bindings.len(), 1);
    assert_eq!(page.bindings[0].consumer_version_id, first.version_id);
    assert_eq!(page.bindings[0].consumer_name, "review-runner");
    assert_eq!(page.bindings[0].owner_id, "alice");
    assert!(a.impact(NAME, "1.4.0", None).await?.bindings.is_empty());
    let edit = d.update(head, &agent("1.4.0").to_string()).await?;
    let next = d
        .freeze("next", edit, &catalog(), &Policy::default())
        .await?;
    assert_eq!(next.version, 2);
    assert_ne!(first.digest, next.digest);
    assert_eq!(
        d.history(head.agent_id).await?[2].changed_fields,
        ["skillBindings"]
    );
    let updated = d.version(next.version_id).await?;
    assert_eq!(
        Snapshot::restore(&alice.scope, updated.content.get(), &next.digest)?
            .definition()
            .skill_pins[0]
            .release_id,
        second
    );
    assert_eq!(
        frozen.content.get(),
        d.version(first.version_id).await?.content.get()
    );
    assert!(matches!(
        a.update(NAME, 2, key(7), DOC.as_bytes()).await,
        Err(Error::VersionReserved)
    ));
    sqlx::query(
        "INSERT INTO irminsul.project_roles VALUES ('north','review','maint','skill_maintainer')",
    )
    .execute(&owner)
    .await?;
    let withdraw = json!({"releaseId":second,"digest":newer.digest,"reason":"No longer supported"});
    store(&app, &user("maint"))
        .revoke(NAME, "1.4.0", key(8), withdraw.to_string().as_bytes())
        .await?;
    assert_eq!(
        a.notices(None).await?[0].consumer_version_id,
        next.version_id
    );
    assert!(matches!(
        d.freeze("late", edit, &catalog(), &Policy::default()).await,
        Err(Error::Definition(CompileError::SkillUnavailable))
    ));
    assert_eq!(
        next,
        d.freeze("next", edit, &catalog(), &Policy::default())
            .await?
    );
    assert!(matches!(
        d.update(edit, &agent("1.4.0").to_string()).await,
        Err(Error::Definition(CompileError::SkillUnavailable))
    ));
    let mut legacy = request;
    legacy["apiVersion"] = json!("irminsul.celestia.dev/v1");
    legacy["spec"]
        .as_object_mut()
        .unwrap()
        .remove("skillBindings");
    let removed = d.update(edit, &legacy.to_string()).await?;
    let third = d
        .freeze("late", removed, &catalog(), &Policy::default())
        .await?;
    assert_eq!(third.version, 3);
    assert!(
        !d.version(third.version_id)
            .await?
            .content
            .get()
            .contains("skillPins")
    );
    let count:i64=sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.skill_bindings b
         JOIN irminsul.audit_events a ON a.version_id=b.consumer_version_id AND a.release_id=b.release_id::text
         JOIN irminsul.outbox o ON o.event_id=a.event_id
         WHERE a.event_type='skill_bound' AND a.actor_id=b.owner_id AND a.skill_validation='package-v1'")
        .fetch_one(&owner).await?;
    assert_eq!(count, 2);
    let denied: (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE a.reason_code='release_unavailable'),
                count(*) FILTER (WHERE a.reason_code='required_tool_denied')
         FROM irminsul.audit_events a JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
         WHERE event_type='skill_binding_denied' AND outcome='denied' AND skill_name IS NULL
           AND a.project_id='review' AND a.actor_id='alice'",
    )
    .fetch_one(&owner)
    .await?;
    assert_eq!(denied, (3, 2));
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn multiple_pins_commit_only_with_all_evidence_and_intact_bytes(
    owner: PgPool,
) -> Result<(), Error> {
    let app = setup(&owner).await;
    let alice = user("alice");
    let a = store(&app, &alice);
    let d = DraftStore {
        pool: &app,
        identity: &alice,
    };
    let first = a.create(key(1), DOC.as_bytes()).await?;
    admit(&app, &first, 2).await?;
    let other = a
        .create(key(4), DOC.replace(NAME, "audit-review").as_bytes())
        .await?;
    admit(&app, &other, 5).await?;
    let mut value = agent("1.2.0");
    value["spec"]["skillBindings"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"audit-review","version":"1.2.0"}));
    let head = d.create("save", &value.to_string()).await?;
    sqlx::raw_sql(
        "CREATE FUNCTION block_pin() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'evidence unavailable'; END $$;
        CREATE TRIGGER block_pin BEFORE INSERT ON irminsul.audit_events
        FOR EACH ROW WHEN (NEW.event_type='skill_bound' AND NEW.skill_name='code-review')
        EXECUTE FUNCTION block_pin()",
    )
    .execute(&owner)
    .await?;
    assert!(matches!(
        d.freeze("pair", head, &catalog(), &Policy::default()).await,
        Err(Error::Database(_))
    ));
    sqlx::query("DROP TRIGGER block_pin ON irminsul.audit_events")
        .execute(&owner)
        .await?;
    let empty:(i64,i64,i64,i64)=sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.versions),(SELECT count(*) FROM irminsul.skill_bindings),
                (SELECT count(*) FROM irminsul.audit_events WHERE event_type='skill_bound'),
                (SELECT count(*) FROM irminsul.idempotency_records WHERE action='version_frozen')")
        .fetch_one(&owner).await?;
    assert_eq!(empty, (0, 0, 0, 0));
    let result = d
        .freeze("pair", head, &catalog(), &Policy::default())
        .await?;
    assert_eq!(result.version, 1);
    for name in [NAME, "audit-review"] {
        assert_eq!(
            a.impact(name, "1.2.0", None).await?.bindings[0].consumer_version_id,
            result.version_id
        );
    }
    sqlx::query(
        "UPDATE irminsul.skill_releases SET content=decode('7b7d','hex'),
        digest='sha256:'||encode(sha256(decode('7b7d','hex')),'hex') WHERE name='audit-review'",
    )
    .execute(&owner)
    .await?;
    assert!(matches!(
        d.freeze("corrupt", head, &catalog(), &Policy::default())
            .await,
        Err(Error::CorruptVersion)
    ));
    Ok(())
}
