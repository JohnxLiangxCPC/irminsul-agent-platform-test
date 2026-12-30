//! At-least-once audit delivery. The sink must deduplicate durable writes by event ID.
//! A lost response may retry the same event, never the operation that produced it.

use crate::{Error, Identity, Role, ScopedTx};
use sqlx::{PgPool, types::Uuid};

#[derive(sqlx::FromRow, serde::Serialize)]
pub struct Event {
    pub tenant_id: String,
    pub project_id: String,
    pub event_id: Uuid,
    pub source_sequence: i64,
    pub recorded_at_micros: i64,
    pub actor_id: String,
    pub delegated_subject: Option<String>,
    pub service: String,
    pub event_type: String,
    pub version_id: Option<Uuid>,
    pub environment: Option<String>,
    pub release_id: Option<String>,
    pub task_id: Option<String>,
    pub run_id: Option<String>,
    pub operation_id: Option<String>,
    pub step: Option<i32>,
    pub attempt: Option<i32>,
    pub reason_code: String,
    pub outcome: String,
    pub memory_ref: Option<Uuid>,
    pub memory_policy: Option<String>,
    pub turn_count: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_revision: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_validation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<serde_json::Value>,
}

pub enum Receipt {
    /// The sink persisted this event or confirmed an existing durable copy.
    Durable(Uuid),
    Unconfirmed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Idle,
    Pending(Uuid),
    Delivered(Uuid),
    Stale(Uuid),
}

#[derive(sqlx::FromRow)]
struct Claim {
    #[sqlx(flatten)]
    event: Event,
    attempts: i32,
}

/// Reserve one due event for 30 seconds. Release all database locks before I/O.
pub async fn deliver_one(
    pool: &PgPool,
    worker: &Identity,
    collect: impl AsyncFnOnce(Event) -> Receipt,
) -> Result<Delivery, Error> {
    let mut tx = ScopedTx::begin(pool, worker).await?;
    tx.require_role(Role::Delivery).await?;
    let claim: Option<Claim> = sqlx::query_as(
        "WITH due AS (
            SELECT o.tenant_id, o.project_id, o.event_id
            FROM irminsul.outbox o
            JOIN irminsul.audit_events e USING (tenant_id, project_id, event_id)
            WHERE o.tenant_id = $1 AND o.project_id = $2
              AND o.delivered_at IS NULL AND o.next_attempt_at <= now()
            ORDER BY e.source_sequence LIMIT 1 FOR UPDATE OF o SKIP LOCKED
         ), claimed AS (
            UPDATE irminsul.outbox o
            SET attempts = o.attempts + 1, next_attempt_at = clock_timestamp() + interval '30 seconds'
            FROM due
            WHERE (o.tenant_id, o.project_id, o.event_id) =
                  (due.tenant_id, due.project_id, due.event_id)
            RETURNING o.tenant_id, o.project_id, o.event_id, o.attempts
         )
         SELECT e.*, (extract(epoch FROM e.recorded_at) * 1000000)::bigint AS recorded_at_micros,
                c.attempts
         FROM claimed c JOIN irminsul.audit_events e USING (tenant_id, project_id, event_id)",
    )
    .bind(&worker.scope.tenant)
    .bind(&worker.scope.project)
    .fetch_optional(&mut *tx.tx)
    .await?;
    tx.commit().await?;
    let Some(claim) = claim else {
        return Ok(Delivery::Idle);
    };
    let id = claim.event.event_id;
    if !matches!(collect(claim.event).await, Receipt::Durable(ack) if ack == id) {
        return Ok(Delivery::Pending(id));
    }

    // A late receipt cannot acknowledge a newer worker's claim.
    let mut tx = ScopedTx::begin(pool, worker).await?;
    tx.require_role(Role::Delivery).await?;
    let updated = sqlx::query(
        "UPDATE irminsul.outbox SET delivered_at = clock_timestamp()
         WHERE tenant_id = $1 AND project_id = $2 AND event_id = $3
           AND attempts = $4 AND delivered_at IS NULL",
    )
    .bind(&worker.scope.tenant)
    .bind(&worker.scope.project)
    .bind(id)
    .bind(claim.attempts)
    .execute(&mut *tx.tx)
    .await?;
    tx.commit().await?;
    Ok(if updated.rows_affected() == 1 {
        Delivery::Delivered(id)
    } else {
        Delivery::Stale(id)
    })
}

/// Check actual missing references. The global source sequence can legitimately
/// skip numbers within one project or after a transaction rolls back.
pub async fn first_gap(pool: &PgPool, worker: &Identity) -> Result<Option<Uuid>, Error> {
    let mut tx = ScopedTx::begin(pool, worker).await?;
    tx.require_role(Role::Delivery).await?;
    let id = sqlx::query_scalar(
        "SELECT e.event_id FROM irminsul.audit_events e
         LEFT JOIN irminsul.outbox o USING (tenant_id, project_id, event_id)
         WHERE e.tenant_id = $1 AND e.project_id = $2 AND o.event_id IS NULL
         ORDER BY e.source_sequence LIMIT 1",
    )
    .bind(&worker.scope.tenant)
    .bind(&worker.scope.project)
    .fetch_optional(&mut *tx.tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}
