//! Owner-scoped task index and cancellation fence. No database transaction
//! spans a gateway call. Only an authorized status read can settle the run.
use super::{Account, Error, Evidence, Sessions, Tx, Uuid};

pub const PAGE: usize = 6;

#[derive(sqlx::FromRow)]
pub struct Task {
    pub reference: Uuid,
    pub agent_id: String,
    pub platform_task_id: Option<String>,
    pub status: String,
    pub submitted: String,
    pub started: Option<String>,
    pub cancellation: Option<String>,
    pub finished: Option<String>,
    pub cancel_outcome: Option<String>,
}

impl Task {
    pub fn terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "completed" | "failed" | "canceled" | "denied"
        )
    }

    fn evidence(&self, action: &'static str, outcome: &'static str) -> Evidence<'_> {
        Evidence {
            action,
            reason: "portal",
            outcome,
            reference: Some(self.reference),
            platform: self.platform_task_id.as_deref(),
            attempt: None,
        }
    }
}

pub enum Cancellation {
    Send,
    Reconcile,
    Denied,
    Conflict,
}

pub enum CancelReply {
    Acknowledged,
    Denied,
    Unknown,
}

impl Sessions {
    async fn indexed(
        &self,
        tx: &mut Tx,
        account: &Account,
        reference: Uuid,
        binding: &[u8; 32],
    ) -> Result<Task, Error> {
        sqlx::query_as("SELECT * FROM irminsul.portal_task_index
            WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND reference=$4 AND gateway_binding=$5")
            .bind(&self.scope.tenant).bind(&self.scope.project).bind(account.subject)
            .bind(reference).bind(binding.as_slice()).fetch_optional(&mut **tx).await?.ok_or(Error::NotFound)
    }

    /// Keyset paging uses immutable submission time and UUID. A task leaving
    /// a status filter must not invalidate the anchor for the next page.
    pub async fn history(
        &self,
        account: &Account,
        binding: &[u8; 32],
        agents: &[String],
        status: Option<&str>,
        after: Option<Uuid>,
    ) -> Result<Vec<Task>, Error> {
        let mut tx = self.owner(account).await?;
        let rows = sqlx::query_as(
            "SELECT * FROM irminsul.portal_task_index
            WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND gateway_binding=$4
            AND agent_id=ANY($5) AND ($6::text IS NULL OR status=$6)
            AND ($7::uuid IS NULL OR (submitted_at,reference)<(
                SELECT submitted_at,ref FROM irminsul.portal_tasks WHERE tenant_id=$1
                    AND project_id=$2 AND subject_id=$3 AND ref=$7 AND gateway_binding=$4))
            ORDER BY submitted_at DESC,reference DESC LIMIT $8",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(account.subject)
        .bind(binding.as_slice())
        .bind(agents)
        .bind(status)
        .bind(after)
        .bind((PAGE + 1) as i64)
        .fetch_all(&mut *tx)
        .await?;
        self.record(
            &mut tx,
            account,
            Evidence {
                action: "task_history",
                reason: "portal",
                outcome: "accepted",
                reference: None,
                platform: None,
                attempt: None,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn owned_task(
        &self,
        account: &Account,
        reference: Uuid,
        binding: &[u8; 32],
    ) -> Result<Task, Error> {
        let mut tx = self.owner(account).await?;
        let row = self.indexed(&mut tx, account, reference, binding).await;
        let event = match &row {
            Ok(task) => task.evidence("task_lookup", "accepted"),
            Err(Error::NotFound) => Evidence {
                action: "task_lookup",
                reason: "not_found",
                outcome: "denied",
                reference: None,
                platform: None,
                attempt: None,
            },
            Err(_) => return row,
        };
        self.record(&mut tx, account, event).await?;
        tx.commit().await?;
        row
    }

    pub async fn task_failure(
        &self,
        account: &Account,
        task: &Task,
        denied: bool,
    ) -> Result<(), Error> {
        let mut tx = self.owner(account).await?;
        self.record(
            &mut tx,
            account,
            task.evidence("task_read", if denied { "denied" } else { "unavailable" }),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn observe_task(
        &self,
        account: &Account,
        task: &Task,
        binding: &[u8; 32],
        version: i64,
        state: &'static str,
        has_answer: bool,
    ) -> Result<Task, Error> {
        let mut tx = self.owner(account).await?;
        let updated=sqlx::query("UPDATE irminsul.portal_tasks SET observed=$7,gateway_version=$6,
            working_at=CASE WHEN $7='working' AND cancel_at IS NULL THEN coalesce(working_at,clock_timestamp()) ELSE working_at END,
            cancel_at=CASE WHEN $7='cancel_requested' THEN coalesce(cancel_at,clock_timestamp()) ELSE cancel_at END,
            finished_at=CASE WHEN $7 IN ('completed','failed','canceled') THEN coalesce(finished_at,clock_timestamp()) ELSE finished_at END
            WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND ref=$4 AND gateway_binding=$5
                AND platform_task_id=$8 AND submission='accepted'
                AND (gateway_version<$6 OR (gateway_version=$6 AND observed=$7))
                AND (finished_at IS NULL OR observed=$7)")
            .bind(&self.scope.tenant).bind(&self.scope.project).bind(account.subject).bind(task.reference)
            .bind(binding.as_slice()).bind(version).bind(state).bind(&task.platform_task_id)
            .execute(&mut *tx).await?;
        if updated.rows_affected() != 1 {
            return Err(Error::StaleRevision);
        }
        let current = self
            .indexed(&mut tx, account, task.reference, binding)
            .await?;
        self.record(
            &mut tx,
            account,
            current.evidence(
                if has_answer {
                    "task_result"
                } else {
                    "task_status"
                },
                state,
            ),
        )
        .await?;
        tx.commit().await?;
        Ok(current)
    }

    /// A second key on the same task also reconciles by readback. No gateway
    /// cancellation is retried on a process crash or an ambiguous response.
    pub async fn request_cancel(
        &self,
        account: &Account,
        task: &Task,
        binding: &[u8; 32],
        key: &str,
    ) -> Result<Cancellation, Error> {
        let mut tx = self.owner(account).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,502))")
            .bind(account.subject.to_string())
            .execute(&mut *tx)
            .await?;
        let used: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM irminsul.portal_tasks
            WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND cancel_key=$4 AND ref<>$5)",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(account.subject)
        .bind(key)
        .bind(task.reference)
        .fetch_one(&mut *tx)
        .await?;
        let (action, outcome) = if used {
            (Cancellation::Conflict, "conflict")
        } else {
            let result=sqlx::query("UPDATE irminsul.portal_tasks SET cancel_key=$6,
                cancel_at=clock_timestamp(),cancel_outcome='pending'
                WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND ref=$4 AND gateway_binding=$5
                  AND submission='accepted' AND finished_at IS NULL AND cancel_at IS NULL AND platform_task_id=$7")
                .bind(&self.scope.tenant).bind(&self.scope.project).bind(account.subject)
                .bind(task.reference).bind(binding.as_slice()).bind(key).bind(&task.platform_task_id)
                .execute(&mut *tx).await?;
            if result.rows_affected() == 1 {
                (Cancellation::Send, "pending")
            } else {
                let current = self
                    .indexed(&mut tx, account, task.reference, binding)
                    .await?;
                if current.cancel_outcome.as_deref() == Some("denied") {
                    (Cancellation::Denied, "denied")
                } else if current.platform_task_id.is_none() {
                    (Cancellation::Conflict, "conflict")
                } else {
                    (Cancellation::Reconcile, "reconcile")
                }
            }
        };
        self.record(
            &mut tx,
            account,
            task.evidence("task_cancel_intent", outcome),
        )
        .await?;
        tx.commit().await?;
        Ok(action)
    }

    pub async fn cancel_reply(
        &self,
        account: &Account,
        task: &Task,
        key: &str,
        reply: CancelReply,
    ) -> Result<(), Error> {
        let mut tx = self.owner(account).await?;
        let outcome = match reply {
            CancelReply::Acknowledged => "acknowledged",
            CancelReply::Denied => "denied",
            CancelReply::Unknown => "unknown",
        };
        let updated = sqlx::query(
            "UPDATE irminsul.portal_tasks SET cancel_outcome=$6
            WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND ref=$4
              AND cancel_key=$5 AND cancel_outcome='pending' AND platform_task_id=$7",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(account.subject)
        .bind(task.reference)
        .bind(key)
        .bind(outcome)
        .bind(&task.platform_task_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.record(
            &mut tx,
            account,
            task.evidence("task_cancel_reply", outcome),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
