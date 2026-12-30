use celestia_client::{
    Access, Audience, Error, Gateway, Grant, Reply, Transport, catalog::StatelessCatalog,
};
use contracts::catalog::ProjectScope;
use http::{Request, Response};
use serde_json::{Value, json};

struct StatelessDouble {
    cursor: bool,
    version: &'static str,
}

impl Transport for StatelessDouble {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        request: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        assert_eq!(grant.audience, Audience::User);
        let reply = match gateway {
            Gateway::Llm => {
                assert_eq!(request.uri(), "/v1/models");
                json!({"object":"list","data":[{"object":"model","id":"sample"}]})
            }
            Gateway::Mcp => {
                assert_eq!(request.uri(), "/mcp/catalog");
                let req: Value = serde_json::from_slice(request.body()).unwrap();
                let meta = &req["params"]["_meta"];
                assert_eq!(
                    meta["io.modelcontextprotocol/protocolVersion"],
                    "2026-07-28"
                );
                assert!(meta["io.modelcontextprotocol/clientCapabilities"].is_object());
                assert!(req["params"].get("cursor").is_none());
                let mut result = json!({"cacheScope":"private","ttlMs":0,"resultType":"complete"});
                match req["method"].as_str().unwrap() {
                    "server/discover" => {
                        result["supportedVersions"] = json!([self.version]);
                        result["capabilities"] = json!({"tools":{}});
                    }
                    "tools/list" => {
                        result["tools"] = json!([{"name":"example__lookup","inputSchema":{
                            "type":"object","properties":{"n":{"type":"integer"}},
                            "required":["n"],"additionalProperties":false
                        }}]);
                        if self.cursor {
                            result["nextCursor"] = json!("unexpected");
                        }
                    }
                    _ => panic!("unexpected RPC method"),
                }
                json!({"jsonrpc":"2.0","id":req["id"],"result":result})
            }
            _ => panic!("unexpected gateway"),
        };
        Ok(Reply {
            revision: grant.access.revision.clone(),
            response: Response::builder()
                .header("content-type", "application/json")
                .body(reply.to_string().into_bytes())
                .unwrap(),
        })
    }
}

fn client(version: &'static str, cursor: bool) -> StatelessCatalog<StatelessDouble> {
    StatelessCatalog::new(
        Grant {
            audience: Audience::User,
            task_id: None,
            expires_at: tokio::time::Instant::now() + std::time::Duration::from_secs(30),
            access: Access {
                scope: ProjectScope {
                    tenant: "demo".into(),
                    project: "review".into(),
                },
                actor: "test".into(),
                connection_ref: "test".into(),
                environment: "local".into(),
                revision: "stateless-test".into(),
            },
        },
        StatelessDouble { version, cursor },
    )
    .unwrap()
}

#[tokio::test]
async fn stateless_inspection_is_complete_private_and_read_only() {
    let report = client("2026-07-28", false)
        .inspect("catalog")
        .await
        .unwrap();
    assert_eq!(report.aliases, ["sample"]);
    assert_eq!(report.tools.len(), 1);
    assert_eq!(report.tools[0].name, "example__lookup");
    assert_ne!(report.tools[0].schema_digest, [0; 32]);
    assert_eq!(
        client("unsupported", false).inspect("catalog").await.err(),
        Some(Error::Binding)
    );
    assert_eq!(
        client("2026-07-28", true).inspect("catalog").await.err(),
        Some(Error::Binding)
    );
}
