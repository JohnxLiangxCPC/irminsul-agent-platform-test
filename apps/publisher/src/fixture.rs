//! Loopback-only HTTP/1 transport for the isolated mock listeners.
//! No DNS, redirects, proxies, credential lookup or alternate destinations.
use celestia_client::{
    Access, Audience, Error, Gateway, Grant, PublisherClient, Reply, Transport, UserClient,
};
use http::{Request, Response, header::HOST};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{net::SocketAddr, time::Duration};
use tokio::{net::TcpStream, time::Instant};

pub struct Local(SocketAddr, Option<String>);

pub async fn container(access: Access) -> Result<PublisherClient<Local>, Error> {
    let address = storage::deployment::fixture_address("mock-gateway", 8404)
        .await
        .map_err(|_| Error::Unavailable)?;
    let token = storage::deployment::secret("management").map_err(|_| Error::Denied)?;
    PublisherClient::fixture(
        Grant {
            access,
            audience: Audience::Publisher,
            task_id: None,
            expires_at: Instant::now() + Duration::from_secs(30),
        },
        Local(address, Some(token)),
    )
}

pub fn client(address: SocketAddr, access: Access) -> Result<PublisherClient<Local>, Error> {
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(Error::Binding);
    }
    PublisherClient::fixture(
        Grant {
            access,
            audience: Audience::Publisher,
            task_id: None,
            expires_at: Instant::now() + Duration::from_secs(60),
        },
        Local(address, None),
    )
}

pub fn smoke(address: SocketAddr, access: Access) -> Result<UserClient<Local>, Error> {
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(Error::Binding);
    }
    UserClient::fixture(
        Grant {
            access,
            audience: Audience::User,
            task_id: None,
            expires_at: Instant::now() + Duration::from_secs(60),
        },
        Local(address, None),
    )
}

impl Transport for Local {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        mut request: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        let allowed = match (gateway, grant.audience, grant.access.actor.as_str()) {
            (Gateway::Management, Audience::Publisher, "publisher") => request
                .uri()
                .path()
                .starts_with("/admin/v1/orgs/demo/projects/review/agents"),
            (Gateway::Agent, Audience::User, "smoke") => {
                request.uri().path().starts_with("/api/v1/tasks/smoke")
            }
            _ => false,
        };
        if !allowed || request.uri().authority().is_some() {
            return Err(Error::Denied);
        }
        request.headers_mut().insert(
            HOST,
            self.0.to_string().parse().map_err(|_| Error::Binding)?,
        );
        request.headers_mut().insert(
            "x-fixture-actor",
            grant.access.actor.parse().map_err(|_| Error::Binding)?,
        );
        request.headers_mut().insert(
            "x-fixture-environment",
            grant
                .access
                .environment
                .parse()
                .map_err(|_| Error::Binding)?,
        );
        if let Some(token) = &self.1 {
            request.headers_mut().insert(
                http::header::AUTHORIZATION,
                format!("Bearer {token}")
                    .parse()
                    .map_err(|_| Error::Binding)?,
            );
        }
        let socket = TcpStream::connect(self.0)
            .await
            .map_err(|_| Error::Unavailable)?;
        let (mut sender, connection) = http1::handshake(TokioIo::new(socket))
            .await
            .map_err(|_| Error::Unavailable)?;
        tokio::spawn(tokio::time::timeout(Duration::from_secs(10), connection));
        let response = sender
            .send_request(request.map(|b| Full::new(Bytes::from(b))))
            .await
            .map_err(|_| Error::Unavailable)?;
        let revision = response
            .headers()
            .get("x-fixture-revision")
            .and_then(|h| h.to_str().ok())
            .ok_or(Error::Binding)?
            .to_owned();
        let (parts, body) = response.into_parts();
        let data = Limited::new(body, 262144)
            .collect()
            .await
            .map_err(|_| Error::Malformed)?;
        Ok(Reply {
            revision,
            response: Response::from_parts(parts, data.to_bytes().to_vec()),
        })
    }
}
