//! One pending projection per visit. Studio may append a response, but
//! only the locked worker can consume it or authorize an effect.
use super::*;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub run_id: Uuid,
    pub version_id: Uuid,
    pub visit_id: Uuid,
    pub revision: i32,
    pub action_digest: String,
    pub decision: String,
    pub feedback: Option<String>,
}

#[derive(sqlx::FromRow)]
pub struct Response {
    pub signal_id: Uuid,
    pub decision: String,
    pub feedback: Option<String>,
    pub action_digest: String,
}

async fn serialize(tx: &mut ScopedTx, visit: Uuid) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text,8331))")
        .bind(visit)
        .execute(&mut *tx.tx)
        .await?;
    Ok(())
}

impl Editor {
    pub async fn pending(&mut self, task: Uuid) -> Result<Option<Value>, Error> {
        Ok(sqlx::query_scalar(
            "SELECT jsonb_build_object('run_id',a.run_id,'visit_id',a.visit_id,
            'version_id',a.version_id,'revision',a.revision,'action_digest',a.action_digest,
            'draft',a.draft,'expires_at',a.expires_at)
            FROM irminsul.workflow_approvals a JOIN irminsul.workflow_previews p
            ON p.run_id=a.run_id AND p.candidate=a.version_id AND p.author=a.actor
            WHERE p.task_id=$1 AND NOT EXISTS (SELECT FROM irminsul.workflow_responses d
            WHERE d.run_id=a.run_id AND d.visit_id=a.visit_id)",
        )
        .bind(task)
        .fetch_optional(&mut *self.tx.tx)
        .await?)
    }

    pub async fn respond(&mut self, task: Uuid, key: Uuid, d: Decision) -> Result<(), Error> {
        if !matches!(d.decision.as_str(), "approve" | "reject" | "return")
            || (d.decision == "return") != d.feedback.is_some()
            || d.feedback
                .as_ref()
                .is_some_and(|s| s.len() > 512 || s.trim().is_empty() || s.contains('\0'))
        {
            return Err(Error::Conflict);
        }
        let permitted: bool = sqlx::query_scalar("SELECT irminsul.has_role('workflow_approver')")
            .fetch_one(&mut *self.tx.tx)
            .await?;
        if !permitted {
            return Err(Error::Forbidden);
        }
        serialize(&mut self.tx, d.visit_id).await?;
        let n=sqlx::query("INSERT INTO irminsul.workflow_responses(run_id,visit_id,request_key,decision,feedback)
            SELECT a.run_id,a.visit_id,$7,$8,$9 FROM irminsul.workflow_approvals a
            JOIN irminsul.workflow_previews p ON p.run_id=a.run_id AND p.candidate=a.version_id AND p.author=a.actor
            WHERE p.task_id=$1 AND a.run_id=$2 AND a.visit_id=$3 AND a.version_id=$4
            AND a.revision=$5 AND a.action_digest=$6 AND a.actor=irminsul.actor()
            AND NOT a.closed AND a.expires_at>clock_timestamp() ON CONFLICT DO NOTHING")
            .bind(task).bind(d.run_id).bind(d.visit_id).bind(d.version_id).bind(d.revision)
            .bind(d.action_digest).bind(key).bind(d.decision).bind(d.feedback)
            .execute(&mut *self.tx.tx).await?.rows_affected();
        if n != 1 {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

impl Store {
    pub async fn approver(&mut self, r: &Run) -> Result<bool, Error> {
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(&r.subject)
            .execute(&mut *self.0.tx)
            .await?;
        let ok = sqlx::query_scalar("SELECT irminsul.has_role('workflow_approver')")
            .fetch_one(&mut *self.0.tx)
            .await?;
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(&self.0.identity.actor)
            .execute(&mut *self.0.tx)
            .await?;
        Ok(ok)
    }

    pub async fn cancelled(&mut self, r: &Run) -> Result<bool, Error> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM irminsul.workflow_preview_stops
            WHERE task_id::text=$1 AND author=$2)",
        )
        .bind(&r.root_task)
        .bind(&r.subject)
        .fetch_one(&mut *self.0.tx)
        .await?)
    }

    pub async fn open_approval(
        &mut self,
        r: &Run,
        digest: &str,
        draft: &str,
        ms: u32,
    ) -> Result<(), Error> {
        one(sqlx::query(
            "INSERT INTO irminsul.workflow_approvals(run_id,visit_id,actor,version_id,
            revision,action_digest,draft,expires_at)
            SELECT run_id,visit_id,subject,version_id,revision+1,$2,$3,
              least(deadline,clock_timestamp()+$4::bigint*interval '1 millisecond')
            FROM irminsul.workflow_runs WHERE run_id=$1 AND state='running'",
        )
        .bind(r.run_id)
        .bind(digest)
        .bind(draft)
        .bind(i64::from(ms))
        .execute(&mut *self.0.tx)
        .await?
        .rows_affected())
    }

    pub async fn response(&mut self, r: &Run) -> Result<Option<Response>, Error> {
        Ok(sqlx::query_as(
            "SELECT d.signal_id,d.decision,d.feedback,a.action_digest
            FROM irminsul.workflow_approvals a JOIN irminsul.workflow_responses d
            USING(tenant_id,project_id,run_id,visit_id,actor)
            WHERE a.run_id=$1 AND a.visit_id=$2 AND a.actor=$3 AND a.version_id=$4 AND a.revision=$5
            AND NOT a.closed AND a.expires_at>clock_timestamp()",
        )
        .bind(r.run_id)
        .bind(r.visit_id)
        .bind(&r.subject)
        .bind(r.version_id)
        .bind(r.revision)
        .fetch_optional(&mut *self.0.tx)
        .await?)
    }

    pub(super) async fn close_approval(&mut self, r: &Run) -> Result<(), Error> {
        serialize(&mut self.0, r.visit_id).await?;
        sqlx::query(
            "UPDATE irminsul.workflow_approvals SET closed=true
            WHERE run_id=$1 AND visit_id=$2 AND NOT closed",
        )
        .bind(r.run_id)
        .bind(r.visit_id)
        .execute(&mut *self.0.tx)
        .await?;
        Ok(())
    }

    /// The approved transition must be the direct parent of this visit.
    /// Compare the recomputed action both before reserving and before sending.
    pub async fn write_allowed(&mut self, r: &Run, digest: &str) -> Result<bool, Error> {
        if !self.approver(r).await? || self.cancelled(r).await? {
            return Ok(false);
        }
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT FROM irminsul.workflow_approvals a
            JOIN irminsul.workflow_responses d USING(tenant_id,project_id,run_id,visit_id,actor)
            JOIN irminsul.workflow_transitions t USING(tenant_id,project_id,run_id,visit_id)
            WHERE a.run_id=$1 AND t.next_visit=$2 AND t.revision=$3 AND t.reason='approved'
            AND t.source_event_id=d.signal_id AND d.decision='approve' AND a.actor=$4 AND a.version_id=$5
            AND a.action_digest=$6 AND a.closed AND a.write_attempt IS NOT DISTINCT FROM $7
            AND a.expires_at>clock_timestamp())")
            .bind(r.run_id).bind(r.visit_id).bind(r.revision).bind(&r.subject).bind(r.version_id)
            .bind(digest).bind(r.fence).fetch_one(&mut *self.0.tx).await?)
    }

    pub async fn consume(&mut self, r: &Run, attempt: Uuid) -> Result<(), Error> {
        one(sqlx::query(
            "UPDATE irminsul.workflow_approvals a SET write_attempt=$3
            FROM irminsul.workflow_transitions t WHERE a.run_id=$1 AND a.run_id=t.run_id
            AND a.visit_id=t.visit_id AND t.next_visit=$2 AND a.write_attempt IS NULL
            AND a.closed AND a.expires_at>clock_timestamp()",
        )
        .bind(r.run_id)
        .bind(r.visit_id)
        .bind(attempt)
        .execute(&mut *self.0.tx)
        .await?
        .rows_affected())
    }

    /// Only the isolated gateway uses this synthetic target. Recheck the
    /// committed intent and the exact payload inside the target transaction.
    pub async fn record_guide(
        mut self,
        r: &Run,
        attempt: Uuid,
        draft: &str,
        digest: &str,
    ) -> Result<bool, Error> {
        if r.fence != Some(attempt)
            || r.skill_revoked
            || r.operation_id != r.run_id
            || !self.write_allowed(r, digest).await?
        {
            return Ok(false);
        }
        let n = sqlx::query(
            "INSERT INTO irminsul.workflow_sandbox_guides(run_id,attempt_id,draft)
            SELECT r.run_id,a.write_attempt,a.draft FROM irminsul.workflow_runs r
            JOIN irminsul.workflow_approvals a USING(tenant_id,project_id,run_id)
            WHERE r.run_id=$1 AND r.fence=$2 AND a.write_attempt=r.fence AND a.draft=$3
            AND least(r.deadline,r.due,a.expires_at)>clock_timestamp() ON CONFLICT DO NOTHING",
        )
        .bind(r.run_id)
        .bind(attempt)
        .bind(draft)
        .execute(&mut *self.0.tx)
        .await?
        .rows_affected();
        self.commit().await?;
        Ok(n == 1)
    }
}
