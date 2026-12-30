//! Project-scoped PostgreSQL access. Only a trusted server may supply an identity.
//! The migration owner and the pooled application login must be separate.

pub mod audit;
pub mod delivery;
pub mod deployment;
pub mod drafts;
pub mod evaluation;
pub mod memory;
pub mod portal;
pub mod previews;
pub mod releases;
pub mod runtime;
pub mod skill_drafts;
pub mod workflows;

use contracts::catalog::ProjectScope;
use sqlx::{PgPool, Postgres, Transaction, types::Uuid};
use thiserror::Error;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

#[derive(Clone)]
pub struct Identity {
    pub scope: ProjectScope,
    /// Stable internal actor identifier, never a client-supplied role or email.
    pub actor: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Author,
    SkillReviewer,
    SkillMaintainer,
    Publisher,
    Auditor,
    Delivery,
    Runtime,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Author => "author",
            Self::SkillReviewer => "skill_reviewer",
            Self::SkillMaintainer => "skill_maintainer",
            Self::Publisher => "publisher",
            Self::Auditor => "auditor",
            Self::Delivery => "delivery",
            Self::Runtime => "runtime",
        }
    }
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("task cancelled")]
    Cancelled,
    #[error("project access denied")]
    Forbidden,
    #[error("unsafe application database role")]
    UnsafeRole,
    #[error("required database write was not applied")]
    IncompleteWrite,
    #[error("agent resource not found")]
    NotFound,
    #[error("draft revision changed")]
    StaleRevision,
    #[error("slug, name or request key conflicts with existing state")]
    Conflict,
    #[error("invalid idempotency key")]
    InvalidKey,
    #[error("independent Skill reviewer required")]
    SelfReview,
    #[error("Skill version already admitted")]
    VersionReserved,
    #[error("configured Skill source unavailable")]
    SourceUnavailable,
    #[error("frozen content failed verification")]
    CorruptVersion,
    #[error(transparent)]
    Definition(#[from] definition::CompileError),
    #[error(transparent)]
    Skill(#[from] skills::Error),
    #[error("database operation failed")]
    Database(#[from] sqlx::Error),
}

/// Access to the underlying connection stays inside the storage crate.
pub struct ScopedTx {
    tx: Transaction<'static, Postgres>,
    identity: Identity,
}

impl ScopedTx {
    pub async fn begin(pool: &PgPool, identity: &Identity) -> Result<Self, Error> {
        let scope = &identity.scope;
        if [&scope.tenant, &scope.project, &identity.actor]
            .iter()
            .any(|id| id.trim().is_empty())
        {
            return Err(Error::Forbidden);
        }

        let mut tx = pool.begin().await?;
        let safe: bool = sqlx::query_scalar(
            "SELECT NOT (r.rolsuper OR r.rolbypassrls OR r.rolcreaterole OR r.rolcreatedb)
                    AND pg_has_role('irminsul_app', 'USAGE')
                    AND NOT pg_has_role(n.nspowner, 'MEMBER')
             FROM pg_roles r CROSS JOIN pg_namespace n
             WHERE r.rolname = current_user AND n.nspname = 'irminsul'",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !safe {
            return Err(Error::UnsafeRole);
        }

        // Local settings disappear on COMMIT, ROLLBACK and SQLx rollback on drop.
        sqlx::query(
            "SELECT set_config('irminsul.tenant', $1, true),
                    set_config('irminsul.project', $2, true),
                    set_config('irminsul.actor', $3, true)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&identity.actor)
        .execute(&mut *tx)
        .await?;

        let mut scoped = Self {
            tx,
            identity: identity.clone(),
        };
        scoped.check_role(None).await?;
        Ok(scoped)
    }

    async fn check_role(&mut self, role: Option<Role>) -> Result<(), Error> {
        let allowed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM irminsul.project_roles
             WHERE tenant_id = $1 AND project_id = $2 AND actor_id = $3
               AND ($4::text IS NULL OR role = $4))",
        )
        .bind(&self.identity.scope.tenant)
        .bind(&self.identity.scope.project)
        .bind(&self.identity.actor)
        .bind(role.map(Role::name))
        .fetch_one(&mut *self.tx)
        .await?;
        if !allowed {
            return Err(Error::Forbidden);
        }
        Ok(())
    }

    pub async fn require_role(&mut self, role: Role) -> Result<(), Error> {
        self.check_role(Some(role)).await
    }

    /// Unknown and inaccessible connections both return None.
    pub async fn connection_id(&mut self, slug: &str) -> Result<Option<Uuid>, Error> {
        let id = sqlx::query_scalar(
            "SELECT c.id FROM irminsul.connections c
             JOIN irminsul.connection_grants g
               ON (g.tenant_id, g.project_id, g.connection_id) = (c.tenant_id, c.project_id, c.id)
             WHERE c.tenant_id = $1 AND c.project_id = $2 AND g.actor_id = $3 AND c.slug = $4",
        )
        .bind(&self.identity.scope.tenant)
        .bind(&self.identity.scope.project)
        .bind(&self.identity.actor)
        .bind(slug)
        .fetch_optional(&mut *self.tx)
        .await?;
        Ok(id)
    }

    pub async fn commit(self) -> Result<(), Error> {
        self.tx.commit().await?;
        Ok(())
    }

    pub async fn rollback(self) -> Result<(), Error> {
        self.tx.rollback().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
