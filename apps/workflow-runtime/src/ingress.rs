use super::*;
use a2a::{Failure, Ingress, Lookup, Submission};
use contracts::TaskStatus;
use storage::workflows::{Admission, Transition};

pub(super) struct Private<G>(pub Arc<Runtime<G>>);

fn failure(e: Error) -> Failure {
    match e {
        Error::NotFound => Failure::NotFound,
        Error::Conflict => Failure::Conflict,
        Error::Definition(_) | Error::Forbidden | Error::CorruptVersion => Failure::Forbidden,
        _ => Failure::StorageUnavailable,
    }
}

async fn deny(mut db: Store, id: Uuid, f: Failure) -> Failure {
    let reason = match f {
        Failure::InvalidRequest => "invalid_input",
        Failure::Conflict => "conflict",
        Failure::NotFound => "missing_task",
        _ => "authorization",
    };
    if db.unbound(id, reason).await.is_err() || db.commit().await.is_err() {
        return Failure::StorageUnavailable;
    }
    f
}

impl<G: Gateways> Ingress for Private<G> {
    async fn accept(&self, m: Submission) -> Result<Uuid, Failure> {
        let mut db = self.0.begin().await.map_err(failure)?;
        let (s, b, _) = match self
            .0
            .restore_bound(&mut db, m.version_id, &m.subject, true, m.release.as_ref())
            .await
        {
            Ok(pair) => pair,
            Err(e) => return Err(deny(db, m.version_id, failure(e)).await),
        };
        if let Err(e) = self.0.check_children(&mut db, &s, &m.subject).await {
            return Err(deny(db, m.version_id, failure(e)).await);
        }
        let entry = &s.graph().entry;
        let Ok(input) = s.result(entry, m.input.as_bytes()) else {
            return Err(deny(db, m.version_id, Failure::InvalidRequest).await);
        };
        let input = json!(input);
        if unsupported_text(&input) {
            return Err(deny(db, m.version_id, Failure::InvalidRequest).await);
        }
        let target = m
            .release
            .as_ref()
            .map(|_| self.0.target())
            .transpose()
            .map_err(failure)?;
        let id = match db
            .admit_bound(
                Admission {
                    version: m.version_id,
                    subject: &m.subject,
                    task: &m.platform_task_id,
                    message: &m.operation_id,
                    input,
                    entry,
                    seconds: b.deployment.limits.max_seconds,
                    expires_at: m.expires_at,
                },
                m.release.as_ref().zip(target.as_ref()),
            )
            .await
        {
            Ok(id) => id,
            Err(Error::Forbidden) => return Err(deny(db, m.version_id, Failure::Forbidden).await),
            Err(Error::Conflict) => return Err(deny(db, m.version_id, Failure::Conflict).await),
            Err(e) => return Err(failure(e)),
        };
        db.commit().await.map_err(failure)?;
        Ok(id)
    }

    async fn task(&self, m: Lookup) -> Result<TaskStatus, Failure> {
        let mut db = self.0.begin().await.map_err(failure)?;
        let Some(r) = db
            .lock(Some(m.runtime_task_id))
            .await
            .map_err(failure)?
            .filter(|r| {
                r.depth == 0
                    && r.release() == m.release.as_ref()
                    && r.subject == m.subject
                    && r.task_id == m.platform_task_id
                    && r.version_id == m.version_id
            })
        else {
            return Err(deny(db, m.version_id, Failure::NotFound).await);
        };
        let (snapshot, _, _) = match self
            .0
            .restore_bound(&mut db, m.version_id, &m.subject, true, m.release.as_ref())
            .await
        {
            Ok(value) => value,
            Err(e) => return Err(deny(db, m.version_id, failure(e)).await),
        };
        if r.active() {
            let t = worker::expired(&r).or_else(|| {
                m.cancel
                    .then(|| Transition::stop(&r, "cancelled", "cancel"))
            });
            if let Some(t) = t {
                let state = t.state;
                self.0.stop(db, &r, t).await.map_err(failure)?;
                return Ok(match state {
                    "cancelled" => TaskStatus::Cancelled,
                    "review_required" => TaskStatus::ReviewRequired,
                    _ => TaskStatus::Failed,
                });
            }
        }
        let status = match r.state.as_str() {
            "ready" if r.revision == 0 => TaskStatus::Submitted,
            "ready" | "running" | "retry_wait" | "waiting" => TaskStatus::Working,
            "succeeded" => {
                let rows = db.outputs(&r, &[r.visit_id]).await.map_err(failure)?;
                let Some((_, _, output)) = rows.first() else {
                    return Err(deny(db, m.version_id, Failure::Conflict).await);
                };
                let text = output.to_string();
                if !matches!(
                    snapshot.graph().nodes.get(&r.node),
                    Some(workflow::Node::Output { .. })
                ) || snapshot.answer(text.as_bytes()).is_err()
                {
                    return Err(deny(db, m.version_id, Failure::Conflict).await);
                }
                TaskStatus::Completed(text)
            }
            "cancelled" => TaskStatus::Cancelled,
            "review_required" => TaskStatus::ReviewRequired,
            _ => TaskStatus::Failed,
        };
        db.control(
            &r,
            if m.cancel {
                "cancel_terminal"
            } else {
                "lookup"
            },
        )
        .await
        .map_err(failure)?;
        db.commit().await.map_err(failure)?;
        Ok(status)
    }

    fn report(&self, reason: Failure) {
        if matches!(reason, Failure::StorageUnavailable) {
            self.0.gateway.alarm()
        } else {
            eprintln!("private workflow request rejected {reason:?}")
        }
    }
}
