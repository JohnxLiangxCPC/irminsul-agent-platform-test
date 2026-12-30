//! Private PR fixture composition. No live transport or publisher credentials.
use super::{Runtime, claim_pinned, service};
use celestia_client::{
    Access, Audience, Error, Grant, RuntimeClient, Transport,
    catalog::{
        Discovery,
        exchange::{Config, Exchange, Operation},
    },
};
use contracts::compatibility::{InferenceEvidence, Status};
use definition::{Limits, Policy, Snapshot};
use executor::{Action, Clock, Conversation, Journal, Outcome, Stop};
use std::time::Duration;
use storage::runtime::{Execution, Lease, Queue};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

const ALIAS: &str = "review-fast";
const CONTEXT_BYTES: usize = 64 * 1024;
const OUTPUT_RESERVE: usize = 4096;

struct Deadline(Instant);

impl Clock for Deadline {
    fn remaining(&self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }
}

fn classify(error: Error) -> Stop {
    match error {
        Error::ToolDenied => Stop::ToolDenied,
        Error::Denied | Error::Revoked => Stop::AccessDenied,
        Error::ContextLimit => Stop::ContextLimit,
        Error::Limit => Stop::PayloadLimit,
        Error::InvalidArguments => Stop::InvalidArguments,
        Error::Timeout | Error::Unavailable => Stop::Unconfirmed,
        Error::Binding | Error::NotFound | Error::Conflict | Error::Changed => Stop::BindingChanged,
        Error::Malformed | Error::Pagination | Error::Closed => Stop::MalformedReply,
    }
}

struct Turn<'a, T>(Exchange<'a, T>);

impl<T: Transport> Conversation for Turn<'_, T> {
    fn next(&self) -> Result<Action, Stop> {
        Ok(match self.0.next_operation().map_err(classify)? {
            Operation::Infer => Action::Model,
            Operation::Read { .. } => Action::Read,
        })
    }

    async fn dispatch(&mut self, window: Duration) -> Result<Option<String>, Stop> {
        let deadline = Instant::now() + window;
        let reply = timeout_at(deadline, self.0.step()).await;
        if Instant::now() >= deadline {
            return Err(Stop::Unconfirmed);
        }
        let result = reply.map_err(|_| Stop::Unconfirmed)?.map_err(classify)?;
        if result.as_ref().is_some_and(|s| s.len() > OUTPUT_RESERVE) {
            return Err(Stop::PayloadLimit);
        }
        Ok(result)
    }
}

async fn discover<T: Transport>(
    lease: &Lease,
    transport: T,
    deadline: &Deadline,
) -> Result<(RuntimeClient<T>, Discovery), Stop> {
    if lease.environment != "sandbox"
        || lease.deployment != a2a::DEPLOYMENT
        || lease.subject != "alice"
    {
        return Err(Stop::AccessDenied);
    }
    if deadline.remaining() <= Duration::from_millis(100) {
        return Err(Stop::Deadline);
    }
    let grant = Grant {
        access: Access {
            scope: service().scope,
            actor: lease.subject.clone(),
            environment: lease.environment.clone(),
            connection_ref: "sandbox".into(),
            revision: "gateway-v1".into(),
        },
        audience: Audience::Runtime,
        task_id: Some(lease.platform_task_id.clone()),
        expires_at: deadline.0,
    };
    let mut client = RuntimeClient::fixture(grant, transport).map_err(classify)?;
    client.set_evidence(
        ALIAS,
        &InferenceEvidence {
            delegated_access: Status::FixturePass,
            tool_calling: Status::FixturePass,
            ..Default::default()
        },
    );
    let until =
        (deadline.0 - Duration::from_millis(100)).min(Instant::now() + Duration::from_secs(10));
    let discovery = timeout_at(until, client.catalog().discover("engineering"))
        .await
        .map_err(|_| Stop::Deadline)?
        .map_err(|e| {
            if matches!(e, Error::Timeout | Error::Unavailable) {
                Stop::GatewayUnavailable
            } else {
                classify(e)
            }
        })?;
    Ok((client, discovery))
}

fn prepare<'a, T: Transport>(
    snapshot: &'a Snapshot,
    client: &'a RuntimeClient<T>,
    discovery: &'a Discovery,
    input: &str,
    project: &Policy,
) -> Result<(Turn<'a, T>, Limits), Stop> {
    let binding = snapshot
        .rebind(&service().scope, &discovery.catalog, &Policy::default())
        .map_err(|e| match e {
            definition::CompileError::SchemaChanged => Stop::BindingChanged,
            _ => Stop::AccessDenied,
        })?;
    let agent = &snapshot.definition().agent;
    let spec = &agent.spec;
    let [pin] = binding.tools.as_slice() else {
        return Err(Stop::BindingChanged);
    };
    if binding.model_alias != ALIAS
        || binding.connection_ref != "sandbox"
        || agent.metadata.name != a2a::AGENT
        || spec.memory.mode != "task"
        || pin.name != "github__read_pr"
        || pin.namespace != "engineering"
        || pin.target_id != "fixture-pr-read"
    {
        return Err(Stop::BindingChanged);
    }
    let tool = discovery
        .tools
        .iter()
        .find(|t| t.descriptor().name == pin.name)
        .ok_or(Stop::AccessDenied)?;
    let frozen = spec.limits;
    let limits = Limits {
        max_model_calls: frozen.max_model_calls.min(project.limits.max_model_calls),
        max_tool_calls: frozen.max_tool_calls.min(project.limits.max_tool_calls),
        max_wall_seconds: frozen.max_wall_seconds.min(project.limits.max_wall_seconds),
        max_tool_result_bytes: frozen
            .max_tool_result_bytes
            .min(project.limits.max_tool_result_bytes),
    };
    let config = Config {
        alias: ALIAS,
        max_output_tokens: spec.model.max_output_tokens.min(project.max_output_tokens),
        max_tool_result_bytes: limits.max_tool_result_bytes as usize,
        tools: vec![tool],
    };
    if config.max_output_tokens == 0 || config.max_tool_result_bytes == 0 {
        return Err(Stop::PayloadLimit);
    }
    let exchange = Exchange::new(client, config, &spec.instructions, input)
        .and_then(|e| e.bounded(CONTEXT_BYTES, OUTPUT_RESERVE))
        .map_err(classify)?;
    Ok((Turn(exchange), limits))
}

impl<S: Fn(a2a::Failure)> Runtime<S> {
    /// Drain at most one queued task using the synthetic gateways for this deployment.
    /// An answer is released only after its terminal transaction commits.
    pub async fn run_fixture(
        &self,
        worker: Uuid,
        transport: impl Transport,
        project: &Policy,
    ) -> Result<Option<Outcome>, storage::Error> {
        self.run(worker, transport, project)
            .await
            .inspect_err(|_| (self.security)(a2a::Failure::StorageUnavailable))
    }

    async fn run(
        &self,
        worker: Uuid,
        transport: impl Transport,
        project: &Policy,
    ) -> Result<Option<Outcome>, storage::Error> {
        let queue = Queue {
            pool: &self.pool,
            service: &service(),
        };
        // Sample before claiming so time spent acquiring and loading counts too.
        let started = Instant::now();
        let Some((mut lease, version)) = claim_pinned(&queue, worker).await? else {
            return Ok(None);
        };
        let project_ms = i64::from(project.limits.max_wall_seconds) * 1000 - lease.queued_ms;
        let deadline = Deadline(
            started + Duration::from_millis(lease.remaining_ms.min(project_ms).max(0) as u64),
        );
        let snapshot = Snapshot::restore(
            &queue.service.scope,
            version.content.get(),
            &version.reference.digest,
        )?;
        let resources = discover(&lease, transport, &deadline).await;
        let prepared = match &resources {
            Ok((client, discovery)) => prepare(&snapshot, client, discovery, &lease.input, project),
            Err(reason) => Err(*reason),
        };
        let mut journal = Execution::new(&queue, &mut lease);
        let result = match prepared {
            Ok((mut turn, limits)) => {
                executor::execute(&mut turn, &mut journal, &deadline, limits).await?
            }
            Err(reason) => {
                journal.finish(&Err(reason)).await?;
                Err(reason)
            }
        };
        Ok(Some(result))
    }
}
