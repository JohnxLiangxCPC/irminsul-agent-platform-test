mod support;

use celestia_client::{
    Audience, Error, Gateway, Grant, Reply, RuntimeClient, Transport, UserClient,
    catalog::{
        Tool,
        exchange::{Config, Exchange, Operation},
    },
};
use contracts::compatibility::{InferenceEvidence, Status};
use http::Request;
use mock_gateway::{AGENT, Fault, Fixture, MODEL, Operation::*, READ_TOOL};
use serde_json::{Value, json};
use support::{Offline, access, user};

const INPUT: &str = "Summarize PR 123.";
const ID: &str = "call-task-1-1";

type InspectReply = dyn Fn(&Value, &mut Value) + Send + Sync;
struct Inspect(Offline, Box<InspectReply>);

impl Transport for Inspect {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        assert_eq!(grant.audience, Audience::Runtime);
        assert_eq!(grant.task_id.as_deref(), Some("task-1"));
        let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
        let dispatch = req.uri() == "/v1/chat/completions" || body["method"] == "tools/call";
        let mut reply = self.0.send(grant, gateway, req).await?;
        if dispatch && reply.response.status().is_success() {
            let mut response: Value = serde_json::from_slice(reply.response.body()).unwrap();
            (self.1)(&body, &mut response);
            *reply.response.body_mut() = serde_json::to_vec(&response).unwrap();
        }
        Ok(reply)
    }
}

async fn setup(
    inspect: impl Fn(&Value, &mut Value) + Send + Sync + 'static,
) -> (Fixture, RuntimeClient<Inspect>, Tool) {
    let f = Fixture::default();
    let tasks = UserClient::fixture(user(access()), Offline(f.clone())).unwrap();
    let task = tasks.submit(AGENT, INPUT, "request-1").await.unwrap();
    let grant = Grant {
        audience: Audience::Runtime,
        task_id: Some(task.id),
        ..user(access())
    };
    let mut client =
        RuntimeClient::fixture(grant, Inspect(Offline(f.clone()), Box::new(inspect))).unwrap();
    client.set_evidence(
        MODEL,
        &InferenceEvidence {
            delegated_access: Status::FixturePass,
            tool_calling: Status::FixturePass,
            ..Default::default()
        },
    );
    let tool = client
        .catalog()
        .tools("engineering")
        .await
        .unwrap()
        .pop()
        .unwrap();
    (f, client, tool)
}

fn start<'a>(client: &'a RuntimeClient<Inspect>, tools: Vec<&'a Tool>) -> Exchange<'a, Inspect> {
    let config = Config {
        alias: MODEL,
        max_output_tokens: 512,
        max_tool_result_bytes: 1024,
        tools,
    };
    Exchange::new(client, config, "Read only.", INPUT).unwrap()
}

#[tokio::test]
async fn correlated_exchange_preserves_call_and_only_discloses_selected_schema() {
    let (f, client, tool) = setup(|body, _| {
        if body["method"] == "tools/call" {
            assert_eq!(body["id"], ID);
            assert_eq!(
                body["params"],
                json!({"name":READ_TOOL,"arguments":{"number":123}})
            );
            return;
        }
        assert_eq!(body["max_tokens"], 512);
        let tools = &body["tools"];
        assert_eq!(tools.as_array().unwrap().len(), 1);
        assert_eq!(tools[0]["function"]["name"], READ_TOOL);
        assert_eq!(
            tools[0]["function"]["parameters"]["required"],
            json!(["number"])
        );
        assert!(!body.to_string().contains("fixture-pr-read"));
        let messages = &body["messages"];
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["content"], INPUT);
        if messages.as_array().unwrap().len() > 2 {
            assert_eq!(messages[2]["tool_calls"][0]["id"], ID);
            assert_eq!(messages[3]["tool_call_id"], ID);
            assert_eq!(messages[3]["role"], "tool");
            assert!(messages[3]["content"].is_string());
        }
    })
    .await;
    let mut run = start(&client, vec![&tool]);
    assert_eq!(run.next_operation(), Ok(Operation::Infer));
    assert_eq!(run.step().await, Ok(None));
    assert_eq!(
        run.next_operation(),
        Ok(Operation::Read {
            id: ID,
            name: READ_TOOL
        })
    );
    assert_eq!(run.step().await, Ok(None));
    assert_eq!(run.next_operation(), Ok(Operation::Infer));
    let answer = run.step().await.unwrap().unwrap();
    assert!(answer.contains("src/retry.rs") && answer.contains("five to three"));
    assert_eq!(run.step().await, Err(Error::Closed));
    assert_eq!(
        (f.attempts(Chat), f.attempts(CallTool), f.upstream_reads()),
        (2, 1, 1)
    );
}

#[tokio::test]
async fn no_silent_downgrade_or_unverified_text_inference() {
    let (f, mut client, tool) = setup(|body, _| assert!(body.get("tools").is_none())).await;
    f.disable_tool_calling();
    assert_eq!(start(&client, vec![&tool]).step().await, Err(Error::Denied));
    assert_eq!(start(&client, vec![]).step().await, Err(Error::Denied));
    assert_eq!(f.attempts(Chat), 0);
    client.set_evidence(
        MODEL,
        &InferenceEvidence {
            delegated_access: Status::FixturePass,
            text_inference: Status::FixturePass,
            ..Default::default()
        },
    );
    assert!(start(&client, vec![]).step().await.unwrap().is_some());
    assert_eq!(f.attempts(Chat), 1);
    assert_eq!(f.attempts(CallTool), 0);
}

#[tokio::test]
async fn merge_is_denied_before_mcp() {
    let (f, client, tool) = setup(|_, _| {}).await;
    f.request_merge();
    let mut run = start(&client, vec![&tool]);
    assert_eq!(run.step().await, Err(Error::ToolDenied));
    assert_eq!(run.next_operation(), Err(Error::Closed));
    assert_eq!(f.attempts(CallTool), 0);
    assert_eq!(f.upstream_reads(), 0);
}

#[tokio::test]
async fn recheck_before_read_and_before_returning_evidence() {
    for (change, expected) in [
        (Fixture::revoke_read as fn(&Fixture), Error::Revoked),
        (Fixture::change_read_schema, Error::Changed),
    ] {
        for reads in [0, 1] {
            let (f, client, tool) = setup(|_, _| {}).await;
            let mut run = start(&client, vec![&tool]);
            assert_eq!(run.step().await, Ok(None));
            if reads == 1 {
                assert_eq!(run.step().await, Ok(None));
            }
            change(&f);
            assert_eq!(run.step().await.unwrap_err(), expected);
            assert_eq!(run.step().await, Err(Error::Closed));
            assert_eq!(
                (f.attempts(Chat), f.attempts(CallTool), f.upstream_reads()),
                (1, reads, reads)
            );
        }
    }
}

type Mutation = fn(&Value, &mut Value);

#[tokio::test]
async fn reject_invalid_model_batches_before_any_read() {
    let cases: &[(Mutation, Error)] = &[
        (|_, v| v["model"] = json!("other"), Error::Malformed),
        (
            |_, v| v["error"] = json!({"code":"failed"}),
            Error::Malformed,
        ),
        (|_, v| v["choices"] = json!([]), Error::Malformed),
        (
            |_, v| v["choices"][0]["message"]["role"] = json!("system"),
            Error::Malformed,
        ),
        (
            |_, v| v["choices"][0]["finish_reason"] = json!("stop"),
            Error::Malformed,
        ),
        (
            |_, v| v["choices"][0]["message"]["tool_calls"][0]["id"] = json!(""),
            Error::Malformed,
        ),
        (
            |_, v| {
                let calls = &mut v["choices"][0]["message"]["tool_calls"];
                *calls = json!([calls[0], calls[0]]);
            },
            Error::Malformed,
        ),
        (
            |_, v| {
                let calls = &mut v["choices"][0]["message"]["tool_calls"];
                *calls = json!([calls[0], calls[0]]);
                calls[1]["id"] = json!("call2");
                calls[1]["function"]["name"] = json!("github__merge_pr");
            },
            Error::ToolDenied,
        ),
        (
            |_, v| {
                v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] = json!("{")
            },
            Error::InvalidArguments,
        ),
        (
            |_, v| {
                v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
                    json!(r#"{"number":123,"extra":true}"#)
            },
            Error::InvalidArguments,
        ),
        (
            |_, v| {
                v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
                    json!(" ".repeat(16385))
            },
            Error::Limit,
        ),
    ];
    for &(change, ref expected) in cases {
        let (f, client, tool) = setup(change).await;
        let mut run = start(&client, vec![&tool]);
        assert_eq!(&run.step().await.unwrap_err(), expected);
        assert_eq!(run.step().await, Err(Error::Closed));
        assert_eq!(f.attempts(CallTool), 0);
        assert_eq!(f.upstream_reads(), 0);
    }
}

#[tokio::test]
async fn invalid_tool_results_cannot_reach_a_second_model_request() {
    for (pointer, value, expected) in [
        ("/id", json!("other"), Error::Malformed),
        ("/jsonrpc", json!("1.0"), Error::Malformed),
        ("/result/isError", json!(true), Error::Malformed),
        ("/result/content/0/type", json!("image"), Error::Malformed),
        (
            "/result/content/0/text",
            json!("é".repeat(513)),
            Error::Limit,
        ),
    ] {
        let (f, client, tool) = setup(move |_, v| {
            if v.get("result").is_some() {
                *v.pointer_mut(pointer).unwrap() = value.clone();
            }
        })
        .await;
        let mut run = start(&client, vec![&tool]);
        assert_eq!(run.step().await, Ok(None));
        assert_eq!(run.step().await, Err(expected));
        assert_eq!(run.step().await, Err(Error::Closed));
        assert_eq!((f.attempts(Chat), f.upstream_reads()), (1, 1));
    }
}

#[tokio::test]
async fn multi_call_batch_dispatches_sequentially_and_never_replays_a_lost_reply() {
    let (f, client, tool) = setup(|_, v| {
        if v.get("choices").is_some() {
            let calls = &mut v["choices"][0]["message"]["tool_calls"];
            *calls = json!([calls[0], calls[0]]);
            calls[1]["id"] = json!("second:opaque");
        }
    })
    .await;
    let mut run = start(&client, vec![&tool]);
    assert_eq!(run.step().await, Ok(None));
    assert_eq!(
        run.next_operation(),
        Ok(Operation::Read {
            id: ID,
            name: READ_TOOL
        })
    );
    assert_eq!(run.step().await, Ok(None));
    assert_eq!(f.upstream_reads(), 1);
    assert_eq!(
        run.next_operation(),
        Ok(Operation::Read {
            id: "second:opaque",
            name: READ_TOOL
        })
    );
    f.inject(CallTool, Fault::LostReply);
    assert_eq!(run.step().await, Err(Error::Timeout));
    assert_eq!(run.step().await, Err(Error::Closed));
    assert_eq!(
        (f.attempts(Chat), f.attempts(CallTool), f.upstream_reads()),
        (1, 2, 2)
    );
}

#[tokio::test]
async fn bounded_context_reserves_output_and_rejects_oversize_tool_pairs() {
    let (f, client, tool) = setup(|body, reply| {
        if body["method"] == "tools/call" {
            reply["result"]["content"][0]["text"] = json!("\"".repeat(900));
        }
    })
    .await;
    assert!(matches!(
        start(&client, vec![&tool]).bounded(1024, 1000),
        Err(Error::ContextLimit)
    ));
    assert_eq!(f.attempts(Chat), 0);
    let mut exchange = start(&client, vec![&tool]).bounded(2048, 512).unwrap();
    assert_eq!(exchange.step().await, Ok(None));
    assert_eq!(exchange.step().await, Err(Error::ContextLimit));
    assert_eq!(exchange.step().await, Err(Error::Closed));
    assert_eq!(f.attempts(Chat), 1);
    assert_eq!(f.upstream_reads(), 1);
}
