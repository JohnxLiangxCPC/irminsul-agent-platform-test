//! Trusted fixture harness only. The browser cannot supply assessments.
//! Derive the frozen version and preview from the admitted run, never a draft.
use crate::{Error, Identity, Role, ScopedTx};
use publication::evaluation::{Assessment, PROFILE};
use sqlx::PgPool;
use uuid::Uuid;

pub async fn record(pool: &PgPool, service: &Identity, result: &Assessment) -> Result<(), Error> {
    let mut tx = ScopedTx::begin(pool, service).await?;
    tx.require_role(Role::Runtime).await?;
    let scope = &service.scope;
    let (preview, version, task, state): (Uuid, Uuid, String, String) = sqlx::query_as(
        "SELECT p.preview_id,t.version_id,t.platform_task_id,r.state
         FROM irminsul.runs r JOIN irminsul.runtime_tasks t
           ON (t.tenant_id,t.project_id,t.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
         JOIN irminsul.preview_tasks p
           ON (p.tenant_id,p.project_id,p.actor_id,p.platform_task_id)=
              (t.tenant_id,t.project_id,t.subject_id,t.platform_task_id)
         JOIN irminsul.evaluation_projects e ON (e.tenant_id,e.project_id)=(r.tenant_id,r.project_id)
         WHERE r.tenant_id=$1 AND r.project_id=$2 AND r.id=$3 AND e.evaluator=irminsul.actor()
           AND p.session_id IS NULL AND t.environment='sandbox' AND t.deployment='review-private'
           AND r.state IN ('completed','failed','unknown','cancelled')",
    )
    .bind(&scope.tenant)
    .bind(&scope.project)
    .bind(result.run())
    .fetch_optional(&mut *tx.tx)
    .await?
    .ok_or(Error::NotFound)?;
    if result.failure().is_none() && state != result.case().expected_state() {
        return Err(Error::Conflict);
    }
    let event = tx.new_event_id().await?;
    let (reason, step) = match result.failure() {
        None => ("passed", None),
        Some((reason, n)) => (
            reason,
            Some(i32::try_from(n).map_err(|_| Error::IncompleteWrite)?),
        ),
    };
    let units = i64::try_from(result.units()).map_err(|_| Error::IncompleteWrite)?;
    let elapsed =
        i64::try_from(result.elapsed().as_micros()).map_err(|_| Error::IncompleteWrite)?;
    sqlx::query(
        "INSERT INTO irminsul.audit_events
         (tenant_id,project_id,event_id,actor_id,service,event_type,version_id,environment,
          release_id,task_id,run_id,step,reason_code,outcome)
         VALUES ($1,$2,$3,$4,'evaluation','case_assessed',$5,'sandbox',$6,$7,$8,$9,$10,$11)",
    )
    .bind(&scope.tenant)
    .bind(&scope.project)
    .bind(event)
    .bind(&service.actor)
    .bind(version)
    .bind(preview.to_string())
    .bind(task)
    .bind(result.run().to_string())
    .bind(step)
    .bind(reason)
    .bind(if step.is_some() { "blocked" } else { "passed" })
    .execute(&mut *tx.tx)
    .await?;
    let saved = sqlx::query(
        "INSERT INTO irminsul.preview_evaluations
         (tenant_id,project_id,preview_id,version_id,run_id,event_id,profile,scenario,
          units,elapsed_us,reason,failed_step)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) ON CONFLICT DO NOTHING",
    )
    .bind(&scope.tenant)
    .bind(&scope.project)
    .bind(preview)
    .bind(version)
    .bind(result.run())
    .bind(event)
    .bind(PROFILE)
    .bind(result.case().name())
    .bind(units)
    .bind(elapsed)
    .bind(reason)
    .bind(step)
    .execute(&mut *tx.tx)
    .await?;
    if saved.rows_affected() != 1 {
        return Err(Error::Conflict);
    }
    tx.enqueue(event).await?;
    tx.commit().await
}
