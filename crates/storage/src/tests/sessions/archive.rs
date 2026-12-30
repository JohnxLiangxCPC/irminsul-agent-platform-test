//! Offline logical restore in the disposable ci/with-postgres.sh cluster.
//! The current ledger and the test collector stay outside the backup.
use super::*;
use crate::delivery::{Delivery, Event, Receipt, deliver_one, first_gap};
use std::{process::Command, time::Instant};

fn postgres(args: &[&str]) {
    let id = std::env::var("IRMINSUL_TEST_PG_CONTAINER").expect("use ci/with-postgres.sh");
    assert!(id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()));
    let result = Command::new("docker")
        .args(["exec", "--user", "postgres", &id])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "disposable PostgreSQL {} failed",
        args[0]
    );
}

async fn collect(sink: &PgPool, event: Event) -> bool {
    let id = event.event_id;
    let value = serde_json::to_value(event).unwrap();
    let inserted =
        sqlx::query("INSERT INTO public.collector VALUES ($1,$2) ON CONFLICT DO NOTHING")
            .bind(id)
            .bind(&value)
            .execute(sink)
            .await
            .unwrap()
            .rows_affected();
    let identical: bool =
        sqlx::query_scalar("SELECT envelope = $2 FROM public.collector WHERE id=$1")
            .bind(id)
            .bind(value)
            .fetch_one(sink)
            .await
            .unwrap();
    assert!(identical, "conflicting delivery for an existing event");
    inserted == 1
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
#[ignore = "requires the pinned PostgreSQL container and Docker"]
async fn v15_archive(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let saved = t.stored().await;
    let worker = principal("north", "review", "drain");
    sqlx::query("INSERT INTO irminsul.project_roles VALUES ('north','review','drain','delivery')")
        .execute(&t.owner)
        .await
        .unwrap();
    let source: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&t.owner)
        .await
        .unwrap();
    assert!(
        source
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    );
    let name = format!("offline_{}", saved.run.simple());
    let file = format!("/var/lib/postgresql/data/{name}.dump");
    postgres(&["pg_dump", "-Fc", "--file", &file, "--dbname", &source]);

    // Commit to an independent table created after the backup, then
    // deliberately lose the first receipt. The snapshot still owes all events.
    sqlx::query("CREATE TABLE public.collector(id uuid PRIMARY KEY,envelope jsonb NOT NULL)")
        .execute(&t.owner)
        .await
        .unwrap();
    let mut sent = 0;
    loop {
        let result = deliver_one(&t.pool, &worker, async |event| {
            let id = event.event_id;
            assert!(collect(&t.owner, event).await);
            if sent == 0 {
                Receipt::Unconfirmed
            } else {
                Receipt::Durable(id)
            }
        })
        .await
        .unwrap();
        match result {
            Delivery::Idle => break,
            Delivery::Pending(_) if sent == 0 => (),
            Delivery::Delivered(_) if sent > 0 => (),
            _ => panic!("unexpected source delivery state"),
        }
        sent += 1;
    }
    assert!(sent > 1);
    let author = principal("north", "review", "alice");
    let controls = crate::memory::controls::Controls {
        pool: &t.pool,
        identity: &author,
    };
    let handle = crate::memory::controls::Handle {
        session_id: t.session,
        generation: 1,
    };
    let pending = controls
        .invalidate(Uuid::from_u128(39), handle, true)
        .await
        .unwrap();
    assert!(!pending.erased);
    assert_eq!(t.store().erase_batch().await, Ok(1));
    let ledger = t.store().ledger().await.unwrap();
    let start = Instant::now();
    let admin = PgPool::connect_with(
        t.owner
            .connect_options()
            .as_ref()
            .clone()
            .database("postgres"),
    )
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE DATABASE {name} TEMPLATE template0"
    )))
    .execute(&admin)
    .await
    .unwrap();
    postgres(&[
        "pg_restore",
        "--single-transaction",
        "--exit-on-error",
        "--dbname",
        &name,
        &file,
    ]);
    let copy = PgPool::connect_with(t.owner.connect_options().as_ref().clone().database(&name))
        .await
        .unwrap();
    let before: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.memory_turns),
                (SELECT count(*) FROM irminsul.deletion_markers),
                (SELECT count(*) FROM irminsul.outbox WHERE delivered_at IS NULL)",
    )
    .fetch_one(&copy)
    .await
    .unwrap();
    assert_eq!(before, (1, 0, sent));
    let pool = app_pool(&copy).await;
    let restored = Sessions {
        pool: &pool,
        ..t.store()
    };
    assert_eq!(restored.reconcile_restore(&ledger).await, Ok(1));
    assert_eq!(restored.append(&saved, &pair()).await, Err(Failure::Denied));
    super::restore::assert_clean(&copy).await;
    let receipts: bool = sqlx::query_scalar(
        "SELECT erased_at IS NOT NULL AND receipt=$1 FROM irminsul.deletion_markers",
    )
    .bind(pending.receipt)
    .fetch_one(&copy)
    .await
    .unwrap();
    assert!(receipts);
    let erased_ms = start.elapsed().as_millis();
    assert_eq!(first_gap(&pool, &worker).await.unwrap(), None);
    let mut duplicates = 0;
    let mut new = 0;
    loop {
        let result = deliver_one(&pool, &worker, async |event| {
            let id = event.event_id;
            if collect(&t.owner, event).await {
                new += 1;
            } else {
                duplicates += 1;
            }
            Receipt::Durable(id)
        })
        .await
        .unwrap();
        match result {
            Delivery::Idle => break,
            Delivery::Delivered(_) => (),
            _ => panic!("restore delivery did not commit"),
        }
    }
    assert_eq!((duplicates, new), (sent, 2));
    let kept: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.outbox WHERE delivered_at IS NULL),
                (SELECT count(*) FROM irminsul.steps),
                count(*) FILTER (WHERE event_type='run_completed'),
                count(*) FILTER (WHERE event_type='memory_erased' AND reason_code='restore'),
                count(*) FILTER (WHERE event_type='memory_append' AND outcome='denied')
         FROM irminsul.audit_events",
    )
    .fetch_one(&copy)
    .await
    .unwrap();
    assert_eq!(kept, (0, 1, 1, 1, 1));
    println!(
        "V15 restored and erased in {erased_ms} ms, replay verified in {} ms total, {sent} duplicates, one erasure and one stale write denial",
        start.elapsed().as_millis()
    );
}
