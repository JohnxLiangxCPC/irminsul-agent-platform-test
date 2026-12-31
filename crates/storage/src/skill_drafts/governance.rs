//! Revocation is a terminal, delivery-backed status event. No private
//! rationale, instructions or file bytes enter the evidence projection.
use super::{
    SkillStore,
    review::{checked_reason, decode},
};
use crate::{Error, Role, ScopedTx, audit::Admission};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Revoke {
    release_id: Uuid,
    digest: String,
    reason: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Revocation {
    pub release_id: Uuid,
    pub event_id: Uuid,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all(serialize = "camelCase"))]
pub struct Binding {
    pub ordinal: i64,
    pub kind: String,
    pub consumer_name: String,
    pub consumer_version_id: Uuid,
    pub owner_id: String,
    pub deployment_ids: Vec<Uuid>,
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Impact {
    pub release_id: Uuid,
    pub revocation_id: Option<Uuid>,
    pub can_revoke: bool,
    #[sqlx(json)]
    pub bindings: Vec<Binding>,
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub release_id: Uuid,
    pub event_id: Uuid,
    pub name: String,
    pub version: String,
    pub source_sequence: i64,
    pub ordinal: i64,
    pub revoked_at_micros: i64,
    pub kind: String,
    pub consumer_name: String,
    pub consumer_version_id: Uuid,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Search {
    pub name: Option<String>,
    pub version: Option<String>,
    pub actor: Option<String>,
    pub event_type: Option<String>,
    pub before: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    pub project_id: String,
    pub source_sequence: i64,
    pub event_id: Uuid,
    pub actor_id: String,
    pub recorded_at_micros: i64,
    pub event_type: String,
    pub reason_code: String,
    pub outcome: String,
    pub operation_id: Option<String>,
    pub release_id: Option<String>,
    pub version_id: Option<Uuid>,
    pub workflow_version_id: Option<String>,
    pub visit_id: Option<String>,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub skill_name: Option<String>,
    pub skill_version: Option<String>,
    pub skill_source: Option<String>,
    pub skill_revision: Option<i64>,
    pub skill_digest: Option<String>,
    pub skill_validation: Option<String>,
}

impl SkillStore<'_> {
    pub async fn impact(
        &self,
        name: &str,
        version: &str,
        before: Option<i64>,
    ) -> Result<Impact, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        match tx.registry_reader().await {
            Err(Error::Forbidden) => tx.require_role(Role::Auditor).await?,
            result => result?,
        }
        let scope = &self.identity.scope;
        // One snapshot for both the status and the scoped page of consumers.
        let page = sqlx::query_as(
            "SELECT release_id,revocation_id,can_revoke,
                coalesce((SELECT jsonb_agg(b ORDER BY b.ordinal DESC) FROM
                  (SELECT ordinal,kind,consumer_name,consumer_version_id,owner_id,deployment_ids
                   FROM irminsul.skill_impact i
                   WHERE i.tenant_id=$1 AND i.project_id=$2 AND i.release_id=s.release_id
                     AND ($5::bigint IS NULL OR ordinal<$5) ORDER BY ordinal DESC LIMIT 50) b),'[]') AS bindings
             FROM irminsul.skill_release_status s
             WHERE tenant_id=$1 AND project_id=$2 AND name=$3 AND version=$4")
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(name)
            .bind(version)
            .bind(before)
            .fetch_optional(&mut *tx.tx)
            .await?
            .ok_or(Error::NotFound)?;
        tx.commit().await?;
        Ok(page)
    }

    pub async fn notices(&self, before: Option<(i64, i64)>) -> Result<Vec<Notice>, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let scope = &self.identity.scope;
        let rows = sqlx::query_as(
            "SELECT * FROM irminsul.skill_owner_notices WHERE tenant_id=$1 AND project_id=$2
             AND ($3::bigint IS NULL OR (source_sequence,ordinal)<($3,$4))
             ORDER BY source_sequence DESC,ordinal DESC LIMIT 50",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(before.map(|b| b.0))
        .bind(before.map(|b| b.1))
        .fetch_all(&mut *tx.tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn audit(&self, search: &Search) -> Result<Vec<Evidence>, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        match tx.require_role(Role::Auditor).await {
            Err(Error::Forbidden) => {
                tx.governance_event("skill_evidence_read", "role_denied", "denied")
                    .await?;
                tx.commit().await?;
                return Err(Error::Forbidden);
            }
            result => result?,
        }
        let scope = &self.identity.scope;
        let rows = sqlx::query_as(
            "SELECT project_id,source_sequence,event_id,actor_id,event_type,reason_code,outcome,
                    (extract(epoch FROM recorded_at)*1000000)::bigint AS recorded_at_micros,
                    operation_id,release_id,version_id,workflow->>'version' AS workflow_version_id,
                    workflow->>'visit' AS visit_id,run_id,task_id,skill_name,skill_version,
                    skill_source,skill_revision,skill_digest,skill_validation
             FROM irminsul.audit_events WHERE tenant_id=$1 AND project_id=$2
               AND starts_with(event_type,'skill_') AND irminsul.has_role('auditor')
               AND ($3::text IS NULL OR skill_name=$3) AND ($4::text IS NULL OR skill_version=$4)
               AND ($5::text IS NULL OR actor_id=$5) AND ($6::text IS NULL OR event_type=$6)
               AND ($7::bigint IS NULL OR source_sequence<$7)
             ORDER BY source_sequence DESC LIMIT 50",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&search.name)
        .bind(&search.version)
        .bind(&search.actor)
        .bind(&search.event_type)
        .bind(search.before)
        .fetch_all(&mut *tx.tx)
        .await?;
        let (reason, outcome) = if rows.is_empty() {
            ("no_matching_events", "empty")
        } else {
            ("authorized", "read")
        };
        tx.governance_event("skill_evidence_read", reason, outcome)
            .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn revoke(
        &self,
        name: &str,
        version: &str,
        key: Uuid,
        input: &[u8],
    ) -> Result<Revocation, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        sqlx::query("SAVEPOINT revoke").execute(&mut *tx.tx).await?;
        let result = tx.revoke_skill(name, version, key, input).await;
        if let Err(ref failure) = result {
            let reason = match failure {
                Error::Forbidden => "role_denied",
                Error::NotFound => "unknown_release",
                Error::Conflict => "revocation_conflict",
                Error::Skill(_) => "invalid_revocation",
                Error::InvalidKey => "invalid_key",
                Error::StaleRevision => "stale_release",
                Error::Database(_) | Error::IncompleteWrite => "revocation_write_failed",
                _ => return result,
            };
            sqlx::query("ROLLBACK TO SAVEPOINT revoke")
                .execute(&mut *tx.tx)
                .await?;
            tx.governance_event("skill_revocation_denied", reason, "denied")
                .await?;
        }
        tx.commit().await?;
        result
    }
}

impl ScopedTx {
    pub(super) async fn governance_event(
        &mut self,
        action: &str,
        reason: &str,
        outcome: &str,
    ) -> Result<(), Error> {
        let event = self.new_event_id().await?;
        let scope = &self.identity.scope;
        let row = sqlx::query(
            "INSERT INTO irminsul.audit_events
               (tenant_id,project_id,event_id,actor_id,service,event_type,operation_id,reason_code,outcome)
             SELECT $1,$2,$3,irminsul.actor(),'api',$4,$3::uuid::text,$5,$6
             WHERE $6='denied' OR irminsul.has_role('auditor')")
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(event)
            .bind(action)
            .bind(reason)
            .bind(outcome)
            .execute(&mut *self.tx)
            .await?;
        if row.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.enqueue(event).await
    }

    async fn revoke_skill(
        &mut self,
        name: &str,
        version: &str,
        key: Uuid,
        input: &[u8],
    ) -> Result<Revocation, Error> {
        self.require_role(Role::SkillMaintainer).await?;
        if key.is_nil() {
            return Err(Error::InvalidKey);
        }
        let event_id = self.new_event_id().await?;
        let fingerprint = Sha256::new()
            .chain_update(serde_json::to_vec(&(name, version)).expect("serializable route"))
            .chain_update(input)
            .finalize()
            .into();
        let admission = self
            .reserve("skill_revoke", &key.to_string(), &fingerprint, event_id)
            .await?;
        if matches!(admission, Admission::Conflict) {
            return Err(Error::Conflict);
        }
        let request: Revoke = decode(input)?;
        let reason = checked_reason(&request.reason)?;
        let scope = &self.identity.scope;
        let (release_id, digest, revoked): (Uuid, String, Option<Uuid>) = sqlx::query_as(
            "SELECT release_id,digest,revocation_id FROM irminsul.skill_release_status
             WHERE tenant_id=$1 AND project_id=$2 AND name=$3 AND version=$4 AND irminsul.has_role('skill_maintainer')")
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(name)
            .bind(version)
            .fetch_optional(&mut *self.tx)
            .await?
            .ok_or(Error::NotFound)?;
        if release_id != request.release_id || digest != request.digest {
            return Err(Error::StaleRevision);
        }
        if let Admission::Existing(original) = admission {
            if revoked != Some(original) {
                return Err(Error::IncompleteWrite);
            }
            return Ok(Revocation {
                release_id,
                event_id: original,
            });
        }
        if revoked.is_some() {
            return Err(Error::Conflict);
        }
        let row = sqlx::query(
            "INSERT INTO irminsul.audit_events
              (tenant_id,project_id,event_id,actor_id,service,event_type,operation_id,release_id,reason_code,outcome,
               skill_name,skill_version,skill_revision,skill_digest,skill_source,skill_validation)
             SELECT tenant_id,project_id,$4,irminsul.actor(),'api','skill_release_revoked',$4::uuid::text,
                    id::text,'maintainer_revoked','completed',name,version,revision,digest,source,validation
             FROM irminsul.skill_release_history WHERE tenant_id=$1 AND project_id=$2 AND id=$3")
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(release_id)
            .bind(event_id)
            .execute(&mut *self.tx)
            .await?;
        if row.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        self.enqueue(event_id).await?;
        let status: String = sqlx::query_scalar("SELECT irminsul.revoke_skill($1,$2,$3)")
            .bind(release_id)
            .bind(event_id)
            .bind(reason)
            .fetch_one(&mut *self.tx)
            .await?;
        match status.as_str() {
            "revoked" => Ok(Revocation {
                release_id,
                event_id,
            }),
            "conflict" => Err(Error::Conflict),
            "forbidden" => Err(Error::Forbidden),
            _ => Err(Error::IncompleteWrite),
        }
    }
}
