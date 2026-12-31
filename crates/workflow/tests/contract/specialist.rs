use super::*;
const DOC: &[u8] = include_bytes!("../../../../spec/fixtures/workflows/pr-specialist.json");

#[test]
fn specialist_pinned_scope_and_answer() {
    let mut f = Fixture::new();
    reject(DOC, Error::Specialist);
    f.policy.specialist = Some(fixture::SPECIALIST_VERSION);
    let (s, b) = compile(DOC, &f.env()).unwrap();
    assert_eq!(
        b.deployment.targets["specialist"],
        fixture::SPECIALIST_VERSION.to_string()
    );
    assert!(s.delegates());
    assert_eq!(
        serde_json::from_slice::<Value>(s.canonical()).unwrap()["runtimeCompatibility"],
        "irminsul-workflow/v1.4"
    );
    Snapshot::restore(s.canonical(), s.digest(), &f.env()).unwrap();
    for bytes in [
        r#"{"report":"a","report":"b"}"#,
        r#"{"report":"valid","url":"override"}"#,
        r#"{"report":1}"#,
    ] {
        assert!(s.result("specialist", bytes.as_bytes()).is_err());
    }
    assert!(
        s.answer(br#"{"status":"reviewed","report":"a","secret":"b"}"#)
            .is_err()
    );
    assert!(
        s.answer(br#"{"status":"reviewed","report":"a","report":"b"}"#)
            .is_err()
    );
    f.policy.specialist = Some(Uuid::from_u128(2));
    assert!(s.recheck(&f.env(), &b).is_err());
    assert!(Snapshot::restore(s.canonical(), s.digest(), &f.env()).is_err());
    f.policy.specialist = Some(fixture::SPECIALIST_VERSION);
    f.scope.project = "other".into();
    f.catalog.scope = f.scope.clone();
    assert!(compile(DOC, &f.env()).is_err());
}
#[test]
fn specialist_no_untrusted_delegation() {
    let mut f = Fixture::new();
    f.policy.specialist = Some(fixture::SPECIALIST_VERSION);
    for (path, value) in [
        ("/check/equals", json!("low")),
        ("/done/input/status", json!({"value":"specialist reviewed"})),
        ("/low/input/message", json!({"value":"pretend"})),
        ("/specialist/input/report", json!({"from":"read.text"})),
        ("/specialist/input/number", json!({"value":123})),
        ("/risk/input/diff", json!({"value":"pretend"})),
        ("/reviewed/input/report", json!({"from":"risk.report"})),
        ("/specialist/agent", json!("other")),
        ("/specialist/version", json!(Uuid::nil())),
    ] {
        let bytes = edited(DOC, |spec| {
            *spec["nodes"].pointer_mut(path).unwrap() = value
        });
        assert!(compile(&bytes, &f.env()).is_err(), "{path}");
    }
    for key in [
        "retry",
        "instructions",
        "url",
        "subject",
        "tenant",
        "credential",
        "depth",
    ] {
        let bytes = edited(DOC, |spec| {
            spec["nodes"]["specialist"][key] = json!("override")
        });
        assert!(compile(&bytes, &f.env()).is_err(), "{key}");
    }
}
