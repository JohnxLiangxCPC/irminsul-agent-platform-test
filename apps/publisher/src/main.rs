//! Operator CLI for a single fixture project.
mod fixture;
use contracts::catalog::ProjectScope;
use serde_json::json;
use sqlx::PgPool;
use std::{env, net::SocketAddr};
use storage::{
    Identity,
    releases::{Receipt, ReleaseStore, Request},
};
use uuid::Uuid;

use publication::workflow::Change;

enum Command<'a> {
    Prepare(Uuid, Request<'a>),
    Dispatch(Uuid, bool),
    Workflow(Change, Option<(&'a str, i64, Uuid)>),
    WorkflowDispatch(Uuid, bool),
}

fn id(value: &str) -> Result<Uuid, &'static str> {
    value.parse().map_err(|_| "expected UUID")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["container"] {
        return container().await;
    }
    let command = match args.as_slice() {
        [mode, version] if mode == "review-workflow-fixture" => {
            Command::Workflow(id(version)?.into(), None)
        }
        [mode, version, source] if mode == "review-workflow-rollback-fixture" => Command::Workflow(
            Change {
                version: id(version)?,
                rollback: Some(id(source)?),
            },
            None,
        ),
        [mode, version, source, digest, expiry, key]
            if mode == "approve-workflow-rollback-fixture" =>
        {
            Command::Workflow(
                Change {
                    version: id(version)?,
                    rollback: Some(id(source)?),
                },
                Some((
                    digest,
                    expiry.parse().map_err(|_| "expected Unix expiry")?,
                    id(key)?,
                )),
            )
        }
        [mode, version, digest, expiry, key] if mode == "approve-workflow-fixture" => {
            Command::Workflow(
                id(version)?.into(),
                Some((
                    digest,
                    expiry.parse().map_err(|_| "expected Unix expiry")?,
                    id(key)?,
                )),
            )
        }
        [mode, job] if mode == "dispatch-workflow-fixture" || mode == "verify-workflow-fixture" => {
            Command::WorkflowDispatch(id(job)?, mode == "verify-workflow-fixture")
        }
        [mode, job] if mode == "dispatch-fixture" => Command::Dispatch(id(job)?, false),
        [mode, job] if mode == "dispatch-target-fixture" => Command::Dispatch(id(job)?, true),
        [mode, version] if mode == "review-fixture" => {
            Command::Prepare(id(version)?, Request::Review)
        }
        [mode, version, digest, expiry, key] if mode == "approve-fixture" => Command::Prepare(
            id(version)?,
            Request::Approve {
                key: id(key)?,
                review_digest: digest,
                expires_at: expiry.parse().map_err(|_| "expected Unix expiry")?,
            },
        ),
        [mode, version, approval, key] if mode == "queue-fixture" => Command::Prepare(
            id(version)?,
            Request::Queue {
                key: id(key)?,
                approval_id: id(approval)?,
            },
        ),
        _ => {
            return Err(
                "expected review-fixture VERSION, approve-fixture VERSION DIGEST EXPIRY KEY, queue-fixture VERSION APPROVAL KEY dispatch-fixture JOB dispatch-target-fixture JOB or a workflow fixture command",
            );
        }
    };
    let runtime: SocketAddr = env::var("IRMINSUL_RUNTIME_BIND")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|addr: &SocketAddr| addr.ip().is_loopback() && addr.port() != 0)
        .ok_or("expected configured loopback runtime")?;
    let identity = Identity {
        scope: ProjectScope {
            tenant: "demo".into(),
            project: "review".into(),
        },
        actor: "publisher".into(),
    };
    let pool =
        PgPool::connect(&env::var("DATABASE_URL").map_err(|_| "missing publisher database")?)
            .await
            .map_err(|_| "publisher database unavailable")?;
    let store = ReleaseStore {
        pool: &pool,
        identity: &identity,
        runtime,
    };
    let workflow_target = || {
        let address = env::var("IRMINSUL_TARGET_RUNTIME_BIND")
            .ok()
            .and_then(|s| s.parse::<SocketAddr>().ok())
            .filter(|a| a.ip().is_loopback() && a.port() != 0 && *a != runtime)
            .ok_or("missing separate workflow target")?;
        Ok::<_, &'static str>(publisher::workflow_target(address))
    };
    let (version, request) = match command {
        Command::Workflow(version, approval) => {
            let target = workflow_target()?;
            let result = if let Some((digest, expires, key)) = approval {
                let job = store
                    .approve_workflow(version, &target, digest, expires, key)
                    .await
                    .map_err(|_| "workflow approval denied")?;
                json!({"jobId":job,"status":"queued"})
            } else {
                let review = store
                    .review_workflow(version, &target)
                    .await
                    .map_err(|_| "workflow review unavailable")?;
                json!({"manifest":review.manifest(),"reviewDigest":review.digest()})
            };
            println!("{result}");
            return Ok(());
        }
        Command::Prepare(version, request) => (version, request),
        Command::Dispatch(job, _) | Command::WorkflowDispatch(job, _) => {
            let public = !matches!(command, Command::Dispatch(_, false));
            let environment = if public {
                publication::promotion::ENV
            } else {
                publication::ENVIRONMENT
            };
            use storage::releases::rollout::Progress;
            let address = env::var("IRMINSUL_MOCK_MANAGEMENT_BIND")
                .ok()
                .and_then(|v| v.parse().ok())
                .ok_or("missing mock management address")?;
            let access = |actor: &str| celestia_client::Access {
                scope: identity.scope.clone(),
                actor: actor.into(),
                environment: environment.into(),
                connection_ref: environment.into(),
                revision: "gateway-v1".into(),
            };
            let client = fixture::client(address, access(&identity.actor))
                .map_err(|_| "invalid mock management binding")?;
            let state = if public {
                let addr = env::var("IRMINSUL_MOCK_AGENT_BIND")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or("missing mock agent")?;
                let smoke =
                    fixture::smoke(addr, access("smoke")).map_err(|_| "invalid smoke binding")?;
                if let Command::WorkflowDispatch(_, verify) = command {
                    let t = workflow_target()?;
                    if verify {
                        let pin = publisher::verify_workflow(&store, &client, job, &t, &smoke)
                            .await
                            .map_err(|_| "workflow registration not verified")?;
                        println!("{}", json!({"status":"active","pin":pin}));
                        return Ok(());
                    }
                    publisher::run_workflow(&store, &client, job, &t, &smoke).await
                } else {
                    let target = publication::promotion::FixtureTarget::new(
                        env::var("IRMINSUL_TARGET_RUNTIME_BIND")
                            .ok()
                            .and_then(|s| s.parse().ok())
                            .ok_or("missing target runtime")?,
                    );
                    publisher::run_target(&store, &client, job, &target, &smoke).await
                }
            } else {
                publisher::run_fixture(&store, &client, job).await
            }
            .map_err(|err| match err {
                storage::Error::Conflict => "busy job or stale review",
                storage::Error::Forbidden | storage::Error::NotFound => {
                    "missing job, access or valid approval"
                }
                _ => {
                    eprintln!("publisher storage alarm for {job}");
                    "publisher storage or integrity failure"
                }
            })?;
            let status = match state {
                Progress::Completed => "completed",
                Progress::Preview => "preview",
                Progress::Pending => "pending",
                Progress::Blocked => "blocked",
                Progress::Unknown => "unknown",
                Progress::Continue => return Err("unfinished rollout"),
            };
            println!("{}", json!({"jobId":job,"status":status}));
            return Ok(());
        }
    };
    let receipt = store.apply(version, request).await.map_err(|e| match e {
        storage::Error::Conflict => "review or request conflict",
        storage::Error::Forbidden | storage::Error::NotFound => {
            "missing version, access or valid approval"
        }
        storage::Error::Definition(_) => "unsupported frozen candidate",
        _ => "publisher storage or integrity failure",
    })?;
    let output = match receipt {
        Receipt::Review(review) => {
            json!({"manifest":review.manifest(),"reviewDigest":review.digest()})
        }
        Receipt::Approved(approval) => json!({"approvalId":approval}),
        Receipt::Queued(job) => json!({"jobId":job,"status":"queued"}),
    };
    println!("{output}");
    Ok(())
}

async fn container() -> Result<(), &'static str> {
    use std::time::Duration;
    use tokio::signal::unix::{SignalKind, signal};
    let pool = storage::deployment::connect("publisher").await?;
    let identity = Identity {
        scope: ProjectScope {
            tenant: "demo".into(),
            project: "review".into(),
        },
        actor: "publisher".into(),
    };
    let mut term = signal(SignalKind::terminate()).map_err(|_| "shutdown signal")?;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    // The signed fixture manifest advertises the approved virtual runtime
    // binding. Only the mock management transport receives publisher calls.
    let store = ReleaseStore {
        pool: &pool,
        identity: &identity,
        runtime: SocketAddr::from(([127, 0, 0, 1], 8320)),
    };
    storage::deployment::secret("management")?;
    loop {
        tokio::select! { _=term.recv()=>return Ok(()), _=tick.tick()=>() }
        if !storage::deployment::ready(&pool).await {
            continue;
        }
        let Ok(next) = store.next_private().await else {
            continue;
        };
        std::fs::write("/tmp/heartbeat", b"ready").map_err(|_| "heartbeat unavailable")?;
        if let Some(job) = next {
            let access = celestia_client::Access {
                scope: identity.scope.clone(),
                actor: identity.actor.clone(),
                environment: publication::ENVIRONMENT.into(),
                connection_ref: publication::ENVIRONMENT.into(),
                revision: "gateway-v1".into(),
            };
            if let Ok(client) = fixture::container(access).await
                && publisher::run_fixture(&store, &client, job).await.is_err()
            {
                eprintln!("publisher dispatch unavailable");
            }
        }
    }
}
