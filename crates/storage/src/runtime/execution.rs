//! An action may start only after the intent, audit and outbox commit together.
use super::{Error, Lease, Queue, ScopedTx};
use executor::{Action, Journal, Outcome, Stop};
use uuid::Uuid;

#[derive(sqlx::FromRow)]
pub(super) struct Attempt {
    pub(super) operation_id: Uuid,
    pub(super) ordinal: i32,
    pub(super) state: String,
}

pub struct Execution<'a> {
    queue: &'a Queue<'a>,
    lease: &'a mut Lease,
    pending: Option<Attempt>,
    skills: Option<&'a super::RunSkills>,
}

impl<'a> Execution<'a> {
    pub fn new(queue: &'a Queue<'a>, lease: &'a mut Lease) -> Self {
        Self {
            queue,
            lease,
            pending: None,
            skills: None,
        }
    }

    pub fn with_skills(mut self, skills: Option<&'a super::RunSkills>) -> Self {
        self.skills = skills;
        self
    }

    async fn resolve(
        &self,
        tx: &mut ScopedTx,
        state: &str,
        reason: &str,
    ) -> Result<Attempt, Error> {
        let pending = self.pending.as_ref().ok_or(Error::IncompleteWrite)?;
        let scope = &self.queue.service.scope;
        let step = sqlx::query_as(
            "UPDATE irminsul.steps SET state=$7
             WHERE tenant_id=$1 AND project_id=$2 AND run_id=$3 AND ordinal=$4
               AND operation_id=$5 AND lease_epoch=$6 AND state='intent'
             RETURNING operation_id,ordinal,state",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(self.lease.run_id)
        .bind(pending.ordinal)
        .bind(pending.operation_id)
        .bind(self.lease.lease_epoch)
        .bind(state)
        .fetch_optional(&mut *tx.tx)
        .await?
        .ok_or(Error::StaleRevision)?;
        tx.runtime_event(self.lease.run_id, "step_resolved", reason, Some(&step))
            .await?;
        Ok(step)
    }
}

impl Journal for Execution<'_> {
    type Error = Error;

    async fn intent(&mut self, ordinal: u32, action: Action) -> Result<(), Error> {
        if self.pending.is_some() {
            return Err(Error::IncompleteWrite);
        }
        let mut tx = self.queue.begin().await?;
        let (version, cancel) = tx.fence(self.lease).await?;
        let scope = &self.queue.service.scope;
        if cancel {
            return Err(Error::Cancelled);
        }
        let (kind, event) = match action {
            Action::Model => ("model", "model_intent"),
            Action::Read => ("read", "read_intent"),
        };
        let attempt = sqlx::query_as(
            "INSERT INTO irminsul.steps
             (tenant_id,project_id,run_id,ordinal,operation_id,state,lease_epoch,action)
             VALUES ($1,$2,$3,$4,gen_random_uuid(),'intent',$5,$6)
             RETURNING operation_id,ordinal,state",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(self.lease.run_id)
        .bind(i32::try_from(ordinal).map_err(|_| Error::IncompleteWrite)?)
        .bind(self.lease.lease_epoch)
        .bind(kind)
        .fetch_one(&mut *tx.tx)
        .await?;
        tx.runtime_event(self.lease.run_id, event, "authorized", Some(&attempt))
            .await?;
        tx.commit().await?;
        self.lease.state_version = version;
        self.pending = Some(attempt);
        Ok(())
    }

    async fn completed(&mut self) -> Result<(), Error> {
        let mut tx = self.queue.begin().await?;
        let (version, cancel) = tx.fence(self.lease).await?;
        self.resolve(&mut tx, "completed", "accepted").await?;
        if cancel {
            tx.close_run(self.lease.run_id, "cancelled", "run_cancelled", "cancelled")
                .await?;
            tx.commit().await?;
            return Err(Error::Cancelled);
        }
        tx.commit().await?;
        self.lease.state_version = version;
        self.pending = None;
        Ok(())
    }

    async fn finish(&mut self, result: &Outcome) -> Result<(), Error> {
        let mut tx = self.queue.begin().await?;
        let scope = &self.queue.service.scope;
        let run = self.lease.run_id;
        // A confirmed response may arrive after a withdrawal. Record its
        // disposition without saving an answer or a memory checkpoint.
        if result.is_ok()
            && let Some(skills) = self.skills
            && !skills
                .current(&mut tx, run, self.lease.lease_owner, self.lease.lease_epoch)
                .await?
        {
            tx.fence(self.lease).await?;
            self.resolve(&mut tx, "completed", "answer_withheld")
                .await?;
            tx.skill_run_event(run, "skill_result_denied", "invalid_or_inactive")
                .await?;
            tx.close_run(run, "cancelled", "run_cancelled", "answer_withheld")
                .await?;
            tx.commit().await?;
            return Err(Error::Cancelled);
        }
        if result.is_ok() {
            // Serialize final checkpoint writes with invalidation. A late
            // answer must never recreate a payload after erasure.
            sqlx::query(
                "SELECT s.id FROM irminsul.memory_sessions s JOIN irminsul.memory_bindings b
                ON (s.tenant_id,s.project_id,s.id)=(b.tenant_id,b.project_id,b.session_id)
                WHERE b.tenant_id=$1 AND b.project_id=$2 AND b.run_id=$3 FOR UPDATE OF s,b",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(run)
            .execute(&mut *tx.tx)
            .await?;
            let valid: bool = sqlx::query_scalar("SELECT irminsul.memory_current($1,$2,$3)")
                .bind(&scope.tenant)
                .bind(&scope.project)
                .bind(run)
                .fetch_one(&mut *tx.tx)
                .await?;
            if !valid {
                return Err(Error::StaleRevision);
            }
        }
        let (version, cancel) = tx.fence(self.lease).await?;
        let (state, event, reason) = match result {
            Ok(_) => ("completed", "run_completed", "answered"),
            Err(Stop::Unconfirmed) => ("unknown", "run_unknown", Stop::Unconfirmed.code()),
            Err(_) if cancel => ("cancelled", "run_cancelled", "cancelled"),
            Err(reason) => ("failed", "run_failed", reason.code()),
        };
        if self.pending.is_some() {
            let step_state = if cancel && state == "cancelled" {
                "failed"
            } else {
                state
            };
            let last = self.resolve(&mut tx, step_state, reason).await?;
            if let Ok(answer) = result {
                let saved = sqlx::query(
                    "INSERT INTO irminsul.checkpoints (tenant_id,project_id,run_id,ordinal,payload)
                     VALUES ($1,$2,$3,$4,$5)",
                )
                .bind(&scope.tenant)
                .bind(&scope.project)
                .bind(run)
                .bind(last.ordinal)
                .bind(answer)
                .execute(&mut *tx.tx)
                .await?;
                if saved.rows_affected() != 1 {
                    return Err(Error::IncompleteWrite);
                }
            }
        } else if result.is_ok() {
            return Err(Error::IncompleteWrite);
        }
        // fence() holds the run row lock through this transition and its audit.
        let closed = sqlx::query(
            "UPDATE irminsul.runs SET state=$4,lease_owner=NULL,lease_until=NULL
             WHERE tenant_id=$1 AND project_id=$2 AND id=$3 AND state_version=$5
               AND state='running' AND lease_until>clock_timestamp()",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(run)
        .bind(state)
        .bind(version)
        .execute(&mut *tx.tx)
        .await?;
        if closed.rows_affected() != 1 {
            return Err(Error::StaleRevision);
        }
        tx.runtime_event(run, event, reason, None).await?;
        tx.commit().await?;
        self.lease.state_version = version;
        self.pending = None;
        if state == "cancelled" {
            return Err(Error::Cancelled);
        }
        Ok(())
    }
}
