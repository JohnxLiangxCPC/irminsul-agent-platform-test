//! Reconstruct the two Portal paths after both browser and API have exited.
use contracts::catalog::ProjectScope;
use sqlx::PgPool;
use std::{collections::HashSet, process::Stdio};
use storage::{
    Identity,
    delivery::{Delivery, Event, Receipt, deliver_one, first_gap},
};
use uuid::Uuid;

const ACTOR: &str = "00000000-0000-4000-8000-000000000023";

const MARKERS: &[&str] = &[
    "fixture-private",
    "fixture-secret",
    "user-portal",
    "@example",
    "Bearer ",
    "ROLE_USER",
];

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    #[serde(rename = "ref")]
    reference: String,
    platform: String,
}

async fn collect(owner: &PgPool) -> Vec<Event> {
    let clean: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (
            SELECT FROM irminsul.portal_tasks t WHERE row_to_json(t)::text ~ $1
            UNION ALL SELECT FROM irminsul.audit_events e WHERE row_to_json(e)::text ~ $1
            UNION ALL SELECT FROM irminsul.outbox o WHERE row_to_json(o)::text ~ $1
        )",
    )
    .bind(MARKERS.join("|"))
    .fetch_one(owner)
    .await
    .unwrap();
    assert!(clean, "sensitive data in local evidence");
    let app = PgPool::connect_with(
        owner
            .connect_options()
            .as_ref()
            .clone()
            .username("irminsul_app")
            .password(&std::env::var("IRMINSUL_TEST_PASSWORD").unwrap()),
    )
    .await
    .unwrap();
    let worker = Identity {
        scope: ProjectScope {
            tenant: "north".into(),
            project: "review".into(),
        },
        actor: "collector".into(),
    };
    assert!(first_gap(&app, &worker).await.unwrap().is_none());
    let mut events = Vec::new();
    loop {
        let delivery = deliver_one(&app, &worker, async |event| {
            let id = event.event_id;
            let envelope = serde_json::to_string(&event).unwrap();
            assert!(
                !MARKERS.iter().any(|marker| envelope.contains(marker)),
                "sensitive evidence"
            );
            // Only the isolated test sink can write this table. Acknowledge
            // each receipt after its unique event has committed.
            sqlx::query("INSERT INTO fixture_sink VALUES ($1, $2::jsonb)")
                .bind(id)
                .bind(envelope)
                .execute(owner)
                .await
                .unwrap();
            events.push(event);
            Receipt::Durable(id)
        })
        .await
        .unwrap();
        if delivery == Delivery::Idle {
            break;
        }
        assert!(matches!(delivery, Delivery::Delivered(_)));
    }
    let counts: (i64,i64,i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.audit_events),
                (SELECT count(*) FROM irminsul.outbox WHERE delivered_at IS NOT NULL AND attempts=1),
                (SELECT count(*) FROM fixture_sink)",
    ).fetch_one(owner).await.unwrap();
    assert_eq!(
        counts,
        (
            events.len() as i64,
            events.len() as i64,
            events.len() as i64
        )
    );
    events
}

fn verify_path(events: &[Event], link: &Link, cancel: bool) {
    assert!(Uuid::parse_str(&link.reference).is_ok());
    let path: Vec<_> = events
        .iter()
        .filter(|e| e.operation_id.as_deref() == Some(link.reference.as_str()))
        .collect();
    let name = if cancel { "cancellation" } else { "completion" };
    let mut steps = Vec::new();
    let mut lookups = 0;
    for event in path {
        let action = event.event_type.as_str();
        let outcome = event.outcome.as_str();
        if action == "task_intent" {
            assert!(event.task_id.is_none());
            assert_eq!(event.reason_code, "submit");
        } else {
            assert_eq!(event.task_id.as_deref(), Some(link.platform.as_str()));
            assert_eq!(
                event.reason_code,
                if action == "task_submission" {
                    "gateway_receipt"
                } else {
                    "portal"
                }
            );
        }
        if matches!(action, "task_intent" | "task_submission") {
            assert_eq!(event.attempt, Some(1));
        }
        // Poll counts vary. Preserve the first working observation and
        // require every mutation and terminal read in source order.
        if action == "task_lookup" {
            assert_eq!(outcome, "accepted");
            lookups += 1;
            continue;
        }
        if action == "task_status"
            && outcome == "working"
            && steps.last() == Some(&(action, outcome))
        {
            continue;
        }
        steps.push((action, outcome));
    }
    assert!(lookups >= 2, "missing owner checks on task reads");
    let mut expected = vec![
        ("task_intent", "pending"),
        ("task_submission", "accepted"),
        ("task_status", "working"),
    ];
    if cancel {
        expected.extend([
            ("task_cancel_intent", "pending"),
            ("task_cancel_reply", "acknowledged"),
            ("task_status", "canceled"),
        ]);
    } else {
        expected.push(("task_result", "completed"));
    }
    assert_eq!(steps, expected);
    println!("Portal {name}: {steps:?}");
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires built Portal, OpenSSL, Linux strace and local Chrome"]
async fn portal_evidence(owner: PgPool) {
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES ('north','review','collector','delivery');
         INSERT INTO irminsul.portal_subjects (id,issuer,external_subject)
            VALUES ('00000000-0000-4000-8000-000000000023','https://idp.test','user-portal');
         INSERT INTO irminsul.portal_memberships (tenant_id,project_id,site,subject_id,display_name)
            SELECT 'north','review','portal',id,'Test' FROM irminsul.portal_subjects;
         CREATE TABLE fixture_sink(event_id uuid PRIMARY KEY, envelope jsonb NOT NULL);",
    )
    .execute(&owner)
    .await
    .unwrap();
    let output = super::browser_command(&owner, "evidence")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .await
        .unwrap();
    assert!(output.status.success());
    let [completed, canceled]: [Link; 2] = serde_json::from_slice(&output.stdout).unwrap();
    assert_ne!(completed.reference, canceled.reference);
    assert_ne!(completed.platform, canceled.platform);

    let events = collect(&owner).await;
    let mut ids = HashSet::new();
    let mut last = 0;
    for e in &events {
        assert!(ids.insert(e.event_id));
        assert!(e.source_sequence > last && e.recorded_at_micros > 0);
        last = e.source_sequence;
        assert_eq!(e.service, "portal");
        assert_eq!(e.actor_id, ACTOR);
        assert_eq!(e.tenant_id, "north");
        assert_eq!(e.project_id, "review");
        let op = e.operation_id.as_deref().unwrap();
        if op != completed.reference && op != canceled.reference {
            assert_eq!(op, e.event_id.to_string());
            assert!(e.task_id.is_none());
            assert!(matches!(
                e.event_type.as_str(),
                "login"
                    | "logout"
                    | "catalog_read"
                    | "task_history"
                    | "task_rejected"
                    | "portal_denied"
            ));
        }
    }
    assert_eq!(events.first().unwrap().event_type, "login");
    assert_eq!(events.last().unwrap().event_type, "logout");
    assert!(
        events
            .iter()
            .any(|e| e.event_type == "catalog_read" && e.outcome == "accepted")
    );
    assert!(
        events
            .iter()
            .any(|e| e.event_type == "task_history" && e.outcome == "accepted")
    );
    assert!(events.iter().any(|e| e.event_type == "task_rejected"
        && e.reason_code == "invalid_request"
        && e.outcome == "denied"));
    verify_path(&events, &completed, false);
    verify_path(&events, &canceled, true);
    println!(
        "Portal fixture: {} delivered events, trace export off, only database, IdP and Agent Gateway TCP destinations",
        events.len()
    );
}
