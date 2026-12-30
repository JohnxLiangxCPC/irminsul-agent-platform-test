//! Studio discovery for the configured gateway-v1 sandbox. Only the server
//! supplies clients, project limits and the MCP namespace.
use crate::agents::{self, Caller, FreezeContext, status};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, Request},
    http::{StatusCode, header, request::Parts},
    middleware::{Next, from_fn_with_state, map_response},
    response::Response,
    routing::{get, post},
};
use celestia_client::{Error, Transport, catalog::CatalogClient};
use contracts::catalog::{Catalog, ModelCapability};
use definition::{Limits, Policy};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::{sync::Arc, time::SystemTime};
use storage::{Role, ScopedTx};
use uuid::Uuid;

const NAMESPACE: &str = "engineering";

/// Compose the existing draft routes with fresh discovery on every freeze.
/// Requires a server-verified Identity and Arc<CatalogClient<T>> per request.
pub fn router<T: Transport + Send + Sync + 'static>(pool: PgPool) -> Router {
    let freeze = post(agents::freeze).route_layer(from_fn_with_state(pool.clone(), refresh::<T>));
    let catalog = Router::new()
        .route("/api/v1/connections/test", post(test::<T>))
        .route("/api/v1/catalog/models", get(models::<T>))
        .route("/api/v1/catalog/tools", get(tools::<T>))
        .layer(DefaultBodyLimit::max(1024))
        .layer(map_response(|mut response: Response| async move {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }))
        .with_state(pool.clone());
    agents::routes(pool, freeze).merge(catalog)
}

struct Bound<T> {
    sessions: bool,
    client: Arc<CatalogClient<T>>,
    id: Uuid,
}

impl<T: Transport + Send + Sync + 'static> FromRequestParts<PgPool> for Bound<T> {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Result<Self, StatusCode> {
        let Caller(identity) = Caller::from_request_parts(parts, pool).await?;
        let client = parts
            .extensions
            .get::<Arc<CatalogClient<T>>>()
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?;
        let access = client.access();
        if access.scope != identity.scope
            || access.actor != identity.actor
            || access.environment != "sandbox"
            || access.connection_ref != "sandbox"
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut tx = ScopedTx::begin(pool, &identity).await.map_err(status)?;
        tx.require_role(Role::Author).await.map_err(status)?;
        let id = tx
            .connection_id(&access.connection_ref)
            .await
            .map_err(status)?
            .ok_or(StatusCode::FORBIDDEN)?;
        tx.commit().await.map_err(status)?;
        Ok(Self {
            client,
            id,
            sessions: parts
                .extensions
                .get::<crate::sessions::SandboxSessions>()
                .is_some(),
        })
    }
}

fn upstream(error: Error) -> StatusCode {
    match error {
        Error::Denied | Error::Revoked => StatusCode::FORBIDDEN,
        Error::Unavailable | Error::Timeout => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_GATEWAY,
    }
}

impl<T: Transport> Bound<T> {
    async fn discover(&self) -> Result<Catalog, StatusCode> {
        let mut catalog = self
            .client
            .discover(NAMESPACE)
            .await
            .map_err(upstream)?
            .catalog;
        catalog
            .models
            .retain(|model| self.client.verified_text(&model.alias));
        Ok(catalog)
    }
}

async fn refresh<T: Transport>(
    bound: Bound<T>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    request.extensions_mut().insert(Arc::new(FreezeContext {
        catalog: bound.discover().await?,
        policy: Policy {
            allow_session: bound.sessions,
            ..Policy::default()
        },
    }));
    Ok(next.run(request).await)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Selection {
    connection_ref: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    sessions: bool,
    connection_id: Uuid,
    connection_ref: String,
    actor: String,
    tenant: String,
    project: String,
    revision: String,
    tested_at: u64,
    models: &'static str,
    read_tools: &'static str,
    tool_calling: &'static str,
    limits: Limits,
}

async fn test<T: Transport>(
    bound: Bound<T>,
    request: Result<Json<Selection>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Report>, StatusCode> {
    let access = bound.client.access();
    if request.map_err(|e| e.status())?.connection_ref != access.connection_ref {
        return Err(StatusCode::NOT_FOUND);
    }
    let catalog = bound.discover().await?;
    Ok(Json(Report {
        sessions: bound.sessions,
        connection_id: bound.id,
        connection_ref: access.connection_ref.clone(),
        actor: access.actor.clone(),
        tenant: access.scope.tenant.clone(),
        project: access.scope.project.clone(),
        revision: access.revision.clone(),
        tested_at: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .as_secs(),
        models: if catalog.models.is_empty() {
            "blocked"
        } else {
            "compatible"
        },
        read_tools: if catalog.tools.is_empty() {
            "blocked"
        } else {
            "compatible"
        },
        tool_calling: if catalog.models.is_empty() {
            "unverified"
        } else if catalog.models.iter().any(|m| m.tool_calling) {
            "compatible"
        } else {
            "blocked"
        },
        limits: Policy::default().limits,
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    alias: String,
    max_output_tokens: u32,
    tool_calling: bool,
}

async fn models<T: Transport>(bound: Bound<T>) -> Result<Json<Vec<Model>>, StatusCode> {
    let ceiling = Policy::default().max_output_tokens;
    let models = bound.client.models().await.map_err(upstream)?;
    Ok(Json(
        models
            .into_iter()
            .filter(|m| bound.client.verified_text(&m.alias))
            .map(
                |ModelCapability {
                     alias,
                     max_output_tokens,
                     tool_calling,
                 }| Model {
                    alias,
                    max_output_tokens: max_output_tokens.min(ceiling),
                    tool_calling,
                },
            )
            .collect(),
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Tool {
    name: String,
    namespace: String,
    schema_digest: String,
}

async fn tools<T: Transport>(bound: Bound<T>) -> Result<Json<Vec<Tool>>, StatusCode> {
    use std::fmt::Write;
    let mut tools = Vec::new();
    for tool in bound.client.tools(NAMESPACE).await.map_err(upstream)? {
        let descriptor = tool.descriptor();
        let mut schema_digest = String::from("sha256:");
        for byte in descriptor.schema_digest.ok_or(StatusCode::BAD_GATEWAY)? {
            write!(schema_digest, "{byte:02x}").expect("write to string");
        }
        tools.push(Tool {
            name: descriptor.name.clone(),
            namespace: descriptor.namespace.clone(),
            schema_digest,
        });
    }
    Ok(Json(tools))
}
