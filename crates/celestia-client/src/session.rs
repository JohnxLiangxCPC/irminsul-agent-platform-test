//! Only typed clients can construct requests. The transport receives the same
//! immutable grant for every page, revalidation and execution in its session.

use crate::{Access, Error, Gateway, Transport, catalog::identifier};
use http::{Request, StatusCode, header::CONTENT_TYPE};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

pub(crate) const MAX_BYTES: usize = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
    User,
    Runtime,
    #[cfg(feature = "publisher")]
    Publisher,
}

/// Metadata from a trusted verifier. Never deserialize this from a task,
/// browser or agent definition. The gateway still enforces authorization.
#[derive(Clone)]
pub struct Grant {
    pub access: Access,
    pub audience: Audience,
    pub task_id: Option<String>,
    pub expires_at: Instant,
}

pub(crate) struct Session<T> {
    pub(crate) grant: Grant,
    transport: T,
}

impl<T: Transport> Session<T> {
    pub(crate) fn fixture(grant: Grant, audience: Audience, transport: T) -> Result<Self, Error> {
        if grant.access.revision != "gateway-v1" {
            return Err(Error::Binding);
        }
        // The fixture has a single reserved administrative identity.
        match audience {
            #[cfg(feature = "publisher")]
            Audience::Publisher if grant.access.actor == "publisher" => (),
            Audience::User | Audience::Runtime if grant.access.actor != "publisher" => (),
            _ => return Err(Error::Denied),
        }
        Self::new(grant, audience, transport)
    }

    pub(crate) fn new(grant: Grant, audience: Audience, transport: T) -> Result<Self, Error> {
        let access = &grant.access;
        if [
            &access.revision,
            &access.actor,
            &access.environment,
            &access.connection_ref,
            &access.scope.tenant,
            &access.scope.project,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
        {
            return Err(Error::Binding);
        }
        if grant.audience != audience || grant.expires_at <= Instant::now() {
            return Err(Error::Denied);
        }
        match (audience, grant.task_id.as_deref()) {
            (Audience::Runtime, Some(id)) if identifier(id) => (),
            (Audience::Runtime, _) | (_, Some(_)) => return Err(Error::Denied),
            (_, None) => (),
        }
        Ok(Self { grant, transport })
    }

    pub(crate) async fn send(
        &self,
        gateway: Gateway,
        request: Request<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        self.send_expected(gateway, request, StatusCode::OK).await
    }

    pub(crate) async fn send_expected(
        &self,
        gateway: Gateway,
        request: Request<Vec<u8>>,
        expected: StatusCode,
    ) -> Result<Vec<u8>, Error> {
        Ok(self.exchange(gateway, request, expected).await?.into_body())
    }

    pub(crate) async fn exchange(
        &self,
        gateway: Gateway,
        request: Request<Vec<u8>>,
        expected: StatusCode,
    ) -> Result<http::Response<Vec<u8>>, Error> {
        match (self.grant.audience, gateway) {
            (Audience::User, Gateway::Agent | Gateway::Llm | Gateway::Mcp)
            | (Audience::Runtime, Gateway::Llm | Gateway::Mcp) => (),
            #[cfg(feature = "publisher")]
            (Audience::Publisher, Gateway::Management) => (),
            _ => return Err(Error::Denied),
        }
        if request.uri().authority().is_some()
            || request.uri().scheme().is_some()
            || !request.uri().path().starts_with('/')
            || request.uri().path().starts_with("//")
        {
            return Err(Error::Binding);
        }
        if request.body().len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        let now = Instant::now();
        if now >= self.grant.expires_at {
            return Err(Error::Denied);
        }
        let deadline = self.grant.expires_at.min(now + REQUEST_TIMEOUT);
        let result = timeout_at(deadline, self.transport.send(&self.grant, gateway, request)).await;
        // Ignore late replies even if the transport completed on the deadline poll.
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        let reply = result.map_err(|_| Error::Timeout)??;
        if reply.revision != self.grant.access.revision {
            return Err(Error::Binding);
        }
        let response = reply.response;
        match response.status() {
            status if status == expected => {}
            StatusCode::TOO_MANY_REQUESTS => return Err(Error::RateLimited),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Error::Denied),
            StatusCode::NOT_FOUND => return Err(Error::NotFound),
            StatusCode::CONFLICT => return Err(Error::Conflict),
            StatusCode::GATEWAY_TIMEOUT | StatusCode::REQUEST_TIMEOUT => {
                return Err(Error::Timeout);
            }
            _ => return Err(Error::Unavailable),
        }
        if response.body().len() > MAX_BYTES
            || response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.split(';').next())
                != Some("application/json")
        {
            return Err(Error::Malformed);
        }
        Ok(response)
    }
}
