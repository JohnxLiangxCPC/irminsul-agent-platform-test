#[path = "contract/ai.rs"]
mod ai;
#[path = "contract/approval.rs"]
mod approval;
#[path = "contract/bindings.rs"]
mod bindings;
#[path = "contract/nested.rs"]
mod nested;
#[path = "contract/parallel.rs"]
mod parallel;
#[path = "contract/reentry.rs"]
mod reentry;
#[path = "contract/specialist.rs"]
mod specialist;
use contracts::{
    Uuid,
    catalog::{Catalog, Effect, ProjectScope},
    pr,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use workflow::*;

const PR: &[u8] = include_bytes!("../../../spec/fixtures/workflows/pr-risk.json");
const GUIDE: &[u8] = include_bytes!("../../../spec/fixtures/workflows/revise-guide.json");

struct Fixture {
    scope: ProjectScope,
    catalog: Catalog,
    schemas: BTreeMap<(String, String), Value>,
    policy: Policy,
}
impl Fixture {
    fn new() -> Self {
        let catalog = pr::fixture_catalog();
        let schema = json!({"type":"object","additionalProperties":false,"required":["number"],
            "properties":{"number":{"type":"integer","minimum":1}}});
        let policy = Policy {
            specialist: None,
            version: "policy-1".into(),
            max_output_tokens: 1024,
            max_read_bytes: 32768,
            limits: Limits {
                max_cost_units: Some(10000),
                ..Limits::default()
            },
            gates: BTreeMap::new(),
        };
        Self {
            scope: catalog.scope.clone(),
            catalog,
            policy,
            schemas: BTreeMap::from([(("engineering".into(), "github__read_pr".into()), schema)]),
        }
    }
    fn env(&self) -> Environment<'_> {
        Environment {
            scope: &self.scope,
            catalog: &self.catalog,
            schemas: &self.schemas,
            policy: &self.policy,
        }
    }
}

fn build(source: &[u8]) -> Snapshot {
    compile(source, &Fixture::new().env()).unwrap().0
}

fn edited(source: &[u8], change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut value: Value = serde_json::from_slice(source).unwrap();
    change(&mut value["spec"]);
    serde_json::to_vec(&value).unwrap()
}
fn reject(source: &[u8], err: Error) {
    assert_eq!(compile(source, &Fixture::new().env()).err(), Some(err));
}

fn visit(node: &str, id: u128, output: Record) -> Visit {
    Visit {
        node: node.into(),
        id: Uuid::from_u128(id),
        output,
    }
}
fn observed(s: &Snapshot, node: &str, id: u128, output: Value) -> Visit {
    visit(
        node,
        id,
        s.result(node, output.to_string().as_bytes()).unwrap(),
    )
}

#[test]
fn freeze_normalizes_sets_defaults_and_pins_only_portable_content() {
    let mut f = Fixture::new();
    for source in [PR, GUIDE] {
        let (s, b) = compile(source, &f.env()).unwrap();
        let expected = match s.name() {
            "pr-risk" => "sha256:3159e650536369a8e8837876871d9836cf7dc14909e565ae11cff6c98e95537b",
            "revise-guide" => {
                "sha256:704175ea730a90639616263dab7c22cab5b8e4f8b819e50d13aa5bc0ab44d9af"
            }
            _ => panic!(),
        };
        assert_eq!(s.digest(), expected);
        let (restored, old) = Snapshot::restore(s.canonical(), s.digest(), &f.env()).unwrap();
        assert!(old == b);
        assert_eq!(restored.digest(), s.digest());
        let text = std::str::from_utf8(s.canonical()).unwrap();
        for private in ["fixture-pr-read", "sandbox", "policy-1", "connectionRef"] {
            assert!(!text.contains(private));
        }
        let extra = format!("{text} ");
        assert_eq!(
            Snapshot::restore(
                extra.as_bytes(),
                &definition::content_digest(extra.as_bytes()),
                &f.env()
            )
            .err(),
            Some(Error::Integrity)
        );
        assert_eq!(
            Snapshot::restore(s.canonical(), "sha256:wrong", &f.env()).err(),
            Some(Error::Integrity)
        );
    }
    let s = build(GUIDE);
    let reordered = edited(GUIDE, |g| {
        g["loops"]["revise_guide"]["members"] = json!(["route", "review", "research", "writer"]);
        g["loops"]["revise_guide"]
            .as_object_mut()
            .unwrap()
            .remove("context");
        g["loops"]["revise_guide"]
            .as_object_mut()
            .unwrap()
            .remove("maxIterations");
        g["nodes"]["writer"]["maxOutputTokens"] = json!(512);
    });
    assert_eq!(s.digest(), build(&reordered).digest());
    assert_ne!(
        s.digest(),
        build(&edited(
            GUIDE,
            |g| g["loops"]["revise_guide"]["maxIterations"] = json!(4)
        ))
        .digest()
    );
    assert_ne!(
        s.digest(),
        build(&edited(GUIDE, |g| g["nodes"]["writer"]["instructions"] =
            json!("Revise.")))
        .digest()
    );
    let (pr, b) = compile(PR, &f.env()).unwrap();
    assert_eq!(
        pr.schema_pin("read"),
        Some("sha256:5c719e13950aeb0277a31677935c7158d6f964a7ed10c79e29ac51938ed26d08")
    );
    f.catalog.tools[0].target_id = "replacement".into();
    let (other, current) = compile(PR, &f.env()).unwrap();
    assert_eq!(pr.digest(), other.digest());
    assert!(b != current);
    assert_eq!(pr.recheck(&f.env(), &b), Err(Error::Scope));
}

#[test]
fn pr_both_branches_project_only_declared_data() {
    let s = build(PR);
    for (level, status) in [("high", "manual review required"), ("low", "reviewed")] {
        let mut path = vec![observed(
            &s,
            "start",
            1,
            json!({"repository":"demo/review","number":123}),
        )];
        assert_eq!(json!(s.map("read", &path).unwrap()), json!({"number":123}));
        path.push(observed(&s, "read", 2, json!({"text":"fixture diff"})));
        assert_eq!(
            json!(s.map("risk", &path).unwrap()),
            json!({"repository":"demo/review","diff":"fixture diff"})
        );
        path.push(observed(
            &s,
            "risk",
            3,
            json!({"level":level,"report":"summary"}),
        ));
        let decision = s.decide("check", &path, Counter::default()).unwrap();
        let Action::Next(target) = decision.action else {
            panic!()
        };
        path.push(visit("check", 4, Record::new()));
        let output = if level == "low" {
            assert_eq!((decision.rule, target), ("otherwise", "low"));
            assert_eq!(s.map("manual", &path).err(), Some(Error::Path));
            path.push(visit("low", 5, s.map(target, &path).unwrap()));
            "done"
        } else {
            assert_eq!((decision.rule, target), ("then", "manual"));
            assert_eq!(s.map("low", &path).err(), Some(Error::Path));
            target
        };
        assert_eq!(
            json!(s.map(output, &path).unwrap()),
            json!({"status":status,"report":"summary"})
        );
    }
}

#[test]
fn reject_unknown_or_ambiguous_documents_and_effects() {
    for change in [
        json!({"kind":"http"}),
        json!({"kind":"script"}),
        json!({"kind":"skill"}),
        json!({"kind":"wait"}),
        json!({"kind":"approval"}),
        json!({"kind":"mcpWrite"}),
        json!({"kind":"aiDecision"}),
        json!({"kind":"agent"}),
        json!({"kind":"parallel"}),
    ] {
        reject(&edited(PR, |s| s["nodes"]["read"] = change), Error::Format)
    }
    for k in [
        "url",
        "effect",
        "targetId",
        "schemaDigest",
        "credential",
        "layout",
    ] {
        reject(
            &edited(PR, |s| s["nodes"]["read"][k] = json!("unexpected")),
            Error::Format,
        );
    }
    let raw = std::str::from_utf8(PR)
        .unwrap()
        .replace("\"entry\":", r#""entr\u0079":"start","entry":"#);
    reject(raw.as_bytes(), Error::Format);
    reject(&vec![b' '; MAX_BYTES + 1], Error::Format);
    for text in [
        "https://untrusted.invalid",
        "Bearer ABCDEFGHIJKLMNOP",
        "password=sample",
    ] {
        reject(
            &edited(PR, |s| s["nodes"]["risk"]["instructions"] = json!(text)),
            Error::Sensitive,
        );
    }
    reject(
        &edited(PR, |s| {
            s["nodes"]["read"]["retry"]["maxAttempts"] = json!(0)
        }),
        Error::Format,
    );
}

#[test]
fn typed_results_fail_closed_before_branching() {
    let s = build(PR);
    for raw in [
        r#"{"level":"medium","report":"a"}"#,
        r#"{"level":"low","report":"a","next":"done"}"#,
        r#"{"level":"low","level":"high","report":"a"}"#,
        r#"{"level":"high","report":" "}"#,
        r#"{"level":"low"}"#,
    ] {
        assert_eq!(s.result("risk", raw.as_bytes()).err(), Some(Error::Result));
    }
    assert_eq!(
        s.result(
            "read",
            json!({"text":"界".repeat(6000)}).to_string().as_bytes()
        )
        .err(),
        Some(Error::Result)
    );
    let s = build(GUIDE);
    for score in [
        json!(-1),
        json!(101),
        json!(89.5),
        json!(90.0),
        json!("90"),
        json!(null),
    ] {
        assert_eq!(
            s.result(
                "review",
                json!({"score":score,"feedback":"x"}).to_string().as_bytes()
            )
            .err(),
            Some(Error::Result)
        );
    }
}
