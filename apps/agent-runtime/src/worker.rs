//! Signed PR fixture composition. No live transport or publisher credentials.
use super::{FixtureEnvironment, Runtime, claim_pinned, service};
use axum::http::Request;
use celestia_client::{
    Access, Audience, Error, Gateway, Grant, Reply, RuntimeClient, Transport,
    catalog::{
        Discovery,
        exchange::{Config, Exchange, Operation},
    },
};
use contracts::compatibility::{InferenceEvidence, Status};
use definition::{Limits, Policy, Snapshot};
use executor::{Action, Clock, Conversation, Journal, Outcome, Stop};
use std::time::Duration;
use storage::runtime::{Execution, Lease, Queue, RunSkills};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

const ALIAS: &str = "review-fast";
const CONTEXT_BYTES: usize = 64 * 1024;
const OUTPUT_RESERVE: usize = 4096;

// Check again at the transport boundary. A cancellation can arrive while
// the exchange is listing schemas between the committed intent and a call.
struct Guard<'a, T> {
    queue: &'a Queue<'a>,
    alarm: &'a (dyn Fn(a2a::Failure) + Sync),
    run: Uuid,
    owner: Uuid,
    epoch: i64,
    history: Option<&'a crate::history::History<'a>>,
    skills: Option<&'a RunSkills>,
    transport: T,
}

impl<T: Transport + Sync> Transport for Guard<'_, T> {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        mut request: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        if let Some(history) = self.history
            && gateway == Gateway::Llm
            && request.uri().path() == "/v1/chat/completions"
        {
            history.enrich(request.body_mut()).await?;
        }
        match self
            .queue
            .active_with_skills(self.run, self.owner, self.epoch, self.skills)
            .await
        {
            Ok(true) if Instant::now() < grant.expires_at => {
                self.transport.send(grant, gateway, request).await
            }
            Ok(_) => Err(Error::Denied),
            Err(_) => {
                (self.alarm)(a2a::Failure::StorageUnavailable);
                Err(Error::Unavailable)
            }
        }
    }
}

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
        Error::Timeout | Error::Unavailable | Error::RateLimited => Stop::Unconfirmed,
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
    let approved = match lease.environment.as_str() {
        "sandbox" => lease.deployment == a2a::DEPLOYMENT,
        contracts::pr::TARGET_ENV => lease.deployment.parse::<Uuid>().is_ok(),
        _ => false,
    };
    if !approved || lease.subject != "alice" {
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
            connection_ref: lease.environment.clone(),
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

async fn prepare<'a, T: Transport>(
    snapshot: &'a Snapshot,
    client: &'a RuntimeClient<T>,
    discovery: &'a Discovery,
    input: &str,
    project: &Policy,
    skills: Option<&RunSkills>,
    queue: &Queue<'_>,
) -> Result<(Turn<'a, T>, Limits), Stop> {
    let fixture = Policy {
        allow_session: project.allow_session,
        ..Policy::default()
    };
    let binding = snapshot
        .rebind_with_skills(
            &service().scope,
            &discovery.catalog,
            if skills.is_some() { project } else { &fixture },
            skills.map_or(&[], RunSkills::releases),
        )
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
        || binding.connection_ref != client.catalog().access().environment
        || agent.metadata.name != a2a::AGENT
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
    let instructions =
        match skills {
            Some(cache) => Some(cache.instructions(queue, snapshot).await.map_err(
                |e| match e {
                    storage::Error::Forbidden => Stop::AccessDenied,
                    _ => Stop::GatewayUnavailable,
                },
            )?),
            None => None,
        };
    let exchange = Exchange::new(
        client,
        config,
        instructions.as_deref().unwrap_or(&spec.instructions),
        input,
    )
    .and_then(|e| e.bounded(CONTEXT_BYTES, OUTPUT_RESERVE))
    .map_err(classify)?;
    Ok((Turn(exchange), limits))
}

impl<S: Fn(a2a::Failure) + Sync> Runtime<S> {
    /// Drain at most one queued task using the synthetic gateways for this deployment.
    /// An answer is released only after its terminal transaction commits.
    pub async fn run_fixture(
        &self,
        worker: Uuid,
        transport: impl Transport + Sync,
        project: &Policy,
    ) -> Result<Option<Outcome>, storage::Error> {
        self.run_configured(
            worker,
            transport,
            project,
            None,
            FixtureEnvironment::Sandbox,
        )
        .await
    }

    /// The published fixture never accepts a session handle or memory key.
    pub async fn run_target_fixture(
        &self,
        worker: Uuid,
        transport: impl Transport + Sync,
        project: &Policy,
    ) -> Result<Option<Outcome>, storage::Error> {
        self.run_configured(worker, transport, project, None, FixtureEnvironment::Target)
            .await
    }

    /// Supply independent key custody and a local classifier for the sandbox.
    pub async fn run_session_fixture(
        &self,
        worker: Uuid,
        transport: impl Transport + Sync,
        project: &Policy,
        key: &storage::memory::ContentKey,
        review: memory::Reviewer,
    ) -> Result<Option<Outcome>, storage::Error> {
        self.run_configured(
            worker,
            transport,
            project,
            Some((key, review)),
            FixtureEnvironment::Sandbox,
        )
        .await
    }

    async fn run_configured(
        &self,
        worker: Uuid,
        transport: impl Transport + Sync,
        project: &Policy,
        memory: Option<(&storage::memory::ContentKey, memory::Reviewer)>,
        environment: FixtureEnvironment,
    ) -> Result<Option<Outcome>, storage::Error> {
        match self
            .run(worker, transport, project, memory, environment)
            .await
        {
            Err(storage::Error::Cancelled) => Ok(Some(Err(Stop::Cancelled))),
            Err(e) => {
                if !matches!(e, storage::Error::StaleRevision) {
                    (self.security)(a2a::Failure::StorageUnavailable);
                }
                Err(e)
            }
            outcome => outcome,
        }
    }

    async fn run(
        &self,
        worker: Uuid,
        transport: impl Transport + Sync,
        project: &Policy,
        memory: Option<(&storage::memory::ContentKey, memory::Reviewer)>,
        environment: FixtureEnvironment,
    ) -> Result<Option<Outcome>, storage::Error> {
        let queue = Queue {
            pool: &self.pool,
            service: &service(),
        };
        if let Some((key, review)) = memory {
            use memory::MemoryStore;
            let store = storage::memory::Sessions {
                pool: &self.pool,
                service: queue.service,
                key,
                review,
                alarm: || eprintln!("memory storage unavailable"),
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| storage::Error::IncompleteWrite)?
                .as_secs() as i64;
            store
                .expire_batch(now)
                .await
                .map_err(|_| storage::Error::IncompleteWrite)?;
            store
                .erase_batch()
                .await
                .map_err(|_| storage::Error::IncompleteWrite)?;
        }
        queue.recover_in(environment).await?;
        // Sample before claiming so time spent acquiring and loading counts too.
        let started = Instant::now();
        let Some((mut lease, version)) = claim_pinned(&queue, worker, environment).await? else {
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
        let history = if snapshot.definition().agent.spec.memory.mode == "session" {
            let Some((key, review)) = memory.filter(|_| project.allow_session) else {
                Execution::new(&queue, &mut lease)
                    .finish(&Err(Stop::AccessDenied))
                    .await?;
                return Ok(Some(Err(Stop::AccessDenied)));
            };
            let store = storage::memory::Sessions {
                pool: &self.pool,
                service: queue.service,
                key,
                review,
                alarm: || eprintln!("memory storage unavailable"),
            };
            let scope = store
                .resolve(&lease, version.reference.agent_id)
                .await
                .map_err(|_| storage::Error::IncompleteWrite)?;
            scope.map(|scope| crate::history::History { store, scope })
        } else {
            None
        };
        let skills = match queue.load_skills(&lease, &snapshot).await {
            Ok(skills) => skills,
            Err(storage::Error::Forbidden) => {
                Execution::new(&queue, &mut lease)
                    .finish(&Err(Stop::AccessDenied))
                    .await?;
                return Ok(Some(Err(Stop::AccessDenied)));
            }
            Err(err) => return Err(err),
        };
        let transport = Guard {
            skills: skills.as_ref(),
            history: history.as_ref(),
            queue: &queue,
            alarm: &self.security,
            run: lease.run_id,
            owner: lease.lease_owner,
            epoch: lease.lease_epoch,
            transport,
        };
        let resources = discover(&lease, transport, &deadline).await;
        let prepared = match &resources {
            Ok((client, discovery)) => {
                prepare(
                    &snapshot,
                    client,
                    discovery,
                    &lease.input,
                    project,
                    skills.as_ref(),
                    &queue,
                )
                .await
            }
            Err(reason) => Err(*reason),
        };
        let mut journal = Execution::new(&queue, &mut lease).with_skills(skills.as_ref());
        let result = match prepared {
            Ok((mut turn, limits)) => {
                executor::execute(&mut turn, &mut journal, &deadline, limits).await?
            }
            Err(reason) => {
                journal.finish(&Err(reason)).await?;
                Err(reason)
            }
        };
        if let (Some(history), Ok(answer)) = (&history, &result) {
            history.record(&lease.input, answer).await?;
        }
        Ok(Some(result))
    }
}
