//! Isolated Agent Gateway and a fixed, synchronous, read-only specialist.
//! The signed task and durable receipt are distinct from the parent run.
use super::{
    gateway::{Call, Reply, Request},
    studio::signed_rpc,
    *,
};
use a2a::{Failure, Ingress, Lookup, Parent, Submission};
use contracts::TaskStatus;
use ring::rand::{SecureRandom, SystemRandom};
use storage::workflows::Run;

struct Reviewer {
    pool: PgPool,
    request: Arc<Request>,
    child: Uuid,
}

fn failure(err: Error) -> Failure {
    match err {
        Error::Forbidden | Error::NotFound => Failure::Forbidden,
        _ => Failure::StorageUnavailable,
    }
}

impl Reviewer {
    async fn verify(
        &self,
        task: &str,
        subject: &str,
        expiry: i64,
    ) -> Result<(Store, Run), Failure> {
        let q = &self.request;
        if task != self.child.to_string() || subject != q.subject || expiry != q.expires_at {
            return Err(Failure::Forbidden);
        }
        let id = Identity {
            scope: pr::fixture_catalog().scope,
            actor: "workflow-runtime".into(),
        };
        let mut db = Store::begin(&self.pool, &id).await.map_err(failure)?;
        let run = db
            .lock(Some(q.run))
            .await
            .map_err(failure)?
            .ok_or(Failure::Forbidden)?;
        let version = db.version(run.version_id).await.map_err(failure)?;
        if run.fence != Some(q.attempt)
            || run.operation_id != q.operation
            || run.visit_id != q.visit
            || run.child_task != Some(self.child)
            || run.child_version != Some(workflow::fixture::SPECIALIST_VERSION)
            || run.subject != q.subject
            || run.task_id != q.task
            || run.version_id != q.version
            || run.node != q.node
            || run.reserved_tokens != Some(q.token_limit)
            || run.reserved_cost != Some(q.cost_limit)
            || run.lease_end != expiry
            || run.remaining_ms <= 0
            || run.lease_ms <= 0
            || db.cancelled(&run).await.map_err(failure)?
            || !db.can_delegate(subject).await.map_err(failure)?
            || db.grant(subject, "sandbox").await.map_err(failure)? != Some(version.connection_id)
        {
            return Err(Failure::Forbidden);
        }
        Ok((db, run))
    }
}

impl Ingress for Reviewer {
    async fn accept(&self, m: Submission) -> Result<Uuid, Failure> {
        let input = serde_json::to_vec(&self.request.input).map_err(|_| Failure::InvalidRequest)?;
        if m.operation_id != self.request.operation.to_string()
            || m.input.as_bytes() != input
            || self.request.scenario == "specialist-denied"
        {
            return Err(Failure::Forbidden);
        }
        let (db, r) = self
            .verify(&m.platform_task_id, &m.subject, m.expires_at)
            .await?;
        db.accept_specialist(&r, &self.request.input)
            .await
            .map_err(failure)
    }
    async fn task(&self, m: Lookup) -> Result<TaskStatus, Failure> {
        let (mut db, r) = self
            .verify(&m.platform_task_id, &m.subject, m.expires_at)
            .await?;
        if db.specialist_receipt(&r).await.map_err(failure)? != Some(m.runtime_task_id) {
            return Err(Failure::NotFound);
        }
        db.commit().await.map_err(failure)?;
        // The deterministic fixture completes at admission. A late cancel
        // cannot undo a completed review or authorize another call.
        let answer = if self.request.scenario == "specialist-invalid" {
            json!({"report":"incomplete","next":"publish"})
        } else {
            json!({"report":format!("Specialist reviewed PR {}. Check retry safety before merge.",self.request.input["number"])})
        };
        Ok(TaskStatus::Completed(answer.to_string()))
    }
    fn report(&self, reason: Failure) {
        eprintln!("private specialist request rejected {reason:?}")
    }
}

pub(super) async fn dispatch(pool: &PgPool, q: Request) -> Reply {
    let (Call::Specialist { version }, Some(child)) = (&q.call, q.child_task) else {
        return Reply::Denied;
    };
    if *version != workflow::fixture::SPECIALIST_VERSION
        || child.is_nil()
        || !q.context.is_null()
        || q.ordinal != 1
        || q.token_limit < 48
        || q.cost_limit < 48
    {
        return Reply::Denied;
    }
    let parent = Parent {
        task_id: q.task.clone(),
        run_id: q.run,
        version_id: q.version,
        visit_id: q.visit,
        operation_id: q.operation,
        attempt_id: q.attempt,
        depth: 1,
        tokens: q.token_limit,
        cost: q.cost_limit,
    };
    let metadata = json!({"caller":"agent-gateway","audience":"pr-reviewer","tenant":"demo",
        "project":"review","environment":"sandbox","deployment":"reviewer-private","subject":q.subject,
        "versionId":version,"platformTaskId":child,"expiresAt":q.expires_at,"parent":parent});
    let send = json!({"metadata":metadata,"message":{"role":"ROLE_USER","messageId":q.operation,
        "parts":[{"text":q.input.to_string()}]}});
    // An ephemeral key for this private gateway/receiver pair only.
    let mut key = [0u8; 32];
    if SystemRandom::new().fill(&mut key).is_err() {
        return Reply::Unavailable;
    }
    let lose = q.scenario == "specialist-unknown";
    let agent = a2a::specialist_fixture(
        parent,
        *version,
        key,
        Reviewer {
            pool: pool.clone(),
            request: Arc::new(q),
            child,
        },
    );
    let (id, _) = match signed_rpc(
        agent.clone(),
        &key,
        a2a::SPECIALIST_PATH,
        "SendMessage",
        send,
    )
    .await
    {
        Ok(result) => result,
        Err(Error::Forbidden) => return Reply::Denied,
        _ => return Reply::Unknown,
    };
    if lose {
        return Reply::Unknown;
    }
    let get = json!({"metadata":metadata,"id":id});
    match signed_rpc(agent, &key, a2a::SPECIALIST_PATH, "GetTask", get).await {
        Ok((receipt, TaskStatus::Completed(answer))) => Reply::Result {
            bytes: answer.into_bytes(),
            receipt,
            tokens: 48,
            cost: 48,
        },
        _ => Reply::Unknown,
    }
}
