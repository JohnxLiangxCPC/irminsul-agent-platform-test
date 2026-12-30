use super::{app_pool, principal, unscoped};
use crate::{
    Error, Identity, ScopedTx,
    delivery::{Delivery, Receipt, deliver_one},
    skill_drafts::SkillStore,
};
use sqlx::PgPool;
use uuid::Uuid;

const INPUT: &str = include_str!("../../../../spec/fixtures/skills/code-review.json");
const NAME: &str = "code-review";

fn key(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

async fn setup(owner: &PgPool) -> Result<PgPool, Error> {
    sqlx::raw_sql(include_str!("identities.sql"))
        .execute(owner)
        .await?;
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES
         ('north','review','other','author'),('south','review','alice','author'),
         ('north','review','audit','auditor'),('north','review','collector','delivery'),
         ('north','review','worker','runtime')",
    )
    .execute(owner)
    .await?;
    Ok(app_pool(owner).await)
}

fn author() -> Identity {
    principal("north", "review", "alice")
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn immutable_history_replay_and_redacted_delivery(owner: PgPool) -> Result<(), Error> {
    let app = setup(&owner).await?;
    let alice = author();
    let store = SkillStore {
        pool: &app,
        identity: &alice,
    };
    let first = store.create(key(1), INPUT.as_bytes()).await?;
    let changed = INPUT.replace("Check the attempt limit.", "Check the new attempt limit.");
    let second = store.update(NAME, 1, key(2), changed.as_bytes()).await?;
    let tool = changed.replace("github__read_pr", "github__get_files");
    let third = store.update(NAME, 2, key(3), tool.as_bytes()).await?;
    assert_eq!((first.revision, second.revision, third.revision), (1, 2, 3));
    assert_eq!(first.version, third.version);
    assert_ne!(first.digest, second.digest);
    assert_ne!(second.digest, third.digest);
    assert_eq!(store.read(NAME, None).await?.head, third);
    let original = store.read(NAME, Some(1)).await?;
    assert_eq!(original.head, first);
    assert_eq!(
        original.package.get().as_bytes(),
        skills::Package::parse(INPUT.as_bytes())?.canonical()
    );
    assert_eq!(store.create(key(1), INPUT.as_bytes()).await?, first);
    assert_eq!(
        store.update(NAME, 1, key(2), changed.as_bytes()).await?,
        second
    );
    assert!(matches!(
        store.update(NAME, 3, key(2), changed.as_bytes()).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        store.update(NAME, 1, key(2), tool.as_bytes()).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        store.update("another", 3, key(4), tool.as_bytes()).await,
        Err(Error::Conflict)
    ));
    assert_eq!(store.history(NAME, Some(3)).await?, [second, first]);
    let history = store.history(NAME, None).await?;
    assert_eq!(history.len(), 3);
    let collector = principal("north", "review", "collector");
    for entry in history.iter().rev() {
        let result = deliver_one(&app, &collector, async |event| {
            assert_eq!(event.skill_revision, Some(entry.revision));
            assert_eq!(event.skill_name.as_deref(), Some(NAME));
            assert_eq!(event.skill_version.as_deref(), Some("1.2.0"));
            assert_eq!(event.skill_digest.as_ref(), Some(&entry.digest));
            assert_eq!(event.skill_source.as_deref(), Some("studio"));
            assert_eq!(event.actor_id, "alice");
            assert_eq!(event.reason_code, "package_validated");
            let redacted = serde_json::to_string(&event).unwrap();
            for value in [
                "checklist",
                "SKILL.md",
                "github__",
                "Review a pull request",
                "changeSummary",
            ] {
                assert!(!redacted.contains(value));
            }
            Receipt::Durable(event.event_id)
        })
        .await?;
        assert!(matches!(result, Delivery::Delivered(_)));
    }
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn scoped_private_access_and_revision_integrity(owner: PgPool) -> Result<(), Error> {
    let app = setup(&owner).await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&app)
        .await?;
    for (i, (tenant, project)) in [("north", "review"), ("north", "other"), ("south", "review")]
        .into_iter()
        .enumerate()
    {
        let id = principal(tenant, project, "alice");
        let store = SkillStore {
            pool: &app,
            identity: &id,
        };
        assert!(matches!(store.read(NAME, None).await, Err(Error::NotFound)));
        let body = INPUT.replace("retry changes", &format!("change {i}"));
        store.create(key(1), body.as_bytes()).await?;
        assert!(
            store
                .read(NAME, Some(1))
                .await?
                .package
                .get()
                .contains(&format!("change {i}"))
        );
        let mut tx = ScopedTx::begin(&app, &id).await?;
        let counts:(i64,i64)=sqlx::query_as(
            "SELECT (SELECT count(*) FROM irminsul.skill_drafts), (SELECT count(*) FROM irminsul.skill_candidates)"
        ).fetch_one(&mut *tx.tx).await?;
        assert_eq!(counts, (1, 1));
        tx.rollback().await?;
        unscoped(&app, pid).await;
        let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.skill_candidates")
            .fetch_one(&app)
            .await?;
        assert_eq!(visible, 0);
    }
    for actor in ["pat", "bob", "collector", "audit", "worker"] {
        let id = principal("north", "review", actor);
        let store = SkillStore {
            pool: &app,
            identity: &id,
        };
        assert!(matches!(
            store.read(NAME, None).await,
            Err(Error::Forbidden)
        ));
        assert!(matches!(
            store.history(NAME, None).await,
            Err(Error::Forbidden)
        ));
        assert!(matches!(
            store.create(key(7), INPUT.as_bytes()).await,
            Err(Error::Forbidden)
        ));
        let mut tx = ScopedTx::begin(&app, &id).await?;
        let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.skill_candidates")
            .fetch_one(&mut *tx.tx)
            .await?;
        assert_eq!(visible, 0);
    }
    let alice = author();
    let store = SkillStore {
        pool: &app,
        identity: &alice,
    };
    store.update(NAME, 1, key(2), INPUT.as_bytes()).await?;
    for statement in [
        "UPDATE irminsul.skill_candidates SET author='other'",
        "DELETE FROM irminsul.skill_candidates",
        "UPDATE irminsul.skill_drafts SET revision=1",
        "UPDATE irminsul.skill_drafts SET revision=4",
        "INSERT INTO irminsul.skill_drafts (tenant_id,project_id,name) VALUES ('south','review','bad')",
    ] {
        let mut tx = ScopedTx::begin(&app, &alice).await?;
        assert!(sqlx::query(statement).execute(&mut *tx.tx).await.is_err());
        tx.rollback().await?;
    }
    let mut tx = ScopedTx::begin(&app, &alice).await?;
    sqlx::query("UPDATE irminsul.skill_drafts SET revision=3")
        .execute(&mut *tx.tx)
        .await?;
    assert!(tx.commit().await.is_err());
    assert_eq!(store.read(NAME, None).await?.head.revision, 2);
    sqlx::query("UPDATE irminsul.skill_candidates SET version='9.9.9' WHERE revision=2")
        .execute(&owner)
        .await?;
    assert!(matches!(
        store.read(NAME, None).await,
        Err(Error::CorruptVersion)
    ));
    sqlx::query("DELETE FROM irminsul.project_roles WHERE tenant_id='north' AND project_id='review' AND actor_id='alice'")
        .execute(&owner).await?;
    assert!(matches!(
        store.create(key(1), INPUT.as_bytes()).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        store.read(NAME, Some(1)).await,
        Err(Error::Forbidden)
    ));
    unscoped(&app, pid).await;
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn competing_edits_and_identical_submissions_on_two_connections(
    owner: PgPool,
) -> Result<(), Error> {
    let app = setup(&owner).await?;
    let second = app_pool(&owner).await;
    let alice = author();
    let other = principal("north", "review", "other");
    let left = SkillStore {
        pool: &app,
        identity: &alice,
    };
    let retry = SkillStore {
        pool: &second,
        identity: &alice,
    };
    let right = SkillStore {
        pool: &second,
        identity: &other,
    };
    let (a, b) = tokio::join!(
        left.create(key(1), INPUT.as_bytes()),
        retry.create(key(1), INPUT.as_bytes())
    );
    assert_eq!(a?, b?);
    let edited = INPUT.replace("1.2.0", "1.3.0");
    let (a, b) = tokio::join!(
        left.update(NAME, 1, key(2), INPUT.as_bytes()),
        right.update(NAME, 1, key(2), edited.as_bytes())
    );
    let winner = match (a, b) {
        (Ok(w), Err(Error::StaleRevision)) | (Err(Error::StaleRevision), Ok(w)) => w,
        _ => panic!("expected one stale writer"),
    };
    assert_eq!(left.read(NAME, None).await?.head, winner);
    assert_eq!(left.history(NAME, None).await?.len(), 2);
    let state: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.idempotency_records),
         (SELECT count(*) FROM irminsul.skill_candidates),
         count(*) FILTER(WHERE reason_code='stale_revision'),count(*)
         FROM irminsul.audit_events JOIN irminsul.outbox USING(tenant_id,project_id,event_id)",
    )
    .fetch_one(&owner)
    .await?;
    assert_eq!(state, (2, 2, 1, 3));
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn invalid_inputs_and_failed_evidence_cannot_advance_the_head(
    owner: PgPool,
) -> Result<(), Error> {
    let app = setup(&owner).await?;
    let alice = author();
    let store = SkillStore {
        pool: &app,
        identity: &alice,
    };
    let bad = INPUT.replace("1.2.0", "latest");
    assert!(matches!(
        store.create(key(1), bad.as_bytes()).await,
        Err(Error::Skill(_))
    ));
    assert!(matches!(store.read(NAME, None).await, Err(Error::NotFound)));
    let first = store.create(key(1), INPUT.as_bytes()).await?;
    for (deny, restore) in [
        (
            "REVOKE INSERT ON irminsul.audit_events FROM irminsul_app",
            "GRANT INSERT ON irminsul.audit_events TO irminsul_app",
        ),
        (
            "REVOKE INSERT (tenant_id,project_id,event_id) ON irminsul.outbox FROM irminsul_app",
            "GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app",
        ),
    ] {
        sqlx::query(deny).execute(&owner).await?;
        assert!(matches!(
            store.update(NAME, 1, key(2), INPUT.as_bytes()).await,
            Err(Error::Database(_))
        ));
        sqlx::query(restore).execute(&owner).await?;
        assert_eq!(store.read(NAME, None).await?.head, first);
        let totals:(i64,i64,i64,i64)=sqlx::query_as(
            "SELECT (SELECT count(*) FROM irminsul.idempotency_records),
             (SELECT count(*) FROM irminsul.skill_candidates),(SELECT count(*) FROM irminsul.audit_events),
             (SELECT count(*) FROM irminsul.outbox)"
        ).fetch_one(&owner).await?;
        assert_eq!(totals, (1, 1, 2, 2));
    }
    assert_eq!(
        store
            .update(NAME, 1, key(2), INPUT.as_bytes())
            .await?
            .revision,
        2
    );
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn history_cursor_survives_a_new_head(owner: PgPool) -> Result<(), Error> {
    let app = setup(&owner).await?;
    let alice = author();
    let store = SkillStore {
        pool: &app,
        identity: &alice,
    };
    store.create(key(1), INPUT.as_bytes()).await?;
    for n in 1..51 {
        let input = INPUT.replace("1.2.0", &format!("1.2.{n}"));
        store
            .update(NAME, n, key(n as u128 + 1), input.as_bytes())
            .await?;
    }
    let page = store.history(NAME, None).await?;
    assert_eq!(page.len(), 50);
    assert_eq!(page[0].revision, 51);
    let before = page.last().unwrap().revision;
    assert_eq!(before, 2);
    store.update(NAME, 51, key(52), INPUT.as_bytes()).await?;
    let tail = store.history(NAME, Some(before)).await?;
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].revision, 1);
    assert!(store.history(NAME, Some(1)).await?.is_empty());
    assert!(matches!(
        store.history("missing", Some(2)).await,
        Err(Error::NotFound)
    ));
    Ok(())
}
