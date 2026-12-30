use super::{app_pool, principal};
use crate::{
    Error, Identity, ScopedTx,
    audit::{Action, DispatchError, Intent, StorageOutage, dispatch},
    delivery::{Delivery, Receipt, deliver_one, first_gap},
};
use sqlx::{PgPool, types::Uuid};
use std::collections::HashSet;

async fn fixture(owner: &PgPool) -> Result<PgPool, Error> {
    sqlx::raw_sql(include_str!("identities.sql"))
        .execute(owner)
        .await?;
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES
            ('north', 'review', 'worker', 'delivery'),
            ('south', 'review', 'worker', 'delivery'),
            ('north', 'review', 'reader', 'auditor');
         INSERT INTO irminsul.versions
            (tenant_id, project_id, id, agent_id, version, content, digest, frozen_by)
         SELECT tenant_id, project_id, id, id, 1, '{}', 'sha256:' || repeat('1',64), 'alice'
         FROM irminsul.agents;",
    )
    .execute(owner)
    .await?;
    Ok(app_pool(owner).await)
}

fn actor(name: &str) -> Identity {
    principal("north", "review", name)
}

fn intent() -> Intent {
    Intent {
        action: Action::TestSubmission,
        version_id: Uuid::from_u128(0x11),
        operation_id: Uuid::from_u128(0x51),
        request_digest: [0x77; 32],
    }
}

fn no_outage(_: StorageOutage) {
    panic!("unexpected storage alarm")
}

async fn counts(owner: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.idempotency_records),
                (SELECT count(*) FROM irminsul.audit_events),
                (SELECT count(*) FROM irminsul.outbox)",
    )
    .fetch_one(owner)
    .await
    .unwrap()
}

async fn verify_outage(app: &PgPool) {
    let mut alarms = Vec::new();
    let mut sends = 0;
    let result = dispatch(
        app,
        &actor("alice"),
        intent(),
        |alarm| alarms.push(alarm.operation_id),
        async || sends += 1,
    )
    .await;
    assert_eq!(result, Err(DispatchError::Unavailable));
    assert_eq!(alarms, [intent().operation_id]);
    assert_eq!(sends, 0);
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn v06_offline_database_stops_dispatch(owner: PgPool) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    // Take the isolated test database offline for the application login only.
    let mut control = owner.acquire().await?;
    app.acquire().await?.close().await?;
    sqlx::query(
        "DO $$ BEGIN EXECUTE format('REVOKE CONNECT ON DATABASE %I FROM PUBLIC', current_database()); END $$",
    )
    .execute(&mut *control)
    .await?;
    verify_outage(&app).await;
    sqlx::query(
        "DO $$ BEGIN EXECUTE format('GRANT CONNECT ON DATABASE %I TO PUBLIC', current_database()); END $$",
    )
    .execute(&mut *control)
    .await?;
    drop(control);
    assert_eq!(counts(&owner).await, (0, 0, 0));
    assert_eq!(
        dispatch(&app, &actor("alice"), intent(), no_outage, async || 1).await,
        Ok(1)
    );
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn v06_failed_event_enqueue_and_commit_leave_no_partial_work(
    owner: PgPool,
) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    sqlx::query("REVOKE INSERT ON irminsul.audit_events FROM irminsul_app")
        .execute(&owner)
        .await?;
    verify_outage(&app).await;
    assert_eq!(counts(&owner).await, (0, 0, 0));

    sqlx::raw_sql(
        "GRANT INSERT ON irminsul.audit_events TO irminsul_app;
         REVOKE INSERT (tenant_id, project_id, event_id) ON irminsul.outbox FROM irminsul_app;",
    )
    .execute(&owner)
    .await?;
    verify_outage(&app).await;
    assert_eq!(counts(&owner).await, (0, 0, 0));

    // Both inserts succeed, then a deferred constraint aborts COMMIT.
    sqlx::raw_sql(
        "GRANT INSERT (tenant_id, project_id, event_id) ON irminsul.outbox TO irminsul_app;
         CREATE FUNCTION irminsul.reject_commit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'synthetic commit failure'; END $$;
         CREATE CONSTRAINT TRIGGER fail_at_commit AFTER INSERT ON irminsul.outbox
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION irminsul.reject_commit();",
    )
    .execute(&owner)
    .await?;
    verify_outage(&app).await;
    assert_eq!(counts(&owner).await, (0, 0, 0));
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn committed_before_dispatch_and_not_repeated(owner: PgPool) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    let alice = actor("alice");
    let first = dispatch(&app, &alice, intent(), no_outage, async || {
        // A different session must see all three writes before the gateway can start.
        assert_eq!(counts(&owner).await, (1, 1, 1));
        sqlx::query_scalar::<_, Uuid>(
            "SELECT e.event_id FROM irminsul.audit_events e
             JOIN irminsul.outbox o USING (tenant_id, project_id, event_id)
             JOIN irminsul.idempotency_records r ON r.response_ref = e.event_id::text
             WHERE e.actor_id = 'alice' AND e.reason_code = 'authorized' AND e.outcome = 'intent'",
        )
        .fetch_one(&owner)
        .await
        .unwrap()
    })
    .await
    .unwrap();
    let replay = dispatch(&app, &alice, intent(), no_outage, async || {
        panic!("replayed")
    })
    .await;
    assert_eq!(
        replay,
        Err(DispatchError::AlreadyAdmitted { event_id: first })
    );
    let changed = Intent {
        request_digest: [0x55; 32],
        ..intent()
    };
    let conflict = dispatch(&app, &alice, changed, no_outage, async || {
        panic!("conflict")
    })
    .await;
    assert_eq!(conflict, Err(DispatchError::Conflict));
    assert_eq!(counts(&owner).await, (1, 2, 2));
    let conflicts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.audit_events WHERE reason_code = 'key_conflict' AND outcome = 'denied'"
    ).fetch_one(&owner).await?;
    assert_eq!(conflicts, 1);
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn denials_are_append_only_and_access_is_scoped(owner: PgPool) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    let request = Intent {
        action: Action::Registration,
        version_id: Uuid::nil(),
        ..intent()
    };
    let denied = dispatch(&app, &actor("alice"), request, no_outage, async || {
        panic!("denied")
    })
    .await;
    assert_eq!(denied, Err(DispatchError::Forbidden));
    assert_eq!(counts(&owner).await, (0, 1, 1));

    let reader = actor("reader");
    let mut tx = ScopedTx::begin(&app, &reader).await?;
    let denied: bool = sqlx::query_scalar(
        "SELECT actor_id = 'alice' AND service = 'publisher' AND event_type = 'registration'
           AND reason_code = 'missing_role' AND outcome = 'denied' AND version_id IS NULL
         FROM irminsul.audit_events",
    )
    .fetch_one(&mut *tx.tx)
    .await?;
    assert!(denied);
    tx.commit().await?;
    for sql in [
        "UPDATE irminsul.audit_events SET outcome = 'intent'",
        "DELETE FROM irminsul.audit_events",
    ] {
        let mut tx = ScopedTx::begin(&app, &reader).await?;
        let error = sqlx::query(sql).execute(&mut *tx.tx).await.unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("42501")
        );
        tx.rollback().await?;
    }
    let mut tx = ScopedTx::begin(&app, &actor("alice")).await?;
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.audit_events")
        .fetch_one(&mut *tx.tx)
        .await?;
    assert_eq!(visible, 0);
    tx.commit().await?;
    assert!(matches!(
        deliver_one(&app, &reader, async |_| panic!("auditor")).await,
        Err(Error::Forbidden)
    ));
    let south = principal("south", "review", "worker");
    assert_eq!(
        deliver_one(&app, &south, async |_| panic!("foreign event")).await?,
        Delivery::Idle
    );
    Ok(())
}

async fn expire_claim(owner: &PgPool) {
    let result = sqlx::query(
        "UPDATE irminsul.outbox SET next_attempt_at = now() WHERE delivered_at IS NULL",
    )
    .execute(owner)
    .await
    .unwrap();
    assert_eq!(result.rows_affected(), 1);
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn collector_retries_only_evidence_until_matching_durable_receipt(
    owner: PgPool,
) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    let worker = actor("worker");
    let mut sends = 0;
    dispatch(&app, &actor("alice"), intent(), no_outage, async || {
        sends += 1
    })
    .await
    .unwrap();
    let id: Uuid = sqlx::query_scalar("SELECT event_id FROM irminsul.audit_events")
        .fetch_one(&owner)
        .await?;
    let offline = deliver_one(&app, &worker, async |event| {
        assert_eq!(event.event_id, id);
        assert_eq!(
            (event.tenant_id.as_str(), event.project_id.as_str()),
            ("north", "review")
        );
        assert_eq!(
            (event.service.as_str(), event.event_type.as_str()),
            ("api", "test_submission")
        );
        assert_eq!(event.version_id, Some(intent().version_id));
        assert_eq!(event.operation_id, Some(intent().operation_id.to_string()));
        assert!(event.source_sequence > 0 && event.recorded_at_micros > 0);
        Receipt::Unconfirmed
    })
    .await?;
    assert_eq!(offline, Delivery::Pending(id));
    assert_eq!(
        deliver_one(&app, &worker, async |_| panic!("early retry")).await?,
        Delivery::Idle
    );
    expire_claim(&owner).await;
    let wrong = deliver_one(&app, &worker, async |_| Receipt::Durable(Uuid::nil())).await?;
    assert_eq!(wrong, Delivery::Pending(id));

    // Acknowledgement lost after the first durable write. The sink recognizes the retry.
    let mut sink = HashSet::new();
    expire_claim(&owner).await;
    let lost = deliver_one(&app, &worker, async |event| {
        assert!(sink.insert(event.event_id));
        Receipt::Unconfirmed
    })
    .await?;
    assert_eq!(lost, Delivery::Pending(id));
    expire_claim(&owner).await;
    let ack = deliver_one(&app, &worker, async |event| {
        assert!(!sink.insert(event.event_id));
        Receipt::Durable(event.event_id)
    })
    .await?;
    assert_eq!(ack, Delivery::Delivered(id));
    assert_eq!(
        deliver_one(&app, &worker, async |_| panic!("duplicate")).await?,
        Delivery::Idle
    );
    let state: (i32, bool) =
        sqlx::query_as("SELECT attempts, delivered_at IS NOT NULL FROM irminsul.outbox")
            .fetch_one(&owner)
            .await?;
    assert_eq!(state, (4, true));
    assert_eq!((sends, sink.len()), (1, 1));
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn stale_receipts_cannot_overwrite_new_claims_and_gaps_are_scoped(
    owner: PgPool,
) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    let worker = actor("worker");
    dispatch(&app, &actor("alice"), intent(), no_outage, async || ())
        .await
        .unwrap();
    assert_eq!(first_gap(&app, &worker).await?, None);
    let late = deliver_one(&app, &worker, async |event| {
        expire_claim(&owner).await;
        let newer = deliver_one(&app, &worker, async |_| Receipt::Unconfirmed)
            .await
            .unwrap();
        assert_eq!(newer, Delivery::Pending(event.event_id));
        Receipt::Durable(event.event_id)
    })
    .await?;
    let id: Uuid =
        sqlx::query_scalar("SELECT event_id FROM irminsul.outbox WHERE delivered_at IS NULL")
            .fetch_one(&owner)
            .await?;
    assert_eq!(late, Delivery::Stale(id));

    // Simulate incomplete restoration as the fixture owner.
    sqlx::query("DELETE FROM irminsul.outbox WHERE event_id = $1")
        .bind(id)
        .execute(&owner)
        .await?;
    assert_eq!(first_gap(&app, &worker).await?, Some(id));
    assert_eq!(
        first_gap(&app, &principal("south", "review", "worker")).await?,
        None
    );
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn competing_admissions_dispatch_once(owner: PgPool) -> Result<(), Error> {
    let one = fixture(&owner).await?;
    let two = app_pool(&owner).await;
    let publisher = actor("pat");
    let request = Intent {
        action: Action::Registration,
        ..intent()
    };
    let (left, right) = tokio::join!(
        dispatch(&one, &publisher, request, no_outage, async || ()),
        dispatch(&two, &publisher, request, no_outage, async || ()),
    );
    let results = [left, right];
    let id: Uuid = sqlx::query_scalar("SELECT event_id FROM irminsul.audit_events")
        .fetch_one(&owner)
        .await?;
    assert!(results.contains(&Ok(())));
    assert!(results.contains(&Err(DispatchError::AlreadyAdmitted { event_id: id })));
    assert_eq!(counts(&owner).await, (1, 1, 1));
    Ok(())
}
