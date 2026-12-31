use super::*;

impl Editor {
    pub async fn can_delegate(&mut self) -> Result<bool, Error> {
        Ok(
            sqlx::query_scalar("SELECT irminsul.has_role('workflow_delegate')")
                .fetch_one(&mut *self.tx.tx)
                .await?,
        )
    }
}

impl Store {
    pub async fn can_delegate(&mut self, subject: &str) -> Result<bool, Error> {
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(subject)
            .execute(&mut *self.0.tx)
            .await?;
        let ok = sqlx::query_scalar("SELECT irminsul.has_role('workflow_delegate')")
            .fetch_one(&mut *self.0.tx)
            .await?;
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(&self.0.identity.actor)
            .execute(&mut *self.0.tx)
            .await?;
        Ok(ok)
    }

    pub async fn specialist_receipt(&mut self, run: &Run) -> Result<Option<Uuid>, Error> {
        Ok(sqlx::query_scalar(
            "SELECT c.runtime_task FROM irminsul.workflow_specialist_receipts c
            JOIN irminsul.workflow_attempts a USING(tenant_id,project_id,child_task)
            WHERE a.run_id=$1 AND a.attempt_id=$2 AND a.visit_id=$3 AND a.gateway='agent'",
        )
        .bind(run.run_id)
        .bind(run.fence)
        .bind(run.visit_id)
        .fetch_optional(&mut *self.0.tx)
        .await?)
    }

    pub async fn authorize_specialist(
        &mut self,
        r: &Run,
        target: Option<&Target>,
    ) -> Result<(), Error> {
        let version = self.version(r.version_id).await?;
        let allowed = match (r.release(), target) {
            (None, None) => {
                version.subject == r.subject
                    && self.grant(&r.subject, "sandbox").await? == Some(version.connection_id)
            }
            (Some(pin), Some(target)) => {
                pin.version_id == r.version_id
                    && pin.digest == version.digest
                    && self.route(&r.subject, Some(pin.job_id), target).await? == *pin
            }
            _ => false,
        };
        if !allowed
            || !self.can_delegate(&r.subject).await?
            || self.cancelled(r).await?
            || version.binding["targets"][&r.node] != json!(r.child_version)
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }

    /// The private Agent Gateway double admits exactly the reserved child
    /// and the two fields derived from this run. The parent is locked.
    pub async fn accept_specialist(
        mut self,
        r: &Run,
        input: &Value,
        target: Option<&Target>,
    ) -> Result<Uuid, Error> {
        let child = r.child_task.ok_or(Error::Forbidden)?;
        self.authorize_specialist(r, target).await?;
        let verified: bool = sqlx::query_scalar(
            "SELECT EXISTS(
            SELECT FROM irminsul.workflow_runs r JOIN irminsul.workflow_attempts a
            USING(tenant_id,project_id,run_id,visit_id)
            JOIN irminsul.workflow_steps s USING(tenant_id,project_id,run_id)
            WHERE r.run_id=$1 AND r.fence=$2 AND r.fence=a.attempt_id AND a.child_task=$3
            AND r.state='running' AND least(r.deadline,r.due)>clock_timestamp()
            AND a.gateway='agent' AND a.outcome IS NULL AND s.output->>'level'='high'
            AND jsonb_build_object('number',r.input->'number','report',s.output->'report')=$4)",
        )
        .bind(r.run_id)
        .bind(r.fence)
        .bind(child)
        .bind(input)
        .fetch_one(&mut *self.0.tx)
        .await?;
        if !verified {
            return Err(Error::Forbidden);
        }
        let inserted = sqlx::query(
            "INSERT INTO irminsul.workflow_specialist_receipts(child_task)
            VALUES ($1) ON CONFLICT DO NOTHING",
        )
        .bind(child)
        .execute(&mut *self.0.tx)
        .await?
        .rows_affected();
        let id = self.specialist_receipt(r).await?.ok_or(Error::Conflict)?;
        if inserted == 1 {
            self.event(
                Some(r.run_id),
                Some(r.visit_id),
                "workflow_specialist",
                "accepted",
                "completed",
                json!({"gateway":"agent","attemptId":r.fence,"childTask":child,
                    "childVersion":r.child_version,"childRuntimeTask":id}),
            )
            .await?;
        }
        self.commit().await?;
        Ok(id)
    }
}
