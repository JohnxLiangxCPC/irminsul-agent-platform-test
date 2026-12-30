//! Private Skill staging. Only the head moves. Every successful save adds
//! immutable validated bytes, their author and a delivery-backed audit event.
pub(crate) mod bindings;
mod git;
pub mod governance;
pub mod registry;
pub mod review;

use crate::{Error, Identity, Role, ScopedTx, audit::Admission};
use serde::Serialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use skills::Package;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, PartialEq, Eq, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Revision {
    pub name: String,
    pub version: String,
    pub revision: i64,
    pub digest: String,
    pub author: String,
    pub source: String,
    pub validation: String,
    pub recorded_at_micros: i64,
}

#[derive(Serialize)]
pub struct Draft {
    #[serde(flatten)]
    pub head: Revision,
    pub package: Box<RawValue>,
}

#[derive(sqlx::FromRow)]
struct Stored {
    #[sqlx(flatten)]
    head: Revision,
    content: Vec<u8>,
}

impl Stored {
    fn checked(&self) -> Result<Package, Error> {
        let head = &self.head;
        let checked =
            Package::restore(&self.content, &head.digest).map_err(|_| Error::CorruptVersion)?;
        if checked.name() != head.name || checked.version() != head.version {
            return Err(Error::CorruptVersion);
        }
        Ok(checked)
    }

    fn compare(self, previous: Option<Stored>) -> Result<Comparison, Error> {
        let old = previous.as_ref().map(Stored::checked).transpose()?;
        let changes = self.checked()?.changes_from(old.as_ref())?;
        Ok(Comparison {
            base: previous.map(|row| row.head),
            target: self.head,
            changes,
        })
    }

    fn verify(self) -> Result<Draft, Error> {
        self.checked()?;
        let head = self.head;
        let package = serde_json::from_slice(&self.content).map_err(|_| Error::CorruptVersion)?;
        Ok(Draft { head, package })
    }
}

#[derive(Serialize)]
pub struct Comparison {
    pub base: Option<Revision>,
    pub target: Revision,
    pub changes: skills::Changes,
}

#[derive(Clone, Copy)]
pub enum Import {
    Studio,
    Api,
    Git,
}

pub struct SkillStore<'a> {
    pub pool: &'a PgPool,
    pub identity: &'a Identity,
}

impl SkillStore<'_> {
    pub async fn create(&self, key: Uuid, input: &[u8]) -> Result<Revision, Error> {
        self.import(Import::Studio, key, None, input).await
    }

    pub async fn update(
        &self,
        name: &str,
        expected: i64,
        key: Uuid,
        input: &[u8],
    ) -> Result<Revision, Error> {
        self.import(Import::Studio, key, Some((name, expected)), input)
            .await
    }

    pub async fn import(
        &self,
        channel: Import,
        key: Uuid,
        expected: Option<(&str, i64)>,
        input: &[u8],
    ) -> Result<Revision, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        sqlx::query("SAVEPOINT skill_save")
            .execute(&mut *tx.tx)
            .await?;
        let result = tx.save_skill(channel, key, expected, input).await;
        if let Err(ref failure) = result {
            let reason = match failure {
                Error::Forbidden => "role_denied",
                Error::Skill(_) => "invalid_package",
                Error::SourceUnavailable => "source_unavailable",
                Error::StaleRevision => "stale_revision",
                Error::Conflict => "conflict",
                Error::VersionReserved => "version_reserved",
                Error::NotFound => "not_found",
                Error::InvalidKey => "invalid_key",
                _ => return result,
            };
            // Drop the tentative reservation. Never copy rejected names,
            // package data or client key material into evidence.
            sqlx::query("ROLLBACK TO SAVEPOINT skill_save")
                .execute(&mut *tx.tx)
                .await?;
            let scope = &self.identity.scope;
            let event = tx.new_event_id().await?;
            sqlx::query(
                "INSERT INTO irminsul.audit_events
                 (tenant_id,project_id,event_id,actor_id,service,event_type,operation_id,reason_code,outcome)
                 VALUES ($1,$2,$3,$4,'api','skill_draft_denied',$3::uuid::text,$5,'denied')",
            ).bind(&scope.tenant).bind(&scope.project).bind(event).bind(&self.identity.actor)
                .bind(reason).execute(&mut *tx.tx).await?;
            tx.enqueue(event).await?;
        }
        tx.commit().await?;
        result
    }

    /// None selects the current head in the same statement as the content.
    pub async fn read(&self, name: &str, revision: Option<i64>) -> Result<Draft, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.require_role(Role::Author).await?;
        let stored = tx.snapshot(name, revision).await?;
        let draft = stored.verify()?;
        tx.commit().await?;
        Ok(draft)
    }

    /// Compare immutable, verified snapshots in one author scope.
    pub async fn compare(
        &self,
        name: &str,
        revision: i64,
        base: Option<i64>,
    ) -> Result<Comparison, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.require_role(Role::Author).await?;
        let target = tx.snapshot(name, Some(revision)).await?;
        let previous = match base {
            Some(n) => Some(tx.snapshot(name, Some(n)).await?),
            None => None,
        };
        let comparison = target.compare(previous)?;
        tx.commit().await?;
        Ok(comparison)
    }

    /// A cursor is exclusive, so a concurrent edit cannot shift older pages.
    pub async fn history(&self, name: &str, before: Option<i64>) -> Result<Vec<Revision>, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.require_role(Role::Author).await?;
        let scope = &self.identity.scope;
        let rows: Vec<Revision> = sqlx::query_as(
            "SELECT name,version,revision,digest,author,source,validation,
                    (extract(epoch FROM recorded_at)*1000000)::bigint AS recorded_at_micros
             FROM irminsul.skill_candidates
             WHERE tenant_id=$1 AND project_id=$2 AND name=$3 AND ($4::bigint IS NULL OR revision<$4)
             ORDER BY revision DESC LIMIT 50",
        ).bind(&scope.tenant).bind(&scope.project).bind(name).bind(before)
            .fetch_all(&mut *tx.tx).await?;
        if rows.is_empty() && !tx.skill_exists(name).await? {
            return Err(Error::NotFound);
        }
        tx.commit().await?;
        Ok(rows)
    }
}

impl ScopedTx {
    async fn snapshot(&mut self, name: &str, revision: Option<i64>) -> Result<Stored, Error> {
        let scope = &self.identity.scope;
        sqlx::query_as(
            "SELECT c.name,c.version,c.revision,c.digest,c.author,c.source,c.validation,c.content,
                    (extract(epoch FROM c.recorded_at)*1000000)::bigint AS recorded_at_micros
             FROM irminsul.skill_drafts d JOIN irminsul.skill_candidates c USING (tenant_id,project_id,name)
             WHERE d.tenant_id=$1 AND d.project_id=$2 AND d.name=$3 AND c.revision=coalesce($4,d.revision)",
        ).bind(&scope.tenant).bind(&scope.project).bind(name).bind(revision)
            .fetch_optional(&mut *self.tx).await?.ok_or(Error::NotFound)
    }

    async fn skill_exists(&mut self, name: &str) -> Result<bool, Error> {
        let scope = &self.identity.scope;
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM irminsul.skill_drafts WHERE tenant_id=$1 AND project_id=$2 AND name=$3)",
        ).bind(&scope.tenant).bind(&scope.project).bind(name).fetch_one(&mut *self.tx).await?)
    }

    async fn save_skill(
        &mut self,
        channel: Import,
        key: Uuid,
        expected: Option<(&str, i64)>,
        input: &[u8],
    ) -> Result<Revision, Error> {
        self.require_role(Role::Author).await?;
        if key.is_nil() {
            return Err(Error::InvalidKey);
        }
        let action = if expected.is_none() {
            "skill_create"
        } else {
            "skill_update"
        };
        // Bind both the precondition and target. Replay precedes the head
        // check so a lost response remains recoverable after later edits.
        // Keep existing Studio fingerprints stable across the migration.
        let domain: &[u8] = match channel {
            Import::Studio => b"",
            Import::Api => b"api:",
            Import::Git => b"git:",
        };
        let request = Sha256::new()
            .chain_update(domain)
            .chain_update(serde_json::to_vec(&expected).expect("serializable Skill precondition"))
            .chain_update(input)
            .finalize()
            .into();
        let event = self.new_event_id().await?;
        let admission = self
            .reserve(action, &key.to_string(), &request, event)
            .await?;
        let scope = &self.identity.scope;
        match admission {
            Admission::Conflict => return Err(Error::Conflict),
            Admission::Existing(original) => {
                return sqlx::query_as(
                    "SELECT name,version,revision,digest,author,source,validation,
                            (extract(epoch FROM recorded_at)*1000000)::bigint AS recorded_at_micros
                     FROM irminsul.skill_candidates WHERE tenant_id=$1 AND project_id=$2 AND event_id=$3 AND author=$4",
                ).bind(&scope.tenant).bind(&scope.project).bind(original).bind(&self.identity.actor)
                    .fetch_optional(&mut *self.tx).await?.ok_or(Error::IncompleteWrite);
            }
            Admission::New => {}
        }
        let (source, package) = match channel {
            Import::Studio => ("studio".to_owned(), Package::parse(input)?),
            Import::Api => ("api".to_owned(), Package::parse(input)?),
            Import::Git => self.git_package(input).await?,
        };
        let scope = &self.identity.scope;
        let name = package.name();
        let revision: i64 = if let Some((target, expected)) = expected {
            if target != name {
                return Err(Error::Conflict);
            }
            // A second writer waits for the winner, then PostgreSQL
            // rechecks the revision predicate against the committed head.
            let next = sqlx::query_scalar(
                "UPDATE irminsul.skill_drafts SET revision=revision+1
                 WHERE tenant_id=$1 AND project_id=$2 AND name=$3 AND revision=$4 RETURNING revision",
            ).bind(&scope.tenant).bind(&scope.project).bind(name).bind(expected)
                .fetch_optional(&mut *self.tx).await?;
            match next {
                Some(n) => n,
                None if self.skill_exists(name).await? => return Err(Error::StaleRevision),
                None => return Err(Error::NotFound),
            }
        } else {
            sqlx::query_scalar(
                "INSERT INTO irminsul.skill_drafts (tenant_id,project_id,name)
                 VALUES ($1,$2,$3) ON CONFLICT (tenant_id,project_id,name) DO NOTHING RETURNING revision",
            ).bind(&scope.tenant).bind(&scope.project).bind(name)
                .fetch_optional(&mut *self.tx).await?.ok_or(Error::Conflict)?
        };
        // The head is locked above. Check after any concurrent approval commits.
        let reserved: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM irminsul.skill_releases
             WHERE tenant_id=$1 AND project_id=$2 AND name=$3 AND version=$4)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(name)
        .bind(package.version())
        .fetch_one(&mut *self.tx)
        .await?;
        if reserved {
            return Err(Error::VersionReserved);
        }
        sqlx::query_as(
            "INSERT INTO irminsul.skill_candidates
                (tenant_id,project_id,name,revision,version,content,digest,author,event_id,source)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
             RETURNING name,version,revision,digest,author,source,validation,
                       (extract(epoch FROM recorded_at)*1000000)::bigint AS recorded_at_micros",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(name)
        .bind(revision)
        .bind(package.version())
        .bind(package.canonical())
        .bind(package.digest())
        .bind(&self.identity.actor)
        .bind(event)
        .bind(source)
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(Error::IncompleteWrite)
    }
}
