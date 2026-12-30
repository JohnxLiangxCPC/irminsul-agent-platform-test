//! Fixture-only authentication. Portal never mounts a Studio router.
//! Login and the optional test Agent Gateway grant are independent.
mod access;
mod directory;
mod history;
mod oidc;
mod tasks;
pub use directory::FixtureGateway;

use axum::{
    Json, Router,
    extract::{RawQuery, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{Next, from_fn_with_state},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use contracts::catalog::ProjectScope;
use oidc::{Flow, Registration, random};
use ring::{hmac, rand::SystemRandom};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use storage::portal::{Account, SessionUse, Sessions, Site};
use url::Url;

type Shared = Arc<Web>;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Fixture {
    portal_origin: String,
    studio_origin: String,
    issuer: String,
    token_address: SocketAddr,
    public_key: String,
    tenant: String,
    project: String,
}

impl Fixture {
    /// Fixed test registration for the private Portal container network.
    pub fn isolated(public_key: String) -> Self {
        Self {
            portal_origin: "https://portal.test".into(),
            studio_origin: "https://studio.test".into(),
            issuer: "https://idp.test".into(),
            token_address: SocketAddr::from(([127, 0, 0, 1], 9090)),
            public_key,
            tenant: "north".into(),
            project: "review".into(),
        }
    }
}

struct Web {
    site: Site,
    registration: Registration,
    sessions: Sessions,
    gateway: Option<FixtureGateway>,
    cookie: String,
    flow_cookie: String,
    flows: Mutex<HashMap<String, Flow>>,
    key: hmac::Key,
}

fn https_host(origin: &str) -> Option<String> {
    let url = Url::parse(origin).ok()?;
    (url.scheme() == "https" && url.origin().ascii_serialization() == origin)
        .then(|| url.host_str().map(str::to_owned))?
}

pub async fn fixture_router(
    site: Site,
    pool: PgPool,
    cfg: Fixture,
    gateway: Option<FixtureGateway>,
) -> Option<Router> {
    if !cfg.token_address.ip().is_loopback() || gateway.as_ref().is_some_and(|g| !g.loopback()) {
        return None;
    }
    site_router(site, pool, cfg, gateway).await
}

/// Only the dedicated Compose entrypoint may resolve the two private peers.
/// The original CLI and stand-alone rollback test remain loopback-only.
pub async fn container_router(site: Site, pool: PgPool) -> Option<Router> {
    use storage::deployment::{fixture_address, secret};
    let cfg = Fixture {
        portal_origin: "https://portal.localhost:8321".into(),
        studio_origin: "https://studio.localhost:8310".into(),
        issuer: "https://idp.localhost:8310".into(),
        token_address: fixture_address("test-idp", 8400).await.ok()?,
        public_key: secret("oidc.pub").ok()?,
        tenant: "demo".into(),
        project: "review".into(),
    };
    let gateway = if site == Site::Portal {
        Some(FixtureGateway::container(
            fixture_address("mock-gateway", 8401).await.ok()?,
            secret("agent").ok()?,
        ))
    } else {
        None
    };
    site_router(site, pool, cfg, gateway).await
}

async fn site_router(
    site: Site,
    pool: PgPool,
    cfg: Fixture,
    gateway: Option<FixtureGateway>,
) -> Option<Router> {
    let portal = https_host(&cfg.portal_origin)?;
    let studio = https_host(&cfg.studio_origin)?;
    let issuer = https_host(&cfg.issuer)?;
    if portal == studio || portal == issuer || studio == issuer || cfg.token_address.port() == 0 {
        return None;
    }
    let (origin, client, me_path) = match site {
        Site::Portal => (cfg.portal_origin, "irminsul-portal", "/portal/v1/me"),
        Site::Studio => (cfg.studio_origin, "irminsul-studio", "/api/v1/me"),
    };
    let scope = ProjectScope {
        tenant: cfg.tenant,
        project: cfg.project,
    };
    if gateway
        .as_ref()
        .is_some_and(|g| site != Site::Portal || !g.valid(&scope))
    {
        return None;
    }
    let state = Arc::new(Web {
        site,
        gateway,
        sessions: Sessions::new(pool.clone(), site, scope).await.ok()?,
        registration: Registration {
            origin,
            client,
            issuer: cfg.issuer,
            endpoint: cfg.token_address,
            public_key: B64.decode(cfg.public_key).ok()?.try_into().ok()?,
        },
        cookie: format!("__Host-{client}"),
        flow_cookie: format!("__Host-{client}-flow"),
        flows: Mutex::new(HashMap::new()),
        key: hmac::Key::generate(hmac::HMAC_SHA256, &SystemRandom::new()).ok()?,
    });
    let mut protected = Router::new()
        .route(me_path, get(me))
        .route("/auth/logout", post(logout))
        .with_state(state.clone());
    if site == Site::Studio {
        protected = protected.merge(crate::agents::router(pool));
    } else {
        protected = protected.merge(
            directory::routes()
                .merge(tasks::routes())
                .merge(history::routes())
                // No Portal memory or export authority. Authenticate attempts
                // at unregistered operations for scoped, content-free evidence.
                .route(
                    "/portal/v1/{*unavailable}",
                    axum::routing::any(|| async { StatusCode::NOT_FOUND }),
                )
                .with_state(state.clone()),
        );
    }
    let app = protected
        .route_layer(from_fn_with_state(state.clone(), authenticate))
        .merge(
            Router::new()
                .route("/auth/login", get(login))
                .route("/auth/callback", get(callback))
                .with_state(state.clone()),
        )
        .layer(from_fn_with_state(state, boundary));
    Some(app)
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut cookies = single(headers, "cookie")?.split(';').filter_map(|s| {
        let (key, value) = s.trim().split_once('=')?;
        (key == name).then_some(value)
    });
    let token = cookies.next()?;
    (cookies.next().is_none() && token.len() == 43 && B64.decode(token).is_ok()).then_some(token)
}

fn set_cookie(response: &mut Response, name: &str, value: &str, seconds: u32) {
    let cookie =
        format!("{name}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={seconds}");
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("base64url cookie"),
    );
}

impl Web {
    fn tag(&self, purpose: &str, token: &str) -> hmac::Tag {
        hmac::sign(&self.key, format!("{purpose}:{token}").as_bytes())
    }

    async fn deny(&self, status: StatusCode, reason: &'static str) -> Response {
        if self.sessions.reject(reason).await.is_err() {
            return UNAVAILABLE.into_response();
        }
        if reason == "login" || reason == "callback" {
            let mut response=(status,Html(r#"<!doctype html><html lang="zh-Hant"><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>登入失敗</title><main><h1>無法登入</h1><p>請重新登入或向管理員確認工作區權限。</p><a href="/">返回登入頁</a></main></html>"#)).into_response();
            set_cookie(&mut response, &self.flow_cookie, "", 0);
            return response;
        }
        (status, Json(json!({"code":"denied"}))).into_response()
    }
}

async fn boundary(State(web): State<Shared>, request: Request, next: Next) -> Response {
    let host = web.registration.origin.strip_prefix("https://");
    let mut response = if single(request.headers(), "host") != host {
        web.deny(StatusCode::FORBIDDEN, "origin").await
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; base-uri 'none'"),
    );
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Start {
    provider: String,
    return_to: Option<String>,
}

async fn login(
    State(web): State<Shared>,
    RawQuery(query): RawQuery,
) -> Result<Response, StatusCode> {
    let start = serde_urlencoded::from_str::<Start>(&query.unwrap_or_default())
        .ok()
        .filter(|s| s.provider == "test");
    let Some(start) = start else {
        return Ok(web.deny(StatusCode::BAD_REQUEST, "login").await);
    };
    let path = start.return_to.unwrap_or_else(|| "/".into());
    if !(path == "/"
        || (web.site == Site::Portal && matches!(path.as_str(), "/favorites" | "/tasks")))
    {
        return Ok(web.deny(StatusCode::BAD_REQUEST, "login").await);
    }
    let (flow, location) = web.registration.begin(path)?;
    let browser = random()?;
    let mut flows = web.flows.lock().map_err(|_| UNAVAILABLE)?;
    flows.retain(|_, flow| flow.fresh());
    if flows.len() >= 1024 {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    flows.insert(browser.clone(), flow);
    let mut response = Redirect::to(location.as_str()).into_response();
    set_cookie(&mut response, &web.flow_cookie, &browser, 300);
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Callback {
    code: String,
    state: String,
}

async fn callback(
    State(web): State<Shared>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, StatusCode> {
    let flow = cookie(&headers, &web.flow_cookie).and_then(|id| web.flows.lock().ok()?.remove(id));
    let reply = serde_urlencoded::from_str::<Callback>(&query.unwrap_or_default()).ok();
    let Some((flow, reply)) = flow.zip(reply).filter(|(f, r)| {
        f.fresh() && f.state == r.state && !r.code.is_empty() && r.code.len() <= 1024
    }) else {
        return Ok(web.deny(StatusCode::BAD_REQUEST, "callback").await);
    };
    let Some(sub) = web.registration.subject(&flow, &reply.code).await else {
        return Ok(web.deny(StatusCode::BAD_REQUEST, "callback").await);
    };
    let token = random()?;
    let hash = web.tag("session", &token);
    match web
        .sessions
        .login(&web.registration.issuer, &sub, hash.as_ref())
        .await
    {
        Ok(()) => {}
        Err(storage::Error::Forbidden) => {
            return Ok(web.deny(StatusCode::FORBIDDEN, "callback").await);
        }
        Err(_) => return Err(UNAVAILABLE),
    }
    let mut response = Redirect::to(&flow.return_to).into_response();
    set_cookie(&mut response, &web.flow_cookie, "", 0);
    set_cookie(&mut response, &web.cookie, &token, 28800);
    Ok(response)
}

async fn authenticate(
    State(web): State<Shared>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let headers = request.headers();
    let token = cookie(headers, &web.cookie);
    let reading = request.method().is_safe();
    let logout = request.uri().path() == "/auth/logout" && request.method() == "POST";
    // A second tab may have replaced the cookie since this view was opened.
    // Reject its stale proof without removing the new session's cookie.
    let workflow =
        web.site == Site::Studio && request.uri().path().starts_with("/api/v1/workflows/");
    let bound_read = reading
        && (workflow
            || headers.contains_key("x-csrf-token")
                && (web.site == Site::Portal
                    || request.uri().path().starts_with("/api/v1/skills/")
                    || request
                        .uri()
                        .path()
                        .starts_with("/api/v1/skill-submissions")));
    if !reading || bound_read {
        let valid = token
            .zip(single(headers, "x-csrf-token"))
            .is_some_and(|(token, csrf)| {
                B64.decode(csrf).is_ok_and(|bytes| {
                    hmac::verify(&web.key, format!("csrf:{token}").as_bytes(), &bytes).is_ok()
                })
            });
        if bound_read && !valid {
            return Ok(web.deny(StatusCode::UNAUTHORIZED, "session").await);
        }
        if !reading
            && (!valid || single(headers, "origin") != Some(web.registration.origin.as_str()))
        {
            return Ok(web.deny(StatusCode::FORBIDDEN, "csrf").await);
        }
    }
    let account = if let Some(token) = token {
        let hash = web.tag("session", token);
        let action = if logout {
            SessionUse::Logout
        } else if reading && single(headers, "x-portal-poll") == Some("1") {
            SessionUse::Poll
        } else {
            SessionUse::Activity
        };
        web.sessions
            .resolve(hash.as_ref(), action)
            .await
            .map_err(|_| UNAVAILABLE)?
    } else {
        None
    };
    let Some(account) = account else {
        if token.is_some() || !reading {
            web.sessions
                .reject("session")
                .await
                .map_err(|_| UNAVAILABLE)?;
        }
        let mut response = (
            StatusCode::UNAUTHORIZED,
            Json(json!({"providers":[{"id":"test","name":"測試組織"}]})),
        )
            .into_response();
        if token.is_some() {
            set_cookie(&mut response, &web.cookie, "", 0)
        }
        return Ok(response);
    };
    if web.site == Site::Portal && !logout {
        return access::serve(&web, Arc::new(account), request, next).await;
    }
    if web.site == Site::Studio {
        request.extensions_mut().insert(account.identity.clone());
    }
    request.extensions_mut().insert(Arc::new(account));
    Ok(next.run(request).await)
}

async fn me(
    State(web): State<Shared>,
    headers: HeaderMap,
    axum::Extension(account): axum::Extension<Arc<Account>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let token = cookie(&headers, &web.cookie).ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(Json(
        json!({"subject":account.subject,"displayName":account.display_name,
        "workspace":account.identity.scope.project,"capabilities":web.capabilities(&account),
        "csrfToken":B64.encode(web.tag("csrf",token))}),
    ))
}

async fn logout(State(web): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(id) = cookie(&headers, &web.flow_cookie)
        && let Ok(mut flows) = web.flows.lock()
    {
        flows.remove(id);
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    set_cookie(&mut response, &web.cookie, "", 0);
    set_cookie(&mut response, &web.flow_cookie, "", 0);
    response
}
