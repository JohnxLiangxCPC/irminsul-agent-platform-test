mod children;
mod parallel;
use super::{
    gateway::{Call, Reply, Request},
    plan::{Cursor, Local, Plan},
    *,
};
use std::time::Duration;
use storage::workflows::{Intent, Run, Transition, Usage};
use workflow::{Node, Visit};

fn hold(r: &Run, reason: &'static str) -> Transition {
    Transition::stop(r, "review_required", reason)
}
fn failed(r: &Run, reason: &'static str) -> Transition {
    Transition::stop(r, "failed", reason)
}

pub(super) fn expired(r: &Run) -> Option<Transition> {
    if r.remaining_ms <= 0 {
        Some(Transition::stop(r, "timed_out", "deadline"))
    } else if r.fence.is_some() && r.lease_ms <= 0 {
        Some(hold(r, "unresolved"))
    } else {
        None
    }
}

impl<G: Gateways> Runtime<G> {
    pub(super) async fn stop(&self, mut db: Store, r: &Run, t: Transition) -> Result<(), Error> {
        let operations = if r.child_run.is_some() {
            db.stop_descendants(r, t.state, t.reason).await?
        } else if r.parallel {
            db.pending_operations(r).await?
        } else if r.fence.is_some() {
            vec![r.operation_id]
        } else {
            vec![]
        };
        db.advance(r, t).await?;
        for operation in operations {
            self.gateway.cancel(operation)
        }
        Ok(())
    }

    async fn withdrawn(&self, mut db: Store, r: &Run) -> Result<(), Error> {
        db.skill_event(r, None).await?;
        // Never retry a request whose acceptance may have raced withdrawal.
        let t = expired(r).unwrap_or_else(|| {
            if r.fence.is_some() {
                hold(r, "unresolved")
            } else {
                failed(r, "skill_unavailable")
            }
        });
        self.stop(db, r, t).await
    }

    /// Returns false when there is no due work in this project.
    pub async fn tick(&self) -> Result<bool, Error> {
        let result = self.step().await;
        if result.is_err() {
            self.gateway.alarm()
        }
        result
    }

    async fn step(&self) -> Result<bool, Error> {
        let mut db = self.begin().await?;
        let Some(r) = db.lock_due(None, self.published.is_some()).await? else {
            db.commit().await?;
            return Ok(false);
        };
        // Preserve denial evidence even if the lease expired during a restart.
        if r.skill_revoked {
            self.withdrawn(db, &r).await?;
            return Ok(true);
        }
        if let Some(t) = expired(&r) {
            self.stop(db, &r, t).await?;
            return Ok(true);
        }
        if db.cancelled(&r).await? {
            self.stop(db, &r, Transition::stop(&r, "cancelled", "cancel"))
                .await?;
            return Ok(true);
        }
        let mut p = match self.plan(&mut db, &r).await {
            Ok(p) => p,
            Err(Error::Definition(_)) => {
                self.withdrawn(db, &r).await?;
                return Ok(true);
            }
            Err(e) => {
                let t = match e {
                    Error::Forbidden | Error::CorruptVersion => failed(&r, "authorization"),
                    Error::NotFound => failed(&r, "binding_unavailable"),
                    other => return Err(other),
                };
                db.advance(&r, t).await?;
                return Ok(true);
            }
        };
        if let Some(child) = p.child.take() {
            return self.invoke(db, &r, p, child).await.map(|()| true);
        }
        if r.state == "waiting" {
            // A resume consumes the original visit, without another attempt.
            db.advance(&r, p.next).await?;
            return Ok(true);
        }
        if let Some(reason) = p.blocked_reason {
            db.advance(&r, hold(&r, reason)).await?;
            return Ok(true);
        }
        if !p.branches.is_empty() {
            self.parallel(db, &r, p).await?;
            return Ok(true);
        }
        let gateway = match p.call {
            Some(Call::Read { .. } | Call::Write { .. }) => Some("mcp"),
            Some(Call::Specialist { .. }) => Some("agent"),
            Some(_) => Some("llm"),
            None => None,
        };
        let attempt = db
            .reserve(
                &r,
                Intent {
                    child_version: match p.call {
                        Some(Call::Specialist { version }) => Some(version),
                        _ => None,
                    },
                    worker: self.worker,
                    gateway,
                    reserve: p.reserve,
                },
            )
            .await?;
        let Some(call) = p.call.clone() else {
            // No external I/O. Local intent and decision commit together.
            let locked = db.lock(Some(r.run_id)).await?.ok_or(Error::NotFound)?;
            if let Some(digest) = p.approval {
                db.open_approval(
                    &locked,
                    &digest,
                    p.input["draft"].as_str().ok_or(Error::NotFound)?,
                    p.next.backoff_ms,
                )
                .await?;
            }
            p.next.usage = Some(Usage::default());
            db.advance(&locked, p.next).await?;
            return Ok(true);
        };
        if matches!(call, Call::Write { .. }) {
            db.consume(&r, attempt).await?;
        }
        db.commit().await?;
        let Some((mut db, current, _)) = self.fenced(&r, attempt).await? else {
            return Ok(true);
        };
        if let Call::Write { digest, .. } = &call
            && !db.write_allowed(&current, digest).await?
        {
            self.stop(db, &current, failed(&current, "authorization"))
                .await?;
            return Ok(true);
        }
        let scenario = db.scenario(&current).await?;
        db.commit().await?;
        let request = Request {
            branch: None,
            release: r.release().cloned().zip(self.published),
            ordinal: current.ordinal,
            scenario,
            subject: r.subject.clone(),
            task: r.task_id.clone(),
            child_task: current.child_task,
            expires_at: current.lease_end,
            run: r.run_id,
            version: r.version_id,
            visit: r.visit_id,
            operation: r.operation_id,
            attempt,
            node: r.node.clone(),
            iteration: r.iteration,
            input: p.input.take(),
            context: p.context.take(),
            call,
            token_limit: p.reserve.tokens,
            cost_limit: p.reserve.cost,
        };
        let window = current.remaining_ms.min(current.lease_ms).min(25_000);
        let pending = tokio::time::timeout(
            Duration::from_millis(window as u64),
            self.gateway.dispatch(request),
        );
        tokio::pin!(pending);
        let reply = loop {
            tokio::select! {
                result=&mut pending=>break result.unwrap_or(Reply::Unknown),
                _=tokio::time::sleep(Duration::from_millis(200)), if current.depth>0=>{
                    let Some((db,_,_))=self.fenced(&r,attempt).await? else{return Ok(true)};
                    db.commit().await?;
                }
            }
        };
        let Some((mut db, current, s)) = self.fenced(&r, attempt).await? else {
            return Ok(true);
        };
        if current.child_task.is_some() {
            let receipt = db.specialist_receipt(&current).await?;
            let valid = match &reply {
                Reply::Result { receipt: id, .. } => Some(*id) == receipt,
                _ => receipt.is_none(),
            };
            if !valid {
                self.stop(db, &current, hold(&current, "unresolved"))
                    .await?;
                return Ok(true);
            }
        }
        let t = Self::resolve(&s, &current, p, reply);
        if matches!(t.reason, "unresolved" | "usage_invalid") {
            self.stop(db, &current, t).await?;
        } else {
            db.advance(&current, t).await?
        }
        Ok(true)
    }

    async fn plan(&self, db: &mut Store, r: &Run) -> Result<Plan, Error> {
        let (s, mut b, skills) = self
            .restore_bound(db, r.version_id, &r.subject, true, r.release())
            .await?;
        if let (Some(attempts), Some(tokens), Some(cost)) = (r.attempt_cap, r.token_cap, r.cost_cap)
        {
            let limits = &mut b.deployment.limits;
            limits.max_attempts = limits.max_attempts.min(attempts as u32);
            limits.max_tokens = limits.max_tokens.min(tokens as u32);
            limits.max_cost_units =
                Some(limits.max_cost_units.unwrap_or_default().min(cost as u32));
        }
        let cursor: Cursor =
            serde_json::from_value(r.cursor.clone()).map_err(|_| Error::NotFound)?;
        let mut local = Local::default();
        match s.graph().nodes.get(&r.node) {
            Some(Node::Input { .. }) => local.input = Some(db.input(r).await?),
            Some(Node::HumanApproval { .. }) => {
                if !db.approver(r).await? {
                    return Err(Error::Forbidden);
                }
                if r.state == "waiting" {
                    local.response = db.response(r).await?
                }
            }
            _ => {}
        }
        let mut path = Vec::new();
        for (id, node, value) in db.outputs(r, &cursor.path).await? {
            let output = serde_json::from_value(value).map_err(|_| Error::NotFound)?;
            path.push(Visit { id, node, output });
        }
        let mut plan =
            Plan::build(&s, &b, r, cursor, &path, local, &skills).map_err(|_| Error::NotFound)?;
        if let Some(Node::Skill { binding, .. }) = s.graph().nodes.get(&r.node) {
            db.skill_event(r, Some(&binding.name)).await?;
        }
        if let Some(Call::Write { digest, .. }) = &plan.call
            && !db.write_allowed(r, digest).await?
        {
            return Err(Error::Forbidden);
        }
        plan.blocked_reason = plan.blocked(r, &b);
        Ok(plan)
    }

    async fn fenced(
        &self,
        r: &Run,
        attempt: Uuid,
    ) -> Result<Option<(Store, Run, Snapshot)>, Error> {
        let mut db = self.begin().await?;
        let current = db.lock(Some(r.run_id)).await?.ok_or(Error::NotFound)?;
        if current.release() != r.release()
            || current.revision != r.revision
            || current.fence != Some(attempt)
            || current.visit_id != r.visit_id
        {
            db.commit().await?;
            return Ok(None);
        }
        if (current.depth > 0 || current.parallel || current.child_task.is_some())
            && db.cancelled(&current).await?
        {
            self.stop(
                db,
                &current,
                Transition::stop(&current, "cancelled", "cancel"),
            )
            .await?;
            return Ok(None);
        }
        if current.skill_revoked {
            self.withdrawn(db, &current).await?;
            return Ok(None);
        }
        if let Some(t) = expired(&current) {
            self.stop(db, &current, t).await?;
            return Ok(None);
        }
        match self
            .restore_bound(&mut db, r.version_id, &r.subject, true, r.release())
            .await
        {
            Ok((s, _, _)) => Ok(Some((db, current, s))),
            Err(Error::Definition(_)) => {
                self.withdrawn(db, &current).await?;
                Ok(None)
            }
            Err(Error::Forbidden | Error::CorruptVersion) => {
                let t = if current.operation_id == current.run_id {
                    hold(&current, "unresolved")
                } else {
                    failed(&current, "authorization")
                };
                self.stop(db, &current, t).await?;
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    fn resolve(s: &Snapshot, r: &Run, mut p: Plan, reply: Reply) -> Transition {
        let mut t = match reply {
            Reply::Unknown => return hold(r, "unresolved"),
            Reply::Denied => failed(r, "gateway_denied"),
            Reply::Unavailable => failed(r, "gateway_unavailable"),
            Reply::NotStarted if r.ordinal < p.retry.max_attempts as i32 => {
                let mut retry = Transition::stop(r, "retry_wait", "not_started");
                retry.backoff_ms = p.retry.backoff_ms;
                retry
            }
            Reply::NotStarted => failed(r, "retry_limit"),
            Reply::Result {
                bytes,
                receipt,
                tokens,
                cost,
            } => {
                if receipt.is_nil()
                    || !(0..=p.reserve.tokens).contains(&tokens)
                    || !(0..=p.reserve.cost).contains(&cost)
                {
                    return hold(r, "usage_invalid");
                }
                let mut next = if p.result(s, r, &bytes).is_err()
                    || p.next.output.as_ref().is_some_and(super::unsupported_text)
                {
                    hold(r, "invalid_result")
                } else {
                    p.next
                };
                next.receipt = Some(receipt);
                next.usage = Some(Usage { tokens, cost });
                return next;
            }
        };
        t.usage = Some(Usage::default());
        t
    }
}
