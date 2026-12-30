//! Compose the scoped release store with a publisher-only gateway transport.
use celestia_client::{Error as GatewayError, PublisherClient, Transport, UserClient};
use contracts::rollout::Registration;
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
    target: Option<&FixtureTarget>,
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
            let observed = if let Some(target) = target {
                card = contracts::pr::fixture_card(target.address, a.version());
                &card
            } else {
                &a.manifest()["agentCard"]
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
    dispatch(store, client, job, None).await
}

pub async fn run_target<T: Transport>(
    store: &ReleaseStore<'_>,
    client: &PublisherClient<T>,
    job: Uuid,
    target: &FixtureTarget,
    smoke: &UserClient<T>,
) -> Result<Progress, Error> {
    let access = smoke.access();
    if access.scope != store.identity.scope
        || access.actor != "smoke"
        || access.environment != ENV
        || access.connection_ref != ENV
    {
        return Err(Error::Forbidden);
    }
    dispatch(store, client, job, Some((target, smoke))).await
}

async fn dispatch<T: Transport>(
    store: &ReleaseStore<'_>,
    client: &PublisherClient<T>,
    job: Uuid,
    release: Option<(&FixtureTarget, &UserClient<T>)>,
) -> Result<Progress, Error> {
    let environment = if release.is_some() { ENV } else { ENVIRONMENT };
    let target = release.map(|(target, _)| target);
    let access = client.access();
    if access.scope != store.identity.scope
        || access.actor != store.identity.actor
        || access.environment != environment
        || access.connection_ref != environment
    {
        return Err(Error::Forbidden);
    }
    for _ in 0..5 {
        let attempt = match store.claim_for(job, target).await? {
            Claim::Finished(state) => return Ok(state),
            Claim::Send(a) => a,
        };
        let result = if attempt.phase() == Phase::Smoke {
            let (_, smoke) = release.ok_or(Error::CorruptVersion)?;
            smoke
                .smoke(
                    &attempt.pin().ok_or(Error::CorruptVersion)?,
                    attempt.reconcile(),
                )
                .await
                .map(Observation::Smoke)
        } else {
            request(client, job, &attempt, target)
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
        let outcome = store.record_for(*attempt, observation, target).await?;
        if outcome != Progress::Continue {
            return Ok(outcome);
        }
    }
    Err(Error::IncompleteWrite)
}
