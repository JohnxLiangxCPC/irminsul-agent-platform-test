//! Read-only Agent Gateway discovery. A public card is metadata, never an
//! instruction to contact a runtime, exchange credentials or follow a URL.
use crate::{Audience, Error, Gateway, Grant, Transport, catalog::identifier, session::Session};
use http::Request;
use serde::Deserialize;
use std::collections::HashSet;

pub struct AgentDirectory<T>(Session<T>);

#[derive(Debug)]
pub struct PublishedAgent {
    pub id: String,
    pub name: String,
    pub description: String,
    pub accepts_text: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    data: Vec<Card>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Card {
    name: String,
    display_name: Option<String>,
    description: String,
    default_input_modes: Vec<String>,
    supported_interfaces: Vec<Interface>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Interface {
    protocol_binding: String,
    protocol_version: String,
}

impl<T: Transport> AgentDirectory<T> {
    pub fn new(grant: Grant, transport: T) -> Result<Self, Error> {
        Ok(Self(Session::new(grant, Audience::User, transport)?))
    }

    /// The authorized endpoint returns one complete snapshot. Never treat
    /// an unknown page format as a complete set of visible IDs.
    pub async fn list(&self) -> Result<Vec<PublishedAgent>, Error> {
        let request = Request::get("/api/v1/agents")
            .body(vec![])
            .map_err(|_| Error::Binding)?;
        decode(&self.0.send(Gateway::Agent, request).await?)
    }
}

fn decode(bytes: &[u8]) -> Result<Vec<PublishedAgent>, Error> {
    let listing: Listing = serde_json::from_slice(bytes).map_err(|_| Error::Malformed)?;
    if listing.data.len() > 1024 {
        return Err(Error::Limit);
    }
    let mut seen = HashSet::new();
    let mut agents = Vec::new();
    for card in listing.data {
        let id = card.name;
        let name = card.display_name.unwrap_or_else(|| id.clone());
        if !identifier(&id)
            || !seen.insert(id.clone())
            || name.trim().is_empty()
            || name.chars().count() > 128
            || card.description.chars().count() > 2048
            || card.supported_interfaces.is_empty()
        {
            return Err(Error::Malformed);
        }
        let accepts_text = card.default_input_modes.iter().any(|m| m == "text/plain")
            && card
                .supported_interfaces
                .iter()
                .any(|i| i.protocol_binding == "JSONRPC" && i.protocol_version == "1.0");
        agents.push(PublishedAgent {
            id,
            name,
            description: card.description,
            accepts_text,
        });
    }
    agents.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(agents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn require_complete_card_list_and_unique_safe_names() {
        let card = json!({"name":"external","description":"summary","defaultInputModes":["image/png"],
            "supportedInterfaces":[{"protocolBinding":"JSONRPC","protocolVersion":"1.0","url":"https://private.invalid"}]});
        let list = |value: serde_json::Value| decode(&serde_json::to_vec(&value).unwrap());
        let result = list(json!({"data":[card]})).unwrap();
        assert_eq!(result[0].name, "external");
        assert!(!result[0].accepts_text);
        assert!(list(json!({"data":[card,card]})).is_err());
        assert!(list(json!({"data":[card],"nextCursor":"more"})).is_err());
        let mut invalid = card;
        invalid["name"] = json!("../other");
        assert!(list(json!({"data":[invalid]})).is_err());
    }
}
