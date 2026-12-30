use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{Fixture, MODEL, Operation, READ_TOOL, actor};

const PR: &str = include_str!("../../../spec/fixtures/gateway-v1/pr-123.json");
const MERGE: &str = include_str!("../../../spec/fixtures/gateway-v1/request-merge.json");

pub(super) fn llm() -> Router<Fixture> {
    Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat))
}

pub(super) fn mcp() -> Router<Fixture> {
    Router::new().route("/mcp/engineering", post(rpc))
}

async fn models(State(f): State<Fixture>, h: HeaderMap) -> Response {
    f.respond(Operation::ListModels, |world| {
        actor(&h)?;
        Ok(json!({"object":"list","data":[{"id":MODEL,"toolCalling":!world.text_only}]}))
    })
}

fn call(task: &str, merge: bool) -> Value {
    let mut call = if merge {
        serde_json::from_str(MERGE).expect("synthetic merge call")
    } else {
        json!({"type":"function","function":{"name":READ_TOOL,"arguments":r#"{"number":123}"#}})
    };
    call["id"] = json!(format!("call-{task}-1"));
    call
}

async fn chat(State(f): State<Fixture>, h: HeaderMap, Json(req): Json<Value>) -> Response {
    f.respond(Operation::Chat, |world| {
        let task = world.delegated_task(&h)?;
        if req["model"] != MODEL || req["stream"] == true {
            return Err(StatusCode::BAD_REQUEST);
        }
        let messages = req["messages"].as_array().ok_or(StatusCode::BAD_REQUEST)?;
        let tools = req["tools"].as_array().map(Vec::as_slice).unwrap_or_default();
        let expected = call(task, world.request_merge);
        let (reason, message) = match messages.as_slice() {
            [.., user] if user["role"] == "user" && tools.is_empty() => {
                ("stop", json!({"role":"assistant","content":"No PR evidence available."}))
            }
            [.., user] if user["role"] == "user" => {
                if world.text_only || tools.len() != 1 || tools[0]["function"]["name"] != READ_TOOL {
                    return Err(StatusCode::UNPROCESSABLE_ENTITY);
                }
                ("tool_calls", json!({"role":"assistant","content":null,"tool_calls":[expected]}))
            }
            [.., assistant, result] if assistant["role"] == "assistant" && result["role"] == "tool" => {
                let evidence = result["content"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok());
                if world.text_only || world.request_merge
                    || assistant["tool_calls"] != json!([expected])
                    || result["tool_call_id"] != expected["id"]
                    || evidence != Some(serde_json::from_str(PR).expect("synthetic PR"))
                {
                    return Err(StatusCode::BAD_REQUEST);
                }
                ("stop", json!({"role":"assistant","content":"PR 123 changes src/retry.rs to reduce the retry limit from five to three."}))
            }
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        Ok(json!({"id":format!("chat-{task}-{reason}"),"model":MODEL,"created":world.now_ms/1000,
            "choices":[{"index":0,"finish_reason":reason,"message":message}]}))
    })
}

async fn rpc(State(f): State<Fixture>, h: HeaderMap, Json(req): Json<Value>) -> Response {
    let op = match req["method"].as_str() {
        Some("initialize") => Operation::Initialize,
        Some("tools/list") => Operation::ListTools,
        Some("tools/call") => Operation::CallTool,
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    f.respond(op, |world| {
        actor(&h)?;
        if req["jsonrpc"] != "2.0" || !(req["id"].is_string() || req["id"].is_number()) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let params = &req["params"];
        let result = match op {
            Operation::Initialize => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},
                "serverInfo":{"name":"synthetic","version":crate::REVISION}}),
            Operation::ListTools => {
                if !params["cursor"].is_null() {
                    return Err(StatusCode::BAD_REQUEST);
                }
                let mut tools = vec![];
                if !world.read_revoked {
                    tools.push(json!({"name":READ_TOOL, "effect":"read",
                        "inputSchema":{"type":"object","additionalProperties":false,
                            "required":["number"],"properties":{"number":{"type":"integer","minimum":1}}}}));
                }
                json!({"tools":tools})
            }
            Operation::CallTool => {
                world.delegated_task(&h)?;
                if world.read_revoked || params["name"] != READ_TOOL {
                    return Err(StatusCode::FORBIDDEN);
                }
                if params["arguments"] != json!({"number":123}) {
                    return Err(StatusCode::BAD_REQUEST);
                }
                world.upstream_reads += 1;
                json!({"content":[{"type":"text","text":PR}], "isError":false})
            }
            _ => unreachable!(),
        };
        Ok(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
    })
}
