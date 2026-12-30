//! Container startup. Keep credentials out of arguments, logs and URLs.
//! Application processes never run migrations or acquire the owner login.
use crate::MIGRATOR;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::{env, fs, net::SocketAddr, time::Duration};
use tokio::{
    net::lookup_host,
    time::{sleep, timeout},
};

pub type Result<T> = std::result::Result<T, &'static str>;

pub fn secret(name: &str) -> Result<String> {
    let value = fs::read_to_string(format!("/run/secrets/{name}"))
        .map_err(|_| "missing mounted credential")?;
    let value = value.trim();
    if value.len() < 32
        || value.len() > 256
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err("invalid mounted credential");
    }
    Ok(value.to_owned())
}

fn setting(name: &str, expected: &str) -> Result<()> {
    if env::var(name).as_deref() != Ok(expected) {
        return Err("unexpected installation setting");
    }
    Ok(())
}

/// The only transport currently approved for container execution is the
/// isolated integration network. External capability checks belong to F11.
fn validate(role: &str) -> Result<()> {
    setting("BOUNDARY", "fixture").map_err(|_| "external adapters are unverified")?;
    let mode = env::var("IRMINSUL_MODE").unwrap_or_default();
    let selected = match mode.as_str() {
        "development" | "full" => true,
        "portal" => role == "portal",
        "studio" => matches!(role, "app" | "publisher"),
        "runtime" => role == "runtime",
        _ => false,
    };
    if !selected {
        return Err("role outside selected mode");
    }
    setting("DB_HOST", "postgres")?;
    match role {
        "app" | "portal" => {
            setting("OIDC_ISSUER", "https://idp.localhost:8310")?;
            setting(
                "SITE_ORIGIN",
                if role == "app" {
                    "https://studio.localhost:8310"
                } else {
                    "https://portal.localhost:8321"
                },
            )?;
            setting("AGENT_URL", "http://mock-gateway:8401")?;
        }
        "publisher" => setting("MANAGEMENT_URL", "http://mock-gateway:8404")?,
        "runtime" => {
            setting("LLM_URL", "http://mock-gateway:8402")?;
            setting("MCP_URL", "http://mock-gateway:8403")?;
        }
        "migrator" => (),
        _ => return Err("unknown database role"),
    }
    Ok(())
}

pub async fn fixture_address(service: &'static str, port: u16) -> Result<SocketAddr> {
    if !matches!(
        (service, port),
        ("mock-gateway", 8401..=8404) | ("test-idp", 8400)
    ) {
        return Err("unsupported fixture destination");
    }
    let addresses = timeout(Duration::from_secs(3), lookup_host((service, port)))
        .await
        .map_err(|_| "fixture lookup timed out")?
        .map_err(|_| "fixture lookup failed")?;
    addresses
        .into_iter()
        .find(|addr| matches!(addr, SocketAddr::V4(v4) if v4.ip().is_private()))
        .ok_or("expected private fixture address")
}

fn database(role: &str) -> Result<PgPool> {
    validate(role)?;
    let options = PgConnectOptions::new_without_pgpass()
        .host("postgres")
        .database("irminsul")
        .port(5432)
        .username(&format!("irminsul_{role}"))
        .password(&secret("database")?)
        .ssl_mode(PgSslMode::Disable);
    Ok(PgPoolOptions::new()
        .max_connections(8)
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy_with(options))
}

pub async fn migrate() -> Result<()> {
    let pool = database("migrator")?;
    let mut db = pool
        .acquire()
        .await
        .map_err(|_| "migration connection unavailable")?;
    // Serialize the release marker and fixture provisioning too. SQLx also
    // takes its normal migration lock and validates every applied checksum.
    sqlx::query("SELECT pg_advisory_lock(83108321)")
        .execute(&mut *db)
        .await
        .map_err(|_| "migration lock failed")?;
    let isolated: bool = sqlx::query_scalar(
        "SELECT current_user='irminsul_migrator' AND boundary='fixture' FROM public.installation",
    )
    .fetch_one(&mut *db)
    .await
    .map_err(|_| "unknown installation")?;
    if !isolated {
        return Err("database boundary mismatch");
    }
    sqlx::query("UPDATE public.installation SET ready=false")
        .execute(&mut *db)
        .await
        .map_err(|_| "cannot fence migration")?;
    MIGRATOR
        .run(&mut *db)
        .await
        .map_err(|_| "release migration failed")?;
    sqlx::raw_sql(include_str!("provision.sql"))
        .execute(&mut *db)
        .await
        .map_err(|_| "fixture provisioning failed")?;
    db.close()
        .await
        .map_err(|_| "migration disconnect failed")?;
    Ok(())
}

async fn schema(pool: &PgPool) -> std::result::Result<bool, sqlx::Error> {
    let rows: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
        "SELECT version, success, checksum FROM public._sqlx_migrations
         WHERE EXISTS (SELECT FROM public.installation WHERE ready AND boundary='fixture')
           AND (SELECT count(*) FROM pg_policies WHERE schemaname='irminsul'
               AND tablename IN ('portal_tasks','portal_favorites')
               AND policyname='active_portal_session' AND permissive='RESTRICTIVE')=2
         ORDER BY version",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.len() == MIGRATOR.iter().len()
        && rows
            .iter()
            .zip(MIGRATOR.iter())
            .all(|((version, ok, checksum), migration)| {
                *ok && *version == migration.version
                    && checksum.as_slice() == migration.checksum.as_ref()
            }))
}

pub async fn ready(pool: &PgPool) -> bool {
    matches!(
        timeout(Duration::from_secs(3), schema(pool)).await,
        Ok(Ok(true))
    )
}

pub async fn connect(role: &str) -> Result<PgPool> {
    let pool = database(role)?;
    timeout(Duration::from_secs(45), async {
        while !ready(&pool).await {
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .map_err(|_| "database unavailable or incompatible schema")?;
    Ok(pool)
}
