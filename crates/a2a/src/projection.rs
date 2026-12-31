//! Decode exactly the private A2A 1.0 task projection. Reject duplicate
//! fields before converting any JSON to an untyped value.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    jsonrpc: String,
    id: String,
    result: T,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmissionResult {
    task: Task,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Task {
    id: Uuid,
    context_id: Uuid,
    status: Status,
    #[serde(default, deserialize_with = "present")]
    artifacts: Option<[Artifact; 1]>,
    #[serde(default, deserialize_with = "present")]
    metadata: Option<Outcome>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Status {
    state: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Artifact {
    artifact_id: String,
    parts: [Part; 1],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Outcome {
    outcome: String,
}

pub(super) fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// SendMessage wraps the submitted task. GetTask and CancelTask return
/// the task directly and must match the already admitted runtime ID.
pub fn workflow_reply(
    bytes: &[u8],
    rpc: &str,
    expected: Option<Uuid>,
) -> Result<(Uuid, TaskStatus), Failure> {
    use Failure::InvalidRequest;
    if bytes.len() > 512 * 1024 || !identifier(rpc) {
        return Err(InvalidRequest);
    }
    let (protocol, id, t) = if expected.is_some() {
        let m: Envelope<Task> = serde_json::from_slice(bytes).map_err(|_| InvalidRequest)?;
        (m.jsonrpc, m.id, m.result)
    } else {
        let m: Envelope<SubmissionResult> =
            serde_json::from_slice(bytes).map_err(|_| InvalidRequest)?;
        (m.jsonrpc, m.id, m.result.task)
    };
    if protocol != "2.0"
        || id != rpc
        || t.id.is_nil()
        || t.context_id != t.id
        || expected.is_some_and(|want| want != t.id)
    {
        return Err(InvalidRequest);
    }
    let status = match (t.status.state.as_str(), t.artifacts, t.metadata) {
        ("TASK_STATE_SUBMITTED", None, None) => TaskStatus::Submitted,
        ("TASK_STATE_WORKING", None, None) => TaskStatus::Working,
        ("TASK_STATE_CANCELED", None, None) => TaskStatus::Cancelled,
        ("TASK_STATE_FAILED", None, None) => TaskStatus::Failed,
        ("TASK_STATE_FAILED", None, Some(m)) if m.outcome == "review_required" => {
            TaskStatus::ReviewRequired
        }
        ("TASK_STATE_COMPLETED", Some([artifact]), None) if artifact.artifact_id == "answer" => {
            let [part] = artifact.parts;
            if part.text.trim().is_empty() || part.text.contains('\0') {
                return Err(InvalidRequest);
            }
            TaskStatus::Completed(part.text)
        }
        _ => return Err(InvalidRequest),
    };
    if expected.is_none() && !matches!(status, TaskStatus::Submitted) {
        return Err(InvalidRequest);
    }
    Ok((t.id, status))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip_workflow_states() {
        let id = Uuid::from_u128(3);
        for status in [
            TaskStatus::Submitted,
            TaskStatus::Working,
            TaskStatus::Cancelled,
            TaskStatus::Failed,
            TaskStatus::ReviewRequired,
            TaskStatus::Completed("{}".into()),
        ] {
            let projected = project(id, status);
            let rpc = json!({"jsonrpc":"2.0","id":"test","result":projected});
            let (task, parsed) =
                workflow_reply(rpc.to_string().as_bytes(), "test", Some(id)).unwrap();
            assert_eq!(project(task, parsed), projected);
        }
    }

    #[test]
    fn reject_mismatched_tasks_and_unexpected_artifacts() {
        let id = Uuid::from_u128(7);
        let valid = project(id, TaskStatus::Completed("{}".into()));
        let response = |t: Value| json!({"jsonrpc":"2.0","id":"test","result":t}).to_string();
        for (key, value) in [
            ("contextId", json!(Uuid::nil())),
            ("metadata", Value::Null),
            ("metadata", json!({"outcome":"review_required"})),
            ("instructions", json!("hidden")),
            ("artifacts", json!([])),
            ("status", json!({"state":"TASK_STATE_FAILED"})),
        ] {
            let mut bad = valid.clone();
            bad[key] = value;
            assert!(workflow_reply(response(bad).as_bytes(), "test", Some(id)).is_err());
        }
        let text = response(valid.clone());
        assert!(workflow_reply(text.as_bytes(), "test", Some(Uuid::from_u128(9))).is_err());
        assert!(workflow_reply(text.as_bytes(), "other", Some(id)).is_err());
        assert!(
            workflow_reply(
                text.replace("\"status\":", "\"status\":{},\"status\":")
                    .as_bytes(),
                "test",
                Some(id)
            )
            .is_err()
        );
        assert!(workflow_reply(response(json!({"task":valid})).as_bytes(), "test", None).is_err());
        assert!(
            workflow_reply(
                response(json!({"task":project(id,TaskStatus::Submitted)})).as_bytes(),
                "test",
                None
            )
            .is_ok()
        );
    }
}
