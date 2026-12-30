//! Keep the browser surface closed. Only route names, never supplied IDs,
//! query parameters, bodies or credential values, enter refusal evidence.
use super::{Account, Shared, UNAVAILABLE};
use axum::{
    extract::{MatchedPath, Request},
    http::{Method, StatusCode as S},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

fn operation(request: &Request) -> &'static str {
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    match path {
        Some("/portal/v1/agents") => "catalog",
        Some("/portal/v1/favorites/{id}") => "favorite",
        Some("/portal/v1/tasks") if request.method() == Method::POST => "task_submit",
        Some("/portal/v1/tasks") => "task_history",
        Some("/portal/v1/tasks/{reference}/cancel") => "task_cancel",
        Some("/portal/v1/tasks/{reference}") => "task_read",
        Some("/portal/v1/me") => "account",
        _ => {
            let path = request.uri().path();
            if path.ends_with("/export") {
                "export"
            } else if matches!(path.split('/').nth(3), Some("memory" | "sessions")) {
                "memory"
            } else {
                "unsupported"
            }
        }
    }
}

pub(super) async fn serve(
    web: &Shared,
    account: Arc<Account>,
    mut request: Request,
    next: Next,
) -> Result<Response, S> {
    let action = operation(&request);
    // Only the two page handlers accept filters, both with deny_unknown_fields.
    // A read or mutation cannot change its owner or request an export by query.
    let response =
        if request.uri().query().is_some() && !matches!(action, "catalog" | "task_history") {
            S::BAD_REQUEST.into_response()
        } else {
            request.extensions_mut().insert(account.clone());
            next.run(request).await
        };
    if response.status().is_client_error() {
        web.sessions
            .denied(&account, action)
            .await
            .map_err(|_| UNAVAILABLE)?;
    }
    Ok(response)
}
