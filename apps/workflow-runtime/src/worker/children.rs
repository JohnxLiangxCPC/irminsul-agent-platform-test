use super::*;
use crate::plan::ChildPlan;
use storage::workflows::Child;

impl<G: Gateways> Runtime<G> {
    pub(super) async fn invoke(
        &self,
        mut db: Store,
        r: &Run,
        mut p: Plan,
        call: ChildPlan,
    ) -> Result<(), Error> {
        if r.depth >= 2 || r.release().is_some() {
            return db.advance(r, failed(r, "child_depth")).await;
        }
        let (s, b, _) = match self.restore(&mut db, call.version, &r.subject, true).await {
            Ok(v) if v.0.digest() == call.digest => v,
            Ok(_)
            | Err(
                Error::NotFound | Error::CorruptVersion | Error::Forbidden | Error::Definition(_),
            ) => {
                return db.advance(r, failed(r, "child_unavailable")).await;
            }
            Err(e) => return Err(e),
        };
        let entry = &s.graph().entry;
        if s.result(entry, p.input.to_string().as_bytes()).is_err() {
            return db.advance(r, failed(r, "child_input")).await;
        }
        if let Some(id) = r.child_run {
            let child = db.lock(Some(id)).await?.ok_or(Error::NotFound)?;
            if child.version_id != call.version
                || child.subject != r.subject
                || child.depth != r.depth + 1
                || child.root_task != r.root_task
                || r.state != "waiting"
                || db.input(&child).await? != p.input
            {
                return Err(Error::Conflict);
            }
            if child.active() {
                return db.commit().await;
            }
            if child.state != "succeeded" {
                let t = match child.state.as_str() {
                    "review_required" => hold(r, "child_review"),
                    "cancelled" => Transition::stop(r, "cancelled", "cancel"),
                    "timed_out" => Transition::stop(r, "timed_out", "deadline"),
                    _ => failed(r, "child_failed"),
                };
                return db.advance(r, t).await;
            }
            let rows = db.outputs(&child, &[child.visit_id]).await?;
            let output = &rows.first().ok_or(Error::CorruptVersion)?.2;
            if !matches!(s.graph().nodes.get(&child.node), Some(Node::Output { .. }))
                || s.answer(output.to_string().as_bytes()).is_err()
            {
                return db.advance(r, hold(r, "invalid_result")).await;
            }
            p.next.reason = "child_completed";
            p.next.output = Some(output.clone());
            return db.advance(r, p.next).await;
        }
        if r.state == "waiting" {
            return Err(Error::CorruptVersion);
        }
        if let Some(reason) = p.blocked_reason {
            return db.advance(r, hold(r, reason)).await;
        }
        let limits = b.deployment.limits;
        let attempts = limits.max_attempts.min(
            call.limits
                .max_attempts
                .saturating_sub(r.attempts as u32 + 1),
        );
        if attempts == 0 {
            return db.advance(r, hold(r, "attempt_limit")).await;
        }
        let tokens = limits
            .max_tokens
            .min(call.limits.max_tokens.saturating_sub(r.tokens as u32));
        let cost = limits.max_cost_units.unwrap_or_default().min(
            call.limits
                .max_cost_units
                .unwrap_or_default()
                .saturating_sub(r.cost as u32),
        );
        db.reserve(
            r,
            Intent {
                worker: self.worker,
                child_version: None,
                gateway: None,
                reserve: Usage::default(),
            },
        )
        .await?;
        let locked = db.lock(Some(r.run_id)).await?.ok_or(Error::NotFound)?;
        db.start_child(
            &locked,
            Child {
                version: call.version,
                entry: entry.clone(),
                input: p.input,
                seconds: limits.max_seconds,
                attempts: attempts as i32,
                tokens: tokens as i32,
                cost: i64::from(cost),
            },
        )
        .await
    }
}
