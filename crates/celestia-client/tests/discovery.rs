mod support;

use celestia_client::{Access, Error, Gateway, Grant, Reply, Transport, catalog::CatalogClient};
use contracts::compatibility::{InferenceEvidence, Status};
use definition::{CompileError, Policy};
use http::{Request, StatusCode};
use mock_gateway::{Fault, Fixture, MODEL, Operation::*, READ_TOOL};
use serde_json::{Value, json};
use support::{Offline, access, user};

const DRAFT: &str = include_str!("../../../spec/fixtures/pr-summarizer.yaml");
const NS: &str = "engineering";

fn client(f: &Fixture) -> CatalogClient<Offline> {
    CatalogClient::fixture(user(access()), Offline(f.clone())).unwrap()
}

fn proof() -> InferenceEvidence {
    InferenceEvidence {
        delegated_access: Status::FixturePass,
        tool_calling: Status::FixturePass,
        ..Default::default()
    }
}

#[tokio::test]
async fn scoped_aliases_and_paged_tools_require_separate_model_evidence() {
    let f = Fixture::default();
    f.paginate_catalogs();
    let mut catalog = client(&f);
    catalog.set_evidence("other-alias", &proof());
    let discovered = catalog.discover(NS).await.unwrap();
    assert_eq!(f.attempts(ListModels), 2);
    assert_eq!(f.attempts(Initialize), 1);
    assert_eq!(f.attempts(ListTools), 2);
    assert_eq!(discovered.catalog.models.len(), 1);
    let model = &discovered.catalog.models[0];
    assert_eq!(model.alias, MODEL);
    assert_eq!(model.max_output_tokens, 1024);
    assert!(!model.tool_calling);
    assert_eq!(discovered.tools.len(), 1);
    assert_eq!(discovered.tools[0].descriptor().name, READ_TOOL);
    assert_eq!(discovered.tools[0].schema()["required"], json!(["number"]));
    assert!(matches!(
        definition::compile(
            DRAFT,
            &access().scope,
            &discovered.catalog,
            &Policy::default()
        ),
        Err(CompileError::ModelUnavailable)
    ));
    let bob = CatalogClient::fixture(
        user(Access {
            actor: "bob".into(),
            ..access()
        }),
        Offline(f.clone()),
    )
    .unwrap();
    let hidden = bob.discover(NS).await.unwrap();
    assert!(hidden.catalog.models.is_empty() && hidden.tools.is_empty());
    catalog.set_evidence(MODEL, &proof());
    assert!(catalog.models().await.unwrap()[0].tool_calling);
    f.disable_tool_calling();
    assert!(!catalog.models().await.unwrap()[0].tool_calling);
    assert_eq!(f.attempts(Chat), 0);
}

#[tokio::test]
async fn v03_revoked_tool_cannot_start_execution() {
    let f = Fixture::default();
    f.paginate_catalogs();
    let catalog = client(&f);
    let pin = catalog.tools(NS).await.unwrap().pop().unwrap();
    catalog.revalidate(&pin).await.unwrap();
    f.revoke_read();
    assert_eq!(catalog.revalidate(&pin).await, Err(Error::Revoked));
    assert_eq!(f.attempts(CallTool), 0);
    assert_eq!(f.upstream_reads(), 0);
}

#[tokio::test]
async fn pin_changes_are_detected_before_dispatch_and_on_rebinding() {
    let f = Fixture::default();
    let mut c = client(&f);
    c.set_evidence(MODEL, &proof());
    let first = c.discover(NS).await.unwrap();
    let policy = Policy::default();
    let (snapshot, _) =
        definition::compile(DRAFT, &access().scope, &first.catalog, &policy).unwrap();
    assert_eq!(
        snapshot.definition().tool_schemas[0].schema_digest,
        "sha256:5c719e13950aeb0277a31677935c7158d6f964a7ed10c79e29ac51938ed26d08"
    );
    f.change_read_schema();
    assert_eq!(c.revalidate(&first.tools[0]).await, Err(Error::Changed));
    let current = c.discover(NS).await.unwrap();
    assert!(matches!(
        snapshot.rebind(&access().scope, &current.catalog, &policy),
        Err(CompileError::SchemaChanged)
    ));
    assert_eq!(f.upstream_reads(), 0);
}

fn listing(token: Option<&str>) -> Request<Vec<u8>> {
    let params = token.map(|c| json!({"cursor":c})).unwrap_or(json!({}));
    Request::post("/mcp/engineering")
        .header("content-type", "application/json")
        .body(
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":params})
                .to_string()
                .into_bytes(),
        )
        .unwrap()
}

#[tokio::test]
async fn cursor_and_pin_cannot_cross_principal_project_environment_or_endpoint() {
    let f = Fixture::default();
    f.paginate_catalogs();
    let transport = Offline(f.clone());
    let pin = client(&f).tools(NS).await.unwrap().pop().unwrap();
    let first = transport
        .send(&user(access()), Gateway::Mcp, listing(None))
        .await
        .unwrap();
    let page: Value = serde_json::from_slice(first.response.body()).unwrap();
    let cursor = page["result"]["nextCursor"].as_str().unwrap();
    for i in 0..6 {
        let mut foreign = access();
        match i {
            0 => foreign.actor = "bob".into(),
            1 => foreign.scope.tenant = "other".into(),
            2 => foreign.scope.project = "other".into(),
            3 => foreign.environment = "other".into(),
            4 => foreign.connection_ref = "other".into(),
            _ => foreign.revision = "other".into(),
        }
        let copied = transport
            .send(&user(foreign.clone()), Gateway::Mcp, listing(Some(cursor)))
            .await
            .unwrap();
        assert_eq!(copied.response.status(), StatusCode::FORBIDDEN);
        match CatalogClient::fixture(user(foreign), Offline(f.clone())) {
            Ok(client) => assert_eq!(client.revalidate(&pin).await, Err(Error::Binding)),
            Err(err) => assert_eq!(err, Error::Binding),
        }
    }
    let swapped = Request::get(format!("/v1/models?cursor={cursor}"))
        .body(vec![])
        .unwrap();
    assert_eq!(
        transport
            .send(&user(access()), Gateway::Llm, swapped)
            .await
            .unwrap()
            .response
            .status(),
        StatusCode::FORBIDDEN
    );
    for expected in [StatusCode::OK, StatusCode::FORBIDDEN] {
        let own = transport
            .send(&user(access()), Gateway::Mcp, listing(Some(cursor)))
            .await
            .unwrap();
        assert_eq!(own.response.status(), expected);
    }
}

struct Modified(Offline, fn(&mut Value));

impl Transport for Modified {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        let mut reply = self.0.send(grant, gateway, req).await?;
        let mut json: Value = serde_json::from_slice(reply.response.body()).unwrap();
        (self.1)(&mut json);
        *reply.response.body_mut() = serde_json::to_vec(&json).unwrap();
        Ok(reply)
    }
}

#[tokio::test]
async fn malformed_catalogs_and_ambiguous_or_unsafe_tools_fail_closed() {
    let f = Fixture::default();
    let modified = |edit: fn(&mut Value)| {
        CatalogClient::fixture(user(access()), Modified(Offline(f.clone()), edit)).unwrap()
    };
    for edit in [
        (|v: &mut Value| v["id"] = json!("wrong")) as fn(&mut Value),
        |v| {
            if let Some(tool) = v.pointer_mut("/result/tools/0") {
                tool["inputSchema"]["type"] = json!("array");
            }
        },
        |v| {
            if let Some(tool) = v.pointer_mut("/result/tools/0") {
                tool["inputSchema"]["$ref"] = json!("external");
            }
        },
        |v| {
            if let Some(tool) = v.pointer_mut("/result/tools/0") {
                tool["name"] = json!("../other");
            }
        },
        |v| {
            if let Some(tool) = v.pointer("/result/tools/0").cloned() {
                v["result"]["tools"] = json!([tool, tool]);
            }
        },
    ] {
        assert_eq!(modified(edit).tools(NS).await.err(), Some(Error::Malformed));
    }
    let write = modified(|v| {
        if let Some(tool) = v.pointer_mut("/result/tools/0") {
            tool["effect"] = json!("write");
        }
    });
    assert_eq!(write.tools(NS).await.err(), Some(Error::Denied));
    let protocol = modified(|v| v["result"]["protocolVersion"] = json!("unknown"));
    assert_eq!(protocol.tools(NS).await.err(), Some(Error::Binding));
    let duplicate = modified(|v| v["data"] = json!([v["data"][0], v["data"][0]]));
    assert_eq!(duplicate.models().await.err(), Some(Error::Malformed));
    assert_eq!(f.upstream_reads(), 0);
}

#[tokio::test]
async fn bound_pagination_and_propagate_gateway_failures_without_fallback() {
    let f = Fixture::default();
    let client = client(&f);
    assert_eq!(client.tools("../private").await.err(), Some(Error::Binding));
    assert_eq!(f.attempts(Initialize), 0);
    for (fault, expected) in [
        (Fault::Denied, Error::Denied),
        (Fault::Timeout, Error::Timeout),
        (Fault::Malformed, Error::Malformed),
        (Fault::Unavailable, Error::Unavailable),
    ] {
        f.inject(ListModels, fault);
        assert_eq!(client.models().await.err(), Some(expected));
    }
    assert_eq!(f.attempts(ListModels), 4);
    let bad = CatalogClient::fixture(
        user(access()),
        Modified(Offline(f.clone()), |v| {
            v["nextCursor"] = json!("x&next=bad")
        }),
    )
    .unwrap();
    assert_eq!(bad.models().await.err(), Some(Error::Pagination));
    assert_eq!(f.attempts(ListModels), 5);
    f.paginate_catalogs();
    let cycle = CatalogClient::fixture(
        user(access()),
        Modified(Offline(f.clone()), |v| {
            if v["result"]["tools"].is_array() {
                v["result"]["nextCursor"] = json!("page-1");
            }
        }),
    )
    .unwrap();
    assert_eq!(cycle.tools(NS).await.err(), Some(Error::Pagination));
    assert_eq!(f.attempts(ListTools), 2);
    assert_eq!(f.upstream_reads(), 0);
}
