//! Separate database logins and signed Agent Gateway tasks.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use storage::workflows::Intake;

const SIGNING: [u8; 32] = [39; 32];
async fn account(owner: &PgPool, service: &str) -> PgPool {
    let key = format!("IRMINSUL_{}_PASSWORD", service.to_uppercase());
    PgPool::connect_with(
        owner
            .connect_options()
            .as_ref()
            .clone()
            .username(&format!("irminsul_{service}"))
            .password(&std::env::var(key).unwrap()),
    )
    .await
    .unwrap()
}
async fn setup(owner: &PgPool) -> (Harness, String) {
    let h = Harness::new(owner).await;
    let id = h.freeze("pr-risk", PR).await;
    (h, format!("/candidates/{id}/triggers"))
}
async fn create(h: &Harness, path: &str, config: Value, key: u128) -> Uuid {
    let result = h.call("POST", path, config.clone(), key, 0).await;
    assert_eq!(result, h.call("POST", path, config, key, 0).await);
    serde_json::from_value(result["id"].clone()).unwrap()
}
async fn count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_runs")
        .fetch_one(pool)
        .await
        .unwrap()
}
fn daily(time: &str, zone: &str, missed: &str) -> Value {
    json!({"kind":"daily","time":time,"zone":zone,"missed":missed,"input":{"repository":"demo/review","number":123}})
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn local_calendar_daylight_gaps_and_overlaps(owner: PgPool) {
    for (zone, wall, anchor, last, next) in [
        (
            "Asia/Kathmandu",
            "09:00",
            "2026-02-01 03:15Z",
            "2026-02-01 03:15",
            "2026-02-02 03:15",
        ),
        (
            "America/New_York",
            "02:30",
            "2026-03-08 07:00Z",
            "2026-03-07 07:30",
            "2026-03-09 06:30",
        ),
        (
            "America/New_York",
            "01:30",
            "2026-11-01 05:45Z",
            "2026-10-31 05:30",
            "2026-11-01 06:30",
        ),
        (
            "America/New_York",
            "01:30",
            "2026-11-01 06:31Z",
            "2026-11-01 06:30",
            "2026-11-02 06:30",
        ),
        (
            "Pacific/Apia",
            "12:00",
            "2011-12-30 01:00Z",
            "2011-12-29 22:00",
            "2011-12-30 22:00",
        ),
    ] {
        let (a, b): (String, String) = sqlx::query_as(
            "SELECT to_char(previous_slot AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI'),
            to_char(next_slot AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI')
            FROM irminsul.daily_slots($1,$2::text::time,$3::text::timestamptz)",
        )
        .bind(zone)
        .bind(wall)
        .bind(anchor)
        .fetch_one(&owner)
        .await
        .unwrap();
        assert_eq!((a.as_str(), b.as_str()), (last, next), "{zone}");
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn daily_skip_coalesce_parallel_recovery_and_no_duplicate_runs(owner: PgPool) {
    let (h, path) = setup(&owner).await;
    let pool = account(&owner, "scheduler").await;
    let time: String = sqlx::query_scalar(
        "SELECT to_char(clock_timestamp() AT TIME ZONE 'UTC' - interval '2 hours','HH24:MI')",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    let latest = create(&h, &path, daily(&time, "UTC", "latest"), 10).await;
    let skip = create(&h, &path, daily(&time, "UTC", "skip"), 11).await;
    assert!(!Intake::tick(&pool).await.unwrap());
    let rewind = "UPDATE irminsul.workflow_triggers SET due=due-interval '30 days'";
    sqlx::query(rewind).execute(&owner).await.unwrap();
    let (a, b) = tokio::join!(Intake::tick(&pool), Intake::tick(&pool));
    assert!(a.unwrap() && b.unwrap());
    assert!(!Intake::tick(&pool).await.unwrap());
    sqlx::query(rewind).execute(&owner).await.unwrap();
    assert!(Intake::tick(&pool).await.unwrap());
    assert!(Intake::tick(&pool).await.unwrap());
    let events: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT trigger_id,task_id FROM irminsul.workflow_trigger_events")
            .fetch_all(&owner)
            .await
            .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, latest);
    assert_eq!(count(&owner).await, 0);
    let final_view = h.drain(&format!("/tests/{}", events[0].1)).await;
    assert_eq!(final_view["phase"], "succeeded");
    assert_eq!(count(&owner).await, 1);
    let rows = h.call("GET", &path, Value::Null, 0, 0).await;
    assert_eq!(rows[0]["id"], json!(skip));
    assert_eq!(rows[1]["task"], json!(events[0].1));
    assert_eq!(rows[1]["state"], "succeeded");
    let skipped: i64 =
        sqlx::query_scalar("SELECT count(*) FROM irminsul.audit_events WHERE reason_code='missed'")
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(skipped, 2);
}

fn signed(id: Uuid, event: u128, stamp: i64, payload: &str) -> Request<Body> {
    let path = format!("/hooks/v1/workflows/{id}");
    let event = Uuid::from_u128(event);
    let mac = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, &SIGNING),
        format!("POST {path}\n{stamp}\n{event}\n{payload}").as_bytes(),
    );
    Request::post(path)
        .header("content-type", "application/json")
        .header("x-irminsul-event", event.to_string())
        .header("x-irminsul-timestamp", stamp)
        .header("x-irminsul-signature", URL_SAFE_NO_PAD.encode(mac))
        .body(Body::from(payload.to_owned()))
        .unwrap()
}
async fn send(app: &Router, request: Request<Body>) -> (u16, Value) {
    let res = app.clone().oneshot(request).await.unwrap();
    let status = res.status().as_u16();
    let data = to_bytes(res.into_body(), 4096).await.unwrap();
    (status, serde_json::from_slice(&data).unwrap_or(Value::Null))
}
async fn now(owner: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(owner)
        .await
        .unwrap()
}
const BODY: &str = r#"{"repository":"demo/review","number":123}"#;

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn webhook_authentication_replay_and_signed_gateway_admission(owner: PgPool) {
    let (h, path) = setup(&owner).await;
    let id = create(&h, &path, json!({"kind":"webhook"}), 20).await;
    let pool = account(&owner, "webhook").await;
    let app = api::webhook::router(pool.clone(), id, &SIGNING);
    let stamp = now(&owner).await;
    for invalid in [stamp - 360, stamp + 360] {
        assert_eq!(send(&app, signed(id, 1, invalid, BODY)).await.0, 401)
    }
    let mut unsigned = signed(id, 1, stamp, BODY);
    unsigned.headers_mut().remove("x-irminsul-signature");
    assert_eq!(send(&app, unsigned).await.0, 401);
    let mut changed = signed(id, 1, stamp, BODY);
    *changed.body_mut() = Body::from("{}");
    assert_eq!(send(&app, changed).await.0, 401);
    let mut duplicate = signed(id, 1, stamp, BODY);
    duplicate.headers_mut().append(
        "x-irminsul-event",
        Uuid::from_u128(3).to_string().parse().unwrap(),
    );
    assert_eq!(send(&app, duplicate).await.0, 401);
    let mut wrong = signed(Uuid::from_u128(19), 1, stamp, BODY);
    *wrong.uri_mut() = signed(id, 1, stamp, BODY).uri().clone();
    assert_eq!(send(&app, wrong).await.0, 401);
    assert_eq!(count(&owner).await, 0);
    let (a, b) = tokio::join!(
        send(&app, signed(id, 1, stamp, BODY)),
        send(&app, signed(id, 1, stamp, BODY))
    );
    assert!(matches!((a.0, b.0), (202, 409) | (409, 202)), "{a:?} {b:?}");
    let task = if a.0 == 202 { a.1 } else { b.1 };
    let replay = api::webhook::router(pool, id, &SIGNING);
    assert_eq!(send(&replay, signed(id, 1, stamp + 1, "{}")).await.0, 409);
    assert_eq!(count(&owner).await, 0);
    let t = format!("/tests/{}", task["task_id"].as_str().unwrap());
    let result = h.drain(&t).await;
    assert_eq!(result["phase"], "succeeded");
    assert_eq!(
        result["activity"]["result"]["status"],
        "manual review required"
    );
    assert_eq!(count(&owner).await, 1);
    let evidence:String=sqlx::query_scalar("SELECT jsonb_agg(a)::text FROM irminsul.audit_events a
        JOIN irminsul.outbox o USING(tenant_id,project_id,event_id) WHERE a.workflow->>'trigger'='webhook'
        AND a.workflow->>'triggerId'=$1 AND a.event_type='workflow_admitted'")
        .bind(id.to_string()).fetch_one(&owner).await.unwrap();
    assert!(evidence.contains(task["task_id"].as_str().unwrap()));
    assert!(!evidence.contains("demo/review"));
    assert!(!result.to_string().contains("demo/review"));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn scoped_setup_disabled_delivery_and_live_authority(owner: PgPool) {
    let (h, path) = setup(&owner).await;
    let post = |body, key| request(h.router("author"), "POST", &path, body, key, 0);
    for body in [
        daily("25:00", "UTC", "skip"),
        daily("10:00", "Not/AZone", "latest"),
        daily("10:00", "EST", "skip"),
        daily("10:00", "UTC", "all"),
    ] {
        assert_eq!(post(body, 30).await.0, 400);
    }
    let mut invalid = daily("01:20", "America/New_York", "skip");
    invalid["input"] = json!({});
    assert_eq!(post(invalid, 30).await.0, 422);
    let id = create(&h, &path, json!({"kind":"webhook"}), 30).await;
    assert_eq!(post(daily("01:20", "UTC", "skip"), 30).await.0, 409);
    assert_eq!(
        request(h.router("alice"), "GET", &path, Value::Null, 31, 0)
            .await
            .0,
        404
    );
    let pool = account(&owner, "webhook").await;
    let app = api::webhook::router(pool.clone(), id, &SIGNING);
    let stamp = now(&owner).await;
    for (event, body) in [
        (1, r#"{"repository":"private-source","number":123}"#),
        (
            2,
            r#"{"repository":"demo/review","number":124,"number":123}"#,
        ),
        (
            3,
            r#"{"subject":"alice","repository":"demo/review","number":123}"#,
        ),
    ] {
        assert_eq!(send(&app, signed(id, event, stamp, body)).await.0, 202);
        assert!(h.worker.studio(KEY).await.unwrap());
    }
    let denied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.workflow_trigger_events WHERE state='denied'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(denied, 3);
    assert_eq!(send(&app, signed(id, 4, stamp, BODY)).await.0, 202);
    h.call("DELETE", &format!("{path}/{id}"), Value::Null, 32, 0)
        .await;
    assert_eq!(send(&app, signed(id, 5, stamp, BODY)).await.0, 409);
    assert!(h.worker.studio(KEY).await.unwrap());
    let id = create(&h, &path, json!({"kind":"webhook"}), 35).await;
    let app = api::webhook::router(pool, id, &SIGNING);
    assert_eq!(send(&app, signed(id, 6, stamp, BODY)).await.0, 202);
    // Stop between durable intake and signed admission, including a worker restart.
    let who = Identity {
        scope: pr::fixture_catalog().scope,
        actor: "workflow-runtime".into(),
    };
    let mut store = storage::workflows::Store::begin(&h.worker_pool, &who)
        .await
        .unwrap();
    let event = store.next_event().await.unwrap().unwrap();
    store
        .stage_event(event, Some(serde_json::from_str(BODY).unwrap()))
        .await
        .unwrap();
    sqlx::query("DELETE FROM irminsul.project_roles WHERE role='workflow_trigger'")
        .execute(&owner)
        .await
        .unwrap();
    assert!(h.worker.studio(KEY).await.unwrap());
    assert_eq!(post(json!({"kind":"webhook"}), 36).await.0, 403);
    assert!(!h.worker.tick().await.unwrap());
    assert_eq!(count(&owner).await, 0);
    assert_eq!(
        h.call("GET", &path, Value::Null, 0, 0).await[0]["state"],
        "failed"
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn isolated_roles_and_atomic_outbox_recovery(owner: PgPool) {
    let (h, path) = setup(&owner).await;
    let id = create(&h, &path, json!({"kind":"webhook"}), 41).await;
    create(&h, &path, daily("11:11", "UTC", "latest"), 42).await;
    let hook = account(&owner, "webhook").await;
    let timer = account(&owner, "scheduler").await;
    for pool in [&h.app, &h.worker_pool, &hook] {
        assert!(Intake::tick(pool).await.is_err());
    }
    for pool in [&h.app, &h.worker_pool, &timer] {
        assert!(Intake::webhook(pool, id, None).await.is_err());
    }
    for (pool, actor, kind) in [
        (&hook, "workflow-webhook", "webhook"),
        (&timer, "workflow-scheduler", "daily"),
    ] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('irminsul.tenant','demo',true),set_config('irminsul.project','review',true),set_config('irminsul.actor',$1,true)")
            .bind(actor).execute(&mut *tx).await.unwrap();
        let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM irminsul.workflow_triggers")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(kinds, [kind]);
        let hidden:i64=sqlx::query_scalar("SELECT (SELECT count(*) FROM irminsul.workflow_versions)+(SELECT count(*) FROM irminsul.workflow_edits)")
            .fetch_one(&mut *tx).await.unwrap();
        assert_eq!(hidden, 0);
        tx.rollback().await.unwrap();
    }
    sqlx::raw_sql("UPDATE irminsul.workflow_triggers SET due=now()-interval '3 days' WHERE kind='daily';
        CREATE FUNCTION no_receipt() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NULL; END$$;
        CREATE TRIGGER suppress BEFORE INSERT ON irminsul.outbox FOR EACH ROW EXECUTE FUNCTION no_receipt()")
        .execute(&owner).await.unwrap();
    let app = api::webhook::router(hook, id, &SIGNING);
    let stamp = now(&owner).await;
    assert_eq!(send(&app, signed(id, 1, stamp, BODY)).await.0, 503);
    assert!(Intake::tick(&timer).await.is_err());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_trigger_events")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(n, 0);
    sqlx::query("DROP TRIGGER suppress ON irminsul.outbox")
        .execute(&owner)
        .await
        .unwrap();
    assert!(Intake::tick(&timer).await.unwrap());
    assert_eq!(send(&app, signed(id, 1, stamp, BODY)).await.0, 202);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.workflow_trigger_events")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(n, 2);
}
