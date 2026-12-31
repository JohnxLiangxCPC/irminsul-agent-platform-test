use super::*;

const FORK: &[u8] = include_bytes!("../../../../spec/fixtures/workflows/parallel-pr.json");

#[test]
fn parallel_scoped_inputs_and_deterministic_typed_join() {
    let f = Fixture::new();
    let (s, b) = compile(FORK, &f.env()).unwrap();
    assert_eq!(b.deployment.targets["gather.read"], "fixture-pr-read");
    assert!(s.schema_pin("gather.read").is_some());
    let doc: Value = serde_json::from_slice(s.canonical()).unwrap();
    assert_eq!(doc["runtimeCompatibility"], "irminsul-workflow/v2");
    let (restored, _) = Snapshot::restore(s.canonical(), s.digest(), &f.env()).unwrap();
    let start = observed(&s, "start", 1, json!({"number":123}));
    let fork = restored.fork("gather", &[start]).unwrap();
    assert_eq!(
        json!(fork),
        json!({"read":{"number":123},"research":{"number":123}})
    );
    assert!(s.fork("gather", &[]).is_err());
    let mut records = BTreeMap::new();
    records.insert(
        "research".into(),
        Record::from([("notes".into(), json!("safe"))]),
    );
    assert!(s.join("gather", &records).is_err());
    records.insert(
        "read".into(),
        Record::from([("text".into(), json!("patch"))]),
    );
    let merged = s.join("gather", &records).unwrap();
    assert_eq!(json!(merged), json!({"diff":"patch","notes":"safe"}));
    let mut swapped = records.clone();
    swapped
        .get_mut("research")
        .unwrap()
        .insert("notes".into(), json!(0));
    assert!(s.join("gather", &swapped).is_err());
    records.insert("surprise".into(), Record::default());
    assert!(s.join("gather", &records).is_err());
    let changed = edited(FORK, |g| {
        g["nodes"]["gather"]["branches"]["research"]["instructions"] = json!("Other")
    });
    assert_ne!(build(&changed).digest(), s.digest());
    let mut f = Fixture::new();
    f.catalog.tools[0].effect = Some(Effect::Write);
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Tool));
    let mut f = Fixture::new();
    f.catalog.scope.tenant = "other".into();
    assert_eq!(compile(FORK, &f.env()).err(), Some(Error::Scope));
}

#[test]
fn reject_unbounded_depth_sibling_inputs_and_partial_joins() {
    for (path, value, e) in [
        ("/merge/mode", json!("first"), Error::Format),
        ("/merge/fields/diff", json!("read.missing"), Error::Parallel),
        ("/merge/fields/notes", json!("read.text"), Error::Parallel),
        (
            "/branches/research/input/number/from",
            json!("read.text"),
            Error::Mapping,
        ),
        (
            "/branches/research/fields/notes",
            json!({"type":"integer","min":4,"max":3}),
            Error::Mapping,
        ),
        (
            "/branches/read/input/number",
            json!({"value":0}),
            Error::Schema,
        ),
        ("/branches/read/kind", json!("mcpWrite"), Error::Format),
        ("/branches/research/alias", json!("missing"), Error::Model),
        (
            "/branches/research/maxOutputTokens",
            json!(1025),
            Error::Model,
        ),
    ] {
        reject(
            &edited(FORK, |g| {
                *g["nodes"]["gather"].pointer_mut(path).unwrap() = value
            }),
            e,
        )
    }
    for n in [1, 5] {
        reject(
            &edited(FORK, |g| {
                let branches = &mut g["nodes"]["gather"]["branches"];
                if n == 1 {
                    branches.as_object_mut().unwrap().remove("research");
                } else {
                    for i in 2..n {
                        branches[format!("read{i}")] = branches["read"].clone();
                    }
                }
            }),
            Error::Format,
        );
    }
    reject(
        &edited(FORK, |g| {
            g["nodes"]["gather"]["branches"]["read"] = g["nodes"]["gather"].clone()
        }),
        Error::Format,
    );
    reject(
        &edited(FORK, |g| {
            g["nodes"]["risk"]["input"]["diff"]["from"] = json!("read.text")
        }),
        Error::Mapping,
    );
    reject(
        &edited(FORK, |g| {
            g["nodes"]["gather"]["branches"]["read"]["retry"] = json!({})
        }),
        Error::Format,
    );
    let duplicated = String::from_utf8(FORK.to_vec()).unwrap().replace(
        "\"diff\": \"read.text\"",
        "\"diff\": \"read.text\", \"diff\": \"research.notes\"",
    );
    reject(duplicated.as_bytes(), Error::Format);
}
