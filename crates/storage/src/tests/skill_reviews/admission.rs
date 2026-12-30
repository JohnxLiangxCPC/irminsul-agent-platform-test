use super::*;
use crate::skill_drafts::review::Baseline;

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn k02_k04_only_fresh_independent_reviews_enter_release_history(
    owner: PgPool,
) -> Result<(), Error> {
    let app = setup(&owner).await;
    let alice = user("alice");
    let peer = user("reviewer");
    let second = user("second");
    let a = store(&app, &alice);
    let r = store(&app, &peer);
    let b = store(&app, &second);
    let one = a.create(key(1), DOC.as_bytes()).await?;
    let old = a.submit(NAME, key(2), &pin(&one)).await?;
    let revised = DOC.replace("Check the attempt limit.", "Count all attempts.");
    let two = a.update(NAME, 1, key(3), revised.as_bytes()).await?;
    assert_ne!(one.digest, two.digest);
    assert!(matches!(
        r.decide(old.submission_id, key(4), &approve(&one)).await,
        Err(Error::StaleRevision)
    ));
    let returned = a.submit(NAME, key(5), &pin(&two)).await?.submission_id;
    r.decide(returned, key(6), &decision(&two, "request_changes"))
        .await?;
    assert!(r.releases(NAME, None).await?.is_empty());

    let three = a.update(NAME, 2, key(7), DOC.as_bytes()).await?;
    let sent = a.submit(NAME, key(8), &pin(&three)).await?;
    let id = sent.submission_id;
    assert!(matches!(
        a.decide(id, key(9), &approve(&three)).await,
        Err(Error::SelfReview)
    ));
    assert!(matches!(
        r.decide(id, key(9), &approve(&one)).await,
        Err(Error::StaleRevision)
    ));
    assert!(matches!(
        r.decide(
            id,
            key(9),
            &approve(&Revision {
                digest: two.digest.clone(),
                ..three.clone()
            })
        )
        .await,
        Err(Error::StaleRevision)
    ));
    let first = r.decide(id, key(9), &approve(&three)).await?;
    assert_eq!(a.submit(NAME, key(8), &pin(&three)).await?, sent);
    assert_eq!(r.decide(id, key(9), &approve(&three)).await?, first);
    let original = a.release(NAME, "1.2.0", false).await?;
    assert_eq!(original.release.head, three);
    assert_eq!(Some(original.release.id), first.release_id);
    assert_eq!(original.release.approval_event_id, first.event_id);
    assert_eq!(original.release.reviewer, "reviewer");
    assert_eq!(original.comparison.changes.files.len(), 2);
    assert_eq!(
        r.review(id, false).await?.baseline,
        Some(Baseline::Submission)
    );
    assert_eq!(
        r.review(returned, true).await?.submission.status,
        "request_changes"
    );
    assert!(matches!(
        b.update(NAME, 3, key(10), revised.as_bytes()).await,
        Err(Error::VersionReserved)
    ));
    assert_eq!(a.read(NAME, None).await?.head, three);
    assert_eq!(a.update(NAME, 2, key(7), DOC.as_bytes()).await?, three);

    // Keep the release baseline even if another submission intervenes.
    let four = b
        .update(
            NAME,
            3,
            key(10),
            revised.replace("1.2.0", "1.3.0").as_bytes(),
        )
        .await?;
    let interim = b.submit(NAME, key(11), &pin(&four)).await?.submission_id;
    r.decide(interim, key(12), &decision(&four, "reject"))
        .await?;
    let next = DOC
        .replace("1.2.0", "1.3.0")
        .replace("github__read_pr", "github__list_files");
    let five = b.update(NAME, 4, key(13), next.as_bytes()).await?;
    let current = b.submit(NAME, key(14), &pin(&five)).await?.submission_id;
    let view = a.review(current, false).await?;
    assert!(view.submission.eligible);
    assert_eq!(view.baseline, Some(Baseline::Release));
    assert_eq!(view.comparison.base, Some(three.clone()));
    assert!(view.comparison.changes.files.is_empty());
    assert_eq!(view.comparison.changes.tools_added.len(), 1);
    assert!(matches!(
        b.decide(current, key(15), &approve(&five)).await,
        Err(Error::SelfReview)
    ));
    let second = a.decide(current, key(15), &approve(&five)).await?;
    assert_ne!(second.release_id, first.release_id);
    let list = r.releases(NAME, None).await?;
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].head, five);
    assert_eq!(list[1].head, three);
    assert_eq!(r.releases(NAME, Some(5)).await?.len(), 1);
    assert_eq!(
        a.release(NAME, "1.3.0", false).await?.comparison.base,
        Some(three)
    );
    assert!(
        a.release(NAME, "1.3.0", true)
            .await?
            .comparison
            .base
            .is_none()
    );
    assert_eq!(
        r.release(NAME, "1.2.0", true).await?.release.id,
        original.release.id
    );
    assert_eq!(
        r.decide(id, key(9), &approve(&original.release.head))
            .await?,
        first
    );
    let records = a.submissions(Some(NAME), None).await?;
    assert_eq!(
        records
            .iter()
            .map(|s| s.status.as_str())
            .collect::<Vec<_>>(),
        [
            "approve",
            "reject",
            "approve",
            "request_changes",
            "superseded"
        ]
    );
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn k05_one_winner_exact_replay_and_no_partial_admission(owner: PgPool) -> Result<(), Error> {
    let app = setup(&owner).await;
    let pool = app_pool(&owner).await;
    let alice = user("alice");
    let first = user("reviewer");
    let second = user("peer");
    let a = store(&app, &alice);
    let r = store(&app, &first);
    let p = store(&pool, &second);
    let one = a.create(key(1), DOC.as_bytes()).await?;
    let id = a.submit(NAME, key(2), &pin(&one)).await?.submission_id;
    let vote = approve(&one);
    let (left, right) = tokio::join!(r.decide(id, key(3), &vote), p.decide(id, key(4), &vote));
    let (winner, k, receipt) = match (left, right) {
        (Ok(x), Err(Error::StaleRevision)) => (&r, key(3), x),
        (Err(Error::StaleRevision), Ok(x)) => (&p, key(4), x),
        pair => panic!("expected one winning approval, got {pair:?}"),
    };
    assert_eq!(winner.decide(id, k, &vote).await?, receipt);
    assert!(matches!(
        winner.decide(id, k, &decision(&one, "reject")).await,
        Err(Error::Conflict)
    ));
    let two = a
        .update(NAME, 1, key(5), DOC.replace("1.2.0", "1.2.1").as_bytes())
        .await?;
    let pending = a.submit(NAME, key(6), &pin(&two)).await?.submission_id;
    let vote2 = approve(&two);
    // Fail just the second event, after approval and package insertion.
    sqlx::raw_sql("CREATE FUNCTION fail_release() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'audit unavailable'; END $$;
        CREATE TRIGGER fail_release BEFORE INSERT ON irminsul.audit_events
        FOR EACH ROW WHEN (NEW.event_type='skill_release_admitted') EXECUTE FUNCTION fail_release()")
        .execute(&owner).await?;
    assert!(matches!(
        p.decide(pending, key(7), &vote2).await,
        Err(Error::Database(_))
    ));
    sqlx::query("DROP TRIGGER fail_release ON irminsul.audit_events")
        .execute(&owner)
        .await?;
    let counts: (i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
        (SELECT count(*) FROM irminsul.skill_reviews WHERE decision='approve'),
        (SELECT count(*) FROM irminsul.skill_releases),
        (SELECT count(*) FROM irminsul.idempotency_records WHERE action='skill_decide'),
        count(*) FILTER (WHERE event_type='skill_review_approve'),
        count(*) FILTER (WHERE event_type='skill_release_admitted'),
        count(*) FILTER (WHERE reason_code='decision_write_failed')
        FROM irminsul.audit_events JOIN irminsul.outbox USING(tenant_id,project_id,event_id)",
    )
    .fetch_one(&owner)
    .await?;
    assert_eq!(counts, (1, 1, 1, 1, 1, 1));
    assert_eq!(r.review(pending, false).await?.submission.status, "pending");
    sqlx::query(
        "REVOKE INSERT (tenant_id,project_id,event_id) ON irminsul.outbox FROM irminsul_app",
    )
    .execute(&owner)
    .await?;
    assert!(matches!(
        p.decide(pending, key(7), &vote2).await,
        Err(Error::Database(_))
    ));
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await?;
    assert_eq!(a.releases(NAME, None).await?.len(), 1);
    assert_eq!(r.review(pending, false).await?.submission.status, "pending");
    let recovered = p.decide(pending, key(7), &vote2).await?;
    assert!(recovered.release_id.is_some());
    let delivered:i64=sqlx::query_scalar("SELECT count(*) FROM irminsul.audit_events e
        JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
        JOIN irminsul.skill_releases s ON e.tenant_id=s.tenant_id AND e.project_id=s.project_id
          AND e.operation_id=s.submission_id::text AND e.actor_id=s.reviewer
          AND e.skill_name=s.name AND e.skill_version=s.version AND e.skill_digest=s.digest
          AND e.skill_revision=s.revision AND e.skill_validation=s.validation AND e.skill_source=s.source
          AND ((e.event_type='skill_review_approve' AND e.event_id=s.approval_event_id)
            OR (e.event_type='skill_release_admitted' AND e.event_id=s.id AND e.release_id=s.id::text))
        WHERE to_jsonb(e)::text !~ 'SKILL.md|github__|checklist'").fetch_one(&owner).await?;
    assert_eq!(delivered, 4);
    sqlx::query("DELETE FROM irminsul.project_roles WHERE actor_id='peer'")
        .execute(&owner)
        .await?;
    assert!(matches!(
        p.decide(pending, key(7), &vote2).await,
        Err(Error::Forbidden)
    ));
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn k03_scoped_release_reads_and_sql_write_boundary(owner: PgPool) -> Result<(), Error> {
    let app = setup(&owner).await;
    let alice = user("alice");
    let peer = user("reviewer");
    let a = store(&app, &alice);
    let r = store(&app, &peer);
    let one = a.create(key(1), DOC.as_bytes()).await?;
    let id = a.submit(NAME, key(2), &pin(&one)).await?.submission_id;
    let mut tx = ScopedTx::begin(&app, &peer).await?;
    let direct = sqlx::query(
        "INSERT INTO irminsul.skill_reviews
        (tenant_id,project_id,submission_id,event_id,reviewer,decision)
        VALUES('north','review',$1,gen_random_uuid(),'reviewer','approve')",
    )
    .bind(id)
    .execute(&mut *tx.tx)
    .await;
    assert!(direct.is_err());
    tx.rollback().await?;
    // Even the privileged function cannot reuse the submission outbox as release evidence.
    let mut tx = ScopedTx::begin(&app, &peer).await?;
    let event = tx.new_event_id().await?;
    tx.reserve("skill_decide", "forged", &[0; 32], event)
        .await?;
    let result: String = sqlx::query_scalar("SELECT irminsul.admit_skill($1,1,$2,$3,$1)")
        .bind(id)
        .bind(&one.digest)
        .bind(event)
        .fetch_one(&mut *tx.tx)
        .await?;
    assert_eq!(result, "admitted");
    assert!(tx.commit().await.is_err());
    assert!(r.releases(NAME, None).await?.is_empty());
    let vote = approve(&one);
    let receipt = r.decide(id, key(3), &vote).await?;
    for sql in [
        "INSERT INTO irminsul.skill_releases SELECT * FROM irminsul.skill_releases",
        "UPDATE irminsul.skill_releases SET version='1.2.1'",
        "DELETE FROM irminsul.skill_releases",
    ] {
        let mut tx = ScopedTx::begin(&app, &peer).await?;
        let err = sqlx::query(sql).execute(&mut *tx.tx).await.unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().code().as_deref(),
            Some("42501")
        );
        tx.rollback().await?;
    }
    for other in [
        principal("south", "review", "reviewer"),
        principal("north", "other", "reviewer"),
    ] {
        let foreign = store(&app, &other);
        assert!(foreign.releases(NAME, None).await?.is_empty());
        assert!(matches!(
            foreign.release(NAME, "1.2.0", true).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            foreign.decide(id, key(3), &vote).await,
            Err(Error::NotFound)
        ));
    }
    assert!(matches!(
        store(&app, &user("bob")).releases(NAME, None).await,
        Err(Error::Forbidden)
    ));
    assert_eq!(
        Some(
            store(&app, &user("pat"))
                .release(NAME, "1.2.0", true)
                .await?
                .release
                .id
        ),
        receipt.release_id
    );
    // No fetch from staging is needed to read or compare immutable release bytes.
    sqlx::query("UPDATE irminsul.skill_candidates SET version='9.9.9'")
        .execute(&owner)
        .await?;
    assert_eq!(a.release(NAME, "1.2.0", true).await?.comparison.target, one);
    sqlx::query("UPDATE irminsul.skill_releases SET version='9.9.9'")
        .execute(&owner)
        .await?;
    assert!(matches!(
        a.release(NAME, "9.9.9", true).await,
        Err(Error::CorruptVersion)
    ));
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn edit_and_approval_serialize_on_the_head_and_prior_evidence(
    owner: PgPool,
) -> Result<(), Error> {
    let app = setup(&owner).await;
    let pool = app_pool(&owner).await;
    let alice = user("alice");
    let peer = user("reviewer");
    let a = store(&app, &alice);
    let r = store(&pool, &peer);
    let one = a.create(key(1), DOC.as_bytes()).await?;
    let id = a.submit(NAME, key(2), &pin(&one)).await?.submission_id;
    let vote = approve(&one);
    sqlx::query("UPDATE irminsul.audit_events SET skill_validation=NULL WHERE event_id=$1")
        .bind(id)
        .execute(&owner)
        .await?;
    assert!(matches!(
        r.decide(id, key(3), &vote).await,
        Err(Error::IncompleteWrite)
    ));
    assert!(a.releases(NAME, None).await?.is_empty());
    assert_eq!(r.review(id, false).await?.submission.status, "pending");
    sqlx::query("UPDATE irminsul.audit_events SET skill_validation='package-v1' WHERE event_id=$1")
        .bind(id)
        .execute(&owner)
        .await?;
    let change = DOC.replace("Check the attempt", "Validate the attempt");
    let (edit, approve) = tokio::join!(
        a.update(NAME, 1, key(4), change.as_bytes()),
        r.decide(id, key(3), &vote)
    );
    match (edit, approve) {
        (Ok(two), Err(Error::StaleRevision)) => {
            assert_eq!(two.revision, 2);
            assert_eq!(r.review(id, false).await?.submission.status, "superseded");
            assert!(r.releases(NAME, None).await?.is_empty());
        }
        (Err(Error::VersionReserved), Ok(receipt)) => {
            assert_eq!(
                Some(r.release(NAME, "1.2.0", false).await?.release.id),
                receipt.release_id
            );
            assert_eq!(a.read(NAME, None).await?.head, one);
        }
        pair => panic!("unexpected concurrent results {pair:?}"),
    }
    Ok(())
}
