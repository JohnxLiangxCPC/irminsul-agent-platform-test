//! Compose the scoped release store with a publisher-only gateway transport.
use celestia_client::{Error as GatewayError, PublisherClient, Transport};
use contracts::rollout::Registration;
use publication::{ENVIRONMENT, rollout::Phase};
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
            let payload = &a.manifest()["registration"];
            client
                .register_private(
                    payload["name"].as_str().ok_or(GatewayError::Binding)?,
                    payload["digest"].as_str().ok_or(GatewayError::Binding)?,
                    &key,
                )
                .await
        }
        Phase::Validate => {
            client
                .validate_private(
                    id()?,
                    &a.manifest()["agentCard"],
                    &format!("{key}-validate"),
                )
                .await
        }
        Phase::Publish => {
            client
                .publish_private(id()?, a.expires_at(), &format!("{key}-publish"))
                .await
        }
        Phase::Status => client.registration(id()?).await,
    }
}

/// At most one pass through registration, validation, private publication
/// and a status read. A timeout never triggers a second write.
pub async fn run_fixture<T: Transport>(
    store: &ReleaseStore<'_>,
    client: &PublisherClient<T>,
    job: Uuid,
) -> Result<Progress, Error> {
    let access = client.access();
    if access.scope != store.identity.scope
        || access.actor != store.identity.actor
        || access.environment != ENVIRONMENT
        || access.connection_ref != ENVIRONMENT
    {
        return Err(Error::Forbidden);
    }
    for _ in 0..4 {
        let attempt = match store.claim_rollout(job).await? {
            Claim::Finished(state) => return Ok(state),
            Claim::Send(a) => a,
        };
        let observation = match request(client, job, &attempt).await {
            Ok(response) => Observation::Response(response),
            Err(GatewayError::Timeout | GatewayError::Unavailable | GatewayError::NotFound) => {
                Observation::Unavailable
            }
            Err(_) => Observation::Rejected,
        };
        let outcome = store.record_rollout(*attempt, observation).await?;
        if outcome != Progress::Continue {
            return Ok(outcome);
        }
    }
    Err(Error::IncompleteWrite)
}
