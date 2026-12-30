//! Fresh discovery for one immutable principal and connection. Pagination tokens
//! never leave the request that obtained them or cross catalog endpoints.

use crate::{Access, Error, Gateway, Transport};
use contracts::{
    catalog::{Catalog, CatalogTool, Effect, ModelCapability},
    compatibility::{Environment, InferenceEvidence, Workload},
};
use http::{Request, StatusCode, header::CONTENT_TYPE};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub mod exchange;
mod stateless;
pub use stateless::{Inspection, ObservedTool, StatelessCatalog};

const PROTOCOL: &str = "2025-06-18";
const MAX_PAGES: usize = 32;
const MAX_ITEMS: usize = 1024;
const MAX_BYTES: usize = 256 * 1024;

pub struct CatalogClient<T> {
    access: Access,
    transport: T,
    verified_tools: HashSet<String>,
    verified_text: HashSet<String>,
}

/// A pin is issued only after validating a gateway listing. Private routing
/// identifiers stay out of the serialized agent definition.
pub struct Tool {
    access: Access,
    descriptor: CatalogTool,
    schema: Value,
}

impl Tool {
    pub fn descriptor(&self) -> &CatalogTool {
        &self.descriptor
    }

    pub fn schema(&self) -> &Value {
        &self.schema
    }
}

pub struct Discovery {
    pub catalog: Catalog,
    pub tools: Vec<Tool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Models {
    object: String,
    data: Vec<Model>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    id: String,
    tool_calling: bool,
    max_output_tokens: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tools {
    tools: Vec<ListedTool>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedTool {
    name: String,
    target_id: String,
    effect: String,
    input_schema: Value,
}

fn identifier(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && !text.starts_with(['.', '-'])
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

#[derive(Default)]
struct Pages {
    seen: HashSet<String>,
    next: Option<String>,
}

impl Pages {
    fn advance(&mut self, cursor: Option<String>) -> Result<bool, Error> {
        let Some(token) = cursor else {
            return Ok(false);
        };
        // gateway-v1 specifies URL-safe opaque tokens. Never interpret a token as a URL.
        if token.is_empty()
            || token.len() > 512
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || self.seen.len() + 1 >= MAX_PAGES
            || !self.seen.insert(token.clone())
        {
            return Err(Error::Pagination);
        }
        self.next = Some(token);
        Ok(true)
    }
}

fn has_reference(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(k, v)| {
            matches!(k.as_str(), "$ref" | "$dynamicRef" | "$recursiveRef") || has_reference(v)
        }),
        Value::Array(items) => items.iter().any(has_reference),
        _ => false,
    }
}

fn schema_pin(schema: &mut Value) -> Result<[u8; 32], Error> {
    // Only closed, self-contained object schemas are supported by this binding.
    if schema["type"] != "object"
        || !schema["properties"].is_object()
        || schema["additionalProperties"] != false
        || has_reference(schema)
        || jsonschema::validator_for(schema).is_err()
    {
        return Err(Error::Malformed);
    }
    schema.sort_all_objects();
    Ok(Sha256::digest(serde_json::to_vec(schema).map_err(|_| Error::Malformed)?).into())
}

impl<T: Transport> CatalogClient<T> {
    /// The offline binding has no live transport or implicit capability grants.
    pub fn fixture(access: Access, transport: T) -> Result<Self, Error> {
        if access.revision != "gateway-v1" {
            return Err(Error::Binding);
        }
        Self::scoped(access, transport)
    }

    fn scoped(access: Access, transport: T) -> Result<Self, Error> {
        if [
            &access.revision,
            &access.actor,
            &access.environment,
            &access.connection_ref,
            &access.scope.tenant,
            &access.scope.project,
        ]
        .iter()
        .any(|field| field.trim().is_empty())
        {
            return Err(Error::Binding);
        }
        Ok(Self {
            access,
            transport,
            verified_tools: HashSet::new(),
            verified_text: HashSet::new(),
        })
    }

    /// Pass only current probe evidence for this client binding and alias.
    /// An advertised capability alone never enables tool calling.
    pub fn set_evidence(&mut self, alias: &str, evidence: &InferenceEvidence) {
        for (workload, verified) in [
            (Workload::ToolAgent, &mut self.verified_tools),
            (Workload::TextOnly, &mut self.verified_text),
        ] {
            if evidence.check(Environment::Fixture, workload).is_ok() {
                verified.insert(alias.to_owned());
            } else {
                verified.remove(alias);
            }
        }
    }

    async fn exchange(
        &self,
        gateway: Gateway,
        request: Request<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        let reply = self.transport.send(&self.access, gateway, request).await?;
        if reply.revision != self.access.revision {
            return Err(Error::Binding);
        }
        let response = reply.response;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Error::Denied),
            StatusCode::GATEWAY_TIMEOUT | StatusCode::REQUEST_TIMEOUT => {
                return Err(Error::Timeout);
            }
            _ => return Err(Error::Unavailable),
        }
        if response.body().len() > MAX_BYTES
            || response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.split(';').next())
                != Some("application/json")
        {
            return Err(Error::Malformed);
        }
        Ok(response.into_body())
    }

    pub async fn models(&self) -> Result<Vec<ModelCapability>, Error> {
        let mut models = Vec::new();
        let mut names = HashSet::new();
        let mut pages = Pages::default();
        loop {
            let path = match &pages.next {
                None => "/v1/models".to_owned(),
                Some(token) => format!("/v1/models?cursor={token}"),
            };
            let request = Request::get(path)
                .body(Vec::new())
                .map_err(|_| Error::Binding)?;
            let body = self.exchange(Gateway::Llm, request).await?;
            let page: Models = serde_json::from_slice(&body).map_err(|_| Error::Malformed)?;
            if page.object != "list" || models.len() + page.data.len() > MAX_ITEMS {
                return Err(Error::Malformed);
            }
            for model in page.data {
                if !identifier(&model.id)
                    || !names.insert(model.id.clone())
                    || model.max_output_tokens == 0
                {
                    return Err(Error::Malformed);
                }
                models.push(ModelCapability {
                    tool_calling: model.tool_calling && self.verified_tools.contains(&model.id),
                    alias: model.id,
                    max_output_tokens: model.max_output_tokens,
                });
            }
            if !pages.advance(page.next_cursor)? {
                return Ok(models);
            }
        }
    }

    async fn rpc(
        &self,
        namespace: &str,
        id: usize,
        method: &str,
        params: Value,
    ) -> Result<Value, Error> {
        let request = Request::post(format!("/mcp/{namespace}"))
            .header(CONTENT_TYPE, "application/json")
            .body(
                json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
                    .to_string()
                    .into_bytes(),
            )
            .map_err(|_| Error::Binding)?;
        let body = self.exchange(Gateway::Mcp, request).await?;
        let mut reply: Value = serde_json::from_slice(&body).map_err(|_| Error::Malformed)?;
        if reply["jsonrpc"] != "2.0"
            || reply["id"] != id
            || reply.get("error").is_some()
            || !reply["result"].is_object()
        {
            return Err(Error::Malformed);
        }
        Ok(reply["result"].take())
    }

    pub async fn tools(&self, namespace: &str) -> Result<Vec<Tool>, Error> {
        if !identifier(namespace) {
            return Err(Error::Binding);
        }
        let init = self
            .rpc(
                namespace,
                1,
                "initialize",
                json!({
                    "protocolVersion":PROTOCOL, "capabilities":{},
                    "clientInfo":{"name":"irminsul","version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if init["protocolVersion"] != PROTOCOL
            || !init["capabilities"]["tools"].is_object()
            || init["serverInfo"]["version"] != self.access.revision
        {
            return Err(Error::Binding);
        }
        let mut tools = Vec::new();
        let mut names = HashSet::new();
        let mut pages = Pages::default();
        loop {
            let params = match &pages.next {
                None => json!({}),
                Some(token) => json!({"cursor":token}),
            };
            let result = self
                .rpc(namespace, 2 + pages.seen.len(), "tools/list", params)
                .await?;
            let page: Tools = serde_json::from_value(result).map_err(|_| Error::Malformed)?;
            if tools.len() + page.tools.len() > MAX_ITEMS {
                return Err(Error::Malformed);
            }
            for mut tool in page.tools {
                if !identifier(&tool.name)
                    || !names.insert(tool.name.clone())
                    || !identifier(&tool.target_id)
                {
                    return Err(Error::Malformed);
                }
                if tool.effect != "read" {
                    return Err(Error::Denied);
                }
                let pin = schema_pin(&mut tool.input_schema)?;
                tools.push(Tool {
                    access: self.access.clone(),
                    descriptor: CatalogTool {
                        namespace: namespace.into(),
                        name: tool.name,
                        target_id: tool.target_id,
                        effect: Some(Effect::Read),
                        schema_digest: Some(pin),
                    },
                    schema: tool.input_schema,
                });
            }
            if !pages.advance(page.next_cursor)? {
                return Ok(tools);
            }
        }
    }

    pub async fn discover(&self, namespace: &str) -> Result<Discovery, Error> {
        let models = self.models().await?;
        let tools = self.tools(namespace).await?;
        Ok(Discovery {
            catalog: Catalog {
                scope: self.access.scope.clone(),
                connection_ref: self.access.connection_ref.clone(),
                models,
                tools: tools.iter().map(|t| t.descriptor.clone()).collect(),
            },
            tools,
        })
    }

    /// Re-list immediately before an operation. The gateway still enforces its own
    /// grant on execution if permissions change between this check and the call.
    pub async fn revalidate(&self, pin: &Tool) -> Result<(), Error> {
        if pin.access != self.access {
            return Err(Error::Binding);
        }
        let expected = pin.descriptor();
        let current = self
            .tools(&expected.namespace)
            .await?
            .into_iter()
            .find(|t| t.descriptor.name == expected.name)
            .ok_or(Error::Revoked)?;
        if current.descriptor.schema_digest != expected.schema_digest
            || current.descriptor.target_id != expected.target_id
        {
            return Err(Error::Changed);
        }
        Ok(())
    }
}
