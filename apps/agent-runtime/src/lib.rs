//! Composition root for the private, single-deployment fixture.
mod history;
mod worker;
use a2a::{Failure, Ingress};
use contracts::catalog::ProjectScope;
use sqlx::PgPool;
use storage::{
    Identity,
    runtime::{Queue, Submission},
};
use uuid::Uuid;

pub fn service() -> Identity {
    Identity {
        scope: ProjectScope {
            tenant: "demo".into(),
            project: "review".into(),
        },
        actor: "agent-runtime".into(),
    }
}

pub struct Runtime<S> {
    pub pool: PgPool,
    pub security: S,
}

impl<S: Fn(Failure) + Send + Sync + 'static> Ingress for Runtime<S> {
    async fn accept(&self, message: a2a::Submission) -> Result<Uuid, Failure> {
        let queue = Queue {
            pool: &self.pool,
            service: &service(),
        };
        let request = Submission {
            environment: "sandbox".into(),
            deployment: a2a::DEPLOYMENT.into(),
            agent: a2a::AGENT.into(),
            version_id: message.version_id,
            platform_task_id: message.platform_task_id,
            subject: message.subject,
            operation_id: message.operation_id,
            input: message.input,
            expires_at: message.expires_at,
        };
        queue
            .admit(&request)
            .await
            .map(|ids| ids.runtime_task_id)
            .map_err(|e| match e {
                storage::Error::Forbidden => Failure::Forbidden,
                storage::Error::Conflict => Failure::Conflict,
                _ => Failure::StorageUnavailable,
            })
    }

    async fn task(&self, request: a2a::Lookup) -> Result<contracts::TaskStatus, Failure> {
        let queue = Queue {
            pool: &self.pool,
            service: &service(),
        };
        let task = storage::runtime::TaskRef {
            environment: "sandbox".into(),
            deployment: a2a::DEPLOYMENT.into(),
            version_id: request.version_id,
            subject: request.subject,
            platform_task_id: request.platform_task_id,
            runtime_task_id: request.runtime_task_id,
            expires_at: request.expires_at,
        };
        queue
            .task(&task, request.cancel)
            .await
            .map_err(|e| match e {
                storage::Error::NotFound => Failure::NotFound,
                storage::Error::Forbidden => Failure::Forbidden,
                _ => Failure::StorageUnavailable,
            })
    }

    fn report(&self, reason: Failure) {
        (self.security)(reason)
    }
}

/// Run one bounded unit of work under a lease. A worker must still fence every
/// durable transition and record an intent before any external operation.
/// Never return a result from a worker that lost ownership while it was busy.
pub async fn execute_one<T>(
    pool: &PgPool,
    worker: Uuid,
    work: impl AsyncFnOnce(&mut storage::runtime::Lease, storage::drafts::Version) -> T,
) -> Result<Option<(storage::runtime::Lease, T)>, storage::Error> {
    let identity = service();
    let queue = Queue {
        pool,
        service: &identity,
    };
    let Some((mut lease, version)) = claim_pinned(&queue, worker).await? else {
        return Ok(None);
    };
    let result = work(&mut lease, version).await;
    queue.renew(&mut lease).await?;
    Ok(Some((lease, result)))
}

async fn claim_pinned(
    queue: &Queue<'_>,
    worker: Uuid,
) -> Result<Option<(storage::runtime::Lease, storage::drafts::Version)>, storage::Error> {
    let Some(mut lease) = queue.claim(worker).await? else {
        return Ok(None);
    };
    let version = storage::drafts::DraftStore {
        pool: queue.pool,
        identity: queue.service,
    }
    .version(lease.version_id)
    .await?;
    queue.renew(&mut lease).await?;
    Ok(Some((lease, version)))
}
