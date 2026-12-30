//! Atomic task admission and fenced claims. Inputs live only in checkpoints.
mod control;
pub use control::TaskRef;
mod execution;
mod skills;
use crate::{Error, Identity, Role, ScopedTx};
use contracts::rollout::ReleasePin;
use execution::Attempt;
pub use execution::Execution;
use publication::promotion::ENV;
use sha2::{Digest, Sha256};
pub use skills::RunSkills;
use sqlx::{PgPool, types::Uuid};

pub struct Submission {
    pub environment: String,
    pub deployment: String,
    pub agent: String,
    pub version_id: Uuid,
    pub platform_task_id: String,
    pub subject: String,
    pub operation_id: String,
    pub input: String,
    pub expires_at: i64,
}

#[derive(sqlx::FromRow, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub runtime_task_id: Uuid,
    pub run_id: Uuid,
}

#[derive(Clone, Copy)]
pub enum FixtureEnvironment {
    Sandbox,
    Target,
}

impl FixtureEnvironment {
    fn name(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Target => ENV,
        }
    }
}

pub struct Queue<'a> {
    pub pool: &'a PgPool,
    pub service: &'a Identity,
}

#[derive(sqlx::FromRow)]
pub struct Lease {
    pub run_id: Uuid,
    pub runtime_task_id: Uuid,
    pub platform_task_id: String,
    pub subject: String,
    pub version_id: Uuid,
    pub environment: String,
    pub deployment: String,
    pub input: String,
    pub state_version: i64,
    pub lease_epoch: i64,
    pub lease_owner: Uuid,
    pub remaining_ms: i64,
    pub queued_ms: i64,
}

impl Queue<'_> {
    async fn begin(&self) -> Result<ScopedTx, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.service).await?;
        tx.require_role(Role::Runtime).await?;
        Ok(tx)
    }

    /// The gateway harness receives only the verified routing projection.
    pub async fn active_fixture(&self) -> Result<Option<ReleasePin>, Error> {
        let mut tx = self.begin().await?;
        let scope = &self.service.scope;
        let row: Option<(Uuid, Uuid, String, i64, String)> = sqlx::query_as(
            "SELECT job_id,version_id,registration_id,revision,definition_digest
               FROM irminsul.fixture_routes WHERE tenant_id=$1 AND project_id=$2 AND active
                 AND irminsul.agent_skills_current(version_id,definition_digest)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .fetch_optional(&mut *tx.tx)
        .await?;
        tx.commit().await?;
        Ok(row.map(
            |(job_id, version_id, registration_id, revision, digest)| ReleasePin {
                job_id,
                version_id,
                registration_id,
                revision,
                digest,
            },
        ))
    }

    pub async fn admit(&self, request: &Submission) -> Result<Mapping, Error> {
        self.admit_pinned(request, None).await
    }

    pub async fn admit_pinned(
        &self,
        request: &Submission,
        pin: Option<&ReleasePin>,
    ) -> Result<Mapping, Error> {
        let mut tx = self.begin().await?;
        let scope = &self.service.scope;
        let mut allow_new = true;
        if let Some(pin) = pin {
            if request.environment != ENV
                || request.deployment != pin.job_id.to_string()
                || request.version_id != pin.version_id
                || request.agent != contracts::pr::AGENT
            {
                return Err(Error::Forbidden);
            }
            tx.lock_fixture_route().await?;
            // A stale alias lookup can race a cutover. Draining releases can
            // still answer exact replays, never admit new work.
            allow_new = sqlx::query_scalar(
                "SELECT active FROM irminsul.fixture_routes WHERE
                  tenant_id=$1 AND project_id=$2 AND job_id=$3 AND version_id=$4
                  AND registration_id=$5 AND revision=$6 AND definition_digest=$7",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(pin.job_id)
            .bind(pin.version_id)
            .bind(&pin.registration_id)
            .bind(pin.revision)
            .bind(&pin.digest)
            .fetch_optional(&mut *tx.tx)
            .await?
            .ok_or(Error::Forbidden)?;
        } else if request.environment == ENV {
            return Err(Error::Forbidden);
        }
        // A refreshed signature or RPC correlation ID does not create new work.
        let digest = Sha256::digest(request.input.as_bytes());
        let task: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO irminsul.runtime_tasks
                (tenant_id, project_id, environment, deployment, version_id, platform_task_id,
                 subject_id, operation_id, request_digest)
             SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9 WHERE $11::boolean AND to_timestamp($10::bigint) > clock_timestamp()
             ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&request.environment)
        .bind(&request.deployment)
        .bind(request.version_id)
        .bind(&request.platform_task_id)
        .bind(&request.subject)
        .bind(&request.operation_id)
        .bind(digest.as_slice())
        .bind(request.expires_at)
        .bind(allow_new)
        .fetch_optional(&mut *tx.tx)
        .await?;
        let Some(task) = task else {
            // A competing INSERT can commit while we wait. Read in a fresh statement.
            let existing = sqlx::query_as(
                "SELECT r.runtime_task_id, r.id AS run_id FROM irminsul.runtime_tasks t
                 JOIN irminsul.runs r ON (r.tenant_id,r.project_id,r.runtime_task_id) =
                                            (t.tenant_id,t.project_id,t.id)
                 JOIN irminsul.versions v ON (v.tenant_id,v.project_id,v.id) =
                                               (t.tenant_id,t.project_id,t.version_id)
                 WHERE t.tenant_id=$1 AND t.project_id=$2 AND t.environment=$3 AND t.deployment=$4
                   AND t.version_id=$5 AND t.platform_task_id=$6 AND t.subject_id=$7
                   AND t.operation_id=$8 AND t.request_digest=$9 AND to_timestamp($10::bigint) > clock_timestamp()
                   AND v.content -> 'agent' -> 'metadata' ->> 'name' = $11",
            )
            .bind(&scope.tenant).bind(&scope.project).bind(&request.environment)
            .bind(&request.deployment).bind(request.version_id).bind(&request.platform_task_id)
            .bind(&request.subject).bind(&request.operation_id).bind(digest.as_slice())
            .bind(request.expires_at).bind(&request.agent)
            .fetch_optional(&mut *tx.tx).await?.ok_or(Error::Conflict)?;
            tx.commit().await?;
            return Ok(existing);
        };

        // The new scoped task pin makes this one frozen definition visible via RLS.
        let (content, expected, limit, private): (String, String, i32, bool) = sqlx::query_as(
            "SELECT content::text, digest,
                    (content #>> '{agent,spec,limits,maxWallSeconds}')::integer, content->'skillPins' IS NOT NULL
             FROM irminsul.versions WHERE tenant_id=$1 AND project_id=$2 AND id=$3
               AND content #>> '{agent,metadata,name}' = $4
               AND ($5::text IS NULL OR (digest=$5 AND content #>> '{agent,spec,memory,mode}'='task'))",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(request.version_id)
        .bind(&request.agent)
        .bind(pin.map(|p|p.digest.as_str()))
        .fetch_optional(&mut *tx.tx)
        .await?
        .ok_or(Error::Forbidden)?;
        if limit <= 0 || definition::content_digest(content.as_bytes()) != expected {
            return Err(Error::CorruptVersion);
        }
        // Hold the shared release locks until the run is visible to the
        // withdrawal trigger. An exact existing receipt above stays usable.
        if private {
            tx.require_active_skills(request.version_id, &expected)
                .await?;
        }
        let run_id: Uuid = sqlx::query_scalar(
            "INSERT INTO irminsul.runs (tenant_id,project_id,runtime_task_id,deadline)
             SELECT $1,$2,$3,least(to_timestamp($4::bigint), clock_timestamp() + make_interval(secs => $5::int))
             WHERE to_timestamp($4::bigint) > clock_timestamp() RETURNING id",
        ).bind(&scope.tenant).bind(&scope.project).bind(task).bind(request.expires_at).bind(limit)
        .fetch_optional(&mut *tx.tx).await?.ok_or(Error::Forbidden)?;
        let checkpoint = sqlx::query(
            "INSERT INTO irminsul.checkpoints (tenant_id,project_id,run_id,ordinal,payload)
             VALUES ($1,$2,$3,0,$4)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(run_id)
        .bind(&request.input)
        .execute(&mut *tx.tx)
        .await?;
        if checkpoint.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        tx.runtime_event(run_id, "task_admitted", "authorized", None)
            .await?;
        tx.commit().await?;
        Ok(Mapping {
            runtime_task_id: task,
            run_id,
        })
    }

    /// Never reclaim an attempt whose effect may already have been dispatched.
    pub async fn claim(&self, worker: Uuid) -> Result<Option<Lease>, Error> {
        self.claim_in(worker, FixtureEnvironment::Sandbox).await
    }

    pub async fn claim_in(
        &self,
        worker: Uuid,
        environment: FixtureEnvironment,
    ) -> Result<Option<Lease>, Error> {
        let mut tx = self.begin().await?;
        let scope = &self.service.scope;
        let lease: Option<Lease> = sqlx::query_as(
            "WITH due AS (
                SELECT r.id FROM irminsul.runs r
                WHERE r.tenant_id=$1 AND r.project_id=$2 AND NOT r.cancel_requested AND r.deadline > clock_timestamp()
                  AND (r.state='queued' OR (r.state='running' AND r.lease_until <= clock_timestamp()))
                  AND NOT EXISTS (SELECT 1 FROM irminsul.steps s
                      WHERE (s.tenant_id,s.project_id,s.run_id)=(r.tenant_id,r.project_id,r.id))
                  AND EXISTS (SELECT FROM irminsul.runtime_tasks task JOIN irminsul.versions v
                      ON (v.tenant_id,v.project_id,v.id)=(task.tenant_id,task.project_id,task.version_id)
                      WHERE (task.tenant_id,task.project_id,task.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
                      AND task.environment=$4 AND (v.content #>> '{agent,spec,memory,mode}'='task'
                        OR EXISTS (SELECT FROM irminsul.memory_bindings b
                          WHERE (b.tenant_id,b.project_id,b.run_id)=(r.tenant_id,r.project_id,r.id))
                        OR EXISTS (SELECT FROM irminsul.preview_tasks pt
                          WHERE (pt.tenant_id,pt.project_id,pt.actor_id,pt.platform_task_id)=
                                (task.tenant_id,task.project_id,task.subject_id,task.platform_task_id)
                            AND pt.session_id IS NULL)))
                ORDER BY r.queued_at, r.id LIMIT 1 FOR UPDATE OF r SKIP LOCKED
             )
             UPDATE irminsul.runs r SET state='running', state_version=r.state_version+1,
                lease_owner=$3, lease_epoch=r.lease_epoch+1,
                lease_until=least(r.deadline,clock_timestamp()+interval '15 seconds')
             FROM due, irminsul.runtime_tasks t, irminsul.checkpoints c
             WHERE r.tenant_id=$1 AND r.project_id=$2 AND r.id=due.id
               AND (t.tenant_id,t.project_id,t.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
               AND (c.tenant_id,c.project_id,c.run_id)=(r.tenant_id,r.project_id,r.id) AND c.ordinal=0
             RETURNING r.id AS run_id,r.runtime_task_id,t.platform_task_id,t.subject_id AS subject,
                t.version_id,t.environment,t.deployment,c.payload AS input,
                r.state_version,r.lease_epoch,r.lease_owner,
                floor(extract(epoch FROM r.deadline-clock_timestamp())*1000)::bigint AS remaining_ms,
                ceil(extract(epoch FROM clock_timestamp()-r.queued_at)*1000)::bigint AS queued_ms",
        ).bind(&scope.tenant).bind(&scope.project).bind(worker).bind(environment.name())
        .fetch_optional(&mut *tx.tx).await?;
        if let Some(lease) = &lease {
            tx.runtime_event(lease.run_id, "run_claimed", "authorized", None)
                .await?;
        }
        tx.commit().await?;
        Ok(lease)
    }

    /// A stale worker cannot revive a lease, even if its worker ID was reused.
    pub async fn renew(&self, lease: &mut Lease) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        let (version, _) = tx.fence(lease).await?;
        tx.commit().await?;
        lease.state_version = version;
        Ok(())
    }
}

impl ScopedTx {
    async fn fence(&mut self, lease: &Lease) -> Result<(i64, bool), Error> {
        let scope = &self.identity.scope;
        let updated = sqlx::query_as(
            "UPDATE irminsul.runs SET state_version=state_version+1,
                lease_until=least(deadline,clock_timestamp()+interval '15 seconds')
             WHERE tenant_id=$1 AND project_id=$2 AND id=$3 AND state='running'
               AND lease_owner=$4 AND lease_epoch=$5 AND state_version=$6
               AND lease_until > clock_timestamp() RETURNING state_version, cancel_requested",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(lease.run_id)
        .bind(lease.lease_owner)
        .bind(lease.lease_epoch)
        .bind(lease.state_version)
        .fetch_optional(&mut *self.tx)
        .await?;
        if let Some(row) = updated {
            return Ok(row);
        }
        let cancelled: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM irminsul.runs WHERE tenant_id=$1 AND project_id=$2
             AND id=$3 AND lease_epoch=$4 AND state='cancelled')",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(lease.run_id)
        .bind(lease.lease_epoch)
        .fetch_one(&mut *self.tx)
        .await?;
        Err(if cancelled {
            Error::Cancelled
        } else {
            Error::StaleRevision
        })
    }

    async fn runtime_event(
        &mut self,
        run_id: Uuid,
        kind: &str,
        reason: &str,
        attempt: Option<&Attempt>,
    ) -> Result<(), Error> {
        let event_id = self.new_event_id().await?;
        let scope = &self.identity.scope;
        let result = sqlx::query(
            "INSERT INTO irminsul.audit_events
                (tenant_id,project_id,event_id,actor_id,delegated_subject,service,event_type,
                 version_id,environment,release_id,task_id,run_id,operation_id,reason_code,outcome,step,attempt)
             SELECT $1,$2,$3,$4,t.subject_id,'agent-runtime',$5,t.version_id,t.environment,
                    t.deployment,t.platform_task_id,r.id::text,coalesce($7::uuid::text,t.operation_id),$8,
                    coalesce($9,r.state),$10,CASE WHEN $10::int IS NOT NULL THEN 1 END
             FROM irminsul.runs r JOIN irminsul.runtime_tasks t
               ON (r.tenant_id,r.project_id,r.runtime_task_id)=(t.tenant_id,t.project_id,t.id)
             WHERE r.tenant_id=$1 AND r.project_id=$2 AND r.id=$6",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(event_id)
        .bind(&self.identity.actor)
        .bind(kind)
        .bind(run_id)
        .bind(attempt.map(|a| a.operation_id))
        .bind(reason)
        .bind(attempt.map(|a| a.state.as_str()))
        .bind(attempt.map(|a| a.ordinal))
        .execute(&mut *self.tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.enqueue(event_id).await
    }
}
