//! Workflow releases use the same Publisher attempt and response checks as
//! Agent releases. Separate rows preserve both immutable version foreign keys.
use super::*;
pub use publication::workflow::{Change, Target};
use publication::{
    Review,
    workflow::{acknowledged, compare, is_workflow},
};
use serde_json::json;

#[derive(sqlx::FromRow)]
struct Active {
    id: Uuid,
    version_id: Uuid,
    registration_id: String,
    revision: i64,
    manifest: Value,
    review_digest: String,
    receipts: Value,
    smoke_receipt: Value,
}

impl Active {
    fn pin(&self) -> Result<ReleasePin, Error> {
        let digest = self.manifest["definitionDigest"]
            .as_str()
            .ok_or(Error::CorruptVersion)?;
        let pin = ReleasePin {
            job_id: self.id,
            version_id: self.version_id,
            registration_id: self.registration_id.clone(),
            revision: self.revision,
            digest: digest.into(),
        };
        let receipt = json!({"taskId":format!("smoke-{}",self.id),"pin":pin,"completed":true});
        if self.manifest["versionId"] != json!(self.version_id)
            || self.manifest["alias"] != contracts::rollout::WORKFLOW
            || !is_workflow(&self.manifest["action"])
            || self.review_digest
                != definition::content_digest(self.manifest.to_string().as_bytes())
            || !acknowledged(&self.receipts, self.revision, digest)
            || self.smoke_receipt != receipt
        {
            return Err(Error::CorruptVersion);
        }
        Ok(pin)
    }
}

#[derive(sqlx::FromRow)]
struct Route {
    #[sqlx(flatten)]
    row: Active,
    proof: Value,
    connection_id: Uuid,
}

impl ScopedTx {
    pub(crate) async fn workflow_route(
        &mut self,
        viewer: &str,
        wanted: Option<Uuid>,
        target: &Target,
    ) -> Result<ReleasePin, Error> {
        let Route {
            row,
            proof,
            connection_id,
        } = sqlx::query_as("SELECT * FROM irminsul.workflow_route($1,$2)")
            .bind(viewer)
            .bind(wanted)
            .fetch_optional(&mut *self.tx)
            .await?
            .ok_or(Error::Forbidden)?;
        let pin = row.pin()?;
        let parse = |key: &str| {
            serde_json::from_value::<Option<ReleasePin>>(row.manifest[key].clone())
                .map_err(|_| Error::CorruptVersion)
        };
        let review = compare(
            &self.identity.scope,
            row.version_id,
            &proof,
            connection_id,
            target,
            parse("baseline")?.as_ref(),
            parse("rollbackOf")?.as_ref(),
        )
        .ok_or(Error::Forbidden)?;
        if review.manifest() != &row.manifest || review.digest() != row.review_digest {
            return Err(Error::CorruptVersion);
        }
        Ok(pin)
    }

    pub(crate) async fn lock_workflow_route(&mut self) -> Result<(), Error> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('demo/review/target-fixture/workflow-assistant',0))")
            .execute(&mut *self.tx).await?;
        Ok(())
    }
}

fn requested(version: Uuid, manifest: &Value) -> Result<Change, Error> {
    let prior: Option<ReleasePin> = serde_json::from_value(manifest["rollbackOf"].clone())
        .map_err(|_| Error::CorruptVersion)?;
    Ok(Change {
        version,
        rollback: prior.map(|p| p.job_id),
    })
}

impl ScopedTx {
    async fn workflow_access(&mut self) -> Result<Uuid, Error> {
        self.require_role(Role::Publisher).await?;
        if self.identity.scope != contracts::pr::fixture_catalog().scope {
            return Err(Error::Forbidden);
        }
        self.connection_id(ENVIRONMENT)
            .await?
            .ok_or(Error::Forbidden)?;
        let connection = self.connection_id(ENV).await?.ok_or(Error::Forbidden)?;
        // The single synthetic alias is scoped to demo/review. Serialize even
        // the first activation, when there is no active row to lock.
        self.lock_workflow_route().await?;
        Ok(connection)
    }

    async fn active_workflow(&mut self) -> Result<Option<Active>, Error> {
        Ok(sqlx::query_as("SELECT id,version_id,registration_id,revision,manifest,review_digest,receipts,smoke_receipt
            FROM irminsul.workflow_publications WHERE state='active'")
            .fetch_optional(&mut *self.tx).await?)
    }

    async fn workflow_comparison(
        &mut self,
        change: Change,
        target: &Target,
        connection: Uuid,
        baseline: Option<&ReleasePin>,
    ) -> Result<Review, Error> {
        let version = change.version;
        let prior = if let Some(job) = change.rollback {
            let row: Active = sqlx::query_as("SELECT id,version_id,registration_id,revision,manifest,review_digest,receipts,smoke_receipt
              FROM irminsul.workflow_publications WHERE state='draining' AND id=$1 AND version_id=$2")
              .bind(job).bind(version).fetch_optional(&mut *self.tx).await?.ok_or(Error::Conflict)?;
            Some(row.pin()?)
        } else {
            None
        };
        let proof: Option<Value> = sqlx::query_scalar("SELECT irminsul.workflow_tested($1)")
            .bind(version)
            .fetch_one(&mut *self.tx)
            .await?;
        compare(
            &self.identity.scope,
            version,
            &proof.ok_or(Error::NotFound)?,
            connection,
            target,
            baseline,
            prior.as_ref(),
        )
        .ok_or(Error::Conflict)
    }

    async fn against_active(
        &mut self,
        change: Change,
        target: &Target,
        connection: Uuid,
    ) -> Result<Review, Error> {
        // A previous release must use a separately reviewed rollback.
        let prior: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM irminsul.workflow_publications
            WHERE version_id=$1 AND state='draining')",
        )
        .bind(change.version)
        .fetch_one(&mut *self.tx)
        .await?;
        if prior != change.rollback.is_some() {
            return Err(Error::Conflict);
        }
        let baseline = self
            .active_workflow()
            .await?
            .as_ref()
            .map(Active::pin)
            .transpose()?;
        self.workflow_comparison(change, target, connection, baseline.as_ref())
            .await
    }

    async fn workflow_job(&mut self, job: Uuid) -> Result<Job, Error> {
        sqlx::query_as("SELECT 'target-fixture'::text AS environment,state,phase,attempt_id,registration_id,revision,
            id AS deployment_id,coalesce(lease_until>clock_timestamp(),false) AS busy,
            expires_at>extract(epoch FROM clock_timestamp()) AS valid,expires_at,version_id,review_digest,manifest
            FROM irminsul.workflow_publications WHERE id=$1 AND approved_by=irminsul.actor()")
            .bind(job).fetch_optional(&mut *self.tx).await?.ok_or(Error::NotFound)
    }

    async fn check_workflow_job(
        &mut self,
        job: &Job,
        target: &Target,
        connection: Uuid,
    ) -> Result<(), Error> {
        if !job.valid {
            return Err(Error::Forbidden);
        }
        let review = self
            .against_active(
                requested(job.version_id, &job.manifest)?,
                target,
                connection,
            )
            .await?;
        if review.digest() != job.review_digest || review.manifest() != &job.manifest {
            return Err(Error::Conflict);
        }
        if job.phase == "smoke" {
            let receipts: Option<Value> = sqlx::query_scalar(
                "SELECT receipts FROM irminsul.workflow_publications WHERE id=$1",
            )
            .bind(job.deployment_id)
            .fetch_one(&mut *self.tx)
            .await?;
            if !acknowledged(
                &receipts.ok_or(Error::CorruptVersion)?,
                job.revision.ok_or(Error::CorruptVersion)?,
                job.manifest["definitionDigest"]
                    .as_str()
                    .ok_or(Error::CorruptVersion)?,
            ) {
                return Err(Error::CorruptVersion);
            }
        }
        Ok(())
    }

    async fn workflow_decision(
        &mut self,
        event: Uuid,
        version: Uuid,
        kind: &str,
        job: Option<Uuid>,
        outcome: &str,
    ) -> Result<(), Error> {
        let count=sqlx::query("INSERT INTO irminsul.audit_events(tenant_id,project_id,event_id,actor_id,
            service,event_type,environment,release_id,operation_id,reason_code,outcome,workflow)
            VALUES(current_setting('irminsul.tenant'),current_setting('irminsul.project'),$1,irminsul.actor(),
                'publisher',$2,'target-fixture',$3,$1::uuid::text,'workflow_fixture',$4,$5)")
            .bind(event).bind(kind).bind(job.map(|v|v.to_string())).bind(outcome).bind(json!({"version":version}))
            .execute(&mut *self.tx).await?.rows_affected();
        if count != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.enqueue(event).await
    }
}

impl ReleaseStore<'_> {
    pub async fn review_workflow(
        &self,
        change: impl Into<Change>,
        target: &Target,
    ) -> Result<Review, Error> {
        let change = change.into();
        let version = change.version;
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let connection = tx.workflow_access().await?;
        let result = tx.against_active(change, target, connection).await;
        let event = tx.new_event_id().await?;
        tx.workflow_decision(
            event,
            version,
            "workflow_review",
            None,
            if result.is_ok() { "accepted" } else { "denied" },
        )
        .await?;
        tx.commit().await?;
        result
    }

    pub async fn approve_workflow(
        &self,
        change: impl Into<Change>,
        target: &Target,
        digest: &str,
        expires: i64,
        key: Uuid,
    ) -> Result<Uuid, Error> {
        let change = change.into();
        let version = change.version;
        if key.is_nil() || version.is_nil() {
            return Err(Error::InvalidKey);
        }
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let connection = tx.workflow_access().await?;
        let prior:Option<(Uuid,bool)>=sqlx::query_as("SELECT id,version_id=$1 AND review_digest=$2 AND expires_at=$3
            AND (manifest->'rollbackOf'->>'jobId') IS NOT DISTINCT FROM ($5::uuid)::text
            FROM irminsul.workflow_publications WHERE request_key=$4 AND approved_by=irminsul.actor()")
            .bind(version).bind(digest).bind(expires).bind(key).bind(change.rollback).fetch_optional(&mut *tx.tx).await?;
        if let Some((id, same)) = prior {
            return if same { Ok(id) } else { Err(Error::Conflict) };
        }
        let job = tx.new_event_id().await?;
        let result = tx
            .against_active(change, target, connection)
            .await
            .and_then(|review| {
                if review.digest() != digest {
                    Err(Error::Conflict)
                } else {
                    Ok(review)
                }
            });
        let valid: bool =
            sqlx::query_scalar("SELECT $1::bigint>extract(epoch FROM clock_timestamp())")
                .bind(expires)
                .fetch_one(&mut *tx.tx)
                .await?;
        if !valid || result.is_err() {
            tx.workflow_decision(job, version, "workflow_approval", None, "denied")
                .await?;
            tx.commit().await?;
            return Err(result.err().unwrap_or(Error::Forbidden));
        }
        let count=sqlx::query("INSERT INTO irminsul.workflow_publications(id,version_id,request_key,review_digest,manifest,expires_at)
            VALUES($1,$2,$3,$4,$5,$6)").bind(job).bind(version).bind(key).bind(digest)
            .bind(result?.manifest()).bind(expires).execute(&mut *tx.tx).await?.rows_affected();
        if count != 1 {
            return Err(Error::IncompleteWrite);
        }
        tx.workflow_decision(job, version, "workflow_approval", Some(job), "queued")
            .await?;
        tx.commit().await?;
        Ok(job)
    }

    /// Verify local evidence independently of activation. A subsequent
    /// management lookup must agree with this pin before reporting success.
    pub async fn workflow_pin(&self, job: Uuid, target: &Target) -> Result<ReleasePin, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let connection = tx.workflow_access().await?;
        let active = tx
            .active_workflow()
            .await?
            .filter(|a| a.id == job)
            .ok_or(Error::NotFound)?;
        let pin = active.pin()?;
        let baseline: Option<ReleasePin> =
            serde_json::from_value(active.manifest["baseline"].clone())
                .map_err(|_| Error::CorruptVersion)?;
        let review = tx
            .workflow_comparison(
                requested(pin.version_id, &active.manifest)?,
                target,
                connection,
                baseline.as_ref(),
            )
            .await?;
        if review.digest() != active.review_digest || review.manifest() != &active.manifest {
            return Err(Error::Conflict);
        }
        tx.commit().await?;
        Ok(pin)
    }

    pub async fn claim_workflow(&self, job: Uuid, target: &Target) -> Result<Claim, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let connection = tx.workflow_access().await?;
        let current = tx.workflow_job(job).await?;
        match current.state.as_str() {
            "active" | "draining" => return Ok(Claim::Finished(Progress::Completed)),
            "blocked" => return Ok(Claim::Finished(Progress::Blocked)),
            _ if current.busy => return Err(Error::Conflict),
            _ => (),
        }
        let id = tx.new_event_id().await?;
        if let Err(err) = tx.check_workflow_job(&current, target, connection).await {
            tx.workflow_decision(
                id,
                current.version_id,
                "rollout_denied",
                Some(job),
                "denied",
            )
            .await?;
            tx.commit().await?;
            return Err(err);
        }
        let phase = match current.phase.as_str() {
            "register" => Phase::Register,
            "validate" => Phase::Validate,
            "publish" => Phase::Publish,
            "status" => Phase::Status,
            "smoke" => Phase::Smoke,
            _ => return Err(Error::CorruptVersion),
        };
        let a = Attempt {
            id,
            job,
            phase,
            reconcile: matches!(current.state.as_str(), "running" | "unknown"),
            snapshot: current,
        };
        let count=sqlx::query("UPDATE irminsul.workflow_publications SET state='running',attempt_id=$1,
            lease_until=clock_timestamp()+interval '30 seconds' WHERE id=$2 AND expires_at>extract(epoch FROM clock_timestamp())")
            .bind(id).bind(job).execute(&mut *tx.tx).await?.rows_affected();
        if count != 1 {
            return Err(Error::Conflict);
        }
        tx.rollout_event(id, &a, "admitted").await?;
        tx.commit().await?;
        Ok(Claim::Send(Box::new(a)))
    }

    pub async fn record_workflow(
        &self,
        a: Attempt,
        observation: Observation,
        target: &Target,
    ) -> Result<Progress, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let connection = tx.workflow_access().await?;
        let current = tx.workflow_job(a.job).await?;
        if current.state != "running"
            || !current.busy
            || current.attempt_id != Some(a.id)
            || current.phase != a.phase.name()
            || current.manifest != a.snapshot.manifest
            || current.registration_id != a.snapshot.registration_id
            || current.revision != a.snapshot.revision
        {
            return Err(Error::Conflict);
        }
        tx.check_workflow_job(&current, target, connection).await?;
        let result = a.resolve(observation, true);
        let state = match result.progress {
            Progress::Continue | Progress::Pending => "pending",
            Progress::Blocked => "blocked",
            Progress::Unknown => "unknown",
            Progress::Completed => "active",
            Progress::Preview => return Err(Error::CorruptVersion),
        };
        if result.progress == Progress::Completed && !current.manifest["baseline"].is_null() {
            let prior: ReleasePin = serde_json::from_value(current.manifest["baseline"].clone())
                .map_err(|_| Error::CorruptVersion)?;
            if result.revision.is_none_or(|r| r <= prior.revision)
                || result.registration.as_ref() == Some(&prior.registration_id)
            {
                return Err(Error::Conflict);
            }
            let drained=sqlx::query("UPDATE irminsul.workflow_publications SET state='draining' WHERE id=$1 AND state='active'")
                .bind(prior.job_id).execute(&mut *tx.tx).await?.rows_affected();
            if drained != 1 {
                return Err(Error::Conflict);
            }
        }
        let count=sqlx::query("UPDATE irminsul.workflow_publications SET state=$1,phase=$2,registration_id=$3,
            revision=$4,receipts=coalesce($5,receipts),smoke_receipt=$6,attempt_id=NULL,lease_until=NULL
            WHERE id=$7 AND attempt_id=$8 AND lease_until>clock_timestamp() AND expires_at>extract(epoch FROM clock_timestamp())")
            .bind(state).bind(result.phase.name()).bind(result.registration).bind(result.revision)
            .bind(result.receipts).bind(result.smoke_receipt).bind(a.job).bind(a.id)
            .execute(&mut *tx.tx).await?.rows_affected();
        if count != 1 {
            return Err(Error::Conflict);
        }
        let event = tx.new_event_id().await?;
        tx.rollout_event(event, &a, state).await?;
        tx.commit().await?;
        Ok(result.progress)
    }
}
