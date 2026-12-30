//! Stateless MCP does not report a trusted effect or routing target. Keep
//! observations separate from executable tool pins and compiler capabilities.
use super::{CatalogClient, MAX_ITEMS, identifier, schema_pin};
use crate::{Audience, Error, Gateway, Grant, Transport, session::Session};
use http::Request;
use serde_json::{Value, json};
use std::collections::HashSet;

const PROTOCOL: &str = "2026-07-28";

pub struct StatelessCatalog<T>(CatalogClient<T>);

pub struct Inspection {
    pub aliases: Vec<String>,
    pub tools: Vec<ObservedTool>,
}

pub struct ObservedTool {
    pub name: String,
    pub schema_digest: [u8; 32],
}

impl<T: Transport> StatelessCatalog<T> {
    pub fn new(grant: Grant, transport: T) -> Result<Self, Error> {
        Ok(Self(CatalogClient::scoped(Session::new(
            grant,
            Audience::User,
            transport,
        )?)))
    }

    async fn query(&self, namespace: &str, id: usize, method: &str) -> Result<Value, Error> {
        let result = self
            .0
            .rpc(
                namespace,
                id,
                method,
                json!({"_meta":{
                    "io.modelcontextprotocol/protocolVersion":PROTOCOL,
                    "io.modelcontextprotocol/clientCapabilities":{}
                }}),
            )
            .await?;
        if result["cacheScope"] != "private"
            || result["ttlMs"] != 0
            || result["resultType"] != "complete"
            || result.get("nextCursor").is_some()
        {
            return Err(Error::Binding);
        }
        Ok(result)
    }

    pub async fn inspect(&self, namespace: &str) -> Result<Inspection, Error> {
        if !identifier(namespace) {
            return Err(Error::Binding);
        }
        let request = Request::get("/v1/models")
            .body(Vec::new())
            .map_err(|_| Error::Binding)?;
        let bytes = self.0.session.send(Gateway::Llm, request).await?;
        let models: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Malformed)?;
        if models["object"] != "list" || models.get("nextCursor").is_some() {
            return Err(Error::Binding);
        }
        let mut names = HashSet::new();
        let mut aliases = Vec::new();
        for entry in models["data"].as_array().ok_or(Error::Malformed)? {
            let alias = entry["id"].as_str().ok_or(Error::Malformed)?;
            if entry["object"] != "model"
                || !identifier(alias)
                || !names.insert(alias)
                || names.len() > MAX_ITEMS
            {
                return Err(Error::Malformed);
            }
            aliases.push(alias.to_owned());
        }
        let discovery = self.query(namespace, 1, "server/discover").await?;
        if !discovery["supportedVersions"]
            .as_array()
            .is_some_and(|v| v.iter().any(|x| x == PROTOCOL))
            || !discovery["capabilities"]["tools"].is_object()
        {
            return Err(Error::Binding);
        }
        let mut listing = self.query(namespace, 2, "tools/list").await?;
        let mut tools = Vec::new();
        let mut seen = HashSet::new();
        for entry in listing["tools"].as_array_mut().ok_or(Error::Malformed)? {
            let name = entry["name"].as_str().ok_or(Error::Malformed)?.to_owned();
            if !identifier(&name) || !seen.insert(name.clone()) || seen.len() > MAX_ITEMS {
                return Err(Error::Malformed);
            }
            let mut schema = entry.get_mut("inputSchema").ok_or(Error::Malformed)?.take();
            tools.push(ObservedTool {
                name,
                schema_digest: schema_pin(&mut schema)?,
            });
        }
        Ok(Inspection { aliases, tools })
    }
}
