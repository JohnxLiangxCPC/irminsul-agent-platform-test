//! Private runtime egress. Connect only to the selected fixture listener,
//! with the committed task delegation. No proxy, redirects or alternate hosts.
use axum::http::{Method, Request, Response, header};
use celestia_client::{Audience, Error, Gateway, Grant, Reply, Transport};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use sqlx::PgPool;
use std::time::Duration;
use storage::deployment::{fixture_address, ready};
use tokio::{net::TcpStream, time::Instant};

pub struct Workload<'a> {
    pub pool: &'a PgPool,
    pub token: &'a str,
}

impl Transport for Workload<'_> {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        mut req: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        let port = match (gateway, req.method(), req.uri().path()) {
            (Gateway::Llm, &Method::GET, "/v1/models")
            | (Gateway::Llm, &Method::POST, "/v1/chat/completions") => 8402,
            (Gateway::Mcp, &Method::POST, "/mcp/engineering") => 8403,
            _ => return Err(Error::Denied),
        };
        let access = &grant.access;
        if grant.audience != Audience::Runtime
            || access.actor != "alice"
            || access.scope != agent_runtime::service().scope
            || access.environment != "sandbox"
            || access.connection_ref != "sandbox"
            || access.revision != "gateway-v1"
            || req.uri().authority().is_some()
            || req.uri().scheme().is_some()
        {
            return Err(Error::Denied);
        }
        let task = grant
            .task_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Denied)?;
        let addr = fixture_address("mock-gateway", port)
            .await
            .map_err(|_| Error::Unavailable)?;
        if !ready(self.pool).await {
            return Err(Error::Unavailable);
        }
        let headers = req.headers_mut();
        headers.insert(
            header::HOST,
            addr.to_string().parse().map_err(|_| Error::Binding)?,
        );
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", self.token)
                .parse()
                .map_err(|_| Error::Binding)?,
        );
        headers.insert("x-fixture-task", task.parse().map_err(|_| Error::Binding)?);
        let socket = TcpStream::connect(addr)
            .await
            .map_err(|_| Error::Unavailable)?;
        let (mut sender, connection) = http1::handshake(TokioIo::new(socket))
            .await
            .map_err(|_| Error::Unavailable)?;
        tokio::spawn(tokio::time::timeout(Duration::from_secs(10), connection));
        if Instant::now() >= grant.expires_at {
            return Err(Error::Denied);
        }
        let res = sender
            .send_request(req.map(|b| Full::new(Bytes::from(b))))
            .await
            .map_err(|_| Error::Unavailable)?;
        let (parts, body) = res.into_parts();
        let revision = parts
            .headers
            .get("x-fixture-revision")
            .and_then(|v| v.to_str().ok())
            .ok_or(Error::Binding)?
            .to_owned();
        let bytes = Limited::new(body, 262144)
            .collect()
            .await
            .map_err(|_| Error::Malformed)?
            .to_bytes();
        Ok(Reply {
            revision,
            response: Response::from_parts(parts, bytes.to_vec()),
        })
    }
}
