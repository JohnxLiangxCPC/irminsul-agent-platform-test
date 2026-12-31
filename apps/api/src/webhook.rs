//! Separate, private listener. Each installation binds just one trigger.
//! No browser session, caller-provided principal or runtime signing key.
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, Uri},
    routing::post,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use serde_json::{Value, json};
use sqlx::PgPool;
use storage::{Error, workflows::Intake};
use uuid::Uuid;

#[derive(Clone)]
struct Hook {
    pool: PgPool,
    id: Uuid,
    key: hmac::Key,
}

pub fn router(pool: PgPool, id: Uuid, key: &[u8; 32]) -> Router {
    Router::new()
        .route(&format!("/hooks/v1/workflows/{id}"), post(accept))
        .layer(DefaultBodyLimit::max(workflow::MAX_BYTES))
        .with_state(Hook {
            pool,
            id,
            key: hmac::Key::new(hmac::HMAC_SHA256, key),
        })
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}
fn verified(hook: &Hook, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Option<(Uuid, i64)> {
    if uri.query().is_some()
        || headers.contains_key("content-encoding")
        || single(headers, "content-type")? != "application/json"
    {
        return None;
    }
    let event = single(headers, "x-irminsul-event")?;
    let timestamp = single(headers, "x-irminsul-timestamp")?;
    let signature = URL_SAFE_NO_PAD
        .decode(single(headers, "x-irminsul-signature")?)
        .ok()?;
    let id = Uuid::parse_str(event).ok()?;
    let stamp = timestamp.parse::<i64>().ok()?;
    if id.is_nil() || id.to_string() != event || stamp.to_string() != timestamp {
        return None;
    }
    let mut signed = format!("POST {}\n{timestamp}\n{event}\n", uri.path()).into_bytes();
    signed.extend_from_slice(body);
    hmac::verify(&hook.key, &signed, &signature).ok()?;
    Some((id, stamp))
}

async fn accept(
    State(hook): State<Hook>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let signature = verified(&hook, &uri, &headers, &body);
    if signature.is_some()
        && !matches!(serde_json::from_slice::<Value>(&body), Ok(Value::Object(_)))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let delivery = signature.map(|(id, t)| (id, t, body.as_ref()));
    match Intake::webhook(&hook.pool, hook.id, delivery).await {
        Ok(task) => Ok((StatusCode::ACCEPTED, Json(json!({"task_id":task})))),
        Err(Error::Forbidden) => Err(StatusCode::UNAUTHORIZED),
        Err(Error::Conflict) => Err(StatusCode::CONFLICT),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

/// Readiness is also checked on each delivery in the isolated container.
pub async fn container() -> Result<Router, &'static str> {
    use axum::{
        extract::Request,
        middleware::{Next, from_fn},
        routing::get,
    };
    use storage::deployment::{connect, secret};
    let pool = connect("webhook").await?;
    let id = Uuid::parse_str(&secret("trigger")?).map_err(|_| "invalid trigger")?;
    if id.is_nil() {
        return Err("invalid trigger");
    }
    let key: [u8; 32] = URL_SAFE_NO_PAD
        .decode(secret("signing")?)
        .ok()
        .and_then(|k| k.try_into().ok())
        .ok_or("invalid webhook key")?;
    Ok(router(pool.clone(), id, &key)
        .route("/readyz", get(|| async { StatusCode::OK }))
        .layer(from_fn(move |request: Request, next: Next| {
            let db = pool.clone();
            async move {
                if !Intake::ready(&db, "webhook").await {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                Ok(next.run(request).await)
            }
        })))
}
