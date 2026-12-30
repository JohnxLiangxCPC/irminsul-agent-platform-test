//! One inference or MCP read per step. The executor can check cancellation, reserve
//! budget and persist an intent before each step. Errors close this exchange.

use super::{CatalogClient, Tool, identifier};
use crate::{Error, Gateway, RuntimeClient, Transport};
use contracts::catalog::Effect;
use http::{Request, header::CONTENT_TYPE};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};

const MAX_ARGUMENT_BYTES: usize = 16 * 1024;

pub struct Config<'a> {
    pub alias: &'a str,
    pub max_output_tokens: u32,
    pub max_tool_result_bytes: usize,
    /// Only the tools authorized for the pinned version, never the whole catalog.
    pub tools: Vec<&'a Tool>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Operation<'a> {
    Infer,
    Read { id: &'a str, name: &'a str },
}

pub struct Exchange<'a, T> {
    client: &'a CatalogClient<T>,
    config: Config<'a>,
    messages: Vec<Value>,
    context_left: usize,
    ids: HashSet<String>,
    pending: VecDeque<Read<'a>>,
    closed: bool,
}

struct Read<'a> {
    tool: &'a Tool,
    id: String,
    arguments: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    #[serde(rename = "created")]
    _created: u64,
    id: String,
    model: String,
    choices: [Choice; 1],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    index: u32,
    finish_reason: String,
    message: Assistant,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Assistant {
    role: String,
    content: Option<String>,
    tool_calls: Option<Vec<Call>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Call {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: Function,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Function {
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RpcReply {
    jsonrpc: String,
    id: String,
    result: ToolResult,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ToolResult {
    is_error: bool,
    content: [Text; 1],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

impl<'a, T: Transport> Exchange<'a, T> {
    pub fn new(
        runtime: &'a RuntimeClient<T>,
        config: Config<'a>,
        instructions: &str,
        input: &str,
    ) -> Result<Self, Error> {
        let client = runtime.catalog();
        if !identifier(config.alias)
            || config.max_output_tokens == 0
            || config.max_tool_result_bytes == 0
        {
            return Err(Error::Binding);
        }
        let mut names = HashSet::new();
        for tool in &config.tools {
            if tool.access != client.session.grant.access || !names.insert(&tool.descriptor.name) {
                return Err(Error::Binding);
            }
            if tool.descriptor.effect != Some(Effect::Read) {
                return Err(Error::Denied);
            }
        }
        Ok(Self {
            client,
            config,
            messages: vec![
                json!({"role":"system","content":instructions}),
                json!({"role":"user","content":input}),
            ],
            context_left: crate::session::MAX_BYTES,
            ids: HashSet::new(),
            pending: VecDeque::new(),
            closed: false,
        })
    }

    fn model_request(&self) -> Value {
        let c = &self.config;
        let mut body =
            json!({"model": c.alias, "max_tokens": c.max_output_tokens, "messages": self.messages});
        if !c.tools.is_empty() {
            body["tools"] = Value::Array(
                c.tools
                    .iter()
                    .map(|tool| {
                        json!({"type":"function","function":{
                            "name":tool.descriptor.name, "parameters":tool.schema
                        }})
                    })
                    .collect(),
            );
        }
        body
    }

    /// Count the exact serialized request, including schemas. Reserve a separate
    /// byte allowance for output. Neither allowance is a tokenizer estimate.
    pub fn bounded(mut self, bytes: usize, output_reserve: usize) -> Result<Self, Error> {
        let initial = serde_json::to_vec(&self.model_request())
            .map_err(|_| Error::Binding)?
            .len();
        self.context_left = bytes
            .min(crate::session::MAX_BYTES)
            .checked_sub(output_reserve)
            .and_then(|n| n.checked_sub(initial))
            .ok_or(Error::ContextLimit)?;
        Ok(self)
    }

    fn append(&mut self, message: Value) -> Result<(), Error> {
        // The existing messages array is nonempty. Include the comma.
        let len = serde_json::to_vec(&message)
            .map_err(|_| Error::Binding)?
            .len()
            + 1;
        self.context_left = self
            .context_left
            .checked_sub(len)
            .ok_or(Error::ContextLimit)?;
        self.messages.push(message);
        Ok(())
    }

    pub fn next_operation(&self) -> Result<Operation<'_>, Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        Ok(match self.pending.front() {
            None => Operation::Infer,
            Some(read) => Operation::Read {
                id: &read.id,
                name: &read.tool.descriptor.name,
            },
        })
    }

    /// Returns the final answer on stop, or None when another intent is needed.
    pub async fn step(&mut self) -> Result<Option<String>, Error> {
        self.next_operation()?;
        // Leave closed even if the future is dropped during dispatch.
        self.closed = true;
        let answer = match self.pending.pop_front() {
            Some(read) => {
                self.read(read).await?;
                None
            }
            None => self.infer().await?,
        };
        self.closed = answer.is_some();
        Ok(answer)
    }

    async fn post<R: DeserializeOwned>(
        &self,
        gateway: Gateway,
        path: &str,
        data: Value,
    ) -> Result<R, Error> {
        let body = serde_json::to_vec(&data).map_err(|_| Error::Binding)?;
        let request = Request::post(path)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .map_err(|_| Error::Binding)?;
        let bytes = self.client.session.send(gateway, request).await?;
        serde_json::from_slice(&bytes).map_err(|_| Error::Malformed)
    }

    async fn infer(&mut self) -> Result<Option<String>, Error> {
        let c = &self.config;
        let model = self
            .client
            .models()
            .await?
            .into_iter()
            .find(|m| m.alias == c.alias)
            .ok_or(Error::Denied)?;
        if c.max_output_tokens > model.max_output_tokens {
            return Err(Error::Limit);
        }
        if c.tools.is_empty() {
            if !self.client.verified_text.contains(c.alias) {
                return Err(Error::Denied);
            }
        } else {
            if !model.tool_calling {
                return Err(Error::Denied);
            }
            for tool in &c.tools {
                self.client.revalidate(tool).await?;
            }
        }
        let reply: Completion = self
            .post(Gateway::Llm, "/v1/chat/completions", self.model_request())
            .await?;
        let [choice] = reply.choices;
        let message = choice.message;
        if reply.id.trim().is_empty()
            || reply.model != c.alias
            || choice.index != 0
            || message.role != "assistant"
        {
            return Err(Error::Malformed);
        }
        match (choice.finish_reason.as_str(), &message.tool_calls) {
            ("stop", None) => message
                .content
                .filter(|s| !s.trim().is_empty())
                .map(Some)
                .ok_or(Error::Malformed),
            ("tool_calls", Some(calls)) if !calls.is_empty() => {
                // Validate the entire batch before making the first read available.
                for call in calls {
                    self.enqueue(call)?;
                }
                self.append(json!(message))?;
                Ok(None)
            }
            _ => Err(Error::Malformed),
        }
    }

    fn enqueue(&mut self, call: &Call) -> Result<(), Error> {
        if call.kind != "function"
            || call.id.is_empty()
            || call.id.len() > 128
            || !call.id.bytes().all(|b| b.is_ascii_graphic())
            || !self.ids.insert(call.id.clone())
        {
            return Err(Error::Malformed);
        }
        let tool = self
            .config
            .tools
            .iter()
            .find(|t| t.descriptor.name == call.function.name)
            .ok_or(Error::ToolDenied)?;
        if call.function.arguments.len() > MAX_ARGUMENT_BYTES {
            return Err(Error::Limit);
        }
        let arguments =
            serde_json::from_str(&call.function.arguments).map_err(|_| Error::InvalidArguments)?;
        if !jsonschema::validator_for(tool.schema())
            .map_err(|_| Error::Malformed)?
            .is_valid(&arguments)
        {
            return Err(Error::InvalidArguments);
        }
        self.pending.push_back(Read {
            tool,
            id: call.id.clone(),
            arguments,
        });
        Ok(())
    }

    async fn read(&mut self, read: Read<'a>) -> Result<(), Error> {
        self.client.revalidate(read.tool).await?;
        let descriptor = read.tool.descriptor();
        let path = format!("/mcp/{}", descriptor.namespace);
        let body = json!({"jsonrpc":"2.0","method":"tools/call","id":read.id,
            "params":{"name":descriptor.name,"arguments":read.arguments}});
        let reply: RpcReply = self.post(Gateway::Mcp, &path, body).await?;
        let [content] = reply.result.content;
        if reply.jsonrpc != "2.0"
            || reply.id != read.id
            || reply.result.is_error
            || content.kind != "text"
            || content.text.trim().is_empty()
        {
            return Err(Error::Malformed);
        }
        if content.text.len() > self.config.max_tool_result_bytes {
            return Err(Error::Limit);
        }
        // Keep untrusted payloads as strings, even when they resemble messages.
        self.append(json!({"role":"tool","tool_call_id":read.id,"content":content.text}))
    }
}
