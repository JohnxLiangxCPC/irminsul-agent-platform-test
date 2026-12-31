//! Private Agent Gateway double for an isolated workflow installation.
//! The API has no signer, task listener or workflow database credentials.
//! All RPCs use the authenticated binding, including cancellation and lookup.
use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use contracts::TaskStatus;
use ring::hmac;
use std::time::{SystemTime, UNIX_EPOCH};
use storage::workflows::{Candidate, Task};
use tower::ServiceExt;

fn now() -> Result<i64, Error> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Forbidden)?
        .as_secs() as i64)
}

async fn rpc(
    listener: Router,
    key: &[u8; 32],
    task: &Task,
    method: &str,
    mut params: Value,
) -> Result<(Uuid, TaskStatus), Error> {
    let expiry = if method == "SendMessage" {
        task.expires_at
    } else {
        now()? + 120
    };
    params["metadata"] = json!({"caller":"agent-gateway","audience":"workflow-runtime",
        "tenant":"demo","project":"review","environment":"sandbox","deployment":"workflow-private",
        "subject":task.author,"versionId":task.candidate,"platformTaskId":task.task_id,"expiresAt":expiry});
    signed_rpc(listener, key, "/a2a/workflow", method, params).await
}

pub(super) async fn signed_rpc(
    listener: Router,
    key: &[u8; 32],
    path: &'static str,
    method: &str,
    params: Value,
) -> Result<(Uuid, TaskStatus), Error> {
    let rpc = params["metadata"]["platformTaskId"]
        .as_str()
        .ok_or(Error::InvalidKey)?;
    let expected = if method == "SendMessage" {
        None
    } else {
        Some(serde_json::from_value(params["id"].clone()).map_err(|_| Error::InvalidKey)?)
    };
    let body = json!({"jsonrpc":"2.0","id":rpc,"method":method,"params":params}).to_string();
    let signed = format!("POST {path}\nA2A-Version: 1.0\n{body}");
    let mac = hex::encode(
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), signed.as_bytes()).as_ref(),
    );
    let req = Request::post(path)
        .header("authorization", format!("Fixture-HMAC {mac}"))
        .header("a2a-version", "1.0")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .map_err(|_| Error::InvalidKey)?;
    let response = listener
        .oneshot(req)
        .await
        .expect("infallible fixture router");
    if response.status() != StatusCode::OK {
        return Err(match response.status() {
            StatusCode::CONFLICT => Error::Conflict,
            s if s.is_server_error() => Error::SourceUnavailable,
            _ => Error::Forbidden,
        });
    }
    let bytes = to_bytes(response.into_body(), 512 * 1024)
        .await
        .map_err(|_| Error::SourceUnavailable)?;
    a2a::workflow_reply(&bytes, rpc, expected).map_err(|_| Error::CorruptVersion)
}

impl<G: Gateways> Runtime<G> {
    async fn register_candidate(&self, db: &mut Store, c: &Candidate) -> Result<bool, Error> {
        let auth = self.gateway.authority();
        if !matches!(c.author.as_str(), "author" | "alice")
            || db.grant(&c.author, &auth.catalog.connection_ref).await? != Some(c.connection_id)
        {
            return Ok(false);
        }
        let current = match db.workflow_skills(c.candidate, true).await {
            Ok(skills) => skills,
            Err(Error::Definition(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let Ok(draft) = workflow::Draft::parse(c.document.to_string().as_bytes()) else {
            return Ok(false);
        };
        let Ok((s, b)) = draft.compile(
            &Environment {
                scope: &self.id.scope,
                catalog: &auth.catalog,
                schemas: &auth.schemas,
                policy: &auth.policy,
            },
            current.releases(),
        ) else {
            return Ok(false);
        };
        if s.digest() != c.digest || (s.delegates() && !db.can_delegate(&c.author).await?) {
            return Ok(false);
        }
        match self.check_children(db, &s, &c.author).await {
            Ok(()) => {}
            Err(
                Error::CorruptVersion | Error::Forbidden | Error::NotFound | Error::Definition(_),
            ) => return Ok(false),
            Err(e) => return Err(e),
        }
        // Each simulated private node restores the exact image against its
        // own fixture configuration before this registration is acknowledged.
        let portable = portable(&s);
        let mut nodes = Vec::new();
        if portable {
            for node in contracts::rollout::NODES {
                let peer = workflow::fixture::Authority::fixture();
                let restored = Snapshot::restore(
                    s.canonical(),
                    s.digest(),
                    &Environment {
                        scope: &self.id.scope,
                        catalog: &peer.catalog,
                        schemas: &peer.schemas,
                        policy: &peer.policy,
                    },
                );
                if !matches!(restored,Ok((_,ref pinned)) if pinned==&b) {
                    return Ok(false);
                }
                nodes.push(
                    json!({"node":node,"revision":c.revision,"digest":s.digest(),"accepted":true}),
                );
            }
        }
        db.register(
            c.candidate,
            Version {
                subject: c.author.clone(),
                graph: s.canonical().to_vec(),
                digest: c.digest.clone(),
                binding: binding(&b),
                connection_id: c.connection_id,
            },
        )
        .await?;
        if portable && let Some(profile) = auth.read_profile(workflow::fixture::IMAGE) {
            db.private_checks(c.candidate, &profile, s.delegates(), json!(nodes))
                .await?;
        }
        Ok(true)
    }

    /// Serialize the delivery receipt separately from the run. A crash after
    /// signed admission reconciles the existing task instead of creating a run.
    pub async fn studio(self: &Arc<Self>, key: [u8; 32]) -> Result<bool, Error> {
        let mut db = self.begin().await?;
        if let Some(c) = db.candidate().await? {
            let ok = self.register_candidate(&mut db, &c).await?;
            db.acknowledge(c.candidate, ok).await?;
            return Ok(true);
        }
        let mut staged = false;
        if let Some(e) = db.next_event().await? {
            let input = match self.restore(&mut db, e.candidate, &e.author, true).await {
                Ok((s, _, _)) => s
                    .result(&s.graph().entry, &e.body)
                    .ok()
                    .map(|record| json!(record))
                    .filter(|v| !super::unsupported_text(v)),
                Err(
                    Error::Forbidden
                    | Error::Definition(_)
                    | Error::CorruptVersion
                    | Error::NotFound,
                ) => None,
                Err(err) => return Err(err),
            };
            db.stage_event(e, input).await?;
            staged = true;
            db = self.begin().await?;
        }
        let Some(task) = db.task().await? else {
            db.commit().await?;
            return Ok(staged);
        };
        let result = self.forward(&mut db, &task, key).await;
        match result {
            Ok((run, phase, view)) => db.project(&task, run, phase, view).await?,
            Err(
                Error::Definition(_) | Error::Forbidden | Error::NotFound | Error::CorruptVersion,
            ) => db.project(&task, task.run_id, "failed", None).await?,
            Err(e) => return Err(e),
        }
        Ok(true)
    }

    async fn forward(
        self: &Arc<Self>,
        db: &mut Store,
        t: &Task,
        key: [u8; 32],
    ) -> Result<(Option<Uuid>, &'static str, Option<Value>), Error> {
        let (_, b, _) = self.restore(db, t.candidate, &t.author, false).await?;
        let agent = a2a::workflow_fixture(t.candidate, key, ingress::Private(self.clone()));
        let id = match t.run_id.or(db.admitted(t).await?) {
            Some(run) => run,
            None if t.cancelling => return Ok((None, "cancelled", None)),
            None if now()? >= t.expires_at => return Ok((None, "timed_out", None)),
            None => {
                let (id,_)=rpc(agent,&key,t,"SendMessage",json!({"message":{
                    "role":"ROLE_USER","messageId":t.task_id,"parts":[{"text":t.input.to_string()}]}})).await?;
                if db.admitted(t).await? != Some(id) {
                    return Err(Error::Conflict);
                }
                return Ok((Some(id), "working", None));
            }
        };
        let method = if t.cancelling {
            "CancelTask"
        } else {
            "GetTask"
        };
        let (_, answer) = rpc(agent, &key, t, method, json!({"id":id})).await?;
        let r = db.lock(Some(id)).await?.ok_or(Error::NotFound)?;
        if r.subject != t.author
            || r.version_id != t.candidate
            || r.task_id != t.task_id.to_string()
        {
            return Err(Error::Forbidden);
        }
        let (snapshot, _, _) = self.restore(db, t.candidate, &t.author, true).await?;
        let phase = match (&answer, r.state.as_str()) {
            (TaskStatus::Completed(_), "succeeded") => "succeeded",
            (TaskStatus::Cancelled, "cancelled") => "cancelled",
            (TaskStatus::ReviewRequired, "review_required") => "review_required",
            (TaskStatus::Failed, "timed_out") => "timed_out",
            (TaskStatus::Failed, "rejected") => "rejected",
            (TaskStatus::Failed, "failed") => "failed",
            // The run can advance between GetTask and the checkpoint lock.
            (TaskStatus::Working | TaskStatus::Submitted, _) => "working",
            _ => return Err(Error::CorruptVersion),
        };
        let mut activity = json!({"revision":r.revision,"visits":db.history(&r).await?,
            "limits":b.deployment.limits,"remainingMs":r.remaining_ms.max(0)});
        if snapshot.graph().calls_workflow() {
            activity["children"] = json!(db.child_history(&r).await?);
        }
        if let TaskStatus::Completed(text) = answer {
            let result = json!(
                snapshot
                    .answer(text.as_bytes())
                    .map_err(|_| Error::CorruptVersion)?
            );
            let rows = db.outputs(&r, &[r.visit_id]).await?;
            if rows.first().map(|x| &x.2) != Some(&result) {
                return Err(Error::CorruptVersion);
            }
            activity["result"] = result;
        }
        Ok((Some(id), phase, Some(activity)))
    }
}
