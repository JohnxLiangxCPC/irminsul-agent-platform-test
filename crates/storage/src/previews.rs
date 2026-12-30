//! Short-lived private candidate handles and content-free task receipts.
//! Only a publisher can project a preview from a verified deployment.
use crate::{Error, Identity, Role, ScopedTx, audit::Admission};
use contracts::rollout::PreviewPin;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;
mod runs;
pub use runs::{Activity, RunAccess, RunDefinition};

pub struct PreviewStore<'a> {
    pub pool: &'a PgPool,
    pub identity: &'a Identity,
}

#[derive(sqlx::FromRow)]
struct Binding {
    id: Uuid,
    version_id: Uuid,
    job_id: Uuid,
    definition_digest: String,
    registration_id: Option<String>,
    revision: Option<i64>,
    expires_at: i64,
    state: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Handle {
    pub preview_id: Uuid,
    pub job_id: Uuid,
    pub version_id: Uuid,
    pub definition_digest: String,
    pub expires_at: i64,
}

pub struct Submission {
    memory: Option<crate::memory::controls::Handle>,
    pub pin: PreviewPin,
    pub operation: Uuid,
    pub reconcile: bool,
    preview: Uuid,
}

impl Binding {
    fn pin(&self) -> Result<PreviewPin, Error> {
        if self.state != "preview" {
            return Err(Error::Conflict);
        }
        Ok(PreviewPin {
            job_id: self.job_id,
            version_id: self.version_id,
            digest: self.definition_digest.clone(),
            expires_at: self.expires_at,
            registration_id: self.registration_id.clone().ok_or(Error::IncompleteWrite)?,
            revision: self.revision.ok_or(Error::IncompleteWrite)?,
        })
    }
}

impl ScopedTx {
    async fn preview_binding(
        &mut self,
        id: Option<Uuid>,
        version: Option<Uuid>,
    ) -> Result<Binding, Error> {
        self.require_role(Role::Author).await?;
        let connection = self
            .connection_id("sandbox")
            .await?
            .ok_or(Error::Forbidden)?;
        let scope = &self.identity.scope;
        sqlx::query_as(
            "SELECT p.id,p.job_id,p.version_id,p.definition_digest,p.registration_id,p.revision,p.expires_at,p.state
             FROM irminsul.previews p
             WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND connection_id=$4
             AND ($5::uuid IS NULL OR p.id=$5) AND ($6::uuid IS NULL OR p.version_id=$6)
             AND expires_at>extract(epoch FROM clock_timestamp()) AND state<>'blocked'
             ORDER BY expires_at DESC,id LIMIT 1",
        ).bind(&scope.tenant).bind(&scope.project).bind(&self.identity.actor).bind(connection)
            .bind(id).bind(version).fetch_optional(&mut *self.tx).await?.ok_or(Error::NotFound)
    }

    async fn preview_event(
        &mut self,
        event: Uuid,
        op: Uuid,
        binding: Option<&Binding>,
        task: Option<&str>,
        kind: &str,
        outcome: &str,
    ) -> Result<(), Error> {
        let scope = &self.identity.scope;
        let written = sqlx::query(
            "INSERT INTO irminsul.audit_events
             (tenant_id,project_id,event_id,actor_id,service,event_type,version_id,environment,
              release_id,operation_id,task_id,reason_code,outcome)
             VALUES ($1,$2,$3,$4,'api',$5,$6,'sandbox',$7,$8,$9,$10,$11)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(event)
        .bind(&self.identity.actor)
        .bind(kind)
        .bind(binding.map(|p| p.version_id))
        .bind(binding.map(|p| p.job_id.to_string()))
        .bind(op.to_string())
        .bind(task)
        .bind(if binding.is_some() {
            "private_preview"
        } else {
            "preview_denied"
        })
        .bind(outcome)
        .execute(&mut *self.tx)
        .await?;
        if written.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.enqueue(event).await
    }

    async fn finish_preview<T>(mut self, key: Uuid, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(ref err) = result {
            if !matches!(
                err,
                Error::Forbidden | Error::Conflict | Error::NotFound | Error::InvalidKey
            ) {
                return result;
            }
            sqlx::query("ROLLBACK TO SAVEPOINT preview")
                .execute(&mut *self.tx)
                .await?;
            let event = self.new_event_id().await?;
            self.preview_event(event, key, None, None, "preview_denied", "denied")
                .await?;
        }
        self.commit().await?;
        result
    }
}

impl PreviewStore<'_> {
    async fn begin(&self) -> Result<ScopedTx, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        sqlx::query("SAVEPOINT preview")
            .execute(&mut *tx.tx)
            .await?;
        Ok(tx)
    }

    /// Attach to a preauthorized job, including while the rollout is pending.
    /// The author cannot start or approve a management write.
    pub async fn open(&self, version: Uuid, key: Uuid) -> Result<Handle, Error> {
        let mut tx = self.begin().await?;
        let result = async {
            if key.is_nil() {
                return Err(Error::InvalidKey);
            }
            let mut binding = tx.preview_binding(None, Some(version)).await?;
            tx.require_active_skills(version, &binding.definition_digest)
                .await?;
            let fingerprint = Sha256::digest(version.as_bytes()).into();
            match tx
                .reserve("preview_open", &key.to_string(), &fingerprint, binding.id)
                .await?
            {
                Admission::Conflict => return Err(Error::Conflict),
                Admission::Existing(id) => {
                    binding = tx.preview_binding(Some(id), Some(version)).await?
                }
                Admission::New => {
                    let event = tx.new_event_id().await?;
                    tx.preview_event(event, key, Some(&binding), None, "preview_open", "accepted")
                        .await?;
                }
            }
            Ok(Handle {
                preview_id: binding.id,
                job_id: binding.job_id,
                version_id: binding.version_id,
                definition_digest: binding.definition_digest,
                expires_at: binding.expires_at,
            })
        }
        .await;
        tx.finish_preview(key, result).await
    }

    pub async fn admit(&self, preview: Uuid, key: Uuid, input: &str) -> Result<Submission, Error> {
        self.admit_with_memory(preview, key, input, None).await
    }

    pub async fn admit_with_memory(
        &self,
        preview: Uuid,
        key: Uuid,
        input: &str,
        memory: Option<crate::memory::controls::Handle>,
    ) -> Result<Submission, Error> {
        let mut tx = self.begin().await?;
        let result = async {
            if key.is_nil() {
                return Err(Error::InvalidKey);
            }
            let binding = tx.preview_binding(Some(preview), None).await?;
            let pin = binding.pin()?;
            let fingerprint = match memory {
                Some(handle) => Sha256::digest(
                    serde_json::to_vec(&(preview, &pin, input, handle)).expect("typed input"),
                ),
                None => Sha256::digest(
                    serde_json::to_vec(&(preview, &pin, input)).expect("typed input"),
                ),
            }
            .into();
            let event = tx.new_event_id().await?;
            let (operation, reconcile) = match tx
                .reserve("preview_task", &key.to_string(), &fingerprint, event)
                .await?
            {
                Admission::New => {
                    tx.require_active_skills(binding.version_id, &binding.definition_digest)
                        .await?;
                    (event, false)
                }
                Admission::Existing(id) => (id, true),
                Admission::Conflict => return Err(Error::Conflict),
            };
            if let Some(handle) = memory {
                tx.verify_handle(handle, Some(binding.version_id), !reconcile)
                    .await?;
            }
            let kind = if reconcile {
                "preview_lookup"
            } else {
                "preview_submit"
            };
            tx.preview_event(event, operation, Some(&binding), None, kind, "intent")
                .await?;
            Ok(Submission {
                memory,
                preview,
                pin,
                operation,
                reconcile,
            })
        }
        .await;
        tx.finish_preview(key, result).await
    }

    pub async fn record(&self, submission: &Submission, task: Option<&str>) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        let result = async {
            let binding = tx.preview_binding(Some(submission.preview), None).await?;
            if binding.pin()? != submission.pin {
                return Err(Error::Conflict);
            }
            if let Some(id) = task {
                let scope = &self.identity.scope;
                let inserted = sqlx::query(
                    "INSERT INTO irminsul.preview_tasks
                     (tenant_id,project_id,preview_id,actor_id,operation_id,platform_task_id,session_id,generation)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING",
                )
                .bind(&scope.tenant)
                .bind(&scope.project)
                .bind(binding.id)
                .bind(&self.identity.actor)
                .bind(submission.operation)
                .bind(id)
                .bind(submission.memory.map(|h|h.session_id))
                .bind(submission.memory.map(|h|h.generation))
                .execute(&mut *tx.tx)
                .await?;
                if inserted.rows_affected() == 0 {
                    let same: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT FROM irminsul.preview_tasks
                         WHERE tenant_id=$1 AND project_id=$2 AND preview_id=$3 AND actor_id=$4
                         AND operation_id=$5 AND platform_task_id=$6)",
                    )
                    .bind(&scope.tenant)
                    .bind(&scope.project)
                    .bind(binding.id)
                    .bind(&self.identity.actor)
                    .bind(submission.operation)
                    .bind(id)
                    .fetch_one(&mut *tx.tx)
                    .await?;
                    if !same {
                        return Err(Error::Conflict);
                    }
                } else if let Some(handle)=submission.memory {
                    tx.issue_mapping(handle,binding.version_id,id,binding.expires_at).await?;
                }
            }
            let event = tx.new_event_id().await?;
            tx.preview_event(
                event,
                submission.operation,
                Some(&binding),
                task,
                "preview_result",
                if task.is_some() {
                    "accepted"
                } else {
                    "unconfirmed"
                },
            )
            .await
        }
        .await;
        tx.finish_preview(submission.operation, result).await
    }
}
