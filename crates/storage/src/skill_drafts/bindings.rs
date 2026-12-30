//! Only a scoped active release may satisfy a private Agent selector.
//! The immutable package supplies every tool requirement.
use crate::{Error, ScopedTx, drafts::DraftStore};
use definition::{CompileError, ResolvedSkill, SkillPin, Spec, Tool};
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct ReleasedPackage {
    id: Uuid,
    name: String,
    version: String,
    digest: String,
    content: Vec<u8>,
}

impl ScopedTx {
    pub(crate) async fn resolve_skills(
        &mut self,
        spec: &Spec,
    ) -> Result<Vec<ResolvedSkill>, Error> {
        if spec.skill_bindings.is_empty() {
            return Ok(Vec::new());
        }
        let scope = &self.identity.scope;
        let (names, versions): (Vec<_>, Vec<_>) = spec
            .skill_bindings
            .iter()
            .map(|s| (s.name.as_str(), s.version.as_str()))
            .unzip();
        let rows: Vec<ReleasedPackage> = sqlx::query_as(
            "SELECT r.id,r.name,r.version,r.digest,r.content
             FROM irminsul.skill_release_history r
             JOIN unnest($3::text[],$4::text[]) AS requested(name,version) USING (name,version)
             WHERE tenant_id=$1 AND project_id=$2 AND irminsul.has_role('author')",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&names)
        .bind(&versions)
        .fetch_all(&mut *self.tx)
        .await?;
        if rows.len() != spec.skill_bindings.len() {
            return Err(CompileError::SkillUnavailable.into());
        }
        rows.into_iter()
            .map(|row| {
                let package = skills::Package::restore(&row.content, &row.digest)
                    .map_err(|_| Error::CorruptVersion)?;
                if package.name() != row.name || package.version() != row.version {
                    return Err(Error::CorruptVersion);
                }
                Ok(ResolvedSkill {
                    scope: scope.clone(),
                    pin: SkillPin {
                        name: row.name,
                        version: row.version,
                        release_id: row.id,
                        digest: row.digest,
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
                })
            })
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
