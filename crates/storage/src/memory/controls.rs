//! Authenticated Studio controls. Only the confirmed preview receipt can
//! issue a mapping. The runtime cannot enroll a task using a supplied ID.
use crate::{Error, Identity, Role, ScopedTx, audit::Admission};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Handle {
    pub session_id: Uuid,
    pub generation: i64,
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub session_id: Uuid,
    pub generation: i64,
    pub receipt: Uuid,
    pub erased: bool,
}

pub struct Controls<'a> {
    pub pool: &'a PgPool,
    pub identity: &'a Identity,
}

impl ScopedTx {
    async fn memory_event(
        &mut self,
        kind: &str,
        reference: Option<Uuid>,
        outcome: &str,
    ) -> Result<(), Error> {
        let event = self.new_event_id().await?;
        let scope = &self.identity.scope;
        sqlx::query(
            "INSERT INTO irminsul.audit_events
             (tenant_id,project_id,event_id,actor_id,service,event_type,environment,memory_ref,
              memory_policy,reason_code,outcome,turn_count)
             VALUES ($1,$2,$3,$4,'api',$5,'sandbox',$6,'sandbox-v1',$7,$8,0)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(event)
        .bind(&self.identity.actor)
        .bind(kind)
        .bind(reference)
        .bind(if reference.is_some() {
            "owner_request"
        } else {
            "denied"
        })
        .bind(outcome)
        .execute(&mut *self.tx)
        .await?;
        self.enqueue(event).await
    }

    async fn finish_control<T>(mut self, kind: &str, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(e) = &result {
            if !matches!(
                e,
                Error::NotFound | Error::Conflict | Error::Forbidden | Error::InvalidKey
            ) {
                return result;
            }
            sqlx::query("ROLLBACK TO SAVEPOINT controls")
                .execute(&mut *self.tx)
                .await?;
            self.memory_event(kind, None, "denied").await?;
        }
        self.commit().await?;
        result
    }

    pub(crate) async fn verify_handle(
        &mut self,
        handle: Handle,
        version: Option<Uuid>,
        check_busy: bool,
    ) -> Result<Uuid, Error> {
        let scope = &self.identity.scope;
        let (reference, busy): (Uuid, bool) = sqlx::query_as(
            "SELECT audit_ref,coalesce(lease_until>clock_timestamp(),false)
             FROM irminsul.memory_sessions
             WHERE tenant_id=$1 AND project_id=$2 AND id=$3 AND subject_id=$4
               AND generation=$5 AND ($6::uuid IS NULL OR (version_id=$6 AND access_current))
               AND environment='sandbox' AND revoked_at IS NULL AND expires_at>clock_timestamp()
               AND last_active+make_interval(secs=>idle_seconds)>clock_timestamp()
             FOR UPDATE",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(handle.session_id)
        .bind(&self.identity.actor)
        .bind(handle.generation)
        .bind(version)
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(Error::NotFound)?;
        if check_busy && busy {
            return Err(Error::Conflict);
        }
        Ok(reference)
    }

    pub(crate) async fn issue_mapping(
        &mut self,
        handle: Handle,
        version: Uuid,
        task: &str,
        expires: i64,
    ) -> Result<(), Error> {
        let reference = self.verify_handle(handle, Some(version), false).await?;
        let scope = &self.identity.scope;
        let inserted = sqlx::query(
            "INSERT INTO irminsul.memory_bindings
             (tenant_id,project_id,session_id,generation,run_id,valid_until)
             SELECT a.tenant_id,a.project_id,s.id,s.generation,a.run_id,least(s.expires_at,to_timestamp($7::bigint))
             FROM irminsul.preview_activity a JOIN irminsul.memory_sessions s
               ON (s.tenant_id,s.project_id,s.subject_id,s.version_id)=(a.tenant_id,a.project_id,a.subject_id,a.version_id)
             WHERE a.tenant_id=$1 AND a.project_id=$2 AND a.subject_id=$3 AND a.task_id=$4
               AND a.kind='task_admitted' AND s.id=$5 AND s.generation=$6"
        ).bind(&scope.tenant).bind(&scope.project).bind(&self.identity.actor).bind(task)
          .bind(handle.session_id).bind(handle.generation).bind(expires).execute(&mut *self.tx).await?;
        if inserted.rows_affected() != 1 {
            return Err(Error::Forbidden);
        }
        self.memory_event("memory_bind", Some(reference), "bound")
            .await
    }

    async fn memory_receipt(&mut self, id: Uuid, handle: Option<Uuid>) -> Result<Receipt, Error> {
        let scope = &self.identity.scope;
        sqlx::query_as(
          "SELECT d.session_id,d.generation+1 AS generation,d.receipt,d.erased_at IS NOT NULL AS erased
           FROM irminsul.deletion_markers d JOIN irminsul.memory_sessions s
             ON (s.tenant_id,s.project_id,s.id)=(d.tenant_id,d.project_id,d.session_id)
           WHERE d.tenant_id=$1 AND d.project_id=$2 AND s.subject_id=$3 AND d.receipt=$4
             AND ($5::uuid IS NULL OR s.id=$5)"
        ).bind(&scope.tenant).bind(&scope.project).bind(&self.identity.actor).bind(id).bind(handle)
          .fetch_optional(&mut *self.tx).await?.ok_or(Error::NotFound)
    }
}

impl Controls<'_> {
    async fn begin(&self) -> Result<ScopedTx, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.require_role(Role::Author).await?;
        sqlx::query("SAVEPOINT controls")
            .execute(&mut *tx.tx)
            .await?;
        Ok(tx)
    }

    pub async fn start(&self, key: Uuid, version: Uuid) -> Result<Handle, Error> {
        let mut tx = self.begin().await?;
        let result = async {
            if key.is_nil() {
                return Err(Error::InvalidKey);
            }
            let connection = tx.connection_id("sandbox").await?.ok_or(Error::Forbidden)?;
            let id = tx.new_event_id().await?;
            let hash = Sha256::digest(version.as_bytes()).into();
            match tx.reserve("memory_start", &key.to_string(), &hash, id).await? {
                Admission::Conflict => Err(Error::Conflict),
                Admission::Existing(session_id) => {
                    let handle = Handle { session_id, generation: 1 };
                    tx.verify_handle(handle, Some(version), false).await?;
                    Ok(handle)
                }
                Admission::New => {
                    let p = &self.identity.scope;
                    let reference = sqlx::query_scalar(
                        "INSERT INTO irminsul.memory_sessions
                         (tenant_id,project_id,id,subject_id,environment,version_id,author_grant,connection_grant)
                         SELECT tenant_id,project_id,$3,$4,'sandbox',id,'author',$6 FROM irminsul.versions
                         WHERE tenant_id=$1 AND project_id=$2 AND id=$5 AND content #>> '{agent,spec,memory,mode}'='session'
                         RETURNING audit_ref"
                    ).bind(&p.tenant).bind(&p.project).bind(id).bind(&self.identity.actor).bind(version).bind(connection)
                      .fetch_optional(&mut *tx.tx).await?.ok_or(Error::NotFound)?;
                    tx.memory_event("memory_start", Some(reference), "enabled").await?;
                    Ok(Handle { session_id: id, generation: 1 })
                }
            }
        }.await;
        tx.finish_control("memory_start", result).await
    }

    pub async fn invalidate(
        &self,
        key: Uuid,
        handle: Handle,
        forget: bool,
    ) -> Result<Receipt, Error> {
        let kind = if forget {
            "memory_forget"
        } else {
            "memory_reset"
        };
        let mut tx = self.begin().await?;
        let result = async {
            if key.is_nil() {
                return Err(Error::InvalidKey);
            }
            let hash = Sha256::new()
                .chain_update(handle.session_id.as_bytes())
                .chain_update(handle.generation.to_be_bytes())
                .finalize()
                .into();
            let receipt = tx.new_event_id().await?;
            match tx.reserve(kind, &key.to_string(), &hash, receipt).await? {
                Admission::Conflict => Err(Error::Conflict),
                Admission::Existing(id) => tx.memory_receipt(id, Some(handle.session_id)).await,
                Admission::New => {
                    let reference = tx.verify_handle(handle, None, false).await?;
                    super::invalidate(&mut tx, handle.session_id, kind, Some(receipt))
                        .await
                        .map_err(|_| Error::IncompleteWrite)?;
                    tx.memory_event(kind, Some(reference), "invalidated")
                        .await?;
                    tx.memory_receipt(receipt, Some(handle.session_id)).await
                }
            }
        }
        .await;
        tx.finish_control(kind, result).await
    }

    pub async fn status(&self, session: Uuid, receipt: Uuid) -> Result<Receipt, Error> {
        let mut tx = self.begin().await?;
        let result = tx.memory_receipt(receipt, Some(session)).await;
        tx.finish_control("memory_status", result).await
    }
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    session_id: Uuid,
    generation: i64,
    version_id: Uuid,
    active: bool,
    expires_at: i64,
    receipt: Option<Uuid>,
    erased: bool,
}

impl Controls<'_> {
    pub async fn list(&self) -> Result<Vec<Summary>, Error> {
        let mut tx = self.begin().await?;
        let p = &self.identity.scope;
        let rows = sqlx::query_as(
            "SELECT s.id AS session_id,s.generation,s.version_id,
               (s.access_current AND s.revoked_at IS NULL AND s.expires_at>clock_timestamp()
                AND s.last_active+make_interval(secs=>s.idle_seconds)>clock_timestamp()) AS active,
               extract(epoch FROM least(s.expires_at,s.last_active+make_interval(secs=>s.idle_seconds)))::bigint AS expires_at,
               d.receipt,d.erased_at IS NOT NULL AS erased
             FROM irminsul.memory_sessions s LEFT JOIN LATERAL (
                SELECT receipt,erased_at FROM irminsul.deletion_markers m WHERE
                  (m.tenant_id,m.project_id,m.session_id)=(s.tenant_id,s.project_id,s.id)
                ORDER BY erased_at IS NULL DESC,generation DESC LIMIT 1
             ) d ON true
             WHERE s.tenant_id=$1 AND s.project_id=$2 AND s.subject_id=$3
             ORDER BY s.last_active DESC,s.id LIMIT 100"
        ).bind(&p.tenant).bind(&p.project).bind(&self.identity.actor).fetch_all(&mut *tx.tx).await?;
        tx.commit().await?;
        Ok(rows)
    }
}
