//! Join the original accepted receipt to its redacted runtime timeline.
//! The author cannot read runtime checkpoints or the audit stream.
use super::*;

#[derive(sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    pub event_id: Uuid,
    pub kind: String,
    pub step: Option<i32>,
    pub operation_id: Option<Uuid>,
    pub reason_code: String,
    pub outcome: String,
}

#[derive(sqlx::FromRow, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunDefinition {
    pub version: i64,
    pub agent: String,
    pub model: String,
    pub read_tool: Option<String>,
    pub memory: String,
}

#[derive(sqlx::FromRow, PartialEq)]
struct Receipt {
    #[sqlx(flatten)]
    definition: RunDefinition,
    preview_id: Uuid,
    task_id: String,
    run_id: Uuid,
    operation_id: Uuid,
}

pub struct RunAccess {
    receipt: Receipt,
    pin: PreviewPin,
    operation: Uuid,
    cancel: bool,
    replay: bool,
}

impl RunAccess {
    pub fn task_id(&self) -> &str {
        &self.receipt.task_id
    }
    pub fn run_id(&self) -> Uuid {
        self.receipt.run_id
    }
    pub fn pin(&self) -> &PreviewPin {
        &self.pin
    }
    pub fn into_definition(self) -> RunDefinition {
        self.receipt.definition
    }
    pub fn submission(&self) -> Uuid {
        self.receipt.operation_id
    }
    pub fn send_cancel(&self) -> bool {
        self.cancel && !self.replay
    }
}

impl ScopedTx {
    async fn receipt(&mut self, id: &str) -> Result<(Receipt, Binding), Error> {
        self.require_role(Role::Author).await?;
        if self.connection_id("sandbox").await?.is_none() {
            return Err(Error::Forbidden);
        }
        let scope = &self.identity.scope;
        let mut rows: Vec<Receipt> = sqlx::query_as(
            "SELECT t.preview_id,t.platform_task_id AS task_id,t.operation_id,a.run_id,v.version,
                   v.content #>> '{agent,metadata,name}' AS agent,
                   v.content #>> '{agent,spec,model,alias}' AS model,
                   CASE WHEN t.session_id IS NULL THEN 'task' ELSE 'session' END AS memory,
                   CASE WHEN json_array_length(v.content #> '{agent,spec,tools}')=1
                        THEN v.content #>> '{agent,spec,tools,0,name}' END AS read_tool
             FROM irminsul.preview_tasks t JOIN irminsul.preview_activity a
               ON (t.tenant_id,t.project_id,t.platform_task_id,t.actor_id)=
                  (a.tenant_id,a.project_id,a.task_id,a.subject_id)
             JOIN irminsul.versions v ON (v.tenant_id,v.project_id,v.id)=(a.tenant_id,a.project_id,a.version_id)
             WHERE t.tenant_id=$1 AND t.project_id=$2 AND t.actor_id=$3 AND a.kind='task_admitted'
               AND (t.platform_task_id=$4 OR a.run_id::text=$4)
               AND (t.session_id IS NULL OR EXISTS (
                 SELECT FROM irminsul.memory_bindings b
                 WHERE (b.tenant_id,b.project_id,b.session_id,b.generation,b.run_id)=
                       (t.tenant_id,t.project_id,t.session_id,t.generation,a.run_id)
                   AND irminsul.memory_current(b.tenant_id,b.project_id,b.run_id)
               )) LIMIT 2",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(&self.identity.actor)
        .bind(id)
        .fetch_all(&mut *self.tx)
        .await?;
        if rows.len() != 1 {
            return Err(Error::NotFound);
        }
        let receipt = rows.remove(0);
        let binding = self.preview_binding(Some(receipt.preview_id), None).await?;
        Ok((receipt, binding))
    }
}

impl PreviewStore<'_> {
    /// Admission commits before the gateway call. Replays only query status.
    pub async fn authorize_run(
        &self,
        id: &str,
        cancel: Option<Uuid>,
        sessions: bool,
    ) -> Result<RunAccess, Error> {
        let mut tx = self.begin().await?;
        let event = tx.new_event_id().await?;
        let result = async {
            let (receipt, binding) = tx.receipt(id).await?;
            if !sessions && receipt.definition.memory == "session" {
                return Err(Error::Forbidden);
            }
            let pin = binding.pin()?;
            let (operation, replay, kind) = if let Some(key) = cancel {
                if key.is_nil() {
                    return Err(Error::InvalidKey);
                }
                let digest = Sha256::digest(receipt.operation_id.as_bytes()).into();
                match tx
                    .reserve("preview_cancel", &key.to_string(), &digest, event)
                    .await?
                {
                    Admission::New => (event, false, "preview_cancel"),
                    Admission::Existing(op) => (op, true, "preview_cancel_lookup"),
                    Admission::Conflict => return Err(Error::Conflict),
                }
            } else {
                (event, false, "preview_status")
            };
            tx.preview_event(
                event,
                operation,
                Some(&binding),
                Some(&receipt.task_id),
                kind,
                "intent",
            )
            .await?;
            Ok(RunAccess {
                receipt,
                pin,
                operation,
                cancel: cancel.is_some(),
                replay,
            })
        }
        .await;
        tx.finish_preview(event, result).await
    }

    /// Recheck expiry, identity and binding after the gateway returns. A failed
    /// lookup or an unavailable outbox withholds the entire result.
    pub async fn finish_run(
        &self,
        access: &RunAccess,
        verified: bool,
    ) -> Result<Vec<Activity>, Error> {
        let mut tx = self.begin().await?;
        let result = async {
            let (receipt, binding) = tx.receipt(access.task_id()).await?;
            if receipt != access.receipt || binding.pin()? != access.pin {
                return Err(Error::Conflict);
            }
            let event = tx.new_event_id().await?;
            tx.preview_event(
                event,
                access.operation,
                Some(&binding),
                Some(&receipt.task_id),
                if access.cancel {
                    "preview_cancel_result"
                } else {
                    "preview_status_result"
                },
                if verified { "verified" } else { "unconfirmed" },
            )
            .await?;
            if !verified {
                return Ok(Vec::new());
            }
            let scope = &self.identity.scope;
            let rows: Vec<Activity> = sqlx::query_as(
                "SELECT event_id,kind,step,operation_id,reason_code,outcome
                 FROM irminsul.preview_activity
                 WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND task_id=$4
                   AND run_id=$5 AND version_id=$6 ORDER BY source_sequence LIMIT 17",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(&self.identity.actor)
            .bind(&receipt.task_id)
            .bind(receipt.run_id)
            .bind(access.pin.version_id)
            .fetch_all(&mut *tx.tx)
            .await?;
            // Five sandbox operations produce at most ten intent/result events,
            // plus admission, a possible cancellation request and a terminal event.
            if rows.len() > 16 || rows.first().is_none_or(|row| row.kind != "task_admitted") {
                return Err(Error::IncompleteWrite);
            }
            Ok(rows)
        }
        .await;
        tx.finish_preview(access.operation, result).await
    }
}
