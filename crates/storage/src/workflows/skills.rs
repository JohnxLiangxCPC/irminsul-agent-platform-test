//! Bind under the registry's withdrawal lock and check current evidence
//! again on every visit. A verified package never grants a tool permission.
use super::*;
use crate::skill_drafts::bindings::ReleasedPackage;
use ::skills::Package;
use definition::{CompileError, ResolvedSkill, SkillSelector};

impl Editor {
    pub async fn resolve(
        &mut self,
        selectors: &[&SkillSelector],
        freezing: bool,
    ) -> Result<Vec<ResolvedSkill>, Error> {
        // Sorted names give all consumers a stable lock order. Read a new
        // snapshot after waiting. Freeze needs the exclusive binding lock.
        let lock = if freezing {
            "SELECT pg_advisory_xact_lock(hashtextextended(release_id::text,0))
             FROM irminsul.skill_release_status WHERE name=$1 AND version=$2"
        } else {
            "SELECT pg_advisory_xact_lock_shared(hashtextextended(release_id::text,0))
             FROM irminsul.skill_release_status WHERE name=$1 AND version=$2"
        };
        for s in selectors {
            sqlx::query(lock)
                .bind(&s.name)
                .bind(&s.version)
                .fetch_optional(&mut *self.tx.tx)
                .await?
                .ok_or(CompileError::SkillUnavailable)?;
        }
        self.tx.resolve_selected(selectors).await
    }
}

#[derive(Default)]
pub struct WorkflowSkills {
    releases: Vec<ResolvedSkill>,
    packages: Vec<Package>,
}
impl WorkflowSkills {
    pub fn releases(&self) -> &[ResolvedSkill] {
        &self.releases
    }
    pub fn instructions(&self, selector: &SkillSelector) -> Option<String> {
        let p = self
            .packages
            .iter()
            .find(|p| p.name() == selector.name && p.version() == selector.version)?;
        Some(json!({"name":p.name(),"version":p.version(),"files":p.files()}).to_string())
    }
}

impl Store {
    /// Never hold a release lock across an Agent Gateway round trip. The
    /// worker and the signed handler independently recheck their own fence.
    pub async fn workflow_skills(&mut self, id: Uuid, lock: bool) -> Result<WorkflowSkills, Error> {
        let ids:Vec<Uuid>=sqlx::query_scalar(
            "SELECT id FROM irminsul.workflow_skill_evidence WHERE candidate=$1 ORDER BY name COLLATE \"C\"")
            .bind(id).fetch_all(&mut *self.0.tx).await?;
        if ids.is_empty() {
            return Ok(WorkflowSkills::default());
        }
        if lock {
            for rid in &ids {
                sqlx::query(
                    "SELECT pg_advisory_xact_lock_shared(hashtextextended($1::uuid::text,0))",
                )
                .bind(rid)
                .execute(&mut *self.0.tx)
                .await?;
            }
        }
        let rows:Vec<ReleasedPackage>=sqlx::query_as(
            "SELECT id,name,version,digest,content FROM irminsul.workflow_skill_packages WHERE candidate=$1")
            .bind(id).fetch_all(&mut *self.0.tx).await?;
        if rows.len() != ids.len() {
            return Err(CompileError::SkillUnavailable.into());
        }
        let mut current = WorkflowSkills::default();
        for row in rows {
            let (release, package) = row
                .verified(&self.0.identity.scope)
                .map_err(|_| CompileError::SkillUnavailable)?;
            current.releases.push(release);
            current.packages.push(package);
        }
        Ok(current)
    }

    /// The same transaction records the exact source visit and either
    /// reserves an attempt or terminates the blocked cursor.
    pub async fn skill_event(&mut self, r: &Run, loaded: Option<&str>) -> Result<(), Error> {
        // INSERT RETURNING would require read access to private evidence.
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "WITH pins AS (
                SELECT id,name,revoked,bool_or(revoked) OVER () AS withdrawn
                FROM irminsul.workflow_skill_evidence WHERE candidate=$1
            ) SELECT id FROM pins WHERE CASE WHEN $2::text IS NULL THEN revoked OR NOT withdrawn
                 ELSE name=$2 AND NOT withdrawn END",
        )
        .bind(r.version_id)
        .bind(loaded)
        .fetch_all(&mut *self.0.tx)
        .await?;
        if ids.is_empty() || (loaded.is_some() && ids.len() != 1) {
            return Err(Error::IncompleteWrite);
        }
        for id in ids {
            let event = self.uuid().await?;
            one(sqlx::query("INSERT INTO irminsul.audit_events(tenant_id,project_id,event_id,actor_id,delegated_subject,
                  service,event_type,environment,release_id,task_id,run_id,operation_id,reason_code,outcome,
                  skill_name,skill_version,skill_revision,skill_digest,skill_source,skill_validation,workflow)
                SELECT tenant_id,project_id,$10,irminsul.actor(),$2,'workflow-runtime',
                    CASE WHEN $3::text IS NULL THEN 'skill_load_denied' ELSE 'skill_loaded' END,
                    'sandbox',id::text,$4,$5::uuid::text,$6::uuid::text,
                    CASE WHEN revoked THEN 'skill_revoked' WHEN $3 IS NULL THEN 'invalid_or_inactive' ELSE 'verified' END,
                    CASE WHEN $3 IS NULL THEN 'denied' ELSE 'completed' END,
                    name,version,revision,digest,source,validation,
                    jsonb_build_object('version',$1::uuid,'visit',$7::uuid,'source',$8::text,'iteration',$9::int)
                FROM irminsul.workflow_skill_evidence WHERE candidate=$1 AND id=$11")
            .bind(r.version_id).bind(&r.subject).bind(loaded).bind(&r.task_id).bind(r.run_id)
            .bind(r.operation_id).bind(r.visit_id).bind(&r.node).bind(r.iteration).bind(event).bind(id)
            .execute(&mut *self.0.tx).await?.rows_affected())?;
            self.0.enqueue(event).await?;
        }
        Ok(())
    }
}
