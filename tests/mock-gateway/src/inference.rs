use axum::{
    Json, Router,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{Fixture, MODEL, Operation, PrCase, READ_TOOL, actor};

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

async fn models(State(f): State<Fixture>, h: HeaderMap, RawQuery(query): RawQuery) -> Response {
    f.respond(Operation::ListModels, |world| {
        let user = actor(&h)?;
        let cursor = query
            .as_deref()
            .map(|q| q.strip_prefix("cursor=").ok_or(StatusCode::BAD_REQUEST))
            .transpose()?;
        if let Some(next) = world.pages.next(Operation::ListModels, &h, cursor)? {
            return Ok(json!({"object":"list","data":[],"nextCursor":next}));
        }
        let mut data = vec![];
        if user == "alice" {
            data.push(json!({"id":MODEL,"toolCalling":!world.text_only,"maxOutputTokens":1024}));
        }
        Ok(json!({"object":"list","data":data}))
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
        let (task, case) = world.delegated_task(&h)?;
        let merge = case.map_or(world.request_merge, |c| c == PrCase::RequestMerge);
        if actor(&h)? != "alice" {
            return Err(StatusCode::FORBIDDEN);
        }
        if req["model"] != MODEL || req["stream"] == true {
            return Err(StatusCode::BAD_REQUEST);
        }
        let messages = req["messages"].as_array().ok_or(StatusCode::BAD_REQUEST)?;
        let tools = req["tools"].as_array().map(Vec::as_slice).unwrap_or_default();
        let expected = call(task, merge);
        let (reason, message) = match messages.as_slice() {
            [prior @ .., user] if user["role"]=="user" && user["content"]=="What was the previous retry limit?" => {
                let answer=match prior {
                    [system, question, reply] if system["role"]=="system" && question["role"]=="user"
                      && question["content"]=="Summarize PR 123." && reply["role"]=="assistant"
                      && reply["content"]=="PR 123 changes src/retry.rs to reduce the retry limit from five to three." => "five",
                    _=>"No previous context.",
                };
                ("stop",json!({"role":"assistant","content":answer}))
            }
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
                if world.text_only || merge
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
                let cursor = params.get("cursor").map(|c| c.as_str().ok_or(StatusCode::BAD_REQUEST)).transpose()?;
                if let Some(next) = world.pages.next(Operation::ListTools, &h, cursor)? {
                    json!({"tools":[], "nextCursor":next})
                } else {
                    let mut tools = vec![];
                    if !world.read_revoked && actor(&h)? == "alice" {
                        let minimum = if world.changed_schema { 2 } else { 1 };
                        tools.push(json!({"name":READ_TOOL, "effect":"read", "targetId":"fixture-pr-read",
                            "inputSchema":{"type":"object","additionalProperties":false,
                                "required":["number"],"properties":{"number":{"type":"integer","minimum":minimum}}}}));
                    }
                    json!({"tools":tools})
                }
            }
            Operation::CallTool => {
                let (_, case) = world.delegated_task(&h)?;
                if actor(&h)? != "alice" || world.read_revoked || params["name"] != READ_TOOL {
                    return Err(StatusCode::FORBIDDEN);
                }
                if params["arguments"] != json!({"number":123}) {
                    return Err(StatusCode::BAD_REQUEST);
                }
                if case == Some(PrCase::ReadTimeout) {
                    return Err(StatusCode::GATEWAY_TIMEOUT);
                }
                world.upstream_reads += 1;
                if case == Some(PrCase::LostReadReply) {
                    return Err(StatusCode::GATEWAY_TIMEOUT);
                }
                json!({"content":[{"type":"text","text":PR}], "isError":false})
            }
            _ => unreachable!(),
        };
        Ok(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
    })
}
