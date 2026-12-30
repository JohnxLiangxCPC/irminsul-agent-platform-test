//! Synthetic task only. A harness-observed runtime card and both node
//! reports must point to the release before the fixture returns completion.
use super::*;
use contracts::rollout::{ReleasePin, SmokeReceipt};

fn authorize(h: &HeaderMap) -> Result<(), StatusCode> {
    if h.get("x-fixture-actor").is_some_and(|v| v == "smoke")
        && h.get("x-fixture-environment")
            .is_some_and(|v| v == "target-fixture")
    {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

pub(super) async fn submit(
    State(f): State<Fixture>,
    h: HeaderMap,
    Json(pin): Json<ReleasePin>,
) -> Response {
    f.respond(Operation::Smoke, |w| {
        authorize(&h)?;
        let key = key(&h)?;
        if key != pin.job_id.to_string() || !w.ready_for_smoke(&pin) {
            return Err(StatusCode::CONFLICT);
        }
        let receipt = w
            .smoke
            .entry(key.to_owned())
            .or_insert_with(|| SmokeReceipt {
                task_id: format!("smoke-{key}"),
                pin: pin.clone(),
                completed: true,
            });
        if receipt.pin != pin {
            return Err(StatusCode::CONFLICT);
        }
        Ok(json!(receipt))
    })
}

pub(super) async fn lookup(
    State(f): State<Fixture>,
    h: HeaderMap,
    Path(key): Path<String>,
) -> Response {
    f.respond(Operation::LookupSmoke, |w| {
        authorize(&h)?;
        let receipt = w.smoke.get(&key).ok_or(StatusCode::NOT_FOUND)?;
        if !w.ready_for_smoke(&receipt.pin) {
            return Err(StatusCode::CONFLICT);
        }
        Ok(json!(receipt))
    })
}
