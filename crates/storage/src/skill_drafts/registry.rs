//! An admitted package is independent of the moving draft and any Git mirror.
use super::{Comparison, Revision, SkillStore, Stored};
use crate::{Error, Role, ScopedTx};
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub id: Uuid,
    pub submission_id: Uuid,
    pub approval_event_id: Uuid,
    #[serde(flatten)]
    #[sqlx(flatten)]
    pub head: Revision,
    pub reviewer: String,
    pub admitted_at_micros: i64,
    pub change_summary: String,
}

#[derive(Serialize)]
pub struct ReleaseDetail {
    pub release: Release,
    pub comparison: Comparison,
}

#[derive(sqlx::FromRow)]
struct PackageRow {
    #[sqlx(flatten)]
    release: Release,
    content: Vec<u8>,
}

impl SkillStore<'_> {
    pub async fn releases(&self, name: &str, before: Option<i64>) -> Result<Vec<Release>, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.registry_reader().await?;
        let scope = &self.identity.scope;
        let rows = sqlx::query_as(
            "SELECT id,submission_id,approval_event_id,name,version,revision,digest,validation,
                    source,author,reviewer,recorded_at_micros,admitted_at_micros,change_summary
             FROM irminsul.skill_release_history
             WHERE tenant_id=$1 AND project_id=$2 AND name=$3
               AND ($4::bigint IS NULL OR revision<$4) ORDER BY revision DESC LIMIT 50",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(name)
        .bind(before)
        .fetch_all(&mut *tx.tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn release(
        &self,
        name: &str,
        version: &str,
        full: bool,
    ) -> Result<ReleaseDetail, Error> {
        self.compare_release(name, version, full, None).await
    }

    pub async fn compare_release(
        &self,
        name: &str,
        version: &str,
        full: bool,
        base: Option<&str>,
    ) -> Result<ReleaseDetail, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.registry_reader().await?;
        let scope = &self.identity.scope;
        let row: PackageRow = sqlx::query_as(
            "SELECT h.* FROM irminsul.skill_release_history h
             WHERE h.tenant_id=$1 AND h.project_id=$2 AND h.name=$3 AND h.version=$4",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(name)
        .bind(version)
        .fetch_optional(&mut *tx.tx)
        .await?
        .ok_or(Error::NotFound)?;
        let head = row.release.head.clone();
        let previous = if let Some(base) = base {
            // Upgrades may skip releases. Compare only the requested pair.
            let old = sqlx::query_as(
                "SELECT * FROM irminsul.skill_release_history
                 WHERE tenant_id=$1 AND project_id=$2 AND name=$3 AND version=$4",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(name)
            .bind(base)
            .fetch_optional(&mut *tx.tx)
            .await?
            .ok_or(Error::NotFound)?;
            Some(old)
        } else if full {
            None
        } else {
            tx.previous_release(&head).await?
        };
        let comparison = Stored {
            head,
            content: row.content,
        }
        .compare(previous)?;
        tx.commit().await?;
        Ok(ReleaseDetail {
            release: row.release,
            comparison,
        })
    }
}

impl ScopedTx {
    pub(super) async fn registry_reader(&mut self) -> Result<(), Error> {
        match self.review_reader(false).await {
            Err(Error::Forbidden) => match self.require_role(Role::Publisher).await {
                Err(Error::Forbidden) => self.require_role(Role::SkillMaintainer).await,
                result => result,
            },
            result => result,
        }
    }

    pub(super) async fn previous_release(
        &mut self,
        head: &Revision,
    ) -> Result<Option<Stored>, Error> {
        let scope = &self.identity.scope;
        Ok(sqlx::query_as(
            "SELECT * FROM irminsul.skill_release_history WHERE tenant_id=$1 AND project_id=$2 AND name=$3
               AND revision<$4 ORDER BY revision DESC LIMIT 1",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&head.name)
        .bind(head.revision)
        .fetch_optional(&mut *self.tx)
        .await?)
    }

    pub(super) async fn released(&mut self, approval: Uuid) -> Result<Uuid, Error> {
        let scope = &self.identity.scope;
        sqlx::query_scalar(
            "SELECT id FROM irminsul.skill_releases
             WHERE tenant_id=$1 AND project_id=$2 AND approval_event_id=$3 AND reviewer=$4",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(approval)
        .bind(&self.identity.actor)
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(Error::IncompleteWrite)
    }

    pub(super) async fn admit_skill(
        &mut self,
        id: Uuid,
        head: &Revision,
        event: Uuid,
    ) -> Result<Uuid, Error> {
        let release = self.new_event_id().await?;
        let result: String = sqlx::query_scalar("SELECT irminsul.admit_skill($1,$2,$3,$4,$5)")
            .bind(id)
            .bind(head.revision)
            .bind(&head.digest)
            .bind(event)
            .bind(release)
            .fetch_one(&mut *self.tx)
            .await?;
        match result.as_str() {
            "admitted" => (),
            "reserved" => return Err(Error::VersionReserved),
            "stale" => return Err(Error::StaleRevision),
            "forbidden" => return Err(Error::Forbidden),
            _ => return Err(Error::IncompleteWrite),
        }
        // Use the restricted writer for the second event. Missing privileges
        // or a missing enqueue must roll back the approval and release too.
        let scope = &self.identity.scope;
        let audit = sqlx::query(
            "INSERT INTO irminsul.audit_events
                (tenant_id,project_id,event_id,actor_id,service,event_type,operation_id,
                 release_id,reason_code,outcome,skill_name,skill_version,skill_revision,
                 skill_digest,skill_source,skill_validation)
             SELECT tenant_id,project_id,id,reviewer,'api','skill_release_admitted',
                    submission_id::text,id::text,'admitted','completed',name,version,revision,
                    digest,source,validation
             FROM irminsul.skill_release_history
             WHERE tenant_id=$1 AND project_id=$2 AND id=$3 AND approval_event_id=$4
               AND reviewer=irminsul.actor() AND irminsul.has_role('skill_reviewer')",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(release)
        .bind(event)
        .execute(&mut *self.tx)
        .await?;
        if audit.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.enqueue(release).await?;
        sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
            .execute(&mut *self.tx)
            .await?;
        Ok(release)
    }
}
