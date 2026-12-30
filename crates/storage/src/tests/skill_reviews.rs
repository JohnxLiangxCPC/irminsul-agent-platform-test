use super::{app_pool, principal, unscoped};
use crate::{
    Error, Identity, ScopedTx,
    skill_drafts::{Revision, SkillStore},
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const DOC: &str = include_str!("../../../../spec/fixtures/skills/code-review.json");
const NAME: &str = "code-review";

fn key(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

async fn setup(owner: &PgPool) -> PgPool {
    sqlx::raw_sql(include_str!("identities.sql"))
        .execute(owner)
        .await
        .unwrap();
    sqlx::raw_sql("INSERT INTO irminsul.project_roles VALUES
        ('north','review','alice','skill_reviewer'),
        ('north','review','second','author'),('north','review','second','skill_reviewer'),
        ('north','review','sender','author'),('north','review','sender','skill_reviewer'),
        ('north','review','reviewer','skill_reviewer'),('north','review','peer','skill_reviewer'),
        ('north','other','reviewer','skill_reviewer'),('south','review','reviewer','skill_reviewer')")
        .execute(owner).await.unwrap();
    app_pool(owner).await
}

fn user(actor: &str) -> Identity {
    principal("north", "review", actor)
}
fn store<'a>(pool: &'a PgPool, identity: &'a Identity) -> SkillStore<'a> {
    SkillStore { pool, identity }
}
fn pin(r: &Revision) -> Vec<u8> {
    serde_json::to_vec(&json!({"revision":r.revision,"digest":r.digest})).unwrap()
}
fn approve(r: &Revision) -> Vec<u8> {
    serde_json::to_vec(&json!({"revision":r.revision,"digest":r.digest,"decision":"approve"}))
        .unwrap()
}

fn decision(r: &Revision, choice: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"revision":r.revision,"digest":r.digest,"decision":choice,"reason":"Check the private limits."})).unwrap()
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn independent_review_requires_current_grant_and_excludes_every_contributor(
    owner: PgPool,
) -> Result<(), Error> {
    let app = setup(&owner).await;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&app)
        .await?;
    let alice = user("alice");
    let editor = user("second");
    let sender = user("sender");
    let reviewer = user("reviewer");
    let a = store(&app, &alice);
    let b = store(&app, &editor);
    let c = store(&app, &sender);
    let r = store(&app, &reviewer);
    let v1 = a.create(key(1), DOC.as_bytes()).await?;
    let v2 = b
        .update(
            NAME,
            1,
            key(2),
            DOC.replace("Check the attempt", "Verify the attempt")
                .as_bytes(),
        )
        .await?;
    assert!(matches!(
        c.submit(NAME, key(3), &pin(&v1)).await,
        Err(Error::StaleRevision)
    ));
    let submit = c.submit(NAME, key(3), &pin(&v2)).await?;
    let id = submit.submission_id;
    assert_eq!(c.submit(NAME, key(3), &pin(&v2)).await?, submit);
    assert!(matches!(
        c.submit(NAME, key(3), &pin(&v1)).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        c.submit(NAME, key(4), &pin(&v2)).await,
        Err(Error::Conflict)
    ));
    let approve = approve(&v2);
    for author in [&a, &b, &c] {
        assert!(!author.review(id, false).await?.submission.eligible);
        assert!(matches!(
            author.decide(id, key(5), &approve).await,
            Err(Error::SelfReview)
        ));
        assert!(matches!(
            author.decide(id, key(5), &decision(&v2, "reject")).await,
            Err(Error::SelfReview)
        ));
    }
    // Approval does not accept private feedback intended for a return.
    assert!(matches!(
        r.decide(id, key(5), &decision(&v2, "approve")).await,
        Err(Error::Skill(_))
    ));
    assert!(matches!(
        r.submit(NAME, key(5), &pin(&v2)).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(r.read(NAME, None).await, Err(Error::Forbidden)));
    // A reviewer can read the submitted revision but cannot see an earlier unsubmitted draft.
    let mut tx = ScopedTx::begin(&app, &reviewer).await?;
    let visible: Vec<i64> = sqlx::query_scalar("SELECT revision FROM irminsul.skill_candidates")
        .fetch_all(&mut *tx.tx)
        .await?;
    assert_eq!(visible, [2]);
    tx.rollback().await?;
    for other in [
        principal("south", "review", "reviewer"),
        principal("north", "other", "reviewer"),
    ] {
        let foreign = store(&app, &other);
        assert!(foreign.submissions(None, None).await?.is_empty());
        assert!(matches!(
            foreign.review(id, false).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            foreign.decide(id, key(5), &approve).await,
            Err(Error::NotFound)
        ));
    }
    for name in ["pat", "bob"] {
        let foreign = user(name);
        let other = store(&app, &foreign);
        assert!(matches!(
            other.submissions(None, None).await,
            Err(Error::Forbidden)
        ));
        assert!(matches!(
            other.review(id, true).await,
            Err(Error::Forbidden)
        ));
        assert!(matches!(
            other.decide(id, key(5), &approve).await,
            Err(Error::Forbidden)
        ));
    }
    let details = r.review(id, false).await?;
    assert!(details.submission.eligible);
    assert!(details.comparison.base.is_none());
    assert_eq!(details.comparison.target, v2);
    let change = decision(&v2, "request_changes");
    let receipt = r.decide(id, key(5), &change).await?;
    assert!(r.submissions(None, None).await?.is_empty());
    assert_eq!(r.decide(id, key(5), &change).await?, receipt);
    assert!(matches!(
        r.decide(id, key(5), &decision(&v2, "reject")).await,
        Err(Error::Conflict)
    ));
    let v3 = a.update(NAME, 2, key(6), DOC.as_bytes()).await?;
    let second = a.submit(NAME, key(7), &pin(&v3)).await?;
    let diff = r.review(second.submission_id, false).await?;
    assert_eq!(diff.comparison.base, Some(v2));
    assert_eq!(diff.comparison.changes.files.len(), 1);
    assert_eq!(
        r.review(second.submission_id, true)
            .await?
            .comparison
            .changes
            .files
            .len(),
        2
    );
    let history = a.submissions(Some(NAME), None).await?;
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].status, "request_changes");
    assert_eq!(
        history[1].reason.as_deref(),
        Some("Check the private limits.")
    );
    assert_eq!(history[1].reviewer.as_deref(), Some("reviewer"));
    assert_eq!(
        a.submissions(Some(NAME), Some(history[0].ordinal))
            .await?
            .len(),
        1
    );
    let safe:bool=sqlx::query_scalar("SELECT NOT EXISTS(SELECT FROM irminsul.audit_events e WHERE row_to_json(e)::text ~ 'private limits|SKILL.md|checklist')")
        .fetch_one(&owner).await?;
    assert!(safe);
    sqlx::query("DELETE FROM irminsul.project_roles WHERE tenant_id='north' AND project_id='review' AND actor_id='reviewer'")
        .execute(&owner).await?;
    assert!(matches!(
        r.decide(id, key(5), &change).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(r.review(id, true).await, Err(Error::Forbidden)));
    unscoped(&app, pid).await;
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn supersession_and_competing_decisions_close_exactly_once(
    owner: PgPool,
) -> Result<(), Error> {
    let app = setup(&owner).await;
    let second = app_pool(&owner).await;
    let alice = user("alice");
    let reviewer = user("reviewer");
    let peer = user("peer");
    let a = store(&app, &alice);
    let r = store(&second, &reviewer);
    let p = store(&app, &peer);
    let initial = a.create(key(1), DOC.as_bytes()).await?;
    let old = a.submit(NAME, key(2), &pin(&initial)).await?.submission_id;
    let v2 = a
        .update(
            NAME,
            1,
            key(3),
            DOC.replace("github__read_pr", "github__list_files")
                .as_bytes(),
        )
        .await?;
    assert_ne!(initial.digest, v2.digest);
    assert_eq!(r.review(old, false).await?.submission.status, "superseded");
    assert!(matches!(
        r.decide(old, key(4), &approve(&initial)).await,
        Err(Error::StaleRevision)
    ));
    let id = a.submit(NAME, key(5), &pin(&v2)).await?.submission_id;
    let reject = decision(&v2, "reject");
    let change = decision(&v2, "request_changes");
    let (left, right) = tokio::join!(r.decide(id, key(6), &reject), p.decide(id, key(7), &change));
    assert!(matches!(
        (left, right),
        (Ok(_), Err(Error::StaleRevision)) | (Err(Error::StaleRevision), Ok(_))
    ));
    let v3 = a.update(NAME, 2, key(8), DOC.as_bytes()).await?;
    let last = a.submit(NAME, key(9), &pin(&v3)).await?.submission_id;
    let reject = decision(&v3, "reject");
    let (edit, review) = tokio::join!(
        a.update(NAME, 3, key(10), DOC.as_bytes()),
        r.decide(last, key(11), &reject)
    );
    let v4 = edit?;
    assert_eq!(v4.revision, 4);
    let state = r.review(last, false).await?.submission;
    match review {
        Ok(_) => assert_eq!(state.status, "reject"),
        Err(Error::StaleRevision) => assert_eq!(state.status, "superseded"),
        Err(other) => return Err(other),
    }
    assert!(r.submissions(None, None).await?.is_empty());
    let counts:(i64,i64,i64)=sqlx::query_as("SELECT
        (SELECT count(*) FROM irminsul.skill_submissions),(SELECT count(*) FROM irminsul.skill_reviews),
        count(*) FROM irminsul.audit_events JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
        WHERE event_type LIKE 'skill_review_%' AND outcome='completed'").fetch_one(&owner).await?;
    assert_eq!(counts, (3, 3, 6));

    // Concurrent submission and edit must never strand an obsolete queue item.
    let b = store(&second, &alice);
    let pin = pin(&v4);
    let (send, edit) = tokio::join!(
        b.submit(NAME, key(12), &pin),
        a.update(NAME, 4, key(13), DOC.as_bytes())
    );
    assert_eq!(edit?.revision, 5);
    match send {
        Ok(receipt) => assert_eq!(
            r.review(receipt.submission_id, false)
                .await?
                .submission
                .status,
            "superseded"
        ),
        Err(Error::StaleRevision) => (),
        Err(other) => return Err(other),
    }
    assert!(r.submissions(None, None).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn submission_and_decision_require_evidence_and_sql_independence(
    owner: PgPool,
) -> Result<(), Error> {
    let app = setup(&owner).await;
    let alice = user("alice");
    let reviewer = user("reviewer");
    let a = store(&app, &alice);
    let r = store(&app, &reviewer);
    let v = a.create(key(1), DOC.as_bytes()).await?;
    sqlx::query("REVOKE INSERT ON irminsul.audit_events FROM irminsul_app")
        .execute(&owner)
        .await?;
    assert!(matches!(
        a.submit(NAME, key(2), &pin(&v)).await,
        Err(Error::Database(_))
    ));
    sqlx::query("GRANT INSERT ON irminsul.audit_events TO irminsul_app")
        .execute(&owner)
        .await?;
    assert!(r.submissions(None, None).await?.is_empty());
    let receipt = a.submit(NAME, key(2), &pin(&v)).await?;
    let id = receipt.submission_id;
    for (actor, claimed, choice) in [
        (&alice, "alice", "reject"),
        (&alice, "reviewer", "reject"),
        (&reviewer, "reviewer", "approve"),
        (&alice, "alice", "superseded"),
    ] {
        let mut tx = ScopedTx::begin(&app, actor).await?;
        let refused=sqlx::query("INSERT INTO irminsul.skill_reviews
          (tenant_id,project_id,submission_id,event_id,reviewer,decision,reason)
          VALUES ('north','review',$1,gen_random_uuid(),$2,$3,CASE WHEN $3='superseded' THEN NULL ELSE 'reason' END)")
          .bind(id).bind(claimed).bind(choice).execute(&mut *tx.tx).await;
        assert!(refused.is_err());
        tx.rollback().await?;
    }
    sqlx::query(
        "REVOKE INSERT (tenant_id,project_id,event_id) ON irminsul.outbox FROM irminsul_app",
    )
    .execute(&owner)
    .await?;
    let request = decision(&v, "reject");
    assert!(matches!(
        r.decide(id, key(3), &request).await,
        Err(Error::Database(_))
    ));
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await?;
    let counts:(i64,i64,i64,i64)=sqlx::query_as("SELECT
       (SELECT count(*) FROM irminsul.skill_reviews), (SELECT count(*) FROM irminsul.idempotency_records),
       (SELECT count(*) FROM irminsul.audit_events), (SELECT count(*) FROM irminsul.outbox)").fetch_one(&owner).await?;
    assert_eq!(counts, (0, 2, 2, 2));
    assert!(r.review(id, false).await?.submission.eligible);
    r.decide(id, key(3), &request).await?;
    assert_eq!(a.submit(NAME, key(2), &pin(&v)).await?, receipt);
    assert_eq!(a.review(id, false).await?.submission.status, "reject");
    for sql in [
        "UPDATE irminsul.skill_reviews SET reason='rewrite'",
        "DELETE FROM irminsul.skill_reviews",
        "UPDATE irminsul.skill_submissions SET contributors='{}'",
        "DELETE FROM irminsul.skill_submissions",
    ] {
        let mut tx = ScopedTx::begin(&app, &reviewer).await?;
        assert!(sqlx::query(sql).execute(&mut *tx.tx).await.is_err());
        tx.rollback().await?;
    }
    Ok(())
}

mod admission;

mod revocation;

mod bindings;
