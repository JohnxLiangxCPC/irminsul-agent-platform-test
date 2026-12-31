//! Configuration always uses Studio authentication. No sender key or
//! mutable destination belongs to a registered workflow.
use super::*;
use storage::workflows::Trigger;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    kind: String,
    time: Option<String>,
    zone: Option<String>,
    missed: Option<String>,
    input: Option<Box<RawValue>>,
}

pub(super) fn routes() -> Router<PgPool> {
    Router::new()
        .route(
            "/api/v1/workflows/candidates/{id}/triggers",
            get(list).post(create),
        )
        .route(
            "/api/v1/workflows/candidates/{id}/triggers/{trigger}",
            axum::routing::delete(disable),
        )
}

async fn create(
    c: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(config): Json<Config>,
) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let key = operation(&headers)?;
    let doc = db.authorized(id).await.map_err(status)?;
    let s = compile(&mut db, doc.to_string().as_bytes(), false)
        .await
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    let trigger = match (
        config.kind.as_str(),
        config.time,
        config.zone,
        config.missed,
        config.input,
    ) {
        ("webhook", None, None, None, None) => Trigger::Webhook,
        ("daily", Some(time), Some(zone), Some(missed), Some(input)) => {
            let data = s
                .result(&s.graph().entry, input.get().as_bytes())
                .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
            if data
                .values()
                .any(|v| v.as_str().is_some_and(|s| s.contains('\0')))
                || zone.contains('\0')
                || time.contains('\0')
            {
                return Err(StatusCode::BAD_REQUEST);
            }
            Trigger::Daily {
                time,
                zone,
                missed,
                input: json!(data),
            }
        }
        _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
    };
    let result = db.configure(id, key, trigger).await;
    db.finish(
        "workflow_trigger_create",
        if result.is_ok() {
            "configured"
        } else {
            "denied"
        },
        Some(*result.as_ref().unwrap_or(&id)),
    )
    .await
    .map_err(status)?;
    Ok(Json(json!({"id":result.map_err(status)?})))
}
async fn list(c: Caller, State(pool): State<PgPool>, Path(id): Path<Uuid>) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let rows = db.triggers(id).await.map_err(status)?;
    db.finish("workflow_trigger_list", "allowed", Some(id))
        .await
        .map_err(status)?;
    Ok(Json(json!(rows)))
}
async fn disable(
    c: Caller,
    State(pool): State<PgPool>,
    Path((id, trigger)): Path<(Uuid, Uuid)>,
) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let result = db.disable_trigger(id, trigger).await;
    db.finish(
        "workflow_trigger_stop",
        if result.is_ok() { "stopped" } else { "denied" },
        Some(trigger),
    )
    .await
    .map_err(status)?;
    result.map_err(status)?;
    Ok(Json(json!({"disabled":true})))
}
