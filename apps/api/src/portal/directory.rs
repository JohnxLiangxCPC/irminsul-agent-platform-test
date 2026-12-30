//! The test gateway has a separate, explicit user grant. Logging in alone
//! never enables discovery, even for another member of the same project.
use super::{Shared, UNAVAILABLE, Web};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{Method, Request, StatusCode, header},
    routing::{get, put},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use celestia_client::{
    Access, Audience, Error, Gateway, Grant, Reply, Transport,
    directory::{AgentDirectory, PublishedAgent},
    tasks::TaskClient,
};
use contracts::catalog::ProjectScope;
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use storage::portal::Account;
use tokio::{net::TcpStream, time::Instant};
use uuid::Uuid;

const REVISION: &str = "agent-directory-v1";
const SUBMISSION_REVISION: &str = "agent-tasks-v1";
const PAGE: usize = 6;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureGateway {
    address: SocketAddr,
    grants: Vec<Credential>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Credential {
    tenant: String,
    project: String,
    subject: Uuid,
    token: String,
    expires_at: u64,
    #[serde(default)]
    submit: bool,
    #[serde(default)]
    manage: bool,
}

impl FixtureGateway {
    pub(super) fn loopback(&self) -> bool {
        self.address.ip().is_loopback()
    }

    pub(super) fn container(address: SocketAddr, token: String) -> Self {
        Self {
            address,
            grants: vec![Credential {
                tenant: "demo".into(),
                project: "review".into(),
                subject: Uuid::from_u128(0x00000000_0000_4000_8000_000000000037),
                token,
                submit: false,
                manage: false,
                expires_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
                    + 28800,
            }],
        }
    }

    pub(super) fn valid(&self, scope: &ProjectScope) -> bool {
        let mut subjects = HashSet::new();
        let mut tokens = HashSet::new();
        self.address.port() != 0
            && self.grants.iter().all(|g| {
                (!g.manage || g.submit)
                    && g.tenant == scope.tenant
                    && g.project == scope.project
                    && subjects.insert(g.subject)
                    && tokens.insert(&g.token)
                    && (32..=256).contains(&g.token.len())
                    && g.token
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            })
    }
}

pub(super) struct Wire<'a> {
    address: SocketAddr,
    credential: &'a Credential,
}

impl Transport for Wire<'_> {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        request: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        let c = self.credential;
        if grant.audience != Audience::User
            || gateway != Gateway::Agent
            || grant.access.actor != c.subject.to_string()
            || grant.access.scope.project != c.project
            || grant.access.scope.tenant != c.tenant
        {
            return Err(Error::Denied);
        }
        let mut req = Request::builder()
            .method(request.method())
            .uri(request.uri());
        match (
            request.method(),
            request
                .uri()
                .path_and_query()
                .ok_or(Error::Binding)?
                .as_str(),
        ) {
            (&Method::GET, "/api/v1/agents") if request.body().is_empty() => (),
            (&Method::GET, path)
                if c.manage
                    && request.body().is_empty()
                    && path.strip_prefix("/api/v1/tasks/").is_some_and(valid_id) => {}
            (&Method::POST, path)
                if c.submit
                    && grant.access.revision == SUBMISSION_REVISION
                    && (path == "/api/v1/tasks"
                        || (c.manage
                            && path
                                .strip_prefix("/api/v1/tasks/")
                                .and_then(|p| p.strip_suffix("/cancel"))
                                .is_some_and(valid_id))) =>
            {
                let key = request
                    .headers()
                    .get("idempotency-key")
                    .ok_or(Error::Binding)?;
                req = req
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("Idempotency-Key", key);
            }
            _ => return Err(Error::Denied),
        }
        let req = req
            .header(header::HOST, self.address.to_string())
            .header(header::AUTHORIZATION, format!("Bearer {}", c.token))
            .header(header::CONNECTION, "close")
            .body(Full::new(Bytes::from(request.into_body())))
            .map_err(|_| Error::Binding)?;
        let io = TcpStream::connect(self.address)
            .await
            .map_err(|_| Error::Unavailable)?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(io))
            .await
            .map_err(|_| Error::Unavailable)?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let res = sender
            .send_request(req)
            .await
            .map_err(|_| Error::Unavailable)?;
        let (parts, body) = res.into_parts();
        let revision = parts
            .headers
            .get("x-fixture-revision")
            .and_then(|v| v.to_str().ok())
            .ok_or(Error::Binding)?
            .to_owned();
        let bytes = Limited::new(body, 256 * 1024)
            .collect()
            .await
            .map_err(|_| Error::Malformed)?
            .to_bytes();
        Ok(Reply {
            revision,
            response: axum::http::Response::from_parts(parts, bytes.to_vec()),
        })
    }
}

impl Web {
    pub(super) fn capabilities(&self, account: &Account) -> Vec<&'static str> {
        match self.gateway_access(account) {
            Some((_, wire)) if wire.credential.manage => {
                vec!["discover", "submit", "history", "cancel"]
            }
            Some((_, wire)) if wire.credential.submit => vec!["discover", "submit"],
            Some(_) => vec!["discover"],
            None => vec![],
        }
    }

    pub(super) fn manages(&self, account: &Account) -> bool {
        self.gateway_access(account)
            .is_some_and(|(_, wire)| wire.credential.manage)
    }

    fn gateway_access(&self, account: &Account) -> Option<(Grant, Wire<'_>)> {
        let cfg = self.gateway.as_ref()?;
        let scope = &account.identity.scope;
        let c = cfg.grants.iter().find(|g| {
            g.tenant == scope.tenant && g.project == scope.project && g.subject == account.subject
        })?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let lifetime = Duration::from_secs(c.expires_at).checked_sub(now)?;
        let grant = Grant {
            access: Access {
                scope: scope.clone(),
                actor: account.subject.to_string(),
                environment: "portal-fixture".into(),
                connection_ref: "portal-fixture".into(),
                revision: if c.submit {
                    SUBMISSION_REVISION
                } else {
                    REVISION
                }
                .into(),
            },
            audience: Audience::User,
            task_id: None,
            expires_at: Instant::now().checked_add(lifetime)?,
        };
        Some((
            grant,
            Wire {
                address: cfg.address,
                credential: c,
            },
        ))
    }

    pub(super) fn task_client(
        &self,
        account: &Account,
    ) -> Option<(TaskClient<Wire<'_>>, [u8; 32])> {
        let (grant, wire) = self.gateway_access(account)?;
        if !wire.credential.submit {
            return None;
        }
        // Replaying against a replacement gateway or principal could create
        // another task. Persist only a digest of this fixture binding.
        let binding = ring::digest::digest(
            &ring::digest::SHA256,
            json!([grant.access.revision, wire.address, wire.credential.token])
                .to_string()
                .as_bytes(),
        );
        Some((
            TaskClient::new(grant, wire).ok()?,
            binding.as_ref().try_into().ok()?,
        ))
    }

    fn directory(&self, account: &Account) -> Option<AgentDirectory<Wire<'_>>> {
        let (grant, wire) = self.gateway_access(account)?;
        AgentDirectory::new(grant, wire).ok()
    }

    pub(super) async fn visible(
        &self,
        account: &Account,
    ) -> Result<Vec<PublishedAgent>, StatusCode> {
        let result = match self.directory(account) {
            Some(client) => client.list().await,
            None => Err(Error::Denied),
        };
        match result {
            Ok(agents) => Ok(agents),
            Err(Error::Denied | Error::Revoked) => Err(StatusCode::FORBIDDEN),
            Err(_) => Err(UNAVAILABLE),
        }
    }
}

pub(super) fn routes() -> Router<Shared> {
    Router::new()
        .route("/portal/v1/agents", get(list))
        .route("/portal/v1/favorites/{id}", put(change).delete(change))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct Filter {
    id: Option<String>,
    q: String,
    favorites: bool,
    cursor: Option<String>,
}

pub(super) fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && !id.starts_with(['.', '-'])
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn cursor(web: &Web, account: &Account, filter: &Filter, last: &str) -> String {
    let scope = &account.identity.scope;
    let binding = json!([
        scope.tenant,
        scope.project,
        account.subject,
        filter.id,
        filter.q,
        filter.favorites,
        last
    ]);
    format!(
        "{last}.{}",
        B64.encode(web.tag("cursor", &binding.to_string()))
    )
}

async fn list(
    State(web): State<Shared>,
    Extension(account): Extension<Arc<Account>>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, StatusCode> {
    let filter: Filter = serde_urlencoded::from_str(&raw.unwrap_or_default())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if filter.q.chars().count() > 256 || filter.id.as_deref().is_some_and(|id| !valid_id(id)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let after = match filter.cursor.as_deref() {
        None => "",
        Some(value) => {
            let (last, _) = value.rsplit_once('.').ok_or(StatusCode::BAD_REQUEST)?;
            if !valid_id(last) || value != cursor(&web, &account, &filter, last) {
                return Err(StatusCode::BAD_REQUEST);
            }
            last
        }
    };
    let agents = web.visible(&account).await?;
    let saved = web
        .sessions
        .catalog_favorites(&account)
        .await
        .map_err(crate::agents::status)?;
    let search = filter.q.trim().to_lowercase();
    let mut visible = agents
        .into_iter()
        .filter(|a| {
            a.id.as_str() > after
                && filter.id.as_ref().is_none_or(|id| a.id == *id)
                && (!filter.favorites || saved.contains(&a.id))
                && [&a.id, &a.name, &a.description]
                    .iter()
                    .any(|s| s.to_lowercase().contains(&search))
        })
        .peekable();
    let mut page = Vec::new();
    let mut next = None;
    while let Some(a) = visible.next() {
        page.push(json!({"id":a.id,"name":a.name,"description":a.description,
            "favorite":saved.contains(&a.id),"acceptsText":a.accepts_text}));
        if page.len() == PAGE {
            if visible.peek().is_some() {
                next = Some(cursor(&web, &account, &filter, &a.id));
            }
            break;
        }
    }
    let mut result = json!({"agents":page});
    if let Some(token) = next {
        result["nextCursor"] = json!(token)
    }
    Ok(Json(result))
}

async fn change(
    State(web): State<Shared>,
    Extension(account): Extension<Arc<Account>>,
    Path(id): Path<String>,
    method: Method,
) -> Result<StatusCode, StatusCode> {
    if !valid_id(&id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let save = method == Method::PUT;
    if save
        && !web
            .visible(&account)
            .await?
            .into_iter()
            .any(|agent| agent.id == id)
    {
        return Err(StatusCode::NOT_FOUND);
    }
    web.sessions
        .favorite(&account, &id, save)
        .await
        .map_err(crate::agents::status)?;
    Ok(StatusCode::NO_CONTENT)
}
