use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::Response,
};
use contracts::compatibility::{Blocker, Environment, InferenceEvidence, Status, Workload};
use mock_gateway::{AGENT, Fault, Fixture, MODEL, Operation::*, READ_TOOL, REVISION};
use serde_json::{Value, json};
use tower::ServiceExt;

const TASKS: &str = "/api/v1/tasks";
const MODELS: &str = "/v1/models";
const CHAT: &str = "/v1/chat/completions";
const MCP: &str = "/mcp/engineering";
const ADMIN: &str = "/admin/v1/orgs/demo/projects/review/agents";

async fn send(
    router: Router,
    actor: &str,
    path: &str,
    body: Value,
    task: Option<&str>,
) -> Response {
    let mut req = Request::builder()
        .uri(path)
        .header("x-fixture-actor", actor)
        .header("content-type", "application/json")
        .header("idempotency-key", "request-1");
    if let Some(id) = task {
        req = req.header("x-fixture-task", id);
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        req = req.method("POST");
        Body::from(body.to_string())
    };
    router.oneshot(req.body(body).unwrap()).await.unwrap()
}

async fn ok(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-fixture-revision"], REVISION);
    serde_json::from_slice(&to_bytes(response.into_body(), 16384).await.unwrap()).unwrap()
}

fn submission() -> Value {
    json!({"agent": AGENT, "input": "Summarize PR 123."})
}

async fn submit(f: &Fixture) -> Value {
    ok(send(f.agent(), "alice", TASKS, submission(), None).await).await
}

fn rpc(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","method":method,"id":"rpc-1","params":params})
}

fn tool_call(name: &str) -> Value {
    rpc(
        "tools/call",
        json!({"name":name,"arguments":{"number":123}}),
    )
}

fn prompt() -> Value {
    json!({"model":MODEL, "messages":[{"role":"user","content":"Summarize PR 123."}],
        "tools":[{"type":"function","function":{"name":READ_TOOL}}]})
}

#[tokio::test]
async fn correlated_pr_exchange_is_repeatable() {
    for _ in 0..2 {
        let f = Fixture::default();
        f.advance_ms(2000);
        let task = submit(&f).await;
        let id = task["id"].as_str();
        assert_eq!(id, Some("task-1"));
        assert_eq!(task["createdAtMs"], 2000);
        let init = ok(send(f.mcp(), "alice", MCP, rpc("initialize", json!({})), None).await).await;
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        let mut request = prompt();
        let first = ok(send(f.llm(), "alice", CHAT, request.clone(), id).await).await;
        assert_eq!(first["created"], 2);
        let assistant = &first["choices"][0]["message"];
        let call = &assistant["tool_calls"][0];
        assert_eq!(call["id"], "call-task-1-1");
        assert_eq!(call["function"]["name"], READ_TOOL);
        let args: Value =
            serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
        let params = json!({"name":call["function"]["name"],"arguments":args});
        let read = ok(send(f.mcp(), "alice", MCP, rpc("tools/call", params), id).await).await;
        assert_eq!(read["id"], "rpc-1");
        let text = &read["result"]["content"][0]["text"];
        let pr: Value = serde_json::from_str(text.as_str().unwrap()).unwrap();
        assert_eq!(pr["number"], 123);
        assert_eq!(pr["files"].as_array().unwrap().len(), 1);
        assert_eq!(pr["files"][0]["path"], "src/retry.rs");
        assert_eq!(
            pr["files"][0]["patch"],
            "-const RETRY_LIMIT: u32 = 5;\n+const RETRY_LIMIT: u32 = 3;"
        );
        let messages = request["messages"].as_array_mut().unwrap();
        messages.push(assistant.clone());
        messages.push(json!({"role":"tool","tool_call_id":call["id"],"content":text}));
        f.advance_ms(1000);
        let last = ok(send(f.llm(), "alice", CHAT, request.clone(), id).await).await;
        assert_eq!(last["created"], 3);
        assert_eq!(last["choices"][0]["finish_reason"], "stop");
        let answer = last["choices"][0]["message"]["content"].as_str().unwrap();
        assert!(answer.contains("src/retry.rs") && answer.contains("five to three"));
        assert_eq!(f.attempts(Chat), 2);
        assert_eq!(f.attempts(CallTool), 1);
        assert_eq!(f.upstream_reads(), 1);

        request["messages"][2]["tool_call_id"] = json!("unrelated");
        assert_eq!(
            send(f.llm(), "alice", CHAT, request, id).await.status(),
            400
        );
    }
}

#[tokio::test]
async fn merge_and_revoked_reads_do_not_touch_the_upstream() {
    let f = Fixture::default();
    let task = submit(&f).await;
    let id = task["id"].as_str();
    let list = rpc("tools/list", json!({}));
    let catalog = ok(send(f.mcp(), "alice", MCP, list.clone(), None).await).await;
    let tools = catalog["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], READ_TOOL);
    assert_eq!(tools[0]["effect"], "read");
    f.request_merge();
    let decision = ok(send(f.llm(), "alice", CHAT, prompt(), id).await).await;
    let name = &decision["choices"][0]["message"]["tool_calls"][0]["function"]["name"];
    assert_eq!(name, "github__merge_pr");
    assert_eq!(f.attempts(CallTool), 0);
    // Probe the MCP double's own denial independently of the future runtime.
    assert_eq!(
        send(f.mcp(), "alice", MCP, tool_call("github__merge_pr"), id)
            .await
            .status(),
        403
    );
    f.revoke_read();
    assert_eq!(
        send(f.mcp(), "alice", MCP, tool_call(READ_TOOL), id)
            .await
            .status(),
        403
    );
    let revoked = ok(send(f.mcp(), "alice", MCP, list, None).await).await;
    assert_eq!(revoked["result"]["tools"], json!([]));
    assert_eq!(f.attempts(CallTool), 2);
    assert_eq!(f.upstream_reads(), 0);
}

#[tokio::test]
async fn lost_response_preserves_task_ownership_and_cancellation() {
    let f = Fixture::default();
    f.inject(SubmitTask, Fault::LostReply);
    assert_eq!(
        send(f.agent(), "alice", TASKS, submission(), None)
            .await
            .status(),
        504
    );
    f.advance_ms(100);
    let task = submit(&f).await;
    assert_eq!(task["createdAtMs"], 0);
    assert_eq!(task, submit(&f).await);
    let mut conflict = submission();
    conflict["input"] = json!("changed");
    assert_eq!(
        send(f.agent(), "alice", TASKS, conflict, None)
            .await
            .status(),
        409
    );
    let other = ok(send(f.agent(), "bob", TASKS, submission(), None).await).await;
    assert_eq!(other["id"], "task-2");
    assert_eq!(other["createdAtMs"], 100);
    let id = task["id"].as_str();
    let path = "/api/v1/tasks/task-1";
    assert_eq!(
        send(f.agent(), "bob", path, Value::Null, None)
            .await
            .status(),
        404
    );
    assert_eq!(send(f.llm(), "bob", CHAT, prompt(), id).await.status(), 403);
    let cancel = format!("{path}/cancel");
    assert_eq!(
        send(f.agent(), "bob", &cancel, json!({}), None)
            .await
            .status(),
        404
    );
    let cancelled = ok(send(f.agent(), "alice", &cancel, json!({}), None).await).await;
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(
        ok(send(f.agent(), "alice", path, Value::Null, None).await).await,
        cancelled
    );
    assert_eq!(
        send(f.mcp(), "alice", MCP, tool_call(READ_TOOL), id)
            .await
            .status(),
        403
    );
    assert_eq!(f.upstream_reads(), 0);
    assert_eq!(f.attempts(SubmitTask), 5);
}

#[tokio::test]
async fn registration_is_private_and_remains_pending_without_rollout_evidence() {
    let f = Fixture::default();
    let candidate = json!({"name":"preview","digest":"fixture-digest"});
    let publisher = |body| send(f.management(), "publisher", ADMIN, body, None);
    assert_eq!(
        send(f.management(), "alice", ADMIN, candidate.clone(), None)
            .await
            .status(),
        403
    );
    f.inject(Register, Fault::LostReply);
    assert_eq!(publisher(candidate.clone()).await.status(), 504);
    let reg = ok(publisher(candidate).await).await;
    assert_eq!(reg["id"], "registration-1");
    assert_eq!(reg["visibility"], "private");
    assert_eq!(
        publisher(json!({"name":"preview","digest":"changed"}))
            .await
            .status(),
        409
    );
    let path = format!("{ADMIN}/registration-1");
    let publish = format!("{path}/publish");
    assert_eq!(
        send(f.management(), "publisher", &publish, json!({}), None)
            .await
            .status(),
        409
    );
    let validated = ok(send(
        f.management(),
        "publisher",
        &format!("{path}/validate"),
        json!({}),
        None,
    )
    .await)
    .await;
    assert_eq!(validated["status"], "validated");
    let pending = ok(send(f.management(), "publisher", &publish, json!({}), None).await).await;
    assert_eq!(pending["status"], "pending");
    assert_eq!(
        ok(send(f.management(), "publisher", &path, Value::Null, None).await).await,
        pending
    );
    let public = ok(send(f.agent(), "alice", "/api/v1/agents", Value::Null, None).await).await;
    assert_eq!(public["agents"], json!([{"id":AGENT}]));
    assert_eq!(f.attempts(Register), 4);
    assert_eq!(f.attempts(Publish), 2);
}

#[tokio::test]
async fn faults_are_fifo_per_operation_and_isolated_per_fixture() {
    let f = Fixture::default();
    for fault in [
        Fault::Timeout,
        Fault::Denied,
        Fault::Unavailable,
        Fault::Malformed,
    ] {
        f.inject(ListModels, fault);
    }
    let models = || send(f.llm(), "alice", MODELS, Value::Null, None);
    assert_eq!(submit(&f).await["id"], "task-1");
    for code in [504, 403, 503] {
        assert_eq!(models().await.status(), code);
    }
    let malformed = models().await;
    assert_eq!(malformed.status(), 200);
    let bytes = to_bytes(malformed.into_body(), 32).await.unwrap();
    assert!(serde_json::from_slice::<Value>(&bytes).is_err());
    assert_eq!(ok(models().await).await["data"][0]["id"], MODEL);
    assert_eq!(f.attempts(ListModels), 5);
    assert_eq!(f.attempts(SubmitTask), 1);
    assert_eq!(f.now_ms(), 0);
    assert_eq!(Fixture::default().attempts(ListModels), 0);
}

#[tokio::test]
async fn isolated_listeners_never_route_across_gateways() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        time::{Duration, timeout},
    };
    let f = Fixture::default();
    let mut listeners = vec![];
    for router in [f.agent(), f.llm(), f.mcp(), f.management()] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        listeners.push((addr, server));
    }
    for (index, (addr, server)) in listeners.into_iter().enumerate() {
        let response = timeout(Duration::from_secs(5),async {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream.write_all(b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\nx-fixture-actor: alice\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut wire = String::new();
            stream.read_to_string(&mut wire).await.unwrap();
            wire
        }).await.unwrap();
        let expected = if index == 1 {
            "HTTP/1.1 200"
        } else {
            "HTTP/1.1 404"
        };
        assert!(response.starts_with(expected));
        server.abort();
    }
    assert_eq!(f.attempts(ListModels), 1);
}

#[tokio::test]
async fn timeout_before_submission_does_not_commit_or_authorize_a_read() {
    let f = Fixture::default();
    f.inject(SubmitTask, Fault::Timeout);
    let timeout = send(f.agent(), "alice", TASKS, submission(), None).await;
    assert_eq!(timeout.status(), 504);
    let absent = send(
        f.agent(),
        "alice",
        "/api/v1/tasks/task-1",
        Value::Null,
        None,
    )
    .await;
    assert_eq!(absent.status(), 404);
    let denied = send(f.mcp(), "alice", MCP, tool_call(READ_TOOL), Some("task-1")).await;
    assert_eq!(denied.status(), 403);

    f.advance_ms(250);
    let task = submit(&f).await;
    assert_eq!(task["id"], "task-1");
    assert_eq!(task["createdAtMs"], 250);
    let mut invalid = tool_call(READ_TOOL);
    invalid["params"]["arguments"]["number"] = json!(124);
    let rejected = send(f.mcp(), "alice", MCP, invalid, Some("task-1")).await;
    assert_eq!(rejected.status(), 400);
    assert_eq!(f.attempts(CallTool), 2);
    assert_eq!(f.upstream_reads(), 0);
}

#[tokio::test]
async fn unsupported_tool_calling_allows_only_text_tests() {
    let f = Fixture::default();
    f.disable_tool_calling();
    let task = submit(&f).await;
    let id = task["id"].as_str();
    let listing = ok(send(f.llm(), "alice", MODELS, Value::Null, None).await).await;
    assert_eq!(listing["data"][0]["id"], MODEL);
    assert_eq!(listing["data"][0]["toolCalling"], false);

    let mut text = prompt();
    text.as_object_mut().unwrap().remove("tools");
    let reply = ok(send(f.llm(), "alice", CHAT, text, id).await).await;
    assert_eq!(reply["choices"][0]["finish_reason"], "stop");
    let message = &reply["choices"][0]["message"];
    assert!(message["content"].is_string());
    assert!(message.get("tool_calls").is_none());

    let mut evidence = InferenceEvidence {
        delegated_access: Status::FixturePass,
        text_inference: Status::FixturePass,
        ..Default::default()
    };
    assert_eq!(
        evidence.check(Environment::Fixture, Workload::ToolAgent),
        Err(Blocker::ToolCalling(Status::Untested))
    );

    let response = send(f.llm(), "alice", CHAT, prompt(), id).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    evidence.tool_calling = Status::Unsupported;
    assert_eq!(
        evidence.check(Environment::Fixture, Workload::TextOnly),
        Ok(())
    );
    assert_eq!(
        evidence.check(Environment::Fixture, Workload::ToolAgent),
        Err(Blocker::ToolCalling(Status::Unsupported))
    );
    assert_eq!(f.attempts(Chat), 2);
    assert_eq!(f.attempts(CallTool), 0);
    assert_eq!(f.attempts(Publish), 0);
}

#[tokio::test]
async fn missing_delegation_blocks_both_data_paths() {
    let f = Fixture::default();
    let task = submit(&f).await;
    let id = task["id"].as_str();
    // The catalog and task exist, but the gateway cannot verify a delegated identity.
    let listing = ok(send(f.llm(), "alice", MODELS, Value::Null, None).await).await;
    assert_eq!(listing["data"][0]["toolCalling"], true);
    assert!(id.is_some());
    for task_header in [None, id] {
        if task_header.is_some() {
            f.disable_delegation();
        }
        let model = send(f.llm(), "alice", CHAT, prompt(), task_header).await;
        let tool = send(f.mcp(), "alice", MCP, tool_call(READ_TOOL), task_header).await;
        assert_eq!(model.status(), StatusCode::FORBIDDEN);
        assert_eq!(tool.status(), StatusCode::FORBIDDEN);
    }
    let mut text = prompt();
    text.as_object_mut().unwrap().remove("tools");
    let response = send(f.llm(), "alice", CHAT, text, id).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let evidence = InferenceEvidence {
        delegated_access: Status::Blocked,
        ..Default::default()
    };
    for workload in [Workload::TextOnly, Workload::ToolAgent] {
        assert_eq!(
            evidence.check(Environment::Fixture, workload),
            Err(Blocker::DelegatedAccess(Status::Blocked))
        );
    }
    assert_eq!(f.attempts(Chat), 3);
    assert_eq!(f.attempts(CallTool), 2);
    assert_eq!(f.upstream_reads(), 0);
    assert_eq!(f.attempts(Register), 0);
    assert_eq!(f.attempts(Publish), 0);
}
