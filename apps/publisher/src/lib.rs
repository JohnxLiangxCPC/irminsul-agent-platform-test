//! Compose the scoped release store with a publisher-only gateway transport.
use celestia_client::{Error as GatewayError, PublisherClient, Transport, UserClient};
use contracts::rollout::{Registration, ReleasePin, WORKFLOW, workflow_card};
use publication::workflow::Target;

#[derive(Clone, Copy)]
enum Route<'a> {
    Preview,
    Agent(&'a FixtureTarget),
    Workflow(&'a Target),
}

use publication::{
    ENVIRONMENT,
    promotion::{ENV, FixtureTarget},
    rollout::Phase,
};
use storage::{
    Error,
    releases::{
        ReleaseStore,
        rollout::{Attempt, Claim, Observation, Progress},
    },
};
use uuid::Uuid;

async fn request<T: Transport>(
    client: &PublisherClient<T>,
    job: Uuid,
    a: &Attempt,
    route: Route<'_>,
) -> Result<Registration, GatewayError> {
    let key = job.to_string();
    if a.reconcile() {
        return match a.registration_id() {
            Some(id) => client.registration(id).await,
            None => client.by_operation(&key).await,
        };
    }
    let id = || a.registration_id().ok_or(GatewayError::Binding);
    match a.phase() {
        Phase::Register => {
            let (name, digest) = a.candidate();
            client
                .register_fixture(
                    name.as_str().ok_or(GatewayError::Binding)?,
                    digest.as_str().ok_or(GatewayError::Binding)?,
                    &key,
                )
                .await
        }
        Phase::Validate => {
            let card;
            let observed = match route {
                Route::Preview => &a.manifest()["agentCard"],
                Route::Agent(t) => {
                    card = contracts::pr::fixture_card(t.address, a.version());
                    &card
                }
                Route::Workflow(t) => {
                    card = workflow_card(t.address, a.version());
                    &card
                }
            };
            client
                .validate_fixture(id()?, observed, &format!("{key}-validate"))
                .await
        }
        Phase::Publish => {
            client
                .publish_fixture(id()?, a.expires_at(), &format!("{key}-publish"))
                .await
        }
        Phase::Smoke => Err(GatewayError::Binding),
        Phase::Status => client.registration(id()?).await,
    }
}

/// One pass per dispatch. A timeout never triggers a second write.
pub async fn run_fixture<T: Transport>(
    store: &ReleaseStore<'_>,
    client: &PublisherClient<T>,
    job: Uuid,
) -> Result<Progress, Error> {
    dispatch(store, client, job, Route::Preview, None).await
}

pub async fn run_target<T: Transport>(
    store: &ReleaseStore<'_>,
    client: &PublisherClient<T>,
    job: Uuid,
    target: &FixtureTarget,
    smoke: &UserClient<T>,
) -> Result<Progress, Error> {
    dispatch(store, client, job, Route::Agent(target), Some(smoke)).await
}

pub fn workflow_target(address: std::net::SocketAddr) -> Target {
    let mut authority = workflow::fixture::Authority::fixture();
    authority.catalog.connection_ref = ENV.into();
    authority
        .catalog
        .tools
        .retain(|t| t.effect == Some(contracts::catalog::Effect::Read));
    Target {
        address,
        profile: authority
            .read_profile(workflow::fixture::IMAGE)
            .expect("reviewed fixture catalog"),
    }
}

pub async fn run_workflow<T: Transport>(
    store: &ReleaseStore<'_>,
    client: &PublisherClient<T>,
    job: Uuid,
    target: &Target,
    smoke: &UserClient<T>,
) -> Result<Progress, Error> {
    dispatch(store, client, job, Route::Workflow(target), Some(smoke)).await
}

fn authorize<T: Transport>(
    store: &ReleaseStore<'_>,
    client: &PublisherClient<T>,
    smoke: Option<&UserClient<T>>,
) -> Result<(), Error> {
    if let Some(smoke) = smoke {
        let access = smoke.access();
        if access.scope != store.identity.scope
            || access.actor != "smoke"
            || access.environment != ENV
            || access.connection_ref != ENV
        {
            return Err(Error::Forbidden);
        }
    }
    let environment = if smoke.is_some() { ENV } else { ENVIRONMENT };
    let access = client.access();
    if access.scope != store.identity.scope
        || access.actor != store.identity.actor
        || access.environment != environment
        || access.connection_ref != environment
    {
        return Err(Error::Forbidden);
    }
    Ok(())
}

/// Re-read both independent authorities. Do not hold the alias lock
/// during HTTP or return a pin that drained between lookups.
pub async fn verify_workflow<T: Transport>(
    store: &ReleaseStore<'_>,
    client: &PublisherClient<T>,
    job: Uuid,
    target: &Target,
    smoke: &UserClient<T>,
) -> Result<ReleasePin, Error> {
    use publication::rollout::{Decision, assess_for};
    authorize(store, client, Some(smoke))?;
    let pin = store.workflow_pin(job, target).await?;
    let r = client
        .registration(&pin.registration_id)
        .await
        .map_err(|_| Error::SourceUnavailable)?;
    if r.operation != job.to_string()
        || r.name != WORKFLOW
        || r.digest != pin.digest
        || r.revision != pin.revision
        || assess_for(Phase::Status, &r, "public") != Decision::Preview
    {
        return Err(Error::Conflict);
    }
    let result = smoke
        .workflow_smoke(&pin, true)
        .await
        .map_err(|_| Error::SourceUnavailable)?;
    if !result.completed
        || result.pin != pin
        || result.task_id != format!("smoke-{job}")
        || store.workflow_pin(job, target).await? != pin
    {
        return Err(Error::Conflict);
    }
    Ok(pin)
}

async fn dispatch<T: Transport>(
    store: &ReleaseStore<'_>,
    client: &PublisherClient<T>,
    job: Uuid,
    route: Route<'_>,
    smoke: Option<&UserClient<T>>,
) -> Result<Progress, Error> {
    authorize(store, client, smoke)?;
    for _ in 0..5 {
        let claim = match route {
            Route::Preview => store.claim_for(job, None).await?,
            Route::Agent(t) => store.claim_for(job, Some(t)).await?,
            Route::Workflow(t) => store.claim_workflow(job, t).await?,
        };
        let attempt = match claim {
            Claim::Finished(state) => return Ok(state),
            Claim::Send(a) => a,
        };
        let result = if attempt.phase() == Phase::Smoke {
            let user = smoke.ok_or(Error::CorruptVersion)?;
            let pin = attempt.pin().ok_or(Error::CorruptVersion)?;
            match route {
                Route::Workflow(_) => user.workflow_smoke(&pin, attempt.reconcile()).await,
                Route::Agent(_) => user.smoke(&pin, attempt.reconcile()).await,
                Route::Preview => return Err(Error::CorruptVersion),
            }
            .map(Observation::Smoke)
        } else {
            request(client, job, &attempt, route)
                .await
                .map(Observation::Response)
        };
        let observation = match result {
            Ok(response) => response,
            Err(GatewayError::Timeout | GatewayError::Unavailable | GatewayError::NotFound) => {
                Observation::Unavailable
            }
            Err(_) => Observation::Rejected,
        };
        let outcome = match route {
            Route::Preview => store.record_for(*attempt, observation, None).await?,
            Route::Agent(t) => store.record_for(*attempt, observation, Some(t)).await?,
            Route::Workflow(t) => store.record_workflow(*attempt, observation, t).await?,
        };
        if outcome != Progress::Continue {
            return Ok(outcome);
        }
    }
    Err(Error::IncompleteWrite)
}
