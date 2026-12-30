//! Private container entrypoint for the Portal deployment test. No live
//! endpoints or Studio credentials are accepted by this configuration.
use api::portal::{Fixture, FixtureGateway, fixture_router};
use axum::{
    Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{Next, from_fn_with_state},
    response::Response,
    routing::get,
};
use serde::Deserialize;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::time::Duration;
use storage::portal::Site;
use tokio::time::timeout;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Profile {
    password: String,
    public_key: String,
    gateway: Option<FixtureGateway>,
}

async fn ready(pool: PgPool) -> StatusCode {
    // A split deployment never migrates storage. Check both policy
    // installations from 00503 with the actual serving role.
    let query = sqlx::query_scalar::<_, bool>(
        "SELECT current_user = 'irminsul_portal' AND count(*) = 2
           FROM pg_policies
          WHERE schemaname='irminsul' AND tablename IN ('portal_tasks','portal_favorites')
            AND policyname='active_portal_session' AND permissive='RESTRICTIVE'
            AND 'irminsul_portal'=ANY(roles)",
    )
    .fetch_one(&pool);
    match timeout(Duration::from_secs(2), query).await {
        Ok(Ok(true)) => StatusCode::OK,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

// Compose only gates initial startup. Stop serving protected requests if
// storage subsequently loses either of the required session policies.
async fn require_schema(
    State(pool): State<PgPool>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    match ready(pool).await {
        StatusCode::OK => Ok(next.run(request).await),
        status => Err(status),
    }
}

pub async fn router() -> Option<Router> {
    let raw = std::fs::read("/run/secrets/portal.json").ok()?;
    let profile: Profile = serde_json::from_slice(&raw).ok()?;
    if profile.password.is_empty() {
        return None;
    }
    let options = PgConnectOptions::new_without_pgpass()
        .host("portal-db")
        .port(5432)
        .database("irminsul")
        .username("irminsul_portal")
        .password(&profile.password);
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .acquire_timeout(Duration::from_secs(3))
        .connect_with(options)
        .await
        .ok()?;
    let site = fixture_router(
        Site::Portal,
        pool.clone(),
        Fixture::isolated(profile.public_key),
        profile.gateway,
    )
    .await?;
    Some(
        site.layer(from_fn_with_state(pool.clone(), require_schema))
            .route("/livez", get(|| async { StatusCode::OK }))
            .route("/readyz", get(move || ready(pool))),
    )
}

async fn release_ready(pool: PgPool) -> StatusCode {
    if storage::deployment::ready(&pool).await {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

pub async fn container(site: Site) -> Result<Router, &'static str> {
    let role = if site == Site::Portal {
        "portal"
    } else {
        "app"
    };
    let pool = storage::deployment::connect(role).await?;
    let app = api::portal::container_router(site, pool.clone())
        .await
        .ok_or("invalid site binding")?;
    Ok(app
        .layer(from_fn_with_state(
            pool.clone(),
            |State(pool): State<PgPool>, req: Request, next: Next| async move {
                if !storage::deployment::ready(&pool).await {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                Ok(next.run(req).await)
            },
        ))
        .route("/livez", get(|| async { StatusCode::OK }))
        .route("/readyz", get(move || release_ready(pool))))
}
