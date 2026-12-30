//! A run-local cache never grants permission. Every use revalidates the
//! immutable bytes, project, subject, environment, lease and live registry.
use super::{Error, Lease, Queue, ScopedTx};
use crate::skill_drafts::bindings::ReleasedPackage;
use definition::{ResolvedSkill, Snapshot, content_digest};
use skills::Package;
use uuid::Uuid;

pub struct RunSkills {
    run: Uuid,
    owner: Uuid,
    epoch: i64,
    version: Uuid,
    digest: String,
    releases: Vec<ResolvedSkill>,
    packages: Vec<Package>,
}

impl RunSkills {
    pub fn releases(&self) -> &[ResolvedSkill] {
        &self.releases
    }

    /// Include only reviewed files. Never supply provenance, review notes,
    /// registry IDs or an executable tool definition in the instructions.
    pub async fn instructions(
        &self,
        queue: &Queue<'_>,
        snapshot: &Snapshot,
    ) -> Result<String, Error> {
        if snapshot.digest() != self.digest
            || !queue
                .active_with_skills(self.run, self.owner, self.epoch, Some(self))
                .await?
        {
            return Err(Error::Forbidden);
        }
        let mut text = snapshot.definition().agent.spec.instructions.clone();
        for p in &self.packages {
            text.push_str(
                "\n\nPrivate Skill guidance (subject to the Agent's tool restrictions):\n",
            );
            text.push_str(
                &serde_json::json!({
                    "name": p.name(), "version": p.version(), "files": p.files()
                })
                .to_string(),
            );
        }
        Ok(text)
    }

    pub(super) async fn current(
        &self,
        tx: &mut ScopedTx,
        run: Uuid,
        owner: Uuid,
        epoch: i64,
    ) -> Result<bool, Error> {
        if (run, owner, epoch) != (self.run, self.owner, self.epoch)
            || self.releases.iter().zip(&self.packages).any(|(r, p)| {
                r.scope != tx.identity.scope || content_digest(p.canonical()) != r.pin.digest
            })
        {
            return Ok(false);
        }
        Ok(
            sqlx::query_scalar("SELECT irminsul.skill_run_current($1,$2,$3,$4,$5)")
                .bind(run)
                .bind(owner)
                .bind(epoch)
                .bind(self.version)
                .bind(&self.digest)
                .fetch_one(&mut *tx.tx)
                .await?,
        )
    }
}

impl Queue<'_> {
    pub async fn load_skills(
        &self,
        lease: &Lease,
        snapshot: &Snapshot,
    ) -> Result<Option<RunSkills>, Error> {
        let def = snapshot.definition();
        if def.skill_pins.is_empty() {
            return Ok(None);
        }
        let mut tx = self.begin().await?;
        let rows: Vec<ReleasedPackage> =
            sqlx::query_as("SELECT * FROM irminsul.runtime_skill_packages($1,$2,$3,$4,$5)")
                .bind(lease.run_id)
                .bind(lease.lease_owner)
                .bind(lease.lease_epoch)
                .bind(lease.version_id)
                .bind(snapshot.digest())
                .fetch_all(&mut *tx.tx)
                .await?;
        let checked = (|| {
            let (releases, packages): (Vec<_>, Vec<_>) = rows
                .into_iter()
                .map(|row| row.verified(&self.service.scope))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .unzip();
            if def
                .agent
                .spec
                .check_skills(&self.service.scope, &releases)?
                != def.skill_pins
            {
                return Err(Error::CorruptVersion);
            }
            Ok(RunSkills {
                run: lease.run_id,
                owner: lease.lease_owner,
                epoch: lease.lease_epoch,
                version: lease.version_id,
                digest: snapshot.digest().into(),
                releases,
                packages,
            })
        })();
        let (event, reason) = if checked.is_ok() {
            ("skill_loaded", "verified")
        } else {
            ("skill_load_denied", "invalid_or_inactive")
        };
        tx.skill_run_event(lease.run_id, event, reason).await?;
        tx.commit().await?;
        checked.map(Some).map_err(|_| Error::Forbidden)
    }
}

impl ScopedTx {
    pub(super) async fn skill_run_event(
        &mut self,
        run: Uuid,
        kind: &str,
        reason: &str,
    ) -> Result<(), Error> {
        let scope = &self.identity.scope;
        // Keep the executor journal's sequence independent of package events.
        let events=sqlx::query(
            "WITH evidence
                (tenant_id,project_id,event_id,actor_id,delegated_subject,service,event_type,
                 version_id,environment,release_id,task_id,run_id,operation_id,reason_code,outcome,
                 skill_name,skill_version,skill_revision,skill_digest,skill_source,skill_validation) AS MATERIALIZED (
             SELECT $1,$2,gen_random_uuid(),$3::text,t.subject_id,'skill-loader',$5,
                 t.version_id,t.environment,e.id::text,t.platform_task_id,r.id::text,t.operation_id,$6,
                 CASE WHEN $5='skill_loaded' THEN 'completed' ELSE 'denied' END,
                 e.name,e.version,e.revision,e.digest,e.source,e.validation
             FROM irminsul.runs r JOIN irminsul.runtime_tasks t
               ON (t.tenant_id,t.project_id,t.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
             LEFT JOIN irminsul.agent_skill_evidence e
               ON (e.tenant_id,e.project_id,e.agent_version_id)=(t.tenant_id,t.project_id,t.version_id)
             WHERE (r.tenant_id,r.project_id,r.id)=($1,$2,$4) ), logged AS (
                INSERT INTO irminsul.audit_events
                (tenant_id,project_id,event_id,actor_id,delegated_subject,service,event_type,
                 version_id,environment,release_id,task_id,run_id,operation_id,reason_code,outcome,
                 skill_name,skill_version,skill_revision,skill_digest,skill_source,skill_validation)
                SELECT * FROM evidence)
             INSERT INTO irminsul.outbox (tenant_id,project_id,event_id)
             SELECT tenant_id,project_id,event_id FROM evidence")
            .bind(&scope.tenant).bind(&scope.project).bind(&self.identity.actor).bind(run).bind(kind).bind(reason)
            .execute(&mut *self.tx).await?;
        if events.rows_affected() == 0 {
            return Err(Error::IncompleteWrite);
        }
        Ok(())
    }
}
