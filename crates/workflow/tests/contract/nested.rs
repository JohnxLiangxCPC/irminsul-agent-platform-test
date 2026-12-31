use super::*;

const NESTED: &[u8] = include_bytes!("../../../../spec/fixtures/workflows/nested-guide.json");

#[test]
fn structured_regions_have_unique_owners_and_no_cross_boundary_returns() {
    let s = build(NESTED);
    assert!(s.graph().nested());
    assert_eq!(s.graph().region("route"), Some("revision"));
    assert_eq!(s.graph().region("research"), Some("guide"));
    assert_eq!(s.graph().region("release"), Some("guide"));
    assert_eq!(s.graph().region("done"), None);
    assert_eq!(
        serde_json::from_slice::<Value>(s.canonical()).unwrap()["runtimeCompatibility"],
        "irminsul-workflow/v2"
    );
    for (path, value) in [
        ("/loops/guide/returns/research_again/to", json!("writer")),
        ("/loops/revision/returns/revise/to", json!("research")),
        (
            "/loops/guide/members",
            json!(["research", "writer", "review", "verify", "release"]),
        ),
        ("/loops/revision/exit", json!("done")),
        ("/loops/guide/entry", json!("writer")),
    ] {
        reject(
            &edited(NESTED, |g| *g.pointer_mut(path).unwrap() = value),
            Error::Region,
        );
    }
    reject(
        &edited(NESTED, |g| {
            g["loops"]["third"] = g["loops"]["revision"].clone();
            g["loops"]["third"]["entry"] = json!("review");
            g["loops"]["third"]["members"] = json!(["review", "route"]);
        }),
        Error::Region,
    );
}

fn caller(id: Uuid, child: &Snapshot) -> Vec<u8> {
    json!({"apiVersion":"irminsul.celestia.dev/v1","kind":"Workflow","metadata":{"name":"parent"},
        "spec":{"entry":"start","output":child.graph().output,"nodes":{
            "start":{"kind":"input","fields":{"brief":{"type":"text","maxBytes":1024}},"next":"delegate"},
            "delegate":{"kind":"subWorkflow","version":id,"digest":child.digest(),"input":{"brief":{"from":"start.brief"}},"fields":child.graph().output,"next":"done"},
            "done":{"kind":"output","input":{"draft":{"from":"delegate.draft"}}}
        }}}).to_string().into_bytes()
}

#[test]
fn validate_pinned_tree_interfaces_depth_and_scope() {
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    let leaf = build(NESTED);
    let source = caller(first, &leaf);
    let parent = build(&source);
    let wrapper = build(&caller(second, &parent));
    assert_eq!(parent.next_child(&BTreeMap::new()), Ok(Some(first)));
    let mut loaded = BTreeMap::from([(first, leaf), (second, parent)]);
    assert_eq!(wrapper.next_child(&loaded), Ok(None));
    for (path, value) in [
        (
            "/nodes/delegate/digest",
            json!(format!("sha256:{}", "a".repeat(64))),
        ),
        ("/nodes/delegate/input", json!({"wrong":{"value":"ok"}})),
        ("/nodes/delegate/input", json!({"brief":{"value":3}})),
        ("/nodes/start/fields/brief/maxBytes", json!(1025)),
        ("/nodes/delegate/fields/draft/maxBytes", json!(2048)),
    ] {
        let bad = build(&edited(&source, |g| *g.pointer_mut(path).unwrap() = value));
        assert_eq!(bad.next_child(&loaded), Err(Error::Child));
    }
    let third = Uuid::from_u128(3);
    let deep = build(&caller(third, &wrapper));
    loaded.insert(third, wrapper);
    assert_eq!(deep.next_child(&loaded), Err(Error::Child));
    let mut env = Fixture::new();
    env.scope.tenant = "another".into();
    env.catalog.scope = env.scope.clone();
    loaded.insert(first, compile(NESTED, &env.env()).unwrap().0);
    assert_eq!(build(&source).next_child(&loaded), Err(Error::Child));
    reject(&caller(Uuid::nil(), &loaded[&first]), Error::Child);
    reject(
        &edited(&source, |g| {
            g["nodes"]["delegate"]["version"] = json!("latest")
        }),
        Error::Format,
    );
}
