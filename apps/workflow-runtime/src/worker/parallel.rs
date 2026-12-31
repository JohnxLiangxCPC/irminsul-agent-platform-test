use super::*;
use std::collections::BTreeMap;
use storage::workflows::{BranchIntent, BranchKey};
use tokio::task::JoinSet;
use workflow::Record;

// No sibling can start until the parent lease and every reservation and
// intent have committed. Only one worker can advance the parent checkpoint.
impl<G: Gateways> Runtime<G> {
    pub(super) async fn parallel(&self, mut db: Store, r: &Run, plan: Plan) -> Result<(), Error> {
        let intents: Vec<_> = plan
            .branches
            .iter()
            .map(|b| BranchIntent {
                name: b.name.clone(),
                reserve: b.reserve,
                gateway: if matches!(b.call, Call::Read { .. }) {
                    "mcp"
                } else {
                    "llm"
                },
            })
            .collect();
        let (parent, keys) = db.reserve_parallel(r, self.worker, &intents).await?;
        db.commit().await?;
        let Some((mut db, current, _)) = self.fenced(r, parent).await? else {
            return Ok(());
        };
        let scenario = db.scenario(&current).await?;
        db.commit().await?;
        let window =
            Duration::from_millis(current.remaining_ms.min(current.lease_ms).min(25_000) as u64);
        let deadline = tokio::time::Instant::now() + window;
        let mut pending = JoinSet::new();
        for (branch, key) in plan.branches.into_iter().zip(keys) {
            let gateway = self.gateway.clone();
            let request = Request {
                release: r.release().cloned().zip(self.published),
                subject: r.subject.clone(),
                task: r.task_id.clone(),
                child_task: None,
                expires_at: current.lease_end,
                run: r.run_id,
                version: r.version_id,
                visit: r.visit_id,
                operation: key.operation_id,
                attempt: key.attempt_id,
                node: r.node.clone(),
                branch: Some(branch.name.clone()),
                iteration: r.iteration,
                ordinal: 1,
                scenario: scenario.clone(),
                input: branch.input,
                context: Value::Null,
                call: branch.call,
                token_limit: branch.reserve.tokens,
                cost_limit: branch.reserve.cost,
            };
            pending.spawn(async move {
                let reply = tokio::time::timeout_at(deadline, gateway.dispatch(request))
                    .await
                    .unwrap_or(Reply::Unknown);
                (branch.name, key, branch.reserve, reply)
            });
        }
        let mut results = BTreeMap::new();
        loop {
            // A second worker may observe a stop, withdrawal or expired
            // lease during slow I/O. Check even when no reply arrives.
            let reply = tokio::select! {
                reply=pending.join_next()=>Some(reply),
                _=tokio::time::sleep(Duration::from_millis(200))=>None
            };
            let Some((mut db, current, s)) = self.fenced(r, parent).await? else {
                return Ok(());
            };
            let Some(reply) = reply else {
                db.commit().await?;
                continue;
            };
            let Some(Ok((name, key, reserve, reply))) = reply else {
                return self.stop(db, &current, hold(&current, "unresolved")).await;
            };
            let Some(Node::Parallel { branches, .. }) = s.graph().nodes.get(&r.node) else {
                return Err(Error::CorruptVersion);
            };
            let branch = branches.get(&name).ok_or(Error::CorruptVersion)?;
            let settled = settle(branch, &key, reserve, reply);
            let confirmed = match settled {
                Ok(value) => value,
                Err(reason) => return self.stop(db, &current, hold(&current, reason)).await,
            };
            db.record_branch(
                &current,
                &key,
                confirmed.outcome,
                confirmed.usage,
                confirmed.receipt,
            )
            .await?;
            match confirmed.result {
                Ok(record) => {
                    results.insert(name, record);
                }
                Err(reason) => {
                    let t = if reason == "invalid_result" {
                        hold(&current, reason)
                    } else {
                        failed(&current, reason)
                    };
                    return self.stop(db, &current, t).await;
                }
            }
            if pending.is_empty() {
                let Ok(output) = s.join(&r.node, &results) else {
                    return self
                        .stop(db, &current, hold(&current, "invalid_result"))
                        .await;
                };
                let mut next = plan.next;
                next.output = Some(json!(output));
                return db.advance(&current, next).await;
            }
            // Commit receipt and usage immediately. If this worker dies,
            // recovery can account for settled siblings without replay.
            db.commit().await?;
        }
    }
}

struct Confirmed {
    outcome: &'static str,
    receipt: Option<Uuid>,
    usage: Usage,
    result: Result<Record, &'static str>,
}

fn settle(
    branch: &workflow::Branch,
    key: &BranchKey,
    reserve: Usage,
    reply: Reply,
) -> Result<Confirmed, &'static str> {
    let (outcome, reason) = match reply {
        Reply::Unknown => return Err("unresolved"),
        Reply::Denied => ("denied", "gateway_denied"),
        Reply::Unavailable => ("unavailable", "gateway_unavailable"),
        Reply::NotStarted => ("not_started", "retry_limit"),
        Reply::Result {
            bytes,
            receipt,
            tokens,
            cost,
        } => {
            if receipt != key.attempt_id || receipt.is_nil() {
                return Err("unresolved");
            }
            if !(0..=reserve.tokens).contains(&tokens) || !(0..=reserve.cost).contains(&cost) {
                return Err("usage_invalid");
            }
            let result = branch.result(&bytes).map_err(|_| "invalid_result");
            return Ok(Confirmed {
                outcome: if result.is_ok() {
                    "completed"
                } else {
                    "invalid_result"
                },
                receipt: Some(receipt),
                usage: Usage { tokens, cost },
                result,
            });
        }
    };
    Ok(Confirmed {
        outcome,
        receipt: None,
        usage: Usage::default(),
        result: Err(reason),
    })
}
