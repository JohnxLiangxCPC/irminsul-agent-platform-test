use super::*;

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn contention_allows_one_renewable_writer(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let (a, _) = t.task(1).await;
    let (b, _) = t.task(2).await;
    let side = app_pool(&t.owner).await;
    let peer = Sessions {
        pool: &side,
        ..t.store()
    };
    let store = t.store();
    let (x, y) = tokio::join!(store.load(&a, budget()), peer.load(&b, budget()));
    let winner = match (x, y) {
        (Ok(_), Err(Failure::Busy)) => a,
        (Err(Failure::Busy), Ok(_)) => b,
        _ => panic!("expected one writer and one conflict"),
    };
    assert!(peer.load(&winner, budget()).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn dependencies_survive_lease_renewal_and_a_smaller_context(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let source = t.stored().await;
    let (s, mut lease) = t.task(2).await;
    let store = t.store();
    assert_eq!(store.load(&s, budget()).await.unwrap().len(), 1);
    sqlx::query("UPDATE irminsul.memory_sessions SET lease_until=now()-interval '1 second'")
        .execute(&t.owner)
        .await
        .unwrap();
    let small = Budget {
        model_tokens: 662,
        ..budget()
    };
    assert!(store.load(&s, small).await.unwrap().is_empty());
    t.complete(&mut lease, pair().answer).await;
    sqlx::query("UPDATE irminsul.memory_bindings SET revoked_at=now() WHERE run_id=$1")
        .bind(source.run)
        .execute(&t.owner)
        .await
        .unwrap();
    assert_eq!(store.append(&s, &pair()).await, Err(Failure::Denied));
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn idle_expiration_blocks_access_before_sweeping_and_marks_once(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let (s, _) = t.task(1).await;
    let store = t.store();
    assert_eq!(store.expire_batch(now() + 604801).await, Ok(0));
    sqlx::query(
        "UPDATE irminsul.memory_sessions SET created_at=now()-interval '2 days',
         last_active=now()-interval '25 hours',expires_at=now()+interval '1 day'",
    )
    .execute(&t.owner)
    .await
    .unwrap();
    assert!(matches!(
        store.load(&s, budget()).await,
        Err(Failure::Denied)
    ));
    assert_eq!(store.expire_batch(now()).await, Ok(1));
    assert_eq!(store.expire_batch(now()).await, Ok(0));
    assert_marker(&t, "memory_expire").await;
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn forget_requires_issuer_binding_and_invalidates_handle(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let (s, _) = t.task(1).await;
    let store = t.store();
    sqlx::query("DELETE FROM irminsul.memory_bindings")
        .execute(&t.owner)
        .await
        .unwrap();
    assert_eq!(store.forget(&s).await, Err(Failure::Denied));
    assert!(matches!(
        store.load(&s, budget()).await,
        Err(Failure::Denied)
    ));
    let (valid, _) = t.task(2).await;
    assert_eq!(store.forget(&valid).await, Ok(2));
    assert_eq!(store.reset(&valid).await, Err(Failure::Denied));
    assert_marker(&t, "memory_forget").await;
}

async fn assert_marker(t: &Fixture, action: &str) {
    let marker: (i64, String, bool) = sqlx::query_as(
        "SELECT m.generation,m.action,s.revoked_at IS NOT NULL
         FROM irminsul.deletion_markers m JOIN irminsul.memory_sessions s ON s.id=m.session_id
         WHERE s.id=$1",
    )
    .bind(t.session)
    .fetch_one(&t.owner)
    .await
    .unwrap();
    assert_eq!(marker, (1, action.to_owned(), true));
}
