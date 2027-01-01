//! Studio requests are scoped by the authenticated server identity. No
//! browser can supply a grant, registration state or gateway address.
mod triggers;
use crate::agents::{Caller, expected_revision, key, status};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use sqlx::PgPool;
use storage::workflows::{Decision, Editor};
use uuid::Uuid;
use workflow::{Environment, Snapshot, fixture::Authority};

pub(super) fn routes() -> Router<PgPool> {
    Router::new()
        .merge(triggers::routes())
        .route("/api/v1/workflows/check", post(check))
        .route("/api/v1/workflows/drafts/{name}", get(read).put(save))
        .route("/api/v1/workflows/drafts/{name}/register", post(freeze))
        .route("/api/v1/workflows/candidates/{id}/tests", post(submit))
        .route("/api/v1/workflows/tests/{id}/decision", post(respond))
        .route("/api/v1/workflows/tests/{id}", get(inspect).delete(cancel))
}
type Answer = Result<Json<Value>, StatusCode>;

async fn editor(pool: &PgPool, caller: &Caller) -> Result<Editor, StatusCode> {
    let who = &caller.0;
    if who.scope.tenant != "demo"
        || who.scope.project != "review"
        || !matches!(who.actor.as_str(), "author" | "alice")
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Editor::begin(pool, who).await.map_err(status)
}

async fn compile(db: &mut Editor, raw: &[u8], freezing: bool) -> Result<Snapshot, workflow::Error> {
    let mut auth = Authority::fixture();
    if !db
        .can_delegate()
        .await
        .map_err(|_| workflow::Error::Specialist)?
    {
        auth.policy.specialist = None;
    }
    let draft = workflow::Draft::parse(raw)?;
    let releases = db
        .resolve(&draft.selectors()?, freezing)
        .await
        .map_err(|_| workflow::Error::Skill)?;
    let env = Environment {
        scope: &auth.catalog.scope,
        catalog: &auth.catalog,
        schemas: &auth.schemas,
        policy: &auth.policy,
    };
    let (snapshot, _) = draft.compile(&env, &releases)?;
    let mut loaded = std::collections::BTreeMap::new();
    while let Some(id) = snapshot.next_child(&loaded)? {
        let doc = db
            .authorized(id)
            .await
            .map_err(|_| workflow::Error::Child)?;
        let (child, _) = workflow::compile(doc.to_string().as_bytes(), &env)
            .map_err(|_| workflow::Error::Child)?;
        loaded.insert(id, child);
    }
    Ok(snapshot)
}

fn operation(headers: &HeaderMap) -> Result<Uuid, StatusCode> {
    key(headers)?
        .parse::<Uuid>()
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or(StatusCode::BAD_REQUEST)
}

async fn check(c: Caller, State(pool): State<PgPool>, body: Bytes) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let result = compile(&mut db, &body, false).await;
    db.finish(
        "workflow_check",
        if result.is_ok() { "verified" } else { "denied" },
        None,
    )
    .await
    .map_err(status)?;
    Ok(Json(match result {
        Ok(s) => json!({"valid":true,"digest":s.digest()}),
        Err(e) => json!({"valid":false,"reason":e.to_string()}),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistrationQuery {
    revision: Option<i64>,
}

async fn read(
    c: Caller,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let RegistrationQuery { revision } =
        serde_urlencoded::from_str(query.as_deref().unwrap_or_default())
            .map_err(|_| StatusCode::BAD_REQUEST)?;
    if revision.is_some_and(|n| n < 1) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut rows = db.revisions(&name, revision).await.map_err(status)?;
    if revision.is_some() {
        rows.retain(|row| row.state.as_deref() == Some("registered") && row.candidate.is_some());
    }
    db.finish("workflow_read", "allowed", None)
        .await
        .map_err(status)?;
    Ok(Json(json!(rows)))
}

async fn save(
    c: Caller,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let key = operation(&headers)?;
    let expected =
        if headers.get_all("if-match").iter().count() == 1 && headers["if-match"] == "\"0\"" {
            0
        } else {
            expected_revision(&headers)?
        };
    if expected == i64::MAX {
        return Err(StatusCode::BAD_REQUEST);
    }
    let Ok(s) = compile(&mut db, &body, false).await else {
        db.finish("workflow_edit", "denied", Some(key))
            .await
            .map_err(status)?;
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    };
    if s.name() != name {
        return Err(StatusCode::BAD_REQUEST);
    }
    let document: Value = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let result = db.save(&name, expected, key, document, s.digest()).await;
    db.finish(
        "workflow_edit",
        if result.is_ok() { "saved" } else { "denied" },
        Some(key),
    )
    .await
    .map_err(status)?;
    Ok(Json(
        json!({"revision":result.map_err(status)?,"digest":s.digest()}),
    ))
}

async fn freeze(
    c: Caller,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let revision = expected_revision(&headers)?;
    let head = db
        .revisions(&name, Some(revision))
        .await
        .map_err(status)?
        .pop()
        .ok_or(StatusCode::NOT_FOUND)?;
    let snapshot = compile(&mut db, head.document.to_string().as_bytes(), true).await;
    let Some(snapshot) = snapshot.ok().filter(|s| s.digest() == head.digest) else {
        db.finish("workflow_freeze", "denied", None)
            .await
            .map_err(status)?;
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    };
    let candidate = db
        .freeze(&name, revision, snapshot.skill_pins())
        .await
        .map_err(status)?;
    db.finish("workflow_freeze", "queued", Some(candidate))
        .await
        .map_err(status)?;
    Ok(Json(json!({"candidate":candidate})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    input: Box<RawValue>,
    scenario: String,
}

async fn submit(
    c: Caller,
    State(pool): State<PgPool>,
    Path(candidate): Path<Uuid>,
    headers: HeaderMap,
    Json(test): Json<Submission>,
) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let key = operation(&headers)?;
    let document = db.authorized(candidate).await.map_err(status)?;
    let s = compile(&mut db, document.to_string().as_bytes(), false).await;
    let Ok(s) = s else {
        db.finish("workflow_preview", "denied", Some(key))
            .await
            .map_err(status)?;
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    };
    let allowed = match test.scenario.as_str() {
        "default" | "pass" | "alternating" | "stalled" | "retry" | "denied" | "invalid" => true,
        "specialist-denied" | "specialist-unknown" | "specialist-invalid" => s.delegates(),
        "write-unknown" | "write-denied" => s
            .graph()
            .nodes
            .values()
            .any(|n| matches!(n, workflow::Node::McpWrite { .. })),
        "ai-escalate" | "ai-conflict" | "ai-unauthorized" | "ai-forged" => s
            .graph()
            .nodes
            .values()
            .any(|n| matches!(n, workflow::Node::AiDecision { .. })),
        _ => false,
    };
    if !allowed {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let record = s
        .result(&s.graph().entry, test.input.get().as_bytes())
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    if record
        .values()
        .any(|v| v.as_str().is_some_and(|s| s.contains('\0')))
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let task = db
        .submit(candidate, key, json!(record), &test.scenario)
        .await
        .map_err(status)?;
    db.finish("workflow_preview", "queued", Some(task))
        .await
        .map_err(status)?;
    Ok(Json(json!({"task_id":task})))
}

async fn activity(c: Caller, pool: PgPool, id: Uuid, cancel: bool) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let row = db.preview(id, cancel).await.map_err(status)?;
    let pending = if row.phase == "working" && !row.stopping {
        db.pending(id).await.map_err(status)?
    } else {
        None
    };
    db.finish(
        if cancel {
            "workflow_stop"
        } else {
            "workflow_history"
        },
        "allowed",
        Some(id),
    )
    .await
    .map_err(status)?;
    let mut answer = json!(row);
    if let Some(a) = pending {
        answer["approval"] = a
    }
    Ok(Json(answer))
}

async fn respond(
    c: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(d): Json<Decision>,
) -> Answer {
    let mut db = editor(&pool, &c).await?;
    let key = operation(&headers)?;
    let result = db.respond(id, key, d).await;
    db.finish(
        "workflow_response",
        if result.is_ok() { "queued" } else { "denied" },
        Some(id),
    )
    .await
    .map_err(status)?;
    result.map_err(status)?;
    Ok(Json(json!({"accepted":true})))
}
async fn inspect(c: Caller, State(pool): State<PgPool>, Path(id): Path<Uuid>) -> Answer {
    activity(c, pool, id, false).await
}
async fn cancel(c: Caller, State(pool): State<PgPool>, Path(id): Path<Uuid>) -> Answer {
    activity(c, pool, id, true).await
}
