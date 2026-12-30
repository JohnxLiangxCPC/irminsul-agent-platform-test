use super::*;
use crate::skill_drafts::governance::Search;

const VERSION: &str = "1.2.0";
const NOTE: &str = "Private rationale for revocation.";

async fn release(owner: &PgPool) -> Result<(PgPool, Uuid, Vec<u8>), Error> {
    let app = setup(owner).await;
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES
        ('north','review','maint','skill_maintainer'),('north','other','maint','skill_maintainer'),
        ('south','review','maint','skill_maintainer'),('north','review','audit','auditor'),
        ('north','other','audit','auditor'),('north','review','backup','skill_maintainer')",
    )
    .execute(owner)
    .await?;
    let alice = user("alice");
    let a = store(&app, &alice);
    let one = a.create(key(1), DOC.as_bytes()).await?;
    let id = a.submit(NAME, key(2), &pin(&one)).await?.submission_id;
    let rid = store(&app, &user("peer"))
        .decide(id, key(3), &approve(&one))
        .await?
        .release_id
        .unwrap();
    let body =
        serde_json::to_vec(&json!({"releaseId":rid,"digest":one.digest,"reason":NOTE})).unwrap();
    Ok((app, rid, body))
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn revoke_preserves_evidence_and_excludes_inactive_bytes_from_diffs(
    owner: PgPool,
) -> Result<(), Error> {
    let (app, rid, body) = release(&owner).await?;
    let alice = user("alice");
    let peer = user("peer");
    let a = store(&app, &alice);
    let p = store(&app, &peer);
    let original = a.release(NAME, VERSION, true).await?.release;
    let two = a
        .update(NAME, 1, key(4), DOC.replace(VERSION, "1.3.0").as_bytes())
        .await?;
    let id = a.submit(NAME, key(5), &pin(&two)).await?.submission_id;
    p.decide(id, key(6), &approve(&two)).await?;
    assert_eq!(
        a.release(NAME, "1.3.0", false).await?.comparison.base,
        Some(original.head.clone())
    );
    for who in ["alice", "peer", "pat", "bob", "audit"] {
        assert!(matches!(
            store(&app, &user(who))
                .revoke(NAME, VERSION, key(7), &body)
                .await,
            Err(Error::Forbidden)
        ));
    }
    for other in [
        principal("north", "other", "maint"),
        principal("south", "review", "maint"),
    ] {
        let f = store(&app, &other);
        assert!(matches!(
            f.revoke(NAME, VERSION, key(7), &body).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            f.impact(NAME, VERSION, None).await,
            Err(Error::NotFound)
        ));
    }
    let maint = user("maint");
    let m = store(&app, &maint);
    assert!(m.impact(NAME, VERSION, None).await?.can_revoke);
    let receipt = m.revoke(NAME, VERSION, key(7), &body).await?;
    assert_eq!(receipt.release_id, rid);
    assert_eq!(m.revoke(NAME, VERSION, key(7), &body).await?, receipt);
    assert!(matches!(
        m.revoke(NAME, "1.3.0", key(7), &body).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        m.revoke(NAME, VERSION, key(8), &body).await,
        Err(Error::Conflict)
    ));
    for actor in ["alice", "peer", "pat", "maint"] {
        let who = user(actor);
        let reader = store(&app, &who);
        let rows = reader.releases(NAME, None).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].head, two);
        assert!(matches!(
            reader.release(NAME, VERSION, true).await,
            Err(Error::NotFound)
        ));
        assert!(
            reader
                .release(NAME, "1.3.0", false)
                .await?
                .comparison
                .base
                .is_none()
        );
    }
    let replay = p
        .decide(original.submission_id, key(3), &approve(&original.head))
        .await?;
    assert_eq!(replay.release_id, Some(rid));
    assert_eq!(replay.event_id, original.approval_event_id);
    assert!(matches!(
        a.update(NAME, 2, key(9), DOC.as_bytes()).await,
        Err(Error::VersionReserved)
    ));
    sqlx::query("DELETE FROM irminsul.project_roles WHERE actor_id='maint' AND role='skill_maintainer' AND project_id='review'")
        .execute(&owner).await?;
    assert!(matches!(
        m.revoke(NAME, VERSION, key(7), &body).await,
        Err(Error::Forbidden)
    ));
    let reason: String =
        sqlx::query_scalar("SELECT reason FROM irminsul.skill_revocations WHERE event_id=$1")
            .bind(receipt.event_id)
            .fetch_one(&owner)
            .await?;
    assert_eq!(reason, NOTE);
    let audit = user("audit");
    let auditor = store(&app, &audit);
    let filter = Search {
        actor: Some("maint".into()),
        name: Some(NAME.into()),
        version: Some(VERSION.into()),
        event_type: Some("skill_release_revoked".into()),
        before: None,
    };
    let rows = auditor.audit(&filter).await?;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.event_id, receipt.event_id);
    assert_eq!(row.skill_digest.as_ref(), Some(&original.head.digest));
    assert_eq!(row.skill_validation.as_deref(), Some("package-v1"));
    assert_eq!(row.skill_source.as_ref(), Some(&original.head.source));
    assert_eq!(row.skill_revision, Some(1));
    assert_eq!(row.reason_code, "maintainer_revoked");
    assert!(
        store(&app, &principal("north", "other", "audit"))
            .audit(&filter)
            .await?
            .is_empty()
    );
    assert!(
        auditor
            .audit(&Search {
                before: Some(row.source_sequence),
                ..filter
            })
            .await?
            .is_empty()
    );
    let safe = serde_json::to_string(&auditor.audit(&Search::default()).await?).unwrap();
    assert!(!safe.contains(NOTE) && !safe.contains("SKILL.md"));
    assert!(safe.contains("skill_revocation_denied") && safe.contains("skill_release_admitted"));
    assert!(matches!(
        a.audit(&Search::default()).await,
        Err(Error::Forbidden)
    ));
    Ok(())
}

// These rows exercise the impact boundary only. No consumer freezer or
// runtime participation is implied by the database fixtures.
#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn scoped_impact_and_private_owner_notices_survive_revocation(
    owner: PgPool,
) -> Result<(), Error> {
    let (app, rid, body) = release(&owner).await?;
    sqlx::raw_sql("INSERT INTO irminsul.versions (tenant_id,project_id,id,agent_id,version,content,digest,frozen_by)
        SELECT tenant_id,project_id,gen_random_uuid(),id,1,'{}','sha256:'||repeat('0',64),'alice'
        FROM irminsul.agents WHERE tenant_id='north' AND project_id='review';
        INSERT INTO irminsul.deployments (tenant_id,project_id,environment,target,alias,version_id,
            definition_digest,connection_id,review_digest,manifest)
        SELECT tenant_id,project_id,'sandbox','fixture','review',id,digest,
            '00000000-0000-0000-0000-000000000001',digest,'{}' FROM irminsul.versions;
        INSERT INTO irminsul.skill_bindings (tenant_id,project_id,release_id,kind,consumer_version_id,consumer_name,owner_id)
        SELECT v.tenant_id,v.project_id,r.id,'agent',v.id,'same',v.frozen_by
            FROM irminsul.versions v JOIN irminsul.skill_releases r USING (tenant_id,project_id);
        INSERT INTO irminsul.skill_bindings (tenant_id,project_id,release_id,kind,consumer_version_id,consumer_name,owner_id)
        SELECT tenant_id,project_id,id,'workflow',gen_random_uuid(),'check-'||n,
            CASE WHEN n=1 THEN 'sender' ELSE 'alice' END
        FROM irminsul.skill_releases CROSS JOIN generate_series(1,51) n")
        .execute(&owner).await?;
    let alice = user("alice");
    let maint = user("maint");
    let a = store(&app, &alice);
    let m = store(&app, &maint);
    let page = a.impact(NAME, VERSION, None).await?;
    assert_eq!(page.bindings.len(), 50);
    assert!(!page.can_revoke);
    let rest = m
        .impact(NAME, VERSION, Some(page.bindings[49].ordinal))
        .await?;
    assert_eq!(rest.bindings.len(), 2);
    assert_eq!(rest.bindings[0].kind, "workflow");
    assert!(rest.bindings[0].deployment_ids.is_empty());
    let deployment: Uuid = sqlx::query_scalar("SELECT id FROM irminsul.deployments")
        .fetch_one(&owner)
        .await?;
    assert_eq!(rest.bindings[1].deployment_ids, [deployment]);
    assert!(a.notices(None).await?.is_empty());
    let event = m.revoke(NAME, VERSION, key(9), &body).await?.event_id;
    let notices = a.notices(None).await?;
    assert_eq!(notices.len(), 50);
    let last = &notices[49];
    let more = a
        .notices(Some((last.source_sequence, last.ordinal)))
        .await?;
    assert_eq!(more.len(), 1);
    assert_eq!(more[0].consumer_name, "same");
    assert_eq!(more[0].event_id, event);
    assert_eq!(store(&app, &user("sender")).notices(None).await?.len(), 1);
    assert!(
        store(&app, &principal("north", "other", "alice"))
            .notices(None)
            .await?
            .is_empty()
    );
    assert!(m.notices(None).await?.is_empty());
    assert!(matches!(
        a.impact(NAME, VERSION, None).await,
        Err(Error::NotFound)
    ));
    for actor in ["audit", "maint"] {
        let revoked = store(&app, &user(actor))
            .impact(NAME, VERSION, Some(3))
            .await?;
        assert_eq!(revoked.revocation_id, Some(event));
        assert_eq!(revoked.release_id, rid);
        assert!(!revoked.can_revoke);
        assert_eq!(revoked.bindings[1].deployment_ids, [deployment]);
    }
    for statement in [
        "SELECT content FROM irminsul.skill_releases",
        "SELECT reason FROM irminsul.skill_revocations",
        "DELETE FROM irminsul.skill_revocations",
        "INSERT INTO irminsul.skill_bindings DEFAULT VALUES",
    ] {
        let mut tx = ScopedTx::begin(&app, &maint).await?;
        let err = sqlx::query(statement)
            .execute(&mut *tx.tx)
            .await
            .unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().code().as_deref(),
            Some("42501")
        );
        tx.rollback().await?;
    }
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn competing_revocations_and_missing_delivery_never_split_status(
    owner: PgPool,
) -> Result<(), Error> {
    let (app, rid, body) = release(&owner).await?;
    let other = app_pool(&owner).await;
    let maint = user("maint");
    let backup = user("backup");
    let m = store(&app, &maint);
    let b = store(&other, &backup);
    let mut tx = ScopedTx::begin(&app, &maint).await?;
    let forged: String =
        sqlx::query_scalar("SELECT irminsul.revoke_skill($1,$1,'Invalid evidence')")
            .bind(rid)
            .fetch_one(&mut *tx.tx)
            .await?;
    assert_eq!(forged, "incomplete");
    tx.rollback().await?;
    sqlx::query(
        "REVOKE INSERT (tenant_id,project_id,event_id) ON irminsul.outbox FROM irminsul_app",
    )
    .execute(&owner)
    .await?;
    assert!(matches!(
        m.revoke(NAME, VERSION, key(8), &body).await,
        Err(Error::Database(_))
    ));
    assert!(matches!(
        store(&app, &user("audit")).audit(&Search::default()).await,
        Err(Error::Database(_))
    ));
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await?;
    assert_eq!(m.releases(NAME, None).await?.len(), 1);
    let pair = tokio::join!(
        m.revoke(NAME, VERSION, key(8), &body),
        b.revoke(NAME, VERSION, key(9), &body)
    );
    let winner = match pair {
        (Ok(r), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(r)) => r,
        pair => panic!("unexpected results {pair:?}"),
    };
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
        (SELECT count(*) FROM irminsul.skill_revocations WHERE event_id=$1),
        (SELECT count(*) FROM irminsul.idempotency_records WHERE action='skill_revoke'),
        count(*) FILTER (WHERE event_type='skill_release_revoked'),
        count(*) FILTER (WHERE event_type='skill_revocation_denied')
        FROM irminsul.audit_events JOIN irminsul.outbox USING (tenant_id,project_id,event_id)",
    )
    .bind(winner.event_id)
    .fetch_one(&owner)
    .await?;
    assert_eq!(counts, (1, 1, 1, 1));
    let err = sqlx::query(
        "INSERT INTO irminsul.skill_bindings
        (tenant_id,project_id,release_id,kind,consumer_version_id,consumer_name,owner_id)
        VALUES ('north','review',$1,'workflow',gen_random_uuid(),'late','alice')",
    )
    .bind(rid)
    .execute(&owner)
    .await
    .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    Ok(())
}

// Hold the status insert after it acquires the release lock, then wait for
// the new pin to queue behind it. Neither order depends on a timed sleep.
#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn waiting_binding_rechecks_after_revocation_commits(owner: PgPool) -> Result<(), Error> {
    let (app, rid, body) = release(&owner).await?;
    let maint = user("maint");
    let m = store(&app, &maint);
    let mut gate = owner.begin().await?;
    sqlx::query("LOCK TABLE irminsul.skill_revocations IN SHARE MODE")
        .execute(&mut *gate)
        .await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&app)
        .await?;
    let mut writer = owner.begin().await?;
    let binder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    let race = async {
        let insert = async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT pg_backend_pid()=ANY(pg_blocking_pids($1))",
            )
            .bind(pid)
            .fetch_one(&mut *gate)
            .await?
            {
                tokio::task::yield_now().await;
            }
            let binding = sqlx::query(
                "INSERT INTO irminsul.skill_bindings
                    (tenant_id,project_id,release_id,kind,consumer_version_id,consumer_name,owner_id)
                 VALUES ('north','review',$1,'workflow',gen_random_uuid(),'waiting','alice')")
                .bind(rid).execute(&mut *writer);
            let unlock = async {
                while !sqlx::query_scalar::<_, bool>("SELECT $1=ANY(pg_blocking_pids($2))")
                    .bind(pid)
                    .bind(binder)
                    .fetch_one(&mut *gate)
                    .await?
                {
                    tokio::task::yield_now().await;
                }
                gate.commit().await
            };
            let (outcome, unlocked) = tokio::join!(binding, unlock);
            unlocked?;
            let err = outcome.unwrap_err();
            assert_eq!(
                err.as_database_error().unwrap().code().as_deref(),
                Some("23514")
            );
            writer.rollback().await?;
            Ok::<_, Error>(())
        };
        tokio::try_join!(m.revoke(NAME, VERSION, key(11), &body), insert)
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), race)
        .await
        .expect("overlapping writers")?;
    let page = m.impact(NAME, VERSION, None).await?;
    assert!(page.revocation_id.is_some() && page.bindings.is_empty());
    Ok(())
}
