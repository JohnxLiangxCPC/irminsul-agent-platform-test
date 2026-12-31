use super::*;
const DOC: &[u8] = include_bytes!("../../../../spec/fixtures/workflows/approval-guide.json");

fn environment(a: &fixture::Authority) -> Environment<'_> {
    Environment {
        scope: &a.catalog.scope,
        catalog: &a.catalog,
        schemas: &a.schemas,
        policy: &a.policy,
    }
}

#[test]
fn r07_only_the_reviewed_draft_can_reach_the_single_synthetic_target() {
    let mut auth = fixture::Authority::fixture();
    let (s, b) = compile(DOC, &environment(&auth)).unwrap();
    assert_eq!(s.schema_pin("post"), Some(fixture::WRITE_SCHEMA));
    assert_eq!(b.deployment.targets["post"], fixture::WRITE_TARGET);
    let canonical: Value = serde_json::from_slice(s.canonical()).unwrap();
    assert_eq!(canonical["runtimeCompatibility"], "irminsul-workflow/v1.3");
    Snapshot::restore(s.canonical(), s.digest(), &environment(&auth)).unwrap();
    for (path, value) in [
        ("/nodes/pause/seconds", json!(0)),
        ("/nodes/approval/timeoutSeconds", json!(601)),
        ("/nodes/review/input/draft", json!({"from":"start.brief"})),
        ("/nodes/approval/input/draft", json!({"from":"start.brief"})),
        ("/nodes/post/input/draft", json!({"from":"writer.draft"})),
        ("/nodes/post/tool", json!("publish")),
        ("/nodes/done/input/status", json!({"value":"recorded"})),
        ("/nodes/route/routes/approve", json!({"next":"post"})),
        (
            "/loops/revise_guide/returns/human_revision/to",
            json!("research"),
        ),
        ("/loops/revise_guide/context", json!({"mode":"replace"})),
    ] {
        let bytes = edited(DOC, |spec| *spec.pointer_mut(path).unwrap() = value);
        assert!(compile(&bytes, &environment(&auth)).is_err(), "{path}");
    }
    let retry = edited(DOC, |spec| {
        spec["nodes"]["post"]["retry"] = json!({"maxAttempts":2,"backoffMs":1})
    });
    assert!(compile(&retry, &environment(&auth)).is_err());
    auth.catalog.tools.last_mut().unwrap().effect = Some(Effect::Read);
    assert!(s.recheck(&environment(&auth), &b).is_err());
    auth.catalog.tools.last_mut().unwrap().effect = Some(Effect::Write);
    auth.catalog.tools.last_mut().unwrap().target_id = "changed".into();
    assert!(compile(DOC, &environment(&auth)).is_err());
}
