//! Private runtime adapter. An independent issuer provisions the sandbox
//! session and confirms the task-to-session mapping. This store can use those
//! bindings but cannot grant access to itself.
mod cleanup;
mod content;
pub use cleanup::Ledger;
pub mod controls;
mod turns;
pub use content::ContentKey;

use crate::{Identity, Role, ScopedTx};
use ::memory::{
    Append, Budget, Failure, Limits, MemoryStore, Pair, Reviewer, Scope, Turn, sources,
};
use sqlx::PgPool;
use uuid::Uuid;

type Result<T> = std::result::Result<T, Failure>;
fn outage<T>(_: T) -> Failure {
    Failure::Unavailable
}

pub struct Sessions<'a> {
    pub pool: &'a PgPool,
    pub service: &'a Identity,
    pub key: &'a ContentKey,
    pub review: Reviewer,
    pub alarm: fn(),
}

#[derive(sqlx::FromRow)]
struct Grant {
    audit_ref: Uuid,
    subject_id: String,
    version_id: Uuid,
    platform_task_id: String,
    deployment: String,
    max_turns: i32,
    max_tokens: i32,
    running: bool,
    completed: bool,
    busy: bool,
    owns: bool,
    dependencies: Vec<Uuid>,
}

#[derive(Clone, Copy)]
enum Operation<'a> {
    Read(Budget),
    Append(&'a Pair),
    Reset,
    Forget,
}

impl Operation<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::Read(_) => "memory_read",
            Self::Append(_) => "memory_append",
            Self::Reset => "memory_reset",
            Self::Forget => "memory_forget",
        }
    }
}

enum Reply {
    Context(Vec<Turn>),
    Written(Append),
    Generation(i64),
}

impl Sessions<'_> {
    async fn begin(&self) -> Result<ScopedTx> {
        let mut tx = ScopedTx::begin(self.pool, self.service)
            .await
            .map_err(outage)?;
        tx.require_role(Role::Runtime).await.map_err(|e| match e {
            crate::Error::Forbidden => Failure::Denied,
            _ => Failure::Unavailable,
        })?;
        Ok(tx)
    }

    async fn authorize(&self, tx: &mut ScopedTx, scope: &Scope) -> Result<Option<Grant>> {
        if scope.project != self.service.scope
            || scope.environment != "sandbox"
            || scope.session.is_nil()
            || scope.lease_epoch <= 0
            || scope.generation <= 0
        {
            return Ok(None);
        }
        // Match the admitted subject and version as well as the independent
        // binding. Serialize all writers, generation changes and revocations.
        let grant = sqlx::query_as(
            "SELECT s.audit_ref,t.subject_id,t.version_id,t.platform_task_id,t.deployment,
                    s.max_turns,s.max_tokens,
                    (r.state='running' AND NOT r.cancel_requested AND r.lease_until>clock_timestamp()) AS running,
                    (r.state='completed') AS completed,
                    coalesce(s.writer<>r.id AND s.lease_until>clock_timestamp(),false) AS busy,
                    coalesce(s.writer=r.id AND s.epoch=r.lease_epoch AND s.lease_until>clock_timestamp(),false) AS owns,
                    b.dependencies
             FROM irminsul.memory_sessions s
             JOIN irminsul.memory_bindings b ON (b.tenant_id,b.project_id,b.session_id,b.generation)=
                  (s.tenant_id,s.project_id,s.id,s.generation)
             JOIN irminsul.runs r ON (r.tenant_id,r.project_id,r.id)=(b.tenant_id,b.project_id,b.run_id)
             JOIN irminsul.runtime_tasks t ON (t.tenant_id,t.project_id,t.id,t.subject_id,t.version_id,t.environment)=
                  (r.tenant_id,r.project_id,r.runtime_task_id,s.subject_id,s.version_id,s.environment)
             JOIN irminsul.versions v ON (v.tenant_id,v.project_id,v.id)=(s.tenant_id,s.project_id,s.version_id)
             WHERE s.tenant_id=$1 AND s.project_id=$2 AND s.id=$3 AND s.subject_id=$4 AND s.environment=$5
               AND v.agent_id=$6 AND s.version_id=$7 AND s.generation=$8 AND r.id=$9 AND r.lease_epoch=$10
               AND v.content #>> '{agent,spec,memory,mode}'='session'
               AND s.access_current AND s.revoked_at IS NULL AND s.expires_at>clock_timestamp()
               AND s.last_active+make_interval(secs=>s.idle_seconds)>clock_timestamp()
               AND b.revoked_at IS NULL AND b.valid_until>clock_timestamp()
             FOR UPDATE OF s,r,b",
        ).bind(&scope.project.tenant).bind(&scope.project.project).bind(scope.session)
            .bind(&scope.user).bind(&scope.environment).bind(scope.agent).bind(scope.version)
            .bind(scope.generation).bind(scope.run).bind(scope.lease_epoch)
            .fetch_optional(&mut *tx.tx).await.map_err(outage)?;
        if grant.is_some() {
            sqlx::query("SELECT set_config('irminsul.session',$1,true),set_config('irminsul.subject',$2,true)")
                .bind(scope.session.to_string()).bind(&scope.user)
                .execute(&mut *tx.tx).await.map_err(outage)?;
        }
        Ok(grant)
    }

    async fn decide(
        &self,
        tx: &mut ScopedTx,
        s: &Scope,
        grant: &Grant,
        op: Operation<'_>,
    ) -> Result<Reply> {
        match op {
            Operation::Read(limit) => self.read(tx, s, grant, limit).await.map(Reply::Context),
            Operation::Append(pair) => self.write(tx, s, grant, pair).await.map(Reply::Written),
            Operation::Reset | Operation::Forget => invalidate(tx, s.session, op.name(), None)
                .await
                .map(Reply::Generation),
        }
    }

    async fn access(&self, s: &Scope, op: Operation<'_>) -> Result<Reply> {
        let mut tx = self.begin().await?;
        let grant = self.authorize(&mut tx, s).await?;
        let result = match &grant {
            Some(g) => self.decide(&mut tx, s, g, op).await,
            None => Err(Failure::Denied),
        };
        let (reason, outcome, count) = match &result {
            Ok(Reply::Context(turns)) => ("authorized", "allowed", turns.len() as i32),
            Ok(Reply::Written(Append::Skipped)) => ("ineligible", "skipped", 0),
            Ok(Reply::Written(Append::Replayed)) => ("duplicate", "replayed", 0),
            Ok(Reply::Written(Append::Stored)) => ("approved", "stored", 1),
            Ok(Reply::Generation(_)) => ("authorized", "invalidated", 0),
            Err(Failure::Denied) => ("access_denied", "denied", 0),
            Err(Failure::Busy) => ("writer_busy", "denied", 0),
            Err(Failure::TooLarge) => ("context_limit", "denied", 0),
            Err(Failure::Unavailable) => return Err(Failure::Unavailable),
        };
        let verified = grant.as_ref();
        audit(
            &mut tx,
            Evidence {
                kind: op.name(),
                reason,
                outcome,
                count,
                grant: verified,
                reference: verified.map(|g| g.audit_ref),
                run: verified.map(|_| s.run),
            },
        )
        .await?;
        tx.commit().await.map_err(outage)?;
        result
    }

    async fn expire(&self, now: i64) -> Result<usize> {
        let mut tx = self.begin().await?;
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT id,audit_ref FROM irminsul.memory_sessions
             WHERE tenant_id=$1 AND project_id=$2 AND revoked_at IS NULL AND
               least(expires_at,last_active+make_interval(secs=>idle_seconds)) <=
               least(to_timestamp($3::bigint),clock_timestamp())
             ORDER BY expires_at,id LIMIT 100 FOR UPDATE SKIP LOCKED",
        )
        .bind(&self.service.scope.tenant)
        .bind(&self.service.scope.project)
        .bind(now)
        .fetch_all(&mut *tx.tx)
        .await
        .map_err(outage)?;
        for &(id, reference) in &rows {
            invalidate(&mut tx, id, "memory_expire", None).await?;
            audit(
                &mut tx,
                Evidence {
                    kind: "memory_expire",
                    reason: "expired",
                    outcome: "invalidated",
                    count: 0,
                    grant: None,
                    reference: Some(reference),
                    run: None,
                },
            )
            .await?;
        }
        tx.commit().await.map_err(outage)?;
        Ok(rows.len())
    }

    fn checked<T>(&self, result: Result<T>) -> Result<T> {
        if matches!(result, Err(Failure::Unavailable)) {
            (self.alarm)();
        }
        result
    }
}

impl MemoryStore for Sessions<'_> {
    async fn load(&self, scope: &Scope, budget: Budget) -> Result<Vec<Turn>> {
        let Reply::Context(turns) =
            self.checked(self.access(scope, Operation::Read(budget)).await)?
        else {
            unreachable!()
        };
        Ok(turns)
    }

    async fn append(&self, scope: &Scope, completed: &Pair) -> Result<Append> {
        let Reply::Written(result) =
            self.checked(self.access(scope, Operation::Append(completed)).await)?
        else {
            unreachable!()
        };
        Ok(result)
    }

    async fn reset(&self, scope: &Scope) -> Result<i64> {
        let Reply::Generation(g) = self.checked(self.access(scope, Operation::Reset).await)? else {
            unreachable!()
        };
        Ok(g)
    }

    async fn forget(&self, scope: &Scope) -> Result<i64> {
        let Reply::Generation(g) = self.checked(self.access(scope, Operation::Forget).await)?
        else {
            unreachable!()
        };
        Ok(g)
    }

    async fn expire_batch(&self, now: i64) -> Result<usize> {
        self.checked(self.expire(now).await)
    }
}

async fn invalidate(
    tx: &mut ScopedTx,
    id: Uuid,
    action: &str,
    receipt: Option<Uuid>,
) -> Result<i64> {
    let project = &tx.identity.scope;
    sqlx::query_scalar(
        "WITH changed AS (
            UPDATE irminsul.memory_sessions SET generation=generation+1,
              revoked_at=CASE WHEN $4='memory_reset' THEN NULL ELSE clock_timestamp() END,
              writer=NULL,epoch=NULL,lease_until=NULL,last_active=clock_timestamp()
            WHERE tenant_id=$1 AND project_id=$2 AND id=$3 AND revoked_at IS NULL
            RETURNING tenant_id,project_id,id,generation
        )
        INSERT INTO irminsul.deletion_markers (tenant_id,project_id,session_id,generation,action,receipt)
        SELECT tenant_id,project_id,id,generation-1,$4,coalesce($5,gen_random_uuid()) FROM changed RETURNING generation+1",
    )
    .bind(&project.tenant)
    .bind(&project.project)
    .bind(id)
    .bind(action).bind(receipt)
    .fetch_one(&mut *tx.tx)
    .await
    .map_err(outage)
}

struct Evidence<'a> {
    kind: &'static str,
    reason: &'static str,
    outcome: &'static str,
    count: i32,
    grant: Option<&'a Grant>,
    reference: Option<Uuid>,
    run: Option<Uuid>,
}

async fn audit(tx: &mut ScopedTx, e: Evidence<'_>) -> Result<()> {
    let id = tx.new_event_id().await.map_err(outage)?;
    let scope = &tx.identity.scope;
    let event = sqlx::query(
        "INSERT INTO irminsul.audit_events
        (tenant_id,project_id,event_id,actor_id,service,event_type,reason_code,outcome,
         delegated_subject,version_id,environment,release_id,task_id,run_id,memory_ref,memory_policy,turn_count)
         VALUES ($1,$2,$3,$4,'agent-runtime',$5,$6,$7,$8,$9,'sandbox',$10,$11,$12,$13,'sandbox-v1',$14)"
    ).bind(&scope.tenant).bind(&scope.project).bind(id).bind(&tx.identity.actor)
        .bind(e.kind).bind(e.reason).bind(e.outcome).bind(e.grant.map(|g|&g.subject_id))
        .bind(e.grant.map(|g|g.version_id)).bind(e.grant.map(|g|&g.deployment))
        .bind(e.grant.map(|g|&g.platform_task_id)).bind(e.run.map(|id|id.to_string()))
        .bind(e.reference).bind(e.count).execute(&mut *tx.tx).await.map_err(outage)?;
    if event.rows_affected() != 1 {
        return Err(Failure::Unavailable);
    }
    tx.enqueue(id).await.map_err(outage)
}

impl Sessions<'_> {
    /// Resolve only the independently confirmed mapping for this exact task.
    /// A session-capable preview can also carry an explicit task-only receipt.
    pub async fn resolve(
        &self,
        lease: &crate::runtime::Lease,
        agent: Uuid,
    ) -> Result<Option<Scope>> {
        if lease.environment != "sandbox" {
            return Err(Failure::Denied);
        }
        let mut tx = self.begin().await?;
        let p = &self.service.scope;
        let row:Option<(Option<Uuid>,Option<i64>)>=sqlx::query_as(
            "SELECT b.session_id,b.generation FROM irminsul.runs r
             JOIN irminsul.runtime_tasks t ON (t.tenant_id,t.project_id,t.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
             LEFT JOIN irminsul.memory_bindings b ON (b.tenant_id,b.project_id,b.run_id)=(r.tenant_id,r.project_id,r.id)
             WHERE r.tenant_id=$1 AND r.project_id=$2 AND r.id=$3 AND r.lease_epoch=$4 AND r.lease_owner=$5
               AND r.state='running' AND r.lease_until>clock_timestamp()
               AND t.version_id=$6 AND t.subject_id=$7 AND t.environment='sandbox'
               AND (b.run_id IS NOT NULL OR EXISTS (SELECT FROM irminsul.preview_tasks pt
                  WHERE (pt.tenant_id,pt.project_id,pt.actor_id,pt.platform_task_id)=
                    (t.tenant_id,t.project_id,t.subject_id,t.platform_task_id) AND pt.session_id IS NULL))"
        ).bind(&p.tenant).bind(&p.project).bind(lease.run_id).bind(lease.lease_epoch).bind(lease.lease_owner)
          .bind(lease.version_id).bind(&lease.subject).fetch_optional(&mut *tx.tx).await.map_err(outage)?;
        tx.commit().await.map_err(outage)?;
        match row {
            Some((Some(session), Some(generation))) => Ok(Some(Scope {
                project: p.clone(),
                user: lease.subject.clone(),
                environment: lease.environment.clone(),
                agent,
                version: lease.version_id,
                session,
                generation,
                run: lease.run_id,
                lease_epoch: lease.lease_epoch,
            })),
            Some((None, None)) => Ok(None),
            _ => Err(Failure::Denied),
        }
    }
}
