//! Child runs use the same durable queue and journal. A parent cannot run
//! while its current child is active. Lock a family only from parent to child.
use super::*;

pub struct Child {
    pub version: Uuid,
    pub entry: String,
    pub input: Value,
    pub attempts: i32,
    pub tokens: i32,
    pub cost: i64,
    pub seconds: u32,
}

impl Store {
    pub async fn start_child(mut self, parent: &Run, c: Child) -> Result<(), Error> {
        if parent.depth >= 2
            || parent.fence.is_none()
            || parent.child_run.is_some()
            || parent.release().is_some()
        {
            return Err(Error::Conflict);
        }
        let id = self.uuid().await?;
        let visit:Uuid=sqlx::query_scalar("INSERT INTO irminsul.workflow_runs
            (run_id,version_id,subject,task_id,message_id,input,deadline,parent_run,parent_visit,root_run,
             depth,attempt_cap,token_cap,cost_cap)
            SELECT $1,$2,p.subject,'child/'||$1::uuid::text,'child/'||$1::uuid::text,$3,
              least(p.deadline,clock_timestamp()+$4::bigint*interval '1 second'),p.run_id,p.visit_id,
              coalesce(p.root_run,p.run_id),p.depth+1,$5,$6,$7
            FROM irminsul.workflow_runs p JOIN irminsul.workflow_versions v
              ON v.version_id=$2 AND v.subject=p.subject
            WHERE p.run_id=$8 AND p.visit_id=$9 AND p.fence=$10 AND p.deadline>clock_timestamp()
            RETURNING visit_id")
            .bind(id).bind(c.version).bind(c.input).bind(i64::from(c.seconds))
            .bind(c.attempts).bind(c.tokens).bind(c.cost).bind(parent.run_id).bind(parent.visit_id)
            .bind(parent.fence).fetch_one(&mut *self.0.tx).await?;
        one(sqlx::query("INSERT INTO irminsul.workflow_steps(run_id,visit_id,node,iteration) VALUES($1,$2,$3,1)")
            .bind(id).bind(visit).bind(c.entry).execute(&mut *self.0.tx).await?.rows_affected())?;
        self.checkpoint(id, json!({})).await?;
        self.event(
            Some(id),
            Some(visit),
            "workflow_admitted",
            "child",
            "ready",
            json!({"attemptCap":c.attempts,"tokenCap":c.tokens,"costCap":c.cost}),
        )
        .await?;
        let mut waiting = Transition::stop(parent, "waiting", "child_started");
        waiting.usage = Some(Usage::default());
        self.advance(parent, waiting).await
    }

    /// Charge the final totals exactly once, in the transaction leaving
    /// the waiting visit. This also handles failed and cancelled descendants.
    pub(super) async fn collect(&mut self, parent: &Run, child: Uuid) -> Result<(), Error> {
        one(sqlx::query("UPDATE irminsul.workflow_runs p SET
            attempts=p.attempts+c.attempts,tokens=p.tokens+c.tokens,cost=p.cost+c.cost
            FROM irminsul.workflow_runs c WHERE p.run_id=$1 AND p.revision=$2 AND p.state='waiting'
            AND c.run_id=$3 AND c.parent_run=p.run_id AND c.parent_visit=p.visit_id AND c.subject=p.subject
            AND c.state NOT IN ('ready','running','waiting','retry_wait')")
            .bind(parent.run_id).bind(parent.revision).bind(child)
            .execute(&mut *self.0.tx).await?.rows_affected())?;
        Ok(())
    }

    pub async fn stop_descendants(
        &mut self,
        r: &Run,
        state: &'static str,
        reason: &'static str,
    ) -> Result<Vec<Uuid>, Error> {
        let mut chain = Vec::new();
        let mut next = r.child_run;
        while let Some(id) = next {
            let child = self.lock(Some(id)).await?.ok_or(Error::NotFound)?;
            if !child.active() {
                break;
            }
            if chain.len() >= 2 || child.subject != r.subject {
                return Err(Error::Conflict);
            }
            next = child.child_run;
            chain.push(child);
        }
        let mut cancel = Vec::new();
        for child in chain.into_iter().rev() {
            if child.parallel {
                cancel.extend(self.pending_operations(&child).await?);
            } else if child.fence.is_some() {
                cancel.push(child.operation_id);
            }
            let t = if child.remaining_ms <= 0 {
                Transition::stop(&child, "timed_out", "deadline")
            } else {
                Transition::stop(&child, state, reason)
            };
            self.advance_locked(&child, t).await?;
        }
        Ok(cancel)
    }
}
