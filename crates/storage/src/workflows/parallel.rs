//! All sibling intents commit with the parent reservation. Results are
//! fenced individually. A crash never authorizes replay of an unknown call.
use super::*;

pub struct BranchIntent {
    pub name: String,
    pub gateway: &'static str,
    pub reserve: Usage,
}

#[derive(sqlx::FromRow)]
pub struct BranchKey {
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
}

impl Store {
    pub async fn reserve_parallel(
        &mut self,
        r: &Run,
        worker: Uuid,
        branches: &[BranchIntent],
    ) -> Result<(Uuid, Vec<BranchKey>), Error> {
        if !(2..=4).contains(&branches.len()) {
            return Err(Error::Conflict);
        }
        let mut reserve = Usage::default();
        for b in branches {
            reserve.tokens = reserve
                .tokens
                .checked_add(b.reserve.tokens)
                .ok_or(Error::Conflict)?;
            reserve.cost = reserve
                .cost
                .checked_add(b.reserve.cost)
                .ok_or(Error::Conflict)?;
        }
        let parent = self
            .reserve_count(
                r,
                Intent {
                    worker,
                    gateway: Some("parallel"),
                    reserve,
                    child_version: None,
                },
                1 + branches.len() as i32,
            )
            .await?;
        let mut keys = Vec::new();
        for b in branches {
            let key: BranchKey = sqlx::query_as(
                "INSERT INTO irminsul.workflow_branches
                (run_id,parent_attempt,name,gateway,reserved_tokens,reserved_cost)
                VALUES ($1,$2,$3,$4,$5,$6) RETURNING operation_id,attempt_id",
            )
            .bind(r.run_id)
            .bind(parent)
            .bind(&b.name)
            .bind(b.gateway)
            .bind(b.reserve.tokens)
            .bind(b.reserve.cost)
            .fetch_one(&mut *self.0.tx)
            .await?;
            self.event(Some(r.run_id),Some(r.visit_id),"workflow_branch","reserved","running",
                json!({"parentAttempt":parent,"branch":b.name,"gateway":b.gateway,"branchOperation":key.operation_id,
                    "attemptId":key.attempt_id,"reservedTokens":b.reserve.tokens,"reservedCost":b.reserve.cost})).await?;
            keys.push(key);
        }
        Ok((parent, keys))
    }

    pub async fn pending_operations(&mut self, r: &Run) -> Result<Vec<Uuid>, Error> {
        Ok(sqlx::query_scalar(
            "SELECT operation_id FROM irminsul.workflow_branches
            WHERE run_id=$1 AND parent_attempt=$2 AND outcome IS NULL ORDER BY name COLLATE \"C\"",
        )
        .bind(r.run_id)
        .bind(r.fence)
        .fetch_all(&mut *self.0.tx)
        .await?)
    }

    /// The caller holds the current run lock. Never settle a late result
    /// against a renewed visit, even if its branch has the same name.
    pub async fn record_branch(
        &mut self,
        r: &Run,
        key: &BranchKey,
        outcome: &'static str,
        usage: Usage,
        receipt: Option<Uuid>,
    ) -> Result<(), Error> {
        let (name,gateway):(String,String)=sqlx::query_as("UPDATE irminsul.workflow_branches b
            SET outcome=$5,tokens=$6,cost=$7,receipt=$8
            FROM irminsul.workflow_runs r WHERE b.run_id=$1 AND b.parent_attempt=$2 AND b.attempt_id=$3
            AND b.operation_id=$4 AND b.outcome IS NULL AND r.run_id=b.run_id AND r.fence=b.parent_attempt
            AND r.visit_id=$9 AND r.revision=$10 AND least(r.deadline,r.due)>clock_timestamp()
            RETURNING b.name,b.gateway")
            .bind(r.run_id).bind(r.fence).bind(key.attempt_id).bind(key.operation_id).bind(outcome)
            .bind(usage.tokens).bind(usage.cost).bind(receipt).bind(r.visit_id).bind(r.revision)
            .fetch_optional(&mut *self.0.tx).await?.ok_or(Error::Conflict)?;
        self.event(Some(r.run_id),Some(r.visit_id),"workflow_branch","result",outcome,
            json!({"parentAttempt":r.fence,"branch":name,"gateway":gateway,"branchOperation":key.operation_id,
                "attemptId":key.attempt_id,"gatewayReceipt":receipt,"branchTokens":usage.tokens,"branchCost":usage.cost})).await
    }

    /// Unconfirmed operations keep their reservation. All-success is the
    /// sole path that can advance to a successor.
    pub(super) async fn close_parallel(&mut self, r: &Run, join: bool) -> Result<Usage, Error> {
        let stopped:Vec<(String,String,Uuid,Uuid)>=sqlx::query_as("UPDATE irminsul.workflow_branches SET outcome='stopped'
            WHERE run_id=$1 AND parent_attempt=$2 AND outcome IS NULL RETURNING name,gateway,operation_id,attempt_id")
            .bind(r.run_id).bind(r.fence).fetch_all(&mut *self.0.tx).await?;
        for (name, gateway, operation, attempt) in stopped {
            self.event(
                Some(r.run_id),
                Some(r.visit_id),
                "workflow_branch",
                "stop",
                "stopped",
                json!({"parentAttempt":r.fence,"branch":name,"gateway":gateway,
                    "branchOperation":operation,"attemptId":attempt}),
            )
            .await?;
        }
        let (count,ok,tokens,cost):(i64,Option<bool>,Option<i32>,Option<i64>)=sqlx::query_as(
            "SELECT count(*),bool_and(outcome='completed'),sum(coalesce(tokens,reserved_tokens))::integer,
            sum(coalesce(cost,reserved_cost))::bigint FROM irminsul.workflow_branches WHERE run_id=$1 AND parent_attempt=$2")
            .bind(r.run_id).bind(r.fence).fetch_one(&mut *self.0.tx).await?;
        if !(2..=4).contains(&count) || (join && ok != Some(true)) {
            return Err(Error::Conflict);
        }
        Ok(Usage {
            tokens: tokens.ok_or(Error::Conflict)?,
            cost: cost.ok_or(Error::Conflict)?,
        })
    }
}
