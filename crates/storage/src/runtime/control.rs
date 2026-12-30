//! Task queries, cancellation and reconciliation serialize on the same run
//! row as worker transitions. The fixture has no operation lookup endpoint.
use super::{Attempt, Error, Queue, ScopedTx};
use contracts::TaskStatus;
use uuid::Uuid;

pub struct TaskRef {
    pub environment: String,
    pub deployment: String,
    pub version_id: Uuid,
    pub subject: String,
    pub platform_task_id: String,
    pub runtime_task_id: Uuid,
    pub expires_at: i64,
}

#[derive(sqlx::FromRow)]
struct Run {
    id: Uuid,
    state: String,
    cancel_requested: bool,
    expired: bool,
}

impl Queue<'_> {
    /// Query and cancellation both require the same fresh delegation and exact mapping.
    pub async fn task(&self, task: &TaskRef, cancel: bool) -> Result<TaskStatus, Error> {
        let mut tx = self.begin().await?;
        let scope = &self.service.scope;
        let mut run: Run = sqlx::query_as(
            "SELECT r.id,r.state,r.cancel_requested,
                coalesce(r.lease_until,r.deadline)<=clock_timestamp() AS expired
             FROM irminsul.runs r JOIN irminsul.runtime_tasks t
               ON (r.tenant_id,r.project_id,r.runtime_task_id)=(t.tenant_id,t.project_id,t.id)
             WHERE r.tenant_id=$1 AND r.project_id=$2 AND t.environment=$3 AND t.deployment=$4
               AND t.version_id=$5 AND t.subject_id=$6 AND t.platform_task_id=$7
               AND irminsul.memory_current(r.tenant_id,r.project_id,r.id)
               AND t.id=$8 AND to_timestamp($9::bigint)>clock_timestamp() FOR UPDATE OF r",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&task.environment)
        .bind(&task.deployment)
        .bind(task.version_id)
        .bind(&task.subject)
        .bind(&task.platform_task_id)
        .bind(task.runtime_task_id)
        .bind(task.expires_at)
        .fetch_optional(&mut *tx.tx)
        .await?
        .ok_or(Error::NotFound)?;

        if matches!(run.state.as_str(), "queued" | "running") {
            if run.expired {
                tx.reconcile(&mut run).await?;
            }
            if cancel && !run.cancel_requested && matches!(run.state.as_str(), "queued" | "running")
            {
                tx.request_cancel(&mut run).await?;
            }
        }
        let status = match run.state.as_str() {
            "queued" => TaskStatus::Submitted,
            "running" if run.cancel_requested => TaskStatus::CancelRequested,
            "running" => TaskStatus::Working,
            "cancelled" => TaskStatus::Cancelled,
            "unknown" => TaskStatus::Unknown,
            "failed" => TaskStatus::Failed,
            "completed" => {
                let answer = sqlx::query_scalar(
                    "SELECT c.payload FROM irminsul.checkpoints c JOIN irminsul.steps s
                     USING (tenant_id,project_id,run_id,ordinal)
                     WHERE c.tenant_id=$1 AND c.project_id=$2 AND c.run_id=$3 AND c.ordinal>0
                       AND s.state='completed' AND s.action='model' ORDER BY c.ordinal DESC LIMIT 1"
                ).bind(&scope.tenant).bind(&scope.project).bind(run.id)
                .fetch_optional(&mut *tx.tx).await?.ok_or(Error::IncompleteWrite)?;
                TaskStatus::Completed(answer)
            }
            _ => return Err(Error::IncompleteWrite),
        };
        // The signed grant may have expired while waiting on a worker lock.
        let current: bool = sqlx::query_scalar("SELECT to_timestamp($1::bigint)>clock_timestamp()")
            .bind(task.expires_at)
            .fetch_one(&mut *tx.tx)
            .await?;
        if !current {
            return Err(Error::Forbidden);
        }
        tx.runtime_event(
            run.id,
            if cancel {
                "cancel_checked"
            } else {
                "task_queried"
            },
            "authorized",
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(status)
    }

    /// Reclaiming an unstarted, still-valid run is handled by claim(). This
    /// scan handles expired deadlines and attempts that must never be replayed.
    pub async fn recover_one(&self) -> Result<Option<Uuid>, Error> {
        self.recover_in(super::FixtureEnvironment::Sandbox).await
    }

    pub async fn recover_in(
        &self,
        environment: super::FixtureEnvironment,
    ) -> Result<Option<Uuid>, Error> {
        let mut tx = self.begin().await?;
        let scope = &self.service.scope;
        let due: Option<Run> = sqlx::query_as(
            "SELECT r.id,r.state,r.cancel_requested,true AS expired FROM irminsul.runs r
             WHERE r.tenant_id=$1 AND r.project_id=$2 AND r.state IN ('queued','running')
               AND EXISTS (SELECT FROM irminsul.runtime_tasks t
                   WHERE (t.tenant_id,t.project_id,t.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
                     AND t.environment=$3)
               AND (r.deadline<=clock_timestamp() OR
                 (r.lease_until<=clock_timestamp() AND EXISTS (
                    SELECT 1 FROM irminsul.steps s WHERE
                    (s.tenant_id,s.project_id,s.run_id)=(r.tenant_id,r.project_id,r.id))))
             ORDER BY r.queued_at,r.id LIMIT 1 FOR UPDATE OF r SKIP LOCKED",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(environment.name())
        .fetch_optional(&mut *tx.tx)
        .await?;
        let Some(mut run) = due else {
            tx.commit().await?;
            return Ok(None);
        };
        tx.reconcile(&mut run).await?;
        tx.commit().await?;
        Ok(Some(run.id))
    }

    /// Check the worker and cancellation signal again after catalog checks.
    pub async fn active(&self, run: Uuid, owner: Uuid, epoch: i64) -> Result<bool, Error> {
        self.active_with_skills(run, owner, epoch, None).await
    }

    pub async fn active_with_skills(
        &self,
        run: Uuid,
        owner: Uuid,
        epoch: i64,
        skills: Option<&super::RunSkills>,
    ) -> Result<bool, Error> {
        let mut tx = self.begin().await?;
        if let Some(skills) = skills
            && !skills.current(&mut tx, run, owner, epoch).await?
        {
            tx.skill_run_event(run, "skill_dispatch_denied", "invalid_or_inactive")
                .await?;
            tx.commit().await?;
            return Ok(false);
        }
        let scope = &self.service.scope;
        let active = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM irminsul.runs r
              WHERE tenant_id=$1 AND project_id=$2 AND id=$3
              AND state='running' AND lease_owner=$4 AND lease_epoch=$5
              AND lease_until>clock_timestamp() AND NOT cancel_requested
              AND ($6 OR EXISTS (SELECT FROM irminsul.runtime_tasks k JOIN irminsul.versions v
                ON (v.tenant_id,v.project_id,v.id)=(k.tenant_id,k.project_id,k.version_id)
                WHERE (k.tenant_id,k.project_id,k.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
                  AND v.content->'skillPins' IS NULL))
              AND irminsul.memory_current(tenant_id,project_id,id) FOR SHARE)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(run)
        .bind(owner)
        .bind(epoch)
        .bind(skills.is_some())
        .fetch_one(&mut *tx.tx)
        .await?;
        tx.commit().await?;
        Ok(active)
    }
}

impl ScopedTx {
    async fn request_cancel(&mut self, run: &mut Run) -> Result<(), Error> {
        let scope = &self.identity.scope;
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM irminsul.steps
             WHERE tenant_id=$1 AND project_id=$2 AND run_id=$3 AND state='intent')",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(run.id)
        .fetch_one(&mut *self.tx)
        .await?;
        if pending {
            // Preserve the active worker's fence so it can record the actual outcome.
            let update = sqlx::query(
                "UPDATE irminsul.runs SET cancel_requested=true
                 WHERE tenant_id=$1 AND project_id=$2 AND id=$3 AND state='running'",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(run.id)
            .execute(&mut *self.tx)
            .await?;
            if update.rows_affected() != 1 {
                return Err(Error::StaleRevision);
            }
            run.cancel_requested = true;
            self.runtime_event(run.id, "cancel_requested", "in_flight", None)
                .await
        } else {
            self.close_run(run.id, "cancelled", "run_cancelled", "cancelled")
                .await?;
            run.state = "cancelled".into();
            Ok(())
        }
    }

    async fn reconcile(&mut self, run: &mut Run) -> Result<(), Error> {
        let scope = &self.identity.scope;
        let unknown: Option<Attempt> = sqlx::query_as(
            "UPDATE irminsul.steps SET state='unknown' WHERE tenant_id=$1 AND project_id=$2
             AND run_id=$3 AND state='intent' RETURNING operation_id,ordinal,state",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(run.id)
        .fetch_optional(&mut *self.tx)
        .await?;
        if let Some(attempt) = unknown {
            self.runtime_event(run.id, "step_resolved", "worker_lost", Some(&attempt))
                .await?;
            self.close_run(run.id, "unknown", "run_unknown", "worker_lost")
                .await?;
            run.state = "unknown".into();
        } else {
            let reason: Option<String> = sqlx::query_scalar(
                "SELECT CASE WHEN deadline<=clock_timestamp() THEN 'deadline'
                    WHEN EXISTS (SELECT 1 FROM irminsul.steps
                        WHERE tenant_id=$1 AND project_id=$2 AND run_id=$3) THEN 'interrupted' END
                 FROM irminsul.runs WHERE tenant_id=$1 AND project_id=$2 AND id=$3",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(run.id)
            .fetch_one(&mut *self.tx)
            .await?;
            // Completed intermediate messages are intentionally not checkpointed.
            if let Some(reason) = reason {
                self.close_run(run.id, "failed", "run_failed", &reason)
                    .await?;
                run.state = "failed".into();
            }
        }
        Ok(())
    }

    /// Caller holds the run row lock. Terminal states cannot be overwritten.
    pub(super) async fn close_run(
        &mut self,
        run: Uuid,
        state: &str,
        event: &str,
        reason: &str,
    ) -> Result<(), Error> {
        let scope = &self.identity.scope;
        let closed = sqlx::query(
            "UPDATE irminsul.runs SET state=$4,lease_owner=NULL,lease_until=NULL,state_version=state_version+1
             WHERE tenant_id=$1 AND project_id=$2 AND id=$3 AND state IN ('queued','running')"
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(run)
        .bind(state)
        .execute(&mut *self.tx)
        .await?;
        if closed.rows_affected() != 1 {
            return Err(Error::StaleRevision);
        }
        self.runtime_event(run, event, reason, None).await
    }
}
