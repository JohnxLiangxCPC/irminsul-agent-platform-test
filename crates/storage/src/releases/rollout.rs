//! One committed, fenced intent per management or smoke request. No network I/O
//! occurs inside a database transaction.
pub mod workflow;
use super::{Receipt, ReleaseStore, Request};
use crate::{Error, Role, ScopedTx};
use contracts::rollout::{Registration, ReleasePin, SmokeReceipt};
use publication::promotion::{ENV, FixtureTarget};
use publication::{
    ENVIRONMENT,
    rollout::{Decision, Phase, assess_for},
};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    Continue,
    Pending,
    Unknown,
    Blocked,
    Preview,
    Completed,
}

pub enum Claim {
    Finished(Progress),
    Send(Box<Attempt>),
}

pub enum Observation {
    Response(Registration),
    Smoke(SmokeReceipt),
    Unavailable,
    Rejected,
}

#[derive(sqlx::FromRow)]
struct Job {
    environment: String,
    state: String,
    phase: String,
    attempt_id: Option<Uuid>,
    busy: bool,
    valid: bool,
    expires_at: i64,
    registration_id: Option<String>,
    revision: Option<i64>,
    deployment_id: Uuid,
    version_id: Uuid,
    review_digest: String,
    manifest: Value,
}

pub struct Attempt {
    id: Uuid,
    job: Uuid,
    phase: Phase,
    reconcile: bool,
    snapshot: Job,
}

impl Attempt {
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn reconcile(&self) -> bool {
        self.reconcile
    }
    pub fn expires_at(&self) -> i64 {
        self.snapshot.expires_at
    }
    pub fn registration_id(&self) -> Option<&str> {
        self.snapshot.registration_id.as_deref()
    }
    pub fn manifest(&self) -> &Value {
        &self.snapshot.manifest
    }

    pub fn candidate(&self) -> (&Value, &Value) {
        let m = self.manifest();
        if self.snapshot.environment == ENV {
            (&m["alias"], &m["definitionDigest"])
        } else {
            (&m["registration"]["name"], &m["registration"]["digest"])
        }
    }

    pub fn pin(&self) -> Option<ReleasePin> {
        Some(ReleasePin {
            job_id: self.job,
            version_id: self.snapshot.version_id,
            registration_id: self.snapshot.registration_id.clone()?,
            revision: self.snapshot.revision?,
            digest: self.manifest()["definitionDigest"].as_str()?.to_owned(),
        })
    }

    pub fn version(&self) -> Uuid {
        self.snapshot.version_id
    }

    fn matches(&self, r: &Registration) -> bool {
        let (name, digest) = self.candidate();
        r.operation == self.job.to_string()
            && r.name == *name
            && r.digest == *digest
            && self.registration_id().is_none_or(|id| id == r.id)
            && self
                .snapshot
                .revision
                .is_none_or(|revision| revision == r.revision)
    }
}

impl ScopedTx {
    async fn locked_job(&mut self, id: Uuid) -> Result<Job, Error> {
        self.require_role(Role::Publisher).await?;
        let scope = &self.identity.scope;
        // Terminal rows are immutable and excluded by the UPDATE policy.
        // Read them separately so a replay can still return the final state.
        sqlx::query(
            "SELECT id FROM irminsul.release_jobs
                     WHERE tenant_id=$1 AND project_id=$2 AND id=$3 FOR UPDATE",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(id)
        .fetch_optional(&mut *self.tx)
        .await?;
        sqlx::query_as(
            "SELECT d.environment,j.state,j.phase,j.attempt_id,j.registration_id,j.revision,j.deployment_id,
                coalesce(j.lease_until > clock_timestamp(),false) AS busy,
                a.expires_at > clock_timestamp() AND
                (d.environment='target-fixture' OR p.expires_at>extract(epoch FROM clock_timestamp())) AS valid,
                coalesce(p.expires_at,extract(epoch FROM a.expires_at)::bigint) AS expires_at,
                d.version_id,d.review_digest,d.manifest
             FROM irminsul.release_jobs j
             LEFT JOIN irminsul.previews p ON (p.tenant_id,p.project_id,p.job_id)=(j.tenant_id,j.project_id,j.id)
             JOIN irminsul.deployments d ON (d.tenant_id,d.project_id,d.id)=(j.tenant_id,j.project_id,j.deployment_id)
             JOIN irminsul.approvals a ON (a.tenant_id,a.project_id,a.id)=(j.tenant_id,j.project_id,j.approval_id)
             WHERE j.tenant_id=$1 AND j.project_id=$2 AND j.id=$3 AND a.approved_by=$4
               AND ((j.action='register_private' AND d.environment='sandbox' AND p.id IS NOT NULL)
                 OR (j.action IN ('promote_fixture','rollback_fixture') AND d.environment='target-fixture'
                     AND d.manifest->>'action'=j.action))"
        ).bind(&scope.tenant).bind(&scope.project).bind(id).bind(&self.identity.actor)
            .fetch_optional(&mut *self.tx).await?.ok_or(Error::NotFound)
    }

    async fn check_review(
        &mut self,
        job: &Job,
        store: &ReleaseStore<'_>,
        target: Option<&FixtureTarget>,
        event: Uuid,
    ) -> Result<(), Error> {
        if !job.valid {
            return Err(Error::Forbidden);
        }
        let review = if let Some(target) = target {
            self.recheck_target(store.runtime, target, job.version_id, event)
                .await?
        } else {
            let (Receipt::Review(review), _) = self
                .prepare(store.runtime, job.version_id, Request::Review, event)
                .await?
            else {
                return Err(Error::CorruptVersion);
            };
            review
        };
        if job.review_digest != review.digest() || job.manifest != *review.manifest() {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    async fn rollout_event(
        &mut self,
        event: Uuid,
        attempt: &Attempt,
        outcome: &str,
    ) -> Result<(), Error> {
        let scope = &self.identity.scope;
        let kind = if outcome != "admitted" {
            "rollout_result"
        } else if attempt.reconcile {
            "rollout_reconcile"
        } else {
            "rollout_intent"
        };
        let workflow = publication::workflow::is_workflow(&attempt.manifest()["action"]);
        let result = sqlx::query(
            "INSERT INTO irminsul.audit_events
             (tenant_id,project_id,event_id,actor_id,service,event_type,version_id,environment,
              release_id,operation_id,reason_code,outcome,workflow)
             VALUES ($1,$2,$3,$4,'publisher',$5,$6,$7,$8,$9,$10,$11,$12)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(event)
        .bind(&self.identity.actor)
        .bind(kind)
        .bind((!workflow).then_some(attempt.snapshot.version_id))
        .bind(&attempt.snapshot.environment)
        .bind(attempt.job.to_string())
        .bind(attempt.id.to_string())
        .bind(attempt.phase.name())
        .bind(outcome)
        .bind(workflow.then(|| serde_json::json!({"version":attempt.version()})))
        .execute(&mut *self.tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.enqueue(event).await
    }
}

impl ReleaseStore<'_> {
    pub async fn claim_rollout(&self, job: Uuid) -> Result<Claim, Error> {
        self.claim_for(job, None).await
    }

    pub async fn claim_for(
        &self,
        job: Uuid,
        target: Option<&FixtureTarget>,
    ) -> Result<Claim, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let current = tx.locked_job(job).await?;
        if current.environment != if target.is_some() { ENV } else { ENVIRONMENT } {
            return Err(Error::NotFound);
        }
        if current.busy {
            return Err(Error::Conflict);
        }
        let id = tx.new_event_id().await?;
        if current.state == "blocked" {
            return Ok(Claim::Finished(Progress::Blocked));
        }
        if target.is_some() && current.state == "completed" {
            return Ok(Claim::Finished(Progress::Completed));
        }
        if let Err(e) = tx.check_review(&current, self, target, id).await {
            if matches!(
                e,
                Error::Forbidden | Error::Conflict | Error::Definition(_) | Error::CorruptVersion
            ) {
                tx.publication_event(
                    id,
                    "rollout_denied",
                    Some(job),
                    None,
                    "stale_or_denied",
                    &current.environment,
                )
                .await?;
                tx.commit().await?;
            }
            return Err(e);
        }
        if current.state == "completed" {
            return Ok(Claim::Finished(Progress::Preview));
        }
        let phase = match current.phase.as_str() {
            "register" => Phase::Register,
            "validate" => Phase::Validate,
            "publish" => Phase::Publish,
            "status" => Phase::Status,
            "smoke" if target.is_some() => Phase::Smoke,
            _ => return Err(Error::CorruptVersion),
        };
        let attempt = Attempt {
            id,
            job,
            phase,
            reconcile: matches!(current.state.as_str(), "running" | "unknown"),
            snapshot: current,
        };
        let result = sqlx::query(
            "UPDATE irminsul.release_jobs SET state='running',attempt_id=$1,
             lease_until=clock_timestamp()+interval '30 seconds'
             WHERE tenant_id=$2 AND project_id=$3 AND id=$4",
        )
        .bind(id)
        .bind(&self.identity.scope.tenant)
        .bind(&self.identity.scope.project)
        .bind(job)
        .execute(&mut *tx.tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        tx.rollout_event(id, &attempt, "admitted").await?;
        tx.commit().await?;
        Ok(Claim::Send(Box::new(attempt)))
    }

    pub async fn record_rollout(
        &self,
        attempt: Attempt,
        observation: Observation,
    ) -> Result<Progress, Error> {
        self.record_for(attempt, observation, None).await
    }

    pub async fn record_for(
        &self,
        attempt: Attempt,
        observation: Observation,
        target: Option<&FixtureTarget>,
    ) -> Result<Progress, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let current = tx.locked_job(attempt.job).await?;
        if current.environment != if target.is_some() { ENV } else { ENVIRONMENT } {
            return Err(Error::NotFound);
        }
        if !current.busy || current.attempt_id != Some(attempt.id) {
            return Err(Error::Conflict);
        }
        let event = tx.new_event_id().await?;
        tx.check_review(&current, self, target, event).await?;
        let ResultState {
            phase,
            registration,
            revision,
            receipts,
            smoke_receipt,
            progress,
        } = attempt.resolve(observation, target.is_some());
        let (state, deployment) = match progress {
            Progress::Continue | Progress::Pending => ("pending", None),
            Progress::Unknown => ("unknown", None),
            Progress::Blocked => ("blocked", Some("blocked")),
            Progress::Preview => ("completed", Some("preview")),
            Progress::Completed => ("completed", Some("active")),
        };
        let scope = &self.identity.scope;
        let saved=sqlx::query(
            "UPDATE irminsul.release_jobs SET state=$1,phase=$2,registration_id=$3,revision=$4,
             receipts=coalesce($5,receipts),attempt_id=NULL,lease_until=NULL,smoke_receipt=$10
             WHERE tenant_id=$6 AND project_id=$7 AND id=$8 AND attempt_id=$9 AND lease_until>clock_timestamp()"
        ).bind(state).bind(phase.name()).bind(registration).bind(revision).bind(receipts)
            .bind(&scope.tenant).bind(&scope.project).bind(attempt.job).bind(attempt.id).bind(smoke_receipt)
            .execute(&mut *tx.tx).await?;
        if saved.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        if let Some(next) = deployment {
            if next == "active"
                && let Some(previous) = current.manifest["baseline"]["deploymentId"].as_str()
            {
                let drained = sqlx::query(
                    "UPDATE irminsul.deployments SET state='draining' WHERE tenant_id=$1
                 AND project_id=$2 AND id=$3 AND state='active' AND environment='target-fixture'",
                )
                .bind(&scope.tenant)
                .bind(&scope.project)
                .bind(
                    previous
                        .parse::<Uuid>()
                        .map_err(|_| Error::CorruptVersion)?,
                )
                .execute(&mut *tx.tx)
                .await?;
                if drained.rows_affected() != 1 {
                    return Err(Error::Conflict);
                }
            }
            let changed = sqlx::query(
                "UPDATE irminsul.deployments SET state=$1 WHERE tenant_id=$2 AND project_id=$3
                 AND id=$4 AND state='pending'",
            )
            .bind(next)
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(current.deployment_id)
            .execute(&mut *tx.tx)
            .await?;
            if changed.rows_affected() != 1 {
                return Err(Error::Conflict);
            }
            if target.is_none() {
                let projected=sqlx::query(
                "UPDATE irminsul.previews p SET state=$1,registration_id=j.registration_id,revision=j.revision
                 FROM irminsul.release_jobs j WHERE (p.tenant_id,p.project_id,p.job_id)=(j.tenant_id,j.project_id,j.id)
                 AND p.tenant_id=$2 AND p.project_id=$3 AND p.job_id=$4 AND p.state='pending'",
            ).bind(next).bind(&scope.tenant).bind(&scope.project).bind(attempt.job)
                .execute(&mut *tx.tx).await?;
                if projected.rows_affected() != 1 {
                    return Err(Error::Conflict);
                }
            }
        }
        if progress == Progress::Completed
            && current.manifest["action"] == publication::promotion::ROLLBACK
        {
            let events:Vec<Uuid>=sqlx::query_scalar(
                "WITH evidence
                    (tenant_id,project_id,event_id,actor_id,service,event_type,version_id,environment,
                     release_id,operation_id,reason_code,outcome,skill_name,skill_version,skill_revision,
                     skill_digest,skill_source,skill_validation) AS MATERIALIZED (
                 SELECT $1,$2,gen_random_uuid(),$3,'publisher','skill_rollback',$4,$5,
                    id::text,$6,'approved_consumer','completed',name,version,revision,digest,source,validation
                 FROM irminsul.agent_skill_evidence
                 WHERE (tenant_id,project_id,agent_version_id)=($1,$2,$4) ), logged AS (
                 INSERT INTO irminsul.audit_events
                    (tenant_id,project_id,event_id,actor_id,service,event_type,version_id,environment,
                     release_id,operation_id,reason_code,outcome,skill_name,skill_version,skill_revision,
                     skill_digest,skill_source,skill_validation)
                 SELECT * FROM evidence)
                 SELECT event_id FROM evidence")
                .bind(&scope.tenant).bind(&scope.project).bind(&self.identity.actor)
                .bind(current.version_id).bind(ENV).bind(attempt.job.to_string())
                .fetch_all(&mut *tx.tx).await?;
            for event in events {
                tx.enqueue(event).await?;
            }
        }
        tx.rollout_event(event, &attempt, state).await?;
        tx.commit().await?;
        Ok(progress)
    }
}

impl ReleaseStore<'_> {
    /// A read hint only. The existing claim transaction performs the
    /// authorization, lease, reconciliation and intent checks on dispatch.
    pub async fn next_private(&self) -> Result<Option<Uuid>, Error> {
        let mut scoped = ScopedTx::begin(self.pool, self.identity).await?;
        scoped.require_role(Role::Publisher).await?;
        let job = sqlx::query_scalar("SELECT j.id FROM irminsul.release_jobs j
            JOIN irminsul.deployments d ON (j.tenant_id,j.project_id,j.deployment_id)=(d.tenant_id,d.project_id,d.id)
            WHERE j.tenant_id=$1 AND j.project_id=$2 AND d.environment=$3
            AND irminsul.agent_skills_current(d.version_id,d.definition_digest)
            AND (j.state IN ('queued','pending','unknown') OR (j.state='running' AND j.lease_until<=now()))
            ORDER BY j.queued_at,j.id LIMIT 1")
            .bind(&self.identity.scope.tenant).bind(&self.identity.scope.project).bind(ENVIRONMENT)
            .fetch_optional(&mut *scoped.tx).await?;
        scoped.commit().await?;
        Ok(job)
    }
}

struct ResultState {
    phase: Phase,
    registration: Option<String>,
    revision: Option<i64>,
    receipts: Option<Value>,
    smoke_receipt: Option<Value>,
    progress: Progress,
}
impl Attempt {
    fn resolve(&self, observation: Observation, public: bool) -> ResultState {
        let mut phase = self.phase;
        let mut registration = self.snapshot.registration_id.clone();
        let mut revision = self.snapshot.revision;
        let mut receipts = None;
        let mut smoke_receipt = None;
        let progress = match observation {
            Observation::Unavailable if phase == Phase::Status => Progress::Pending,
            Observation::Unavailable => Progress::Unknown,
            Observation::Smoke(r)
                if phase == Phase::Smoke
                    && r.completed
                    && r.task_id == format!("smoke-{}", self.job)
                    && self.pin().as_ref() == Some(&r.pin) =>
            {
                smoke_receipt = Some(serde_json::json!(r));
                Progress::Completed
            }
            Observation::Response(r) if self.matches(&r) => {
                let decision = assess_for(phase, &r, if public { "public" } else { "private" });
                // Store only receipts for the configured nodes and pinned revision.
                if phase == Phase::Status
                    && r.nodes.len() <= contracts::rollout::NODES.len()
                    && r.nodes.iter().all(|n| {
                        contracts::rollout::NODES.contains(&n.node.as_str())
                            && n.revision == r.revision
                            && n.digest == r.digest
                    })
                {
                    receipts = Some(serde_json::json!(r.nodes));
                }
                match decision {
                    Decision::Advance(next) => {
                        phase = next;
                        registration = Some(r.id);
                        revision = Some(r.revision);
                        Progress::Continue
                    }
                    Decision::Preview if public => {
                        phase = Phase::Smoke;
                        Progress::Continue
                    }
                    Decision::Preview => Progress::Preview,
                    Decision::Pending => Progress::Pending,
                    Decision::Blocked => Progress::Blocked,
                }
            }
            _ => Progress::Blocked,
        };

        ResultState {
            phase,
            registration,
            revision,
            receipts,
            smoke_receipt,
            progress,
        }
    }
}
