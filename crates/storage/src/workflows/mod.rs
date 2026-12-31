//! A single locked run is the unit of serialization. Never hold the
//! transaction across gateway I/O. Only the workflow login can see these rows.
mod approvals;
mod children;
pub use children::Child;
mod delivery;
mod triggers;
pub use approvals::*;
pub use delivery::TriggerEvent;
pub use triggers::{Intake, Trigger};
mod journal;
mod parallel;
pub use parallel::*;
mod skills;
mod specialist;
mod studio;
use super::{Error, Identity, ScopedTx};
use contracts::rollout::ReleasePin;
pub use journal::*;
pub use publication::workflow::Target;
use serde_json::{Value, json};
pub use skills::WorkflowSkills;
use sqlx::{
    PgPool,
    types::{Json, Uuid},
};
pub use studio::*;

pub struct Store(ScopedTx);

#[derive(sqlx::FromRow)]
pub struct Version {
    pub subject: String,
    pub graph: Vec<u8>,
    pub digest: String,
    pub binding: Value,
    pub connection_id: Uuid,
}

#[derive(sqlx::FromRow)]
pub struct Run {
    pub depth: i32,
    pub root_task: String,
    pub root_version: Uuid,
    pub child_run: Option<Uuid>,
    pub attempt_cap: Option<i32>,
    pub token_cap: Option<i32>,
    pub cost_cap: Option<i64>,
    pub parallel: bool,
    pub release_pin: Option<Json<ReleasePin>>,
    pub run_id: Uuid,
    pub version_id: Uuid,
    pub subject: String,
    pub task_id: String,
    pub revision: i32,
    pub state: String,
    pub visit_id: Uuid,
    pub fence: Option<Uuid>,
    pub skill_revoked: bool,
    pub remaining_ms: i64,
    pub lease_ms: i64,
    pub attempts: i32,
    pub tokens: i32,
    pub cost: i64,
    pub node: String,
    pub operation_id: Uuid,
    pub ordinal: i32,
    pub iteration: i32,
    pub cursor: Value,
    pub child_task: Option<Uuid>,
    pub child_version: Option<Uuid>,
    pub lease_end: i64,
    pub reserved_tokens: Option<i32>,
    pub reserved_cost: Option<i64>,
}
impl Run {
    pub fn release(&self) -> Option<&ReleasePin> {
        self.release_pin.as_deref()
    }

    pub fn active(&self) -> bool {
        matches!(
            self.state.as_str(),
            "ready" | "retry_wait" | "running" | "waiting"
        )
    }
}
pub struct Admission<'a> {
    pub version: Uuid,
    pub subject: &'a str,
    pub task: &'a str,
    pub message: &'a str,
    pub input: Value,
    pub seconds: u32,
    pub expires_at: i64,
    pub entry: &'a str,
}

fn one(count: u64) -> Result<(), Error> {
    if count != 1 {
        return Err(Error::IncompleteWrite);
    }
    Ok(())
}

impl Store {
    pub async fn begin(pool: &PgPool, id: &Identity) -> Result<Self, Error> {
        let mut tx = ScopedTx::begin(pool, id).await?;
        let ok: bool = sqlx::query_scalar(
            "SELECT current_user='irminsul_workflow' AND irminsul.has_role('workflow')",
        )
        .fetch_one(&mut *tx.tx)
        .await?;
        if !ok {
            return Err(Error::Forbidden);
        }
        Ok(Self(tx))
    }

    pub async fn commit(self) -> Result<(), Error> {
        self.0.commit().await
    }

    pub async fn uuid(&mut self) -> Result<Uuid, Error> {
        Ok(sqlx::query_scalar("SELECT gen_random_uuid()")
            .fetch_one(&mut *self.0.tx)
            .await?)
    }

    /// Resolve the acting author's current grant under the author's own
    /// RLS policies. Restore the service principal before any journal write.
    pub async fn grant(&mut self, subject: &str, slug: &str) -> Result<Option<Uuid>, Error> {
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(subject)
            .execute(&mut *self.0.tx)
            .await?;
        let grant=sqlx::query_scalar("SELECT c.id FROM irminsul.connections c
            JOIN irminsul.connection_grants g ON (g.tenant_id,g.project_id,g.connection_id)=(c.tenant_id,c.project_id,c.id)
            WHERE c.slug=$1 AND g.actor_id=irminsul.actor() AND irminsul.has_role('author')")
            .bind(slug).fetch_optional(&mut *self.0.tx).await?;
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(&self.0.identity.actor)
            .execute(&mut *self.0.tx)
            .await?;
        Ok(grant)
    }

    pub async fn version(&mut self, id: Uuid) -> Result<Version, Error> {
        sqlx::query_as("SELECT subject,graph,digest,binding,connection_id FROM irminsul.workflow_versions WHERE version_id=$1")
            .bind(id).fetch_optional(&mut *self.0.tx).await?.ok_or(Error::NotFound)
    }

    pub async fn register(&mut self, id: Uuid, version: Version) -> Result<(), Error> {
        let changed = sqlx::query(
            "INSERT INTO irminsul.workflow_versions(version_id,graph,digest,binding,connection_id,subject)
            VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(&version.graph)
        .bind(&version.digest)
        .bind(&version.binding)
        .bind(version.connection_id)
        .bind(&version.subject)
        .execute(&mut *self.0.tx)
        .await?;
        if changed.rows_affected() == 0 {
            let prior = self.version(id).await?;
            if prior.subject != version.subject
                || prior.digest != version.digest
                || prior.graph != version.graph
                || prior.binding != version.binding
                || prior.connection_id != version.connection_id
            {
                return Err(Error::Conflict);
            }
        }
        self.event(
            None,
            None,
            "workflow_registered",
            "private",
            "verified",
            json!({"version":id}),
        )
        .await
    }

    pub async fn unbound(&mut self, version: Uuid, reason: &'static str) -> Result<(), Error> {
        self.event(
            None,
            None,
            "workflow_denied",
            reason,
            "denied",
            json!({"version":version}),
        )
        .await
    }

    pub async fn route(
        &mut self,
        viewer: &str,
        job: Option<Uuid>,
        target: &Target,
    ) -> Result<ReleasePin, Error> {
        self.0.workflow_route(viewer, job, target).await
    }

    pub async fn portal_task(
        &mut self,
        subject: &str,
        task: &str,
    ) -> Result<Option<(Uuid, ReleasePin)>, Error> {
        let row: Option<(Uuid,Json<ReleasePin>)> = sqlx::query_as(
            "SELECT run_id,release_pin FROM irminsul.workflow_runs WHERE subject=$1 AND task_id=$2 AND release_id IS NOT NULL")
            .bind(subject).bind(task).fetch_optional(&mut *self.0.tx).await?;
        Ok(row.map(|(id, pin)| (id, pin.0)))
    }

    pub async fn admit(&mut self, a: Admission<'_>) -> Result<Uuid, Error> {
        self.admit_bound(a, None).await
    }

    pub async fn admit_bound(
        &mut self,
        a: Admission<'_>,
        binding: Option<(&ReleasePin, &Target)>,
    ) -> Result<Uuid, Error> {
        let pin = binding.map(|(pin, _)| pin);
        if binding.is_some() {
            self.0.lock_workflow_route().await?;
        }
        // Serialize replays, including a simultaneous first delivery.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(a.task)
            .execute(&mut *self.0.tx)
            .await?;
        let prior: Option<(Uuid, bool)> = sqlx::query_as(
            "SELECT run_id,
            version_id=$1 AND subject=$2 AND task_id=$3 AND message_id=$4 AND input=$5 AND release_pin IS NOT DISTINCT FROM $6
            FROM irminsul.workflow_runs WHERE task_id=$3 OR (subject=$2 AND message_id=$4)",
        )
        .bind(a.version)
        .bind(a.subject)
        .bind(a.task)
        .bind(a.message)
        .bind(&a.input)
        .bind(pin.map(Json))
        .fetch_optional(&mut *self.0.tx)
        .await?;
        if let Some((pin, target)) = binding {
            // Only an exact replay can use a draining deployment. A new
            // submission racing a cutover must resolve the alias again.
            let job = prior.map(|_| pin.job_id);
            if pin.version_id != a.version || self.route(a.subject, job, target).await? != *pin {
                return Err(Error::Conflict);
            }
        }
        if let Some((id, same)) = prior {
            return if same { Ok(id) } else { Err(Error::Conflict) };
        }
        self.verify_trigger(&a).await?;
        let (run,visit):(Uuid,Uuid)=sqlx::query_as("INSERT INTO irminsul.workflow_runs
            (version_id,subject,task_id,message_id,input,release_pin,deadline)
            VALUES($1,$2,$3,$4,$5,$8,least(clock_timestamp()+$6::bigint*interval '1 second',to_timestamp($7::bigint)))
            ON CONFLICT DO NOTHING RETURNING run_id,visit_id")
            .bind(a.version).bind(a.subject).bind(a.task).bind(a.message).bind(a.input)
            .bind(i64::from(a.seconds)).bind(a.expires_at).bind(pin.map(Json)).fetch_optional(&mut *self.0.tx).await?.ok_or(Error::Conflict)?;
        one(sqlx::query("INSERT INTO irminsul.workflow_steps(run_id,visit_id,node,iteration) VALUES($1,$2,$3,1)")
            .bind(run).bind(visit).bind(a.entry).execute(&mut *self.0.tx).await?.rows_affected())?;
        self.checkpoint(run, json!({})).await?;
        self.event(
            Some(run),
            Some(visit),
            "workflow_admitted",
            if pin.is_some() { "portal" } else { "private" },
            "ready",
            json!({}),
        )
        .await?;
        Ok(run)
    }

    /// A worker takes the first due row. An authenticated control request or
    /// returning worker waits for the exact run, then compares its fence.
    pub async fn lock(&mut self, id: Option<Uuid>) -> Result<Option<Run>, Error> {
        self.lock_due(id, false).await
    }

    pub async fn lock_due(
        &mut self,
        id: Option<Uuid>,
        published: bool,
    ) -> Result<Option<Run>, Error> {
        let id = if let Some(id) = id {
            // Lock before joining the checkpoint. A lookup that waits for a
            // transition must use a new READ COMMITTED snapshot for the new
            // revision, or it can miss both the old and the new cursor.
            sqlx::query("SELECT run_id FROM irminsul.workflow_runs WHERE run_id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *self.0.tx)
                .await?;
            id
        } else {
            let due=sqlx::query_scalar("SELECT run_id FROM irminsul.workflow_runs
                WHERE (release_id IS NOT NULL)=$1
                AND NOT EXISTS (SELECT FROM irminsul.workflow_runs child
                   WHERE child.parent_run=workflow_runs.run_id AND child.parent_visit=workflow_runs.visit_id
                   AND child.state IN ('ready','running','waiting','retry_wait'))
                AND state IN ('ready','running','retry_wait','waiting') AND (least(due,deadline)<=clock_timestamp()
                  OR (state='waiting' AND EXISTS (SELECT FROM irminsul.workflow_responses d
                      WHERE d.run_id=workflow_runs.run_id AND d.visit_id=workflow_runs.visit_id))
                  OR EXISTS (SELECT FROM irminsul.workflow_skill_evidence b
                     WHERE b.candidate=workflow_runs.version_id AND b.revoked))
                ORDER BY least(due,deadline),run_id LIMIT 1 FOR UPDATE SKIP LOCKED")
                .bind(published).fetch_optional(&mut *self.0.tx).await?;
            let Some(id) = due else { return Ok(None) };
            id
        };
        Ok(sqlx::query_as("SELECT r.*,s.node,s.operation_id,s.iteration,c.cursor,
            coalesce(root.task_id,r.task_id) AS root_task,coalesce(root.version_id,r.version_id) AS root_version,
            child.run_id AS child_run,coalesce(a.gateway='parallel',false) AS parallel,
            EXISTS (SELECT FROM irminsul.workflow_skill_evidence b
                WHERE b.candidate=r.version_id AND b.revoked) AS skill_revoked,
            floor(extract(epoch FROM (r.deadline-clock_timestamp()))*1000)::bigint AS remaining_ms,
            floor(extract(epoch FROM (r.due-clock_timestamp()))*1000)::bigint AS lease_ms,
            (SELECT count(*)::integer FROM irminsul.workflow_attempts a WHERE a.run_id=r.run_id AND a.visit_id=r.visit_id) AS ordinal,
            a.child_task,a.child_version,floor(extract(epoch FROM least(r.due,r.deadline)))::bigint AS lease_end,
            a.reserved_tokens,a.reserved_cost
            FROM irminsul.workflow_runs r JOIN irminsul.workflow_steps s USING(tenant_id,project_id,run_id,visit_id)
            JOIN irminsul.workflow_checkpoints c USING(tenant_id,project_id,run_id,revision,visit_id)
            LEFT JOIN irminsul.workflow_runs root ON root.run_id=r.root_run
            LEFT JOIN irminsul.workflow_runs child ON child.parent_run=r.run_id AND child.parent_visit=r.visit_id
            LEFT JOIN irminsul.workflow_attempts a ON a.run_id=r.run_id AND a.attempt_id=r.fence
            WHERE r.run_id=$1").bind(id).fetch_optional(&mut *self.0.tx).await?)
    }

    pub async fn input(&mut self, run: &Run) -> Result<Value, Error> {
        Ok(
            sqlx::query_scalar("SELECT input FROM irminsul.workflow_runs WHERE run_id=$1")
                .bind(run.run_id)
                .fetch_one(&mut *self.0.tx)
                .await?,
        )
    }

    pub async fn outputs(
        &mut self,
        run: &Run,
        path: &[Uuid],
    ) -> Result<Vec<(Uuid, String, Value)>, Error> {
        let rows=sqlx::query_as("SELECT s.visit_id,s.node,s.output FROM unnest($2::uuid[]) WITH ORDINALITY AS p(id,n)
            JOIN irminsul.workflow_steps s ON s.visit_id=p.id AND s.run_id=$1 WHERE s.output IS NOT NULL ORDER BY p.n")
            .bind(run.run_id).bind(path).fetch_all(&mut *self.0.tx).await?;
        if rows.len() != path.len() {
            return Err(Error::NotFound);
        }
        Ok(rows)
    }
}
