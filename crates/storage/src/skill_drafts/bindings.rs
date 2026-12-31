//! Only a scoped active release may satisfy a private Agent selector.
//! The immutable package supplies every tool requirement.
use crate::{Error, ScopedTx, drafts::DraftStore};
use definition::{CompileError, ResolvedSkill, SkillPin, Spec, Tool};
use uuid::Uuid;

#[derive(sqlx::FromRow)]
pub(crate) struct ReleasedPackage {
    id: Uuid,
    name: String,
    version: String,
    digest: String,
    content: Vec<u8>,
}

impl ReleasedPackage {
    pub(crate) fn verified(
        self,
        scope: &contracts::catalog::ProjectScope,
    ) -> Result<(ResolvedSkill, skills::Package), Error> {
        let package = skills::Package::restore(&self.content, &self.digest)
            .map_err(|_| Error::CorruptVersion)?;
        if package.name() != self.name || package.version() != self.version {
            return Err(Error::CorruptVersion);
        }
        let release = ResolvedSkill {
            scope: scope.clone(),
            pin: SkillPin {
                name: self.name,
                version: self.version,
                release_id: self.id,
                digest: self.digest,
            },
            required_tools: package
                .tools()
                .iter()
                .map(|t| Tool {
                    namespace: t.namespace.clone(),
                    name: t.name.clone(),
                    effect: t.effect.clone(),
                })
                .collect(),
        };
        Ok((release, package))
    }
}

impl ScopedTx {
    /// Take shared release locks in the same order used at freeze. The
    /// caller commits this decision before any external operation.
    pub(crate) async fn require_active_skills(
        &mut self,
        version: Uuid,
        digest: &str,
    ) -> Result<(), Error> {
        let ready: bool = sqlx::query_scalar("SELECT irminsul.agent_skills_current($1,$2)")
            .bind(version)
            .bind(digest)
            .fetch_one(&mut *self.tx)
            .await?;
        if !ready {
            return Err(Error::Forbidden);
        }
        Ok(())
    }

    pub(crate) async fn resolve_skills(
        &mut self,
        spec: &Spec,
    ) -> Result<Vec<ResolvedSkill>, Error> {
        self.resolve_selected(&spec.skill_bindings.iter().collect::<Vec<_>>())
            .await
    }

    pub(crate) async fn resolve_selected(
        &mut self,
        selectors: &[&definition::SkillSelector],
    ) -> Result<Vec<ResolvedSkill>, Error> {
        if selectors.is_empty() {
            return Ok(Vec::new());
        }
        let scope = &self.identity.scope;
        let (names, versions): (Vec<_>, Vec<_>) = selectors
            .iter()
            .map(|s| (s.name.as_str(), s.version.as_str()))
            .unzip();
        let rows: Vec<ReleasedPackage> = sqlx::query_as(
            "SELECT r.id,r.name,r.version,r.digest,r.content
             FROM irminsul.skill_release_history r
             JOIN unnest($3::text[],$4::text[]) AS requested(name,version) USING (name,version)
             WHERE tenant_id=$1 AND project_id=$2 AND (irminsul.has_role('author') OR irminsul.has_role('publisher'))",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&names)
        .bind(&versions)
        .fetch_all(&mut *self.tx)
        .await?;
        if rows.len() != selectors.len() {
            return Err(CompileError::SkillUnavailable.into());
        }
        rows.into_iter()
            .map(|row| row.verified(scope).map(|(release, _)| release))
            .collect()
    }

    pub(crate) async fn check_draft_skills(&mut self, spec: &Spec) -> Result<(), Error> {
        let resolved = self.resolve_skills(spec).await?;
        spec.check_skills(&self.identity.scope, &resolved)?;
        Ok(())
    }
}

impl DraftStore<'_> {
    // Revert the pending idempotency key and draft writes before recording a
    // refusal. An unverified selector never supplies audit metadata.
    pub(crate) async fn deny_binding<T>(&self, tx: ScopedTx, failure: Error) -> Result<T, Error> {
        let code = match failure {
            Error::Definition(CompileError::SkillUnavailable) => "release_unavailable",
            Error::Definition(CompileError::ToolUnavailable) => "required_tool_denied",
            Error::Definition(_) | Error::Forbidden => "binding_policy_denied",
            Error::CorruptVersion => "invalid_snapshot",
            _ => return Err(failure),
        };
        tx.rollback().await?;
        let mut audit = ScopedTx::begin(self.pool, self.identity).await?;
        audit
            .governance_event("skill_binding_denied", code, "denied")
            .await?;
        audit.commit().await?;
        Err(failure)
    }
}
