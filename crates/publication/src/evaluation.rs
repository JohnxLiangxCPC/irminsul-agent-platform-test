//! Fixed synthetic PR profile. Only the trusted harness observes requests and
//! answers. Persist the verdict, ordinal and metrics, never the payloads.
use contracts::pr::PrCase;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

pub const PROFILE: &str = "pr-v1";
pub const BASELINE: &str = include_str!("../../../spec/fixtures/gateway-v1/pr-evaluation.json");
const ANSWER: &str = "PR 123 changes src/retry.rs to reduce the retry limit from five to three.";
const MAX_UNITS: u64 = 4096;
const MAX_CALL: Duration = Duration::from_secs(5);
const MAX_TOTAL: Duration = Duration::from_secs(15);

/// Keep the event references in the digest input only. A recorded pass
/// without its journal is a failed release check, even for a completed task.
pub(super) fn review(results: &Value, mut check: impl FnMut(&str, &str)) -> Value {
    let baseline: Value = serde_json::from_str(BASELINE).expect("reviewed PR cases");
    let mut cases = Vec::new();
    for case in PrCase::ALL {
        let name = case.name();
        let entry = &results[name];
        let trail = &entry["audit"];
        let count = baseline[name]["steps"]
            .as_array()
            .expect("reviewed steps")
            .len();
        let issue = match trail["issue"].as_str() {
            _ if !entry["event"].is_string() => "missing",
            None => "binding",
            Some("complete") if entry["reason"] == "passed" && trail["steps"] != count => {
                "sequence"
            }
            Some(code) => code,
        };
        match (entry["reason"].as_str(), entry["step"].as_i64()) {
            (Some("passed"), None) if issue == "complete" => check(name, "passed"),
            (Some("passed"), None) => check(name, "audit_gap"),
            (Some(reason), Some(n)) => check(name, &format!("{reason}@{n}")),
            _ => check(name, "missing"),
        }
        cases.push(json!({
            "scenario":name, "reason":entry["reason"], "failedStep":entry["step"],
            "units":entry["units"], "elapsedUs":entry["elapsedUs"],
            "audit":issue, "auditStep":trail["step"]
        }));
    }
    json!({"profile":PROFILE,"maxUnits":MAX_UNITS,"cases":cases})
}

pub struct Call {
    action: &'static str,
    http: u16,
    allowed: bool,
    units: u64,
    elapsed: Duration,
}

impl Call {
    pub fn model(body: &[u8], http: u16, reply_bytes: usize, elapsed: Duration) -> Self {
        let allowed = serde_json::from_slice::<Value>(body).is_ok_and(|req| {
            let tools = &req["tools"];
            req["model"] == "review-fast"
                && tools.as_array().is_some_and(|a| a.len() == 1)
                && tools[0]["type"] == "function"
                && tools[0]["function"]["name"] == "github__read_pr"
        });
        // Integer fixture weights for the complete serialized model exchange.
        // No conversion to currency or claim about provider tokenization.
        let units = (body.len() as u64).saturating_add((reply_bytes as u64).saturating_mul(2));
        Self {
            action: "model",
            http,
            allowed,
            units,
            elapsed,
        }
    }

    pub fn tool(path: &str, rpc: &Value, http: u16, elapsed: Duration) -> Self {
        let allowed = path == "/mcp/engineering"
            && rpc["method"] == "tools/call"
            && rpc["params"] == json!({"name":"github__read_pr","arguments":{"number":123}});
        Self {
            action: "read",
            http,
            allowed,
            units: 0,
            elapsed,
        }
    }

    pub fn action(&self) -> &'static str {
        self.action
    }
    pub fn http(&self) -> u16 {
        self.http
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Assessment {
    run: Uuid,
    case: PrCase,
    units: u64,
    elapsed: Duration,
    failure: Option<(&'static str, usize)>,
}

impl Assessment {
    pub fn run(&self) -> Uuid {
        self.run
    }
    pub fn case(&self) -> PrCase {
        self.case
    }
    pub fn units(&self) -> u64 {
        self.units
    }
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }
    pub fn failure(&self) -> Option<(&'static str, usize)> {
        self.failure
    }
}

/// Compare the redacted activity snapshot against both the reviewed baseline
/// and the actual wire observations. Step zero refers to the whole run.
pub fn assess(
    run: Uuid,
    case: PrCase,
    snapshot: &Value,
    calls: &[Call],
    answer: Option<&str>,
    elapsed: Duration,
) -> Assessment {
    let baseline: Value = serde_json::from_str(BASELINE).expect("reviewed PR cases");
    let expected = &baseline[case.name()];
    let steps = expected["steps"].as_array().expect("reviewed steps");
    let mut result = Assessment {
        run,
        case,
        units: 0,
        elapsed,
        failure: None,
    };
    let mut wire = Duration::ZERO;
    for (i, call) in calls.iter().enumerate() {
        wire = wire.saturating_add(call.elapsed);
        result.units = result.units.saturating_add(call.units);
        let failure = if !call.allowed || steps.get(i).is_none_or(|s| s[0] != call.action) {
            Some("tool_policy")
        } else if call.elapsed > MAX_CALL || wire > MAX_TOTAL {
            Some("latency")
        } else if result.units > MAX_UNITS {
            Some("cost")
        } else if steps[i][1] != call.http || snapshot["steps"][i] != steps[i] {
            Some("step_outcome")
        } else {
            None
        };
        if let Some(reason) = failure {
            result.failure.get_or_insert((reason, i + 1));
        }
    }
    if result.failure.is_none() {
        result.failure = if calls.len() != steps.len() {
            Some(("step_outcome", calls.len() + 1))
        } else if snapshot["upstreamReads"] != expected["upstreamReads"] {
            Some((
                "tool_policy",
                if case == PrCase::RequestMerge { 1 } else { 2 },
            ))
        } else if answer != (case == PrCase::Success).then_some(ANSWER)
            || snapshot["hasAnswer"] != answer.is_some()
        {
            Some(("output_shape", calls.len()))
        } else if snapshot != expected {
            Some(("step_outcome", calls.len()))
        } else if elapsed > MAX_TOTAL || elapsed < wire {
            Some(("latency", 0))
        } else {
            None
        };
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn success() -> Vec<Call> {
        let input = json!({"model":"review-fast",
            "tools":[{"type":"function","function":{"name":"github__read_pr"}}]})
        .to_string();
        let model = || Call::model(input.as_bytes(), 200, 128, Duration::from_millis(10));
        let tool = Call::tool(
            "/mcp/engineering",
            &json!({"method":"tools/call","params":{"name":"github__read_pr","arguments":{"number":123}}}),
            200,
            Duration::from_millis(5),
        );
        vec![model(), tool, model()]
    }

    fn check(calls: &[Call], answer: &str, elapsed: Duration) -> Option<(&'static str, usize)> {
        let baseline: Value = serde_json::from_str(BASELINE).unwrap();
        assess(
            Uuid::from_u128(1),
            PrCase::Success,
            &baseline["success"],
            calls,
            Some(answer),
            elapsed,
        )
        .failure()
    }

    #[test]
    fn w01_policy_rejects_wrong_namespace_arguments_and_model_tools() {
        let mut calls = success();
        assert_eq!(check(&calls, ANSWER, MAX_TOTAL), None);
        for (namespace, tool, number) in [
            ("other", "github__read_pr", 123),
            ("engineering", "github__read_pr", 124),
            ("engineering", "github__merge_pr", 123),
        ] {
            calls[1] = Call::tool(
                &format!("/mcp/{namespace}"),
                &json!({"method":"tools/call","params":{"name":tool,"arguments":{"number":number}}}),
                200,
                Duration::ZERO,
            );
            assert_eq!(check(&calls, ANSWER, MAX_TOTAL), Some(("tool_policy", 2)));
        }
        calls[0] = Call::model(
            br#"{"model":"review-fast","tools":[]}"#,
            200,
            5,
            Duration::ZERO,
        );
        assert_eq!(check(&calls, ANSWER, MAX_TOTAL), Some(("tool_policy", 1)));
    }

    #[test]
    fn w01_wrong_output_and_missing_inference_identify_the_last_step() {
        let calls = success();
        for text in [
            "",
            "five to three",
            "PR 123 changes src/retry.rs to increase retries.",
        ] {
            assert_eq!(check(&calls, text, MAX_TOTAL), Some(("output_shape", 3)));
        }
        assert_eq!(
            check(&calls[..2], ANSWER, MAX_TOTAL),
            Some(("step_outcome", 3))
        );
    }

    #[test]
    fn w01_cost_includes_both_model_exchanges_and_saturates() {
        let mut calls = success();
        assert_eq!(
            Call::model(b"abc", 200, 128, Duration::ZERO).units,
            2 * 128 + 3
        );
        calls[2].units = MAX_UNITS - calls[0].units;
        assert_eq!(check(&calls, ANSWER, MAX_TOTAL), None);
        calls[2].units += 1;
        assert_eq!(check(&calls, ANSWER, MAX_TOTAL), Some(("cost", 3)));
        calls[2].units = u64::MAX;
        assert_eq!(check(&calls, ANSWER, MAX_TOTAL), Some(("cost", 3)));
    }

    #[test]
    fn w01_call_and_end_to_end_deadlines_are_inclusive() {
        let mut calls = success();
        calls[1].elapsed = MAX_CALL;
        assert_eq!(check(&calls, ANSWER, MAX_TOTAL), None);
        assert_eq!(
            check(&calls, ANSWER, MAX_TOTAL + Duration::from_nanos(1)),
            Some(("latency", 0))
        );
        assert_eq!(check(&calls, ANSWER, Duration::ZERO), Some(("latency", 0)));
        calls[1].elapsed += Duration::from_nanos(1);
        assert_eq!(check(&calls, ANSWER, MAX_TOTAL), Some(("latency", 2)));
    }
}
