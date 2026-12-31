use super::*;
const NESTED: &str = include_str!("../../../../spec/fixtures/workflows/nested-guide.json");

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r08_only_authors_registered_versions_can_be_pinned(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let child = h.freeze("nested-guide", NESTED).await;
    let first = h
        .call("GET", "/drafts/nested-guide", Value::Null, 0, 0)
        .await;
    let draft = json!({"draft":{"type":"text","maxBytes":4096}});
    let parent = json!({"apiVersion":"irminsul.celestia.dev/v1","kind":"Workflow","metadata":{"name":"parent"},
    "spec":{"entry":"start","output":draft,"nodes":{
        "start":{"kind":"input","fields":{"brief":{"type":"text","maxBytes":1024}},"next":"delegate"},
        "delegate":{"kind":"subWorkflow","version":child,"digest":first[0]["digest"],"input":{"brief":{"from":"start.brief"}},"fields":draft,"next":"done"},
        "done":{"kind":"output","input":{"draft":{"from":"delegate.draft"}}}
    }}});
    let (status, check) = request(h.router("alice"), "POST", "/check", parent.clone(), 0, 0).await;
    assert_eq!(status, 200);
    assert_eq!(
        check,
        json!({"valid":false,"reason":"invalid or unavailable child workflow"})
    );
    for (key, bad) in [
        ("version", json!(Uuid::from_u128(42))),
        ("digest", json!(format!("sha256:{}", "1".repeat(64)))),
    ] {
        let mut doc = parent.clone();
        doc["spec"]["nodes"]["delegate"][key] = bad;
        assert_eq!(h.call("POST", "/check", doc, 0, 0).await["valid"], false);
    }
    h.call("PUT", "/drafts/parent", parent, 45, 0).await;
    let candidate = h
        .call("POST", "/drafts/parent/register", Value::Null, 0, 1)
        .await;
    let id: Uuid = serde_json::from_value(candidate["candidate"].clone()).unwrap();
    assert!(h.worker.studio(KEY).await.unwrap());

    // A later child revision cannot silently change an existing parent.
    let mut changed: Value = serde_json::from_str(NESTED).unwrap();
    changed["spec"]["nodes"]["review"]["instructions"] = json!("New independent review");
    h.call("PUT", "/drafts/nested-guide", changed, 46, 1).await;
    let new = h
        .call("POST", "/drafts/nested-guide/register", Value::Null, 0, 2)
        .await;
    assert_ne!(new["candidate"], json!(child));
    assert!(h.worker.studio(KEY).await.unwrap());
    let path = h.start(id, json!({"brief":"test"}), "default", 47).await;
    let result = h.drain(&path).await;
    assert_eq!(result["phase"], "succeeded");
    let activity = &result["activity"];
    assert_eq!(activity["result"]["draft"], "Recovery guide 3");
    let runs = activity["children"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["version"], json!(child));
    assert_eq!(runs[0]["parent"], result["run_id"]);
    assert_eq!(runs[0]["parentVisit"], activity["visits"][1]["visit"]);
    assert_eq!(
        runs[0]["visits"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["reason"] == "return")
            .count(),
        5
    );
    let proof: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.workflow_checks WHERE version_id IN ($1,$2)",
    )
    .bind(child)
    .bind(id)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(proof, 0);
    let path = h.start(id, json!({"brief":"test"}), "invalid", 48).await;
    let result = h.drain(&path).await;
    assert_eq!(result["phase"], "review_required");
    assert_eq!(
        result["activity"]["children"][0]["state"],
        "review_required"
    );
    assert!(result["activity"]["result"].is_null());
}
