//! Commit audit decisions before gateway dispatch or disclosure of runtime evidence.
//! The caller supplies trusted identifiers and performs all other policy checks.

use crate::{Error, Identity, Role, ScopedTx};
use sqlx::{PgPool, types::Uuid};

/// One source-ordered page of local runtime evidence. A page says nothing
/// about gateway charges or the completeness of external records.
/// Re-read from the beginning after task completion to verify a final history.
pub struct RuntimePage {
    pub events: Vec<crate::delivery::Event>,
    pub next_after: Option<i64>,
}

/// Read by the verified project, environment and platform task identity.
/// Each page checks the current auditor grant. Return nothing before the
/// access decision and its outbox row commit. Never log raw lookup strings.
pub async fn review_runtime(
    pool: &PgPool,
    reviewer: &Identity,
    environment: &str,
    task: &str,
    after: Option<i64>,
    limit: std::num::NonZeroU8,
) -> Result<RuntimePage, Error> {
    let mut tx = ScopedTx::begin(pool, reviewer).await?;
    let allowed = match tx.require_role(Role::Auditor).await {
        Ok(()) => true,
        Err(Error::Forbidden) => false,
        Err(error) => return Err(error),
    };
    let scope = &reviewer.scope;
    let limit = usize::from(limit.get());
    let mut events = if allowed {
        sqlx::query_as::<_, crate::delivery::Event>(
            "SELECT e.*, (extract(epoch FROM e.recorded_at) * 1000000)::bigint AS recorded_at_micros
             FROM irminsul.audit_events e
             WHERE tenant_id=$1 AND project_id=$2 AND environment=$3 AND task_id=$4
               AND service='agent-runtime' AND source_sequence>$5 AND irminsul.has_role('auditor')
             ORDER BY source_sequence LIMIT $6",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(environment)
        .bind(task)
        .bind(after.unwrap_or(0))
        .bind((limit + 1) as i64)
        .fetch_all(&mut *tx.tx)
        .await?
    } else {
        Vec::new()
    };
    let next_after = (events.len() > limit).then(|| events[limit - 1].source_sequence);
    events.truncate(limit);
    let first = events.first();
    let (reason, outcome) = match (allowed, first) {
        (false, _) => ("missing_role", "denied"),
        (true, None) => ("no_matching_events", "empty"),
        (true, Some(_)) => ("authorized", "read"),
    };
    let id = tx.new_event_id().await?;
    let result = sqlx::query(
        "INSERT INTO irminsul.audit_events
            (tenant_id,project_id,event_id,actor_id,service,event_type,environment,task_id,run_id,
             reason_code,outcome)
         SELECT $1,$2,$3,$4,'audit','runtime_evidence_read',$5,$6,$7,$8,$9
         WHERE NOT $10 OR irminsul.has_role('auditor')",
    )
    .bind(&scope.tenant)
    .bind(&scope.project)
    .bind(id)
    .bind(&reviewer.actor)
    .bind(first.and_then(|e| e.environment.as_deref()))
    .bind(first.and_then(|e| e.task_id.as_deref()))
    .bind(first.and_then(|e| e.run_id.as_deref()))
    .bind(reason)
    .bind(outcome)
    .bind(allowed)
    .execute(&mut *tx.tx)
    .await?;
    if result.rows_affected() != 1 {
        return Err(Error::IncompleteWrite);
    }
    tx.enqueue(id).await?;
    tx.commit().await?;
    if !allowed {
        return Err(Error::Forbidden);
    }
    Ok(RuntimePage { events, next_after })
}

#[derive(Clone, Copy)]
pub enum Action {
    TestSubmission,
    Registration,
}

impl Action {
    fn policy(self) -> (&'static str, &'static str, Role) {
        match self {
            Self::TestSubmission => ("api", "test_submission", Role::Author),
            Self::Registration => ("publisher", "registration", Role::Publisher),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Intent {
    pub action: Action,
    pub version_id: Uuid,
    /// Stable across retries of the same intended effect.
    pub operation_id: Uuid,
    /// Fingerprint of the complete request, including the pinned version.
    pub request_digest: [u8; 32],
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DispatchError {
    #[error("project access denied")]
    Forbidden,
    #[error("operation already admitted")]
    AlreadyAdmitted { event_id: Uuid },
    #[error("operation key reused for a different request")]
    Conflict,
    #[error("required audit storage unavailable")]
    Unavailable,
}

/// Send through a channel independent of the database. Never include the request or SQL error.
pub struct StorageOutage {
    pub operation_id: Uuid,
}

/// Run the callback only after a confirmed commit. A caller must reconcile an
/// existing admission by its reference, even if the first response was lost.
pub async fn dispatch<T>(
    pool: &PgPool,
    identity: &Identity,
    intent: Intent,
    alarm: impl FnOnce(StorageOutage),
    send: impl AsyncFnOnce() -> T,
) -> Result<T, DispatchError> {
    match admit(pool, identity, &intent).await {
        Ok(Admission::New) => Ok(send().await),
        Ok(Admission::Existing(event_id)) => Err(DispatchError::AlreadyAdmitted { event_id }),
        Ok(Admission::Conflict) => Err(DispatchError::Conflict),
        Err(Error::Forbidden) => Err(DispatchError::Forbidden),
        Err(_) => {
            alarm(StorageOutage {
                operation_id: intent.operation_id,
            });
            Err(DispatchError::Unavailable)
        }
    }
}

pub(crate) enum Admission {
    New,
    Existing(Uuid),
    Conflict,
}

async fn admit(pool: &PgPool, identity: &Identity, intent: &Intent) -> Result<Admission, Error> {
    let mut tx = ScopedTx::begin(pool, identity).await?;
    let (_, action, role) = intent.action.policy();
    let event_id = tx.new_event_id().await?;
    match tx.require_role(role).await {
        Ok(()) => {}
        Err(Error::Forbidden) => {
            tx.append_decision(event_id, intent, Decision::RoleDenied)
                .await?;
            tx.commit().await?;
            return Err(Error::Forbidden);
        }
        Err(error) => return Err(error),
    }
    let admission = tx
        .reserve(
            action,
            &intent.operation_id.to_string(),
            &intent.request_digest,
            event_id,
        )
        .await?;
    match admission {
        Admission::New => {
            tx.append_decision(event_id, intent, Decision::Authorized)
                .await?
        }
        Admission::Conflict => {
            tx.append_decision(event_id, intent, Decision::KeyConflict)
                .await?
        }
        Admission::Existing(_) => {}
    }
    tx.commit().await?;
    Ok(admission)
}

enum Decision {
    Authorized,
    KeyConflict,
    RoleDenied,
}

impl ScopedTx {
    pub(crate) async fn new_event_id(&mut self) -> Result<Uuid, Error> {
        Ok(sqlx::query_scalar("SELECT gen_random_uuid()")
            .fetch_one(&mut *self.tx)
            .await?)
    }

    pub(crate) async fn reserve(
        &mut self,
        action: &str,
        key: &str,
        digest: &[u8; 32],
        event_id: Uuid,
    ) -> Result<Admission, Error> {
        let scope = &self.identity.scope;
        let inserted = sqlx::query(
            "INSERT INTO irminsul.idempotency_records
                (tenant_id, project_id, actor_id, action, request_key, request_digest, response_ref)
             VALUES ($1, $2, $3, $4, $5, encode($6, 'hex'), $7)
             ON CONFLICT (tenant_id, project_id, actor_id, action, request_key) DO NOTHING",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&self.identity.actor)
        .bind(action)
        .bind(key)
        .bind(digest.as_slice())
        .bind(event_id.to_string())
        .execute(&mut *self.tx)
        .await?;
        if inserted.rows_affected() == 1 {
            return Ok(Admission::New);
        }

        // A competing insert may have committed while this transaction was waiting.
        let (matches, original): (bool, Uuid) = sqlx::query_as(
            "SELECT request_digest = encode($6, 'hex'), response_ref::uuid
             FROM irminsul.idempotency_records
             WHERE tenant_id = $1 AND project_id = $2 AND actor_id = $3
               AND action = $4 AND request_key = $5",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&self.identity.actor)
        .bind(action)
        .bind(key)
        .bind(digest.as_slice())
        .fetch_one(&mut *self.tx)
        .await?;
        Ok(if matches {
            Admission::Existing(original)
        } else {
            Admission::Conflict
        })
    }

    async fn append_decision(
        &mut self,
        event_id: Uuid,
        intent: &Intent,
        decision: Decision,
    ) -> Result<(), Error> {
        let (version_id, reason, outcome) = match decision {
            Decision::Authorized => (Some(intent.version_id), "authorized", "intent"),
            // Never resolve a resource supplied by an unauthorized actor.
            Decision::RoleDenied => (None, "missing_role", "denied"),
            Decision::KeyConflict => (None, "key_conflict", "denied"),
        };
        let scope = &self.identity.scope;
        let (service, action, _) = intent.action.policy();
        let event = sqlx::query(
            "INSERT INTO irminsul.audit_events
                (tenant_id, project_id, event_id, actor_id, service, event_type,
                 version_id, operation_id, reason_code, outcome)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(event_id)
        .bind(&self.identity.actor)
        .bind(service)
        .bind(action)
        .bind(version_id)
        .bind(intent.operation_id.to_string())
        .bind(reason)
        .bind(outcome)
        .execute(&mut *self.tx)
        .await?;
        if event.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.enqueue(event_id).await
    }

    pub(crate) async fn enqueue(&mut self, event_id: Uuid) -> Result<(), Error> {
        let scope = &self.identity.scope;
        let pending = sqlx::query(
            "INSERT INTO irminsul.outbox (tenant_id, project_id, event_id) VALUES ($1, $2, $3)",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(event_id)
        .execute(&mut *self.tx)
        .await?;
        if pending.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        Ok(())
    }
}
