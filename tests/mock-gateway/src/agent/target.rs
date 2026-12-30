//! A single stable Agent Gateway alias. The trusted fixture supplies route
//! discovery and runtime bindings. Callers can supply neither.
use super::*;
use contracts::rollout::ReleasePin;
use ring::hmac;
use std::{pin::Pin, sync::Arc};

type Read = Pin<Box<dyn Future<Output = Option<ReleasePin>> + Send>>;
type Bind = dyn Fn(&ReleasePin) -> Option<(Router, [u8; 32])> + Send + Sync;

#[derive(Clone)]
struct Target {
    current: Arc<dyn Fn() -> Read + Send + Sync>,
    bind: Arc<Bind>,
}

impl Fixture {
    pub fn target_agent<F>(
        &self,
        current: impl Fn() -> F + Send + Sync + 'static,
        bind: impl Fn(&ReleasePin) -> Option<(Router, [u8; 32])> + Send + Sync + 'static,
    ) -> Router
    where
        F: Future<Output = Option<ReleasePin>> + Send + 'static,
    {
        let target = Target {
            current: Arc::new(move || Box::pin(current())),
            bind: Arc::new(bind),
        };
        Router::new()
            .route("/api/v1/tasks", post(submit_target))
            .route("/api/v1/tasks/{id}", get(read))
            .route("/api/v1/tasks/{id}/cancel", post(cancel_target))
            .layer(Extension(target))
            .with_state(self.clone())
    }
}

impl Target {
    fn route(&self, pin: ReleasePin) -> Result<SignedRoute, StatusCode> {
        let (runtime, key) = (self.bind)(&pin).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(SignedRoute {
            version: pin.version_id.to_string(),
            release: Some(pin),
            runtime,
            preview: false,
            key: hmac::Key::new(hmac::HMAC_SHA256, &key),
        })
    }
}

fn authorize(h: &HeaderMap) -> Result<(), StatusCode> {
    if actor(h)? != "alice"
        || !h
            .get("x-fixture-environment")
            .is_some_and(|e| e == contracts::pr::TARGET_ENV)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

fn reject(code: StatusCode) -> Response {
    ([("x-fixture-revision", crate::REVISION)], code).into_response()
}

async fn submit_target(
    State(f): State<Fixture>,
    Extension(target): Extension<Target>,
    h: HeaderMap,
    req: Json<Request>,
) -> Response {
    let admission = async {
        authorize(&h)?;
        let key = key(&h)?;
        let saved = {
            let world = f.0.lock().unwrap();
            if world.no_delegation {
                return Err(StatusCode::FORBIDDEN);
            }
            world
                .tasks
                .iter()
                .find(|t| t.owner == "alice" && t.key == key && t.release.is_some())
                .and_then(|t| t.release.clone())
        };
        // Idempotency belongs to the caller and operation, not the current alias.
        let pin = match saved {
            Some(pin) => pin,
            None => {
                let pin = (target.current)().await.ok_or(StatusCode::NOT_FOUND)?;
                let world = f.0.lock().unwrap();
                if !world.ready_for_smoke(&pin)
                    || !world
                        .smoke
                        .get(&pin.job_id.to_string())
                        .is_some_and(|s| s.completed && s.pin == pin)
                {
                    return Err(StatusCode::CONFLICT);
                }
                pin
            }
        };
        target.route(pin)
    }
    .await;
    match admission {
        Ok(route) => submit(State(f), h, Some(Extension(route)), req).await,
        Err(code) => reject(code),
    }
}

async fn read(
    State(f): State<Fixture>,
    Extension(target): Extension<Target>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    control(f, target, id, h, false).await
}
async fn cancel_target(
    State(f): State<Fixture>,
    Extension(target): Extension<Target>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    control(f, target, id, h, true).await
}

async fn control(f: Fixture, target: Target, id: String, h: HeaderMap, cancel: bool) -> Response {
    if let Err(code) = authorize(&h) {
        return reject(code);
    }
    let pin =
        f.0.lock()
            .unwrap()
            .tasks
            .iter()
            .find(|t| t.id == id && t.owner == "alice")
            .and_then(|t| t.release.clone());
    match pin
        .ok_or(StatusCode::NOT_FOUND)
        .and_then(|p| target.route(p))
    {
        Ok(route) => private::control(f, route, id, h, cancel).await,
        Err(code) => reject(code),
    }
}
