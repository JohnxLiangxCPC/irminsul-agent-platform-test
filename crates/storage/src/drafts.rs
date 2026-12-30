//! Authoring operations own their transactions. Only freezing needs an authorized catalog.
use crate::{Error, Identity, Role, ScopedTx, audit::Admission};
use contracts::catalog::Catalog;
use definition::{Policy, parse_draft};
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

const FIELDS: [&str; 7] = [
    "model",
    "instructions",
    "tools",
    "limits",
    "memory",
    "skills",
    "skillBindings",
];

fn fields(private: bool) -> &'static [&'static str] {
    if private { &FIELDS } else { &FIELDS[..6] }
}

#[derive(Debug, Serialize, PartialEq, Eq, Clone, Copy, sqlx::FromRow)]
pub struct Revision {
    pub agent_id: Uuid,
    pub revision: i64,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Draft {
    #[serde(flatten)]
    #[sqlx(flatten)]
    pub head: Revision,
    pub definition: Value,
}

#[derive(Debug, Serialize, PartialEq, Eq, sqlx::FromRow)]
pub struct VersionRef {
    pub agent_id: Uuid,
    pub version_id: Uuid,
    pub version: i64,
    pub digest: String,
}

#[derive(Serialize)]
pub struct Version {
    #[serde(flatten)]
    pub reference: VersionRef,
    /// Preserve the exact bytes covered by the digest, including object key order.
    pub content: Box<RawValue>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Change {
    pub event_id: Uuid,
    pub recorded_at_micros: i64,
    pub actor_id: String,
    pub revision: i64,
    pub action: String,
    pub changed_fields: Vec<String>,
    pub version_id: Option<Uuid>,
}

pub struct DraftStore<'a> {
    pub pool: &'a PgPool,
    pub identity: &'a Identity,
}

impl DraftStore<'_> {
    async fn author(&self) -> Result<ScopedTx, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.require_role(Role::Author).await?;
        Ok(tx)
    }

    pub async fn create(&self, key: &str, input: &str) -> Result<Revision, Error> {
        let mut tx = self.author().await?;
        let scope = &self.identity.scope;
        let agent = parse_draft(input)?;
        let event = tx.new_event_id().await?;
        let action = "draft_created";
        if let Some(original) = tx.replay(action, key, input, event).await? {
            let result = sqlx::query_as(
                "SELECT agent_id, revision FROM irminsul.draft_changes
                 WHERE tenant_id = $1 AND project_id = $2 AND event_id = $3 AND action = $4",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(original)
            .bind(action)
            .fetch_one(&mut *tx.tx)
            .await?;
            tx.commit().await?;
            return Ok(result);
        }

        if let Err(failure) = tx.check_draft_skills(&agent.spec).await {
            return self.deny_binding(tx, failure).await;
        }
        sqlx::query(
            "INSERT INTO irminsul.agents (tenant_id, project_id, slug)
             VALUES ($1, $2, $3) ON CONFLICT (tenant_id, project_id, slug) DO NOTHING",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&agent.metadata.name)
        .execute(&mut *tx.tx)
        .await?;

        // Recreating a deleted draft advances its old revision so stale editors cannot overwrite it.
        let head = sqlx::query_as(
            "INSERT INTO irminsul.drafts AS d (tenant_id, project_id, agent_id, definition, updated_by)
             SELECT tenant_id, project_id, id, $4, $5 FROM irminsul.agents
             WHERE tenant_id = $1 AND project_id = $2 AND slug = $3
             ON CONFLICT (tenant_id, project_id, agent_id) DO UPDATE
             SET definition = EXCLUDED.definition, updated_by = EXCLUDED.updated_by,
                 updated_at = clock_timestamp(), revision = d.revision + 1, deleted_at = NULL
             WHERE d.deleted_at IS NOT NULL
             RETURNING agent_id, revision",
        )
        .bind(&scope.tenant).bind(&scope.project).bind(&agent.metadata.name)
        .bind(sqlx::types::Json(&agent)).bind(&self.identity.actor)
        .fetch_optional(&mut *tx.tx).await?.ok_or(Error::Conflict)?;
        tx.change(
            event,
            head,
            action,
            fields(!agent.spec.skill_bindings.is_empty()),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(head)
    }

    pub async fn read(&self, agent_id: Uuid) -> Result<Draft, Error> {
        let mut tx = self.author().await?;
        let scope = &self.identity.scope;
        let draft = sqlx::query_as(
            "SELECT agent_id, revision, definition FROM irminsul.drafts
             WHERE tenant_id = $1 AND project_id = $2 AND agent_id = $3 AND deleted_at IS NULL",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(agent_id)
        .fetch_optional(&mut *tx.tx)
        .await?
        .ok_or(Error::NotFound)?;
        tx.commit().await?;
        Ok(draft)
    }

    pub async fn update(&self, expected: Revision, input: &str) -> Result<Revision, Error> {
        let mut tx = self.author().await?;
        let agent = parse_draft(input)?;
        let next = serde_json::to_value(&agent).expect("agent data is JSON");
        let previous = tx.lock_revision(expected).await?;
        if next["metadata"]["name"] != previous["metadata"]["name"] {
            return Err(Error::Conflict);
        }
        if let Err(failure) = tx.check_draft_skills(&agent.spec).await {
            return self.deny_binding(tx, failure).await;
        }
        let fields: Vec<_> = FIELDS
            .into_iter()
            .filter(|field| next["spec"][*field] != previous["spec"][*field])
            .collect();
        let head = tx.replace(expected, Some(next)).await?;
        let event = tx.new_event_id().await?;
        tx.change(event, head, "draft_updated", &fields, None)
            .await?;
        tx.commit().await?;
        Ok(head)
    }

    pub async fn delete(&self, expected: Revision) -> Result<(), Error> {
        let mut tx = self.author().await?;
        let old = tx.lock_revision(expected).await?;
        let head = tx.replace(expected, None).await?;
        let event = tx.new_event_id().await?;
        tx.change(
            event,
            head,
            "draft_deleted",
            fields(old["spec"].get("skillBindings").is_some()),
            None,
        )
        .await?;
        tx.commit().await
    }

    pub async fn freeze(
        &self,
        key: &str,
        expected: Revision,
        catalog: &Catalog,
        policy: &Policy,
    ) -> Result<VersionRef, Error> {
        let mut tx = self.author().await?;
        let scope = &self.identity.scope;
        let action = "version_frozen";
        let event = tx.new_event_id().await?;
        let request = format!("{}:{}", expected.agent_id, expected.revision);
        if let Some(original) = tx.replay(action, key, &request, event).await? {
            let result = sqlx::query_as(
                "SELECT v.agent_id, v.id AS version_id, v.version, v.digest
                 FROM irminsul.draft_changes c
                 JOIN irminsul.versions v ON (v.tenant_id, v.project_id, v.id) =
                                              (c.tenant_id, c.project_id, c.version_id)
                 WHERE c.tenant_id = $1 AND c.project_id = $2 AND c.event_id = $3 AND c.action = $4",
            )
            .bind(&scope.tenant).bind(&scope.project).bind(original).bind(action)
            .fetch_one(&mut *tx.tx).await?;
            tx.commit().await?;
            return Ok(result);
        }

        // The draft lock serializes version allocation with other freezes and edits.
        let draft = tx.lock_revision(expected).await?;
        let private = draft["spec"].get("skillBindings").is_some();
        let compiled = async {
            if tx.connection_id(&catalog.connection_ref).await?.is_none() {
                return Err(Error::Forbidden);
            }
            let input = draft.to_string();
            let releases = if private {
                let agent = parse_draft(&input)?;
                tx.resolve_skills(&agent.spec).await?
            } else {
                Vec::new()
            };
            Ok(definition::compile_with_skills(&input, scope, catalog, policy, &releases)?.0)
        }
        .await;
        let snapshot = match compiled {
            Err(failure) if private => return self.deny_binding(tx, failure).await,
            result => result?,
        };
        let content = serde_json::to_string(snapshot.definition()).expect("definition is JSON");
        let version: VersionRef = sqlx::query_as(
            "INSERT INTO irminsul.versions (tenant_id, project_id, agent_id, version, content, digest, frozen_by)
             SELECT $1, $2, $3, COALESCE(max(version), 0) + 1, $4::text::json, $5, $6
             FROM irminsul.versions WHERE tenant_id = $1 AND project_id = $2 AND agent_id = $3
             RETURNING agent_id, id AS version_id, version, digest",
        )
        .bind(&scope.tenant).bind(&scope.project).bind(expected.agent_id)
        .bind(content).bind(snapshot.digest()).bind(&self.identity.actor)
        .fetch_one(&mut *tx.tx).await?;
        tx.change(event, expected, action, &[], Some(version.version_id))
            .await?;
        tx.commit().await?;
        Ok(version)
    }

    pub async fn version(&self, id: Uuid) -> Result<Version, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let scope = &self.identity.scope;
        // Runtime readers also need a scoped task pin for this version.
        let (agent_id, version, digest, content): (Uuid, i64, String, String) = sqlx::query_as(
            "SELECT agent_id, version, digest, content::text FROM irminsul.versions
             WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(id)
        .fetch_optional(&mut *tx.tx)
        .await?
        .ok_or(Error::NotFound)?;
        tx.commit().await?;
        if definition::content_digest(content.as_bytes()) != digest {
            return Err(Error::CorruptVersion);
        }
        Ok(Version {
            reference: VersionRef {
                agent_id,
                version_id: id,
                version,
                digest,
            },
            content: RawValue::from_string(content).map_err(|_| Error::CorruptVersion)?,
        })
    }

    pub async fn history(&self, id: Uuid) -> Result<Vec<Change>, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let scope = &self.identity.scope;
        let changes = sqlx::query_as(
            "SELECT event_id, (extract(epoch FROM recorded_at) * 1000000)::bigint AS recorded_at_micros,
                    actor_id, revision, action, changed_fields, version_id
             FROM irminsul.draft_changes
             WHERE tenant_id = $1 AND project_id = $2 AND agent_id = $3 ORDER BY ordinal",
        )
        .bind(&scope.tenant).bind(&scope.project).bind(id)
        .fetch_all(&mut *tx.tx).await?;
        tx.commit().await?;
        if changes.is_empty() {
            return Err(Error::NotFound);
        }
        Ok(changes)
    }
}

impl ScopedTx {
    async fn replay(
        &mut self,
        action: &str,
        key: &str,
        request: &str,
        event: Uuid,
    ) -> Result<Option<Uuid>, Error> {
        if key.trim().is_empty() || key.len() > 256 {
            return Err(Error::InvalidKey);
        }
        let digest = Sha256::digest(request.as_bytes()).into();
        match self.reserve(action, key, &digest, event).await? {
            Admission::New => Ok(None),
            Admission::Existing(original) => Ok(Some(original)),
            Admission::Conflict => Err(Error::Conflict),
        }
    }

    async fn lock_revision(&mut self, expected: Revision) -> Result<Value, Error> {
        let scope = &self.identity.scope;
        let (revision, value): (i64, Value) = sqlx::query_as(
            "SELECT revision, definition FROM irminsul.drafts
             WHERE tenant_id = $1 AND project_id = $2 AND agent_id = $3 AND deleted_at IS NULL
             FOR UPDATE",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(expected.agent_id)
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(Error::NotFound)?;
        if revision != expected.revision {
            return Err(Error::StaleRevision);
        }
        Ok(value)
    }

    async fn replace(
        &mut self,
        expected: Revision,
        value: Option<Value>,
    ) -> Result<Revision, Error> {
        let scope = &self.identity.scope;
        Ok(sqlx::query_as(
            "UPDATE irminsul.drafts
             SET definition = coalesce($5::jsonb, '{}'::jsonb), revision = revision + 1,
                 deleted_at = CASE WHEN $5 IS NULL THEN clock_timestamp() END,
                 updated_by = $6, updated_at = clock_timestamp()
             WHERE tenant_id = $1 AND project_id = $2 AND agent_id = $3 AND revision = $4
               AND deleted_at IS NULL
             RETURNING agent_id, revision",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(expected.agent_id)
        .bind(expected.revision)
        .bind(value)
        .bind(&self.identity.actor)
        .fetch_one(&mut *self.tx)
        .await?)
    }

    async fn change(
        &mut self,
        event: Uuid,
        head: Revision,
        action: &'static str,
        fields: &[&str],
        version: Option<Uuid>,
    ) -> Result<(), Error> {
        let scope = &self.identity.scope;
        let evidence = sqlx::query(
            "INSERT INTO irminsul.audit_events
                 (tenant_id, project_id, event_id, actor_id, service, event_type, version_id,
                  operation_id, reason_code, outcome)
             VALUES ($1, $2, $3, $4, 'api', $5, $6, $3::uuid::text, 'authorized', 'completed')",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(event)
        .bind(&self.identity.actor)
        .bind(action)
        .bind(version)
        .execute(&mut *self.tx)
        .await?;
        let history = sqlx::query(
            "INSERT INTO irminsul.draft_changes
                 (tenant_id, project_id, event_id, agent_id, revision, actor_id, action, changed_fields, version_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(&scope.tenant).bind(&scope.project).bind(event).bind(head.agent_id).bind(head.revision)
        .bind(&self.identity.actor).bind(action).bind(fields).bind(version)
        .execute(&mut *self.tx).await?;
        if evidence.rows_affected() != 1 || history.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.enqueue(event).await
    }
}
