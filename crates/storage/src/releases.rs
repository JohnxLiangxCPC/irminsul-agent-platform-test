//! Publisher-only preparation. A queued job is durable intent, never evidence
//! of registration, readiness or rollout.
pub mod promotion;
pub mod rollout;
use crate::{Error, Identity, Role, ScopedTx, audit::Admission};
use contracts::pr;
use publication::{ACTION, ALIAS, Baseline, ENVIRONMENT, Frozen, Review};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::net::SocketAddr;
use uuid::Uuid;

pub struct ReleaseStore<'a> {
    pub pool: &'a PgPool,
    pub identity: &'a Identity,
    /// A trusted server setting. Never take the address from an agent draft.
    pub runtime: SocketAddr,
}

#[derive(Serialize, Clone, Copy)]
pub enum Request<'a> {
    Review,
    Approve {
        key: Uuid,
        review_digest: &'a str,
        expires_at: i64,
    },
    Queue {
        key: Uuid,
        approval_id: Uuid,
    },
}

pub enum Receipt {
    Review(Review),
    Approved(Uuid),
    Queued(Uuid),
}

impl Request<'_> {
    fn action(&self) -> (&'static str, Option<Uuid>) {
        match self {
            Self::Review => ("candidate_reviewed", None),
            Self::Approve { key, .. } => ("candidate_approved", Some(*key)),
            Self::Queue { key, .. } => ("registration_queued", Some(*key)),
        }
    }
}

impl ReleaseStore<'_> {
    pub async fn apply(&self, version: Uuid, request: Request<'_>) -> Result<Receipt, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let event = tx.new_event_id().await?;
        let (action, key) = request.action();
        // Expected denials retain only a redacted decision. No reservation,
        // deployment or grant is allowed to survive a rejected request.
        sqlx::query("SAVEPOINT publication")
            .execute(&mut *tx.tx)
            .await?;
        match tx.prepare(self.runtime, version, request, event).await {
            Ok((receipt, fresh)) => {
                if fresh {
                    tx.publication_event(
                        event,
                        action,
                        key,
                        Some(version),
                        "authorized",
                        ENVIRONMENT,
                    )
                    .await?;
                }
                tx.commit().await?;
                Ok(receipt)
            }
            Err(error) => {
                let code = match error {
                    Error::Forbidden => "scope_denied",
                    Error::NotFound => "not_found",
                    Error::Conflict => "review_conflict",
                    Error::Definition(_) | Error::CorruptVersion => "invalid_version",
                    Error::InvalidKey => "invalid_key",
                    _ => return Err(error),
                };
                sqlx::query("ROLLBACK TO SAVEPOINT publication")
                    .execute(&mut *tx.tx)
                    .await?;
                tx.publication_event(event, action, key, None, code, ENVIRONMENT)
                    .await?;
                tx.commit().await?;
                Err(error)
            }
        }
    }
}

#[derive(sqlx::FromRow)]
struct Active {
    id: Uuid,
    version_id: Uuid,
    definition_digest: String,
    content: String,
    review_digest: String,
}

impl ScopedTx {
    async fn prepare(
        &mut self,
        runtime: SocketAddr,
        version: Uuid,
        request: Request<'_>,
        event: Uuid,
    ) -> Result<(Receipt, bool), Error> {
        self.require_role(Role::Publisher).await?;
        let connection = self
            .connection_id(ENVIRONMENT)
            .await?
            .ok_or(Error::Forbidden)?;
        let (action, key) = request.action();
        if let Some(key) = key {
            if key.is_nil() {
                return Err(Error::InvalidKey);
            }
            let fingerprint = Sha256::digest(
                serde_json::to_vec(&(version, runtime, connection, request))
                    .expect("typed request"),
            );
            match self
                .reserve(action, &key.to_string(), &fingerprint.into(), event)
                .await?
            {
                Admission::New => (),
                Admission::Conflict => return Err(Error::Conflict),
                Admission::Existing(id) => {
                    return Ok((
                        match request {
                            Request::Approve { .. } => Receipt::Approved(id),
                            Request::Queue { .. } => Receipt::Queued(id),
                            Request::Review => unreachable!(),
                        },
                        false,
                    ));
                }
            }
        }
        let scope = &self.identity.scope;
        let (content, digest): (String, String) = sqlx::query_as(
            "SELECT content::text,digest FROM irminsul.versions
             WHERE tenant_id=$1 AND project_id=$2 AND id=$3",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(version)
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(Error::NotFound)?;
        let active: Option<Active> = sqlx::query_as(
            "SELECT d.id,d.version_id,d.definition_digest,d.review_digest,v.content::text AS content
             FROM irminsul.deployments d JOIN irminsul.versions v
               ON (d.tenant_id,d.project_id,d.version_id)=(v.tenant_id,v.project_id,v.id)
             WHERE d.tenant_id=$1 AND d.project_id=$2 AND d.environment=$3 AND d.target=$4
               AND d.alias=$5 AND d.state='active'",
        ).bind(&scope.tenant).bind(&scope.project).bind(ENVIRONMENT).bind(pr::DEPLOYMENT).bind(ALIAS)
        .fetch_optional(&mut *self.tx).await?;
        let previous = active.as_ref().map(|old| Baseline {
            deployment: old.id,
            review_digest: &old.review_digest,
            version: Frozen {
                id: old.version_id,
                digest: &old.definition_digest,
                content: &old.content,
            },
        });
        let snapshot = definition::Snapshot::restore(scope, &content, &digest)?;
        if !snapshot.definition().skill_pins.is_empty() {
            self.require_active_skills(version, &digest).await?;
        }
        let skills = self
            .resolve_skills(&snapshot.definition().agent.spec)
            .await?;
        let review = publication::review_with_skills(
            &self.identity.scope,
            runtime,
            connection,
            Frozen {
                id: version,
                digest: &digest,
                content: &content,
            },
            previous,
            skills,
        )?;
        let scope = &self.identity.scope;
        let receipt = match request {
            Request::Review => Receipt::Review(review),
            Request::Approve {
                review_digest,
                expires_at,
                ..
            } => {
                if review_digest != review.digest() {
                    return Err(Error::Conflict);
                }
                if !(1..=253402300799).contains(&expires_at) {
                    return Err(Error::Forbidden);
                }
                let created = sqlx::query(
                    "INSERT INTO irminsul.approvals
                        (tenant_id,project_id,id,approved_by,version_id,definition_digest,
                         environment,target,alias,action,review_digest,expires_at)
                     SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,to_timestamp($12::bigint)
                     WHERE to_timestamp($12::bigint)>clock_timestamp()",
                )
                .bind(&scope.tenant)
                .bind(&scope.project)
                .bind(event)
                .bind(&self.identity.actor)
                .bind(version)
                .bind(&digest)
                .bind(ENVIRONMENT)
                .bind(pr::DEPLOYMENT)
                .bind(ALIAS)
                .bind(ACTION)
                .bind(review_digest)
                .bind(expires_at)
                .execute(&mut *self.tx)
                .await?;
                if created.rows_affected() != 1 {
                    return Err(Error::Forbidden);
                }
                Receipt::Approved(event)
            }
            Request::Queue { approval_id, .. } => {
                let deployment: Uuid = sqlx::query_scalar(
                    "INSERT INTO irminsul.deployments
                     (tenant_id,project_id,version_id,definition_digest,environment,target,alias,connection_id,
                      review_digest,manifest)
                     SELECT tenant_id,project_id,version_id,definition_digest,environment,target,alias,$11,
                            review_digest,$12 FROM irminsul.approvals
                     WHERE tenant_id=$1 AND project_id=$2 AND id=$3 AND approved_by=$4
                       AND version_id=$5 AND environment=$6 AND target=$7 AND alias=$8 AND action=$9
                       AND review_digest=$10 AND expires_at>clock_timestamp()
                     RETURNING id",
                ).bind(&scope.tenant).bind(&scope.project).bind(approval_id).bind(&self.identity.actor)
                .bind(version).bind(ENVIRONMENT).bind(pr::DEPLOYMENT).bind(ALIAS).bind(ACTION)
                .bind(review.digest()).bind(connection).bind(review.manifest())
                .fetch_optional(&mut *self.tx).await?.ok_or(Error::Forbidden)?;
                let job = sqlx::query(
                    "INSERT INTO irminsul.release_jobs
                     (tenant_id,project_id,id,deployment_id,approval_id,action,review_digest)
                     VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
                )
                .bind(&scope.tenant)
                .bind(&scope.project)
                .bind(event)
                .bind(deployment)
                .bind(approval_id)
                .bind(ACTION)
                .bind(review.digest())
                .execute(&mut *self.tx)
                .await?;
                if job.rows_affected() != 1 {
                    return Err(Error::Conflict);
                }
                let issued = sqlx::query(
                    "INSERT INTO irminsul.previews
                      (tenant_id,project_id,id,job_id,version_id,definition_digest,connection_id,subject_id,expires_at)
                     SELECT j.tenant_id,j.project_id,j.deployment_id,j.id,a.version_id,a.definition_digest,$4,'alice',
                       floor(extract(epoch FROM least(a.expires_at,j.queued_at+interval '15 minutes')))::bigint
                     FROM irminsul.release_jobs j JOIN irminsul.approvals a
                       ON (a.tenant_id,a.project_id,a.id)=(j.tenant_id,j.project_id,j.approval_id)
                     WHERE j.tenant_id=$1 AND j.project_id=$2 AND j.id=$3",
                ).bind(&scope.tenant).bind(&scope.project).bind(event).bind(connection)
                    .execute(&mut *self.tx).await?;
                if issued.rows_affected() != 1 {
                    return Err(Error::IncompleteWrite);
                }
                Receipt::Queued(event)
            }
        };
        Ok((receipt, true))
    }

    async fn publication_event(
        &mut self,
        event: Uuid,
        kind: &str,
        key: Option<Uuid>,
        version: Option<Uuid>,
        reason: &str,
        environment: &str,
    ) -> Result<(), Error> {
        let scope = &self.identity.scope;
        let result = sqlx::query(
            "INSERT INTO irminsul.audit_events
             (tenant_id,project_id,event_id,actor_id,service,event_type,version_id,environment,
              release_id,operation_id,reason_code,outcome)
             VALUES ($1,$2,$3,$4,'publisher',$5,$6,$7,$8,$9,$10,$11)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(event)
        .bind(&self.identity.actor)
        .bind(kind)
        .bind(version)
        .bind(environment)
        .bind(version.map(|_| event.to_string()))
        .bind(key.unwrap_or(event).to_string())
        .bind(reason)
        .bind(if reason == "authorized" {
            "accepted"
        } else {
            "denied"
        })
        .execute(&mut *self.tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.enqueue(event).await
    }
}
