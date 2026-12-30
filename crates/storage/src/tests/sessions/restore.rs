use super::*;
use crate::{
    Error,
    memory::controls::{Controls, Handle},
};

pub(super) async fn assert_clean(owner: &PgPool) {
    let rows: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.memory_turns),
                (SELECT count(*) FROM irminsul.checkpoints),
                (SELECT count(*) FROM irminsul.deletion_markers WHERE erased_at IS NULL),
                count(*) FILTER (WHERE event_type='memory_erased'),
                count(*) FILTER (WHERE row_to_json(e)::text LIKE '%Synthetic answer%' OR
                                  row_to_json(e)::text LIKE '%Summarize PR%')
         FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)",
    )
    .fetch_one(owner)
    .await
    .unwrap();
    assert_eq!(rows, (0, 0, 0, 1, 0));
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn v11_worker_finishing_after_reset_cannot_recreate_checkpoints(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let first = t.stored().await;
    let (second, mut lease) = t.task(2).await;
    let store = t.store();
    assert_eq!(store.load(&second, budget()).await.unwrap().len(), 1);
    let queue = t.queue();
    let worker = lease.lease_owner;
    let mut journal = Execution::new(&queue, &mut lease);
    journal.intent(1, Action::Model).await.unwrap();
    assert_eq!(store.reset(&second).await, Ok(2));
    assert!(
        !queue
            .active(second.run, worker, second.lease_epoch)
            .await
            .unwrap()
    );
    assert_eq!(store.erase_batch().await, Ok(1));
    assert!(matches!(
        journal.finish(&Ok(pair().answer)).await,
        Err(Error::StaleRevision)
    ));
    assert_eq!(store.append(&first, &pair()).await, Err(Failure::Denied));
    assert_eq!(store.append(&second, &pair()).await, Err(Failure::Denied));
    assert_clean(&t.owner).await;
    let (new, _) = t.task(3).await;
    assert_eq!(new.generation, 2);
    assert!(store.load(&new, budget()).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn v11_expiry_and_failed_cleanup_leave_an_honest_receipt(owner: PgPool) {
    let t = Fixture::new(owner).await;
    t.stored().await;
    let store = t.store();
    sqlx::query(
        "UPDATE irminsul.memory_sessions SET created_at=now()-interval '8 days',
                 expires_at=now()-interval '1 day'",
    )
    .execute(&t.owner)
    .await
    .unwrap();
    assert_eq!(store.expire_batch(now()).await, Ok(1));
    sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app")
        .execute(&t.owner)
        .await
        .unwrap();
    assert_eq!(store.erase_batch().await, Err(Failure::Unavailable));
    let rows: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.memory_turns),
        count(*) FROM irminsul.deletion_markers WHERE erased_at IS NULL",
    )
    .fetch_one(&t.owner)
    .await
    .unwrap();
    assert_eq!(rows, (1, 1));
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&t.owner)
        .await
        .unwrap();
    assert_eq!(store.erase_batch().await, Ok(1));
    assert_eq!(store.erase_batch().await, Ok(0));
    assert_clean(&t.owner).await;
}

// Copy the whole database before deletion. The disposable PostgreSQL
// container owns both copies, including the offline restore target.
#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn v11_restore_older_database_with_newer_deletion_ledger(owner: PgPool) {
    let mut t = Fixture::new(owner).await;
    let first = t.stored().await;
    let (second, _) = t.task(2).await;
    let options = t.owner.connect_options().as_ref().clone();
    let source: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&t.owner)
        .await
        .unwrap();
    assert!(
        source
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    );
    let restored = format!("restore_{}", first.run.simple());
    let admin = PgPool::connect_with(options.clone().database("postgres"))
        .await
        .unwrap();
    t.pool.close().await;
    t.owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE DATABASE {restored} TEMPLATE \"{source}\""
    )))
    .execute(&admin)
    .await
    .unwrap();
    t.owner = PgPool::connect_with(options.clone()).await.unwrap();
    t.pool = app_pool(&t.owner).await;
    // A permission loss can precede the deletion request. The earlier
    // recovery point must already exclude this source.
    sqlx::query("UPDATE irminsul.memory_bindings SET revoked_at=now() WHERE run_id=$1")
        .bind(first.run)
        .execute(&t.owner)
        .await
        .unwrap();
    let revoked = t.store().ledger().await.unwrap();
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE tenant_id='north' AND project_id='review' AND actor_id='alice'")
        .execute(&t.owner).await.unwrap();
    let disabled = t.store().ledger().await.unwrap();
    let actor = principal("north", "review", "alice");
    let handle = Handle {
        session_id: t.session,
        generation: 1,
    };
    let controls = Controls {
        pool: &t.pool,
        identity: &actor,
    };
    let key = Uuid::from_u128(30);
    let pending = controls.invalidate(key, handle, true).await.unwrap();
    assert!(!pending.erased);
    assert_eq!(
        controls
            .invalidate(key, handle, true)
            .await
            .unwrap()
            .receipt,
        pending.receipt
    );
    assert_eq!(t.store().erase_batch().await, Ok(1));
    assert_clean(&t.owner).await;
    let ledger = t.store().ledger().await.unwrap();

    let offline = PgPool::connect_with(options.database(&restored))
        .await
        .unwrap();
    let rows: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.memory_turns),
      (SELECT count(*) FROM irminsul.deletion_markers)",
    )
    .fetch_one(&offline)
    .await
    .unwrap();
    assert_eq!(rows, (1, 0));
    let restricted = app_pool(&offline).await;
    let target = Sessions {
        pool: &restricted,
        ..t.store()
    };
    assert_eq!(target.reconcile_restore(&revoked).await, Ok(0));
    assert!(target.load(&second, budget()).await.unwrap().is_empty());
    assert_eq!(target.reconcile_restore(&disabled).await, Ok(0));
    assert!(matches!(
        target.load(&second, budget()).await,
        Err(Failure::Denied)
    ));
    assert_eq!(target.reconcile_restore(&ledger).await, Ok(1));
    assert!(matches!(
        target.load(&second, budget()).await,
        Err(Failure::Denied)
    ));
    let recovered = Controls {
        pool: &restricted,
        identity: &actor,
    };
    assert!(
        recovered
            .status(t.session, pending.receipt)
            .await
            .unwrap()
            .erased
    );
    assert_clean(&offline).await;
    restricted.close().await;
    offline.close().await;
}
