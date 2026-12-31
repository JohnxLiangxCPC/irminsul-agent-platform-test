use super::*;

#[test]
fn require_a_unique_authorized_read_on_restore_and_recheck() {
    let (s, b) = compile(PR, &Fixture::new().env()).unwrap();
    for effect in [None, Some(Effect::Write)] {
        let mut f = Fixture::new();
        f.catalog.tools[0].effect = effect;
        assert_eq!(s.recheck(&f.env(), &b), Err(Error::Tool));
        assert_eq!(
            Snapshot::restore(s.canonical(), s.digest(), &f.env()).err(),
            Some(Error::Tool)
        );
    }
    let mut f = Fixture::new();
    f.catalog.tools.push(f.catalog.tools[0].clone());
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Tool));
    f.catalog.tools.clear();
    assert_eq!(compile(PR, &f.env()).err(), Some(Error::Tool));
    let mut f = Fixture::new();
    f.catalog.tools[0].schema_digest = None;
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Tool));
    f.catalog.tools[0].schema_digest = Some([1; 32]);
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Schema));
    let mut f = Fixture::new();
    f.catalog.models.clear();
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Model));
    let mut f = Fixture::new();
    f.scope.project = "elsewhere".into();
    assert_eq!(compile(PR, &f.env()).err(), Some(Error::Scope));
    f.catalog.scope = f.scope.clone();
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Scope));
}

#[test]
fn mcp_arguments_must_fit_the_pinned_schema() {
    reject(
        &edited(PR, |g| {
            g["nodes"]["start"]["fields"]["number"]["min"] = json!(0)
        }),
        Error::Schema,
    );
    for input in [
        json!({"number":{"value":0}}),
        json!({"number":{"from":"start.repository"}}),
        json!({"other":{"value":123}}),
        json!({"number":{"value":123},"extra":{"value":true}}),
    ] {
        reject(
            &edited(PR, |g| g["nodes"]["read"]["input"] = input),
            Error::Schema,
        )
    }
    let mut f = Fixture::new();
    f.schemas.values_mut().next().unwrap()["properties"]["number"]["minimum"] = json!(2);
    assert_eq!(compile(PR, &f.env()).err(), Some(Error::Schema));
    f.schemas.clear();
    assert_eq!(compile(PR, &f.env()).err(), Some(Error::Tool));
}

#[test]
fn apply_project_ceilings_and_recheck_without_resetting_them() {
    let mut f = Fixture::new();
    let graph = edited(PR, |g| {
        g["limits"] = json!({"maxAttempts":14,"maxSeconds":300,"maxCostUnits":15000})
    });
    f.policy.limits.max_seconds = 240;
    let (s, b) = compile(&graph, &f.env()).unwrap();
    assert_eq!(
        (
            b.deployment.limits.max_attempts,
            b.deployment.limits.max_seconds,
            b.deployment.limits.max_tokens,
            b.deployment.limits.max_cost_units
        ),
        (14, 240, 100000, Some(10000))
    );
    assert_eq!(s.recheck(&f.env(), &b), Ok(()));
    f.policy.version = "policy-2".into();
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Scope));
    f.policy.version = "policy-1".into();
    f.policy.limits.max_tokens = 511;
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Budget));
    f.policy.limits.max_tokens = 100000;
    for cap in [None, Some(0)] {
        f.policy.limits.max_cost_units = cap;
        assert_eq!(compile(PR, &f.env()).err(), Some(Error::Budget));
    }
    for (k, v) in [
        ("maxSeconds", 601),
        ("maxAttempts", 101),
        ("maxTokens", 100001),
        ("maxCostUnits", 0),
    ] {
        reject(&edited(PR, |g| g["limits"] = json!({k:v})), Error::Format)
    }
}

#[test]
fn mandatory_gates_apply_to_every_success_path_even_if_removed_by_author() {
    let mut f = Fixture::new();
    f.policy.gates.insert(
        "read".into(),
        Gate::Read {
            namespace: "engineering".into(),
            tool: "github__read_pr".into(),
        },
    );
    let raw = edited(PR, |g| g["gates"] = json!([]));
    let (s, b) = compile(&raw, &f.env()).unwrap();
    f.policy.gates.insert("low".into(), Gate::Decision);
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Gate));
    f.policy.gates.remove("low");
    f.policy.gates.insert("risk".into(), Gate::Decision);
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Gate));
    reject(&edited(PR, |g| g["gates"] = json!(["low"])), Error::Gate);
    reject(
        &edited(PR, |g| g["gates"] = json!(["nonexistent"])),
        Error::Gate,
    );
}

#[test]
fn missing_inputs_partial_branch_values_or_incompatible_outputs_are_rejected() {
    for path in ["missing.diff", "read.unknown", "risk.level", "low.message"] {
        reject(
            &edited(PR, |g| {
                g["nodes"]["risk"]["input"]["diff"]["from"] = json!(path)
            }),
            Error::Mapping,
        )
    }
    reject(
        &edited(PR, |g| {
            g["nodes"]["manual"]["input"]["report"]["from"] = json!("low.message")
        }),
        Error::Mapping,
    );
    reject(
        &edited(PR, |g| {
            g["nodes"]["manual"]["input"]["status"] = json!({"value":"posted"})
        }),
        Error::Mapping,
    );
    reject(
        &edited(PR, |g| g["output"]["report"]["maxBytes"] = json!(100)),
        Error::Mapping,
    );
    reject(
        &edited(PR, |g| g["nodes"]["check"]["equals"] = json!(true)),
        Error::Rule,
    );
}

#[test]
fn admitted_binding_cannot_be_reused_by_another_version() {
    let f = Fixture::new();
    let (old, b) = compile(PR, &f.env()).unwrap();
    let changed = build(&edited(PR, |g| {
        g["nodes"]["risk"]["instructions"] = json!("Updated instructions.")
    }));
    assert_ne!(old.digest(), changed.digest());
    assert_eq!(changed.recheck(&f.env(), &b), Err(Error::Integrity));
}

#[test]
fn skill_requires_server_evidence_and_exact_scoped_read_inputs() {
    use definition::{ResolvedSkill, SkillPin, Tool};
    let f = Fixture::new();
    let source = edited(PR, |g| {
        let risk = &mut g["nodes"]["risk"];
        risk.as_object_mut().unwrap().remove("instructions");
        risk["kind"] = json!("skill");
        risk["binding"] = json!({"name":"code-review","version":"1.2.0"});
    });
    let pin = SkillPin {
        name: "code-review".into(),
        version: "1.2.0".into(),
        release_id: Uuid::from_u128(22),
        digest: format!("sha256:{}", "ab".repeat(32)),
    };
    let mut release = ResolvedSkill {
        scope: f.scope.clone(),
        pin: pin.clone(),
        required_tools: vec![Tool {
            namespace: "engineering".into(),
            name: "github__read_pr".into(),
            effect: "read".into(),
        }],
    };
    let with = |r: &ResolvedSkill| {
        Draft::parse(&source)
            .unwrap()
            .compile(&f.env(), std::slice::from_ref(r))
    };
    assert!(matches!(compile(&source, &f.env()), Err(Error::Skill)));
    let (s, b) = with(&release).unwrap();
    assert!(s.skill_pins() == [pin]);
    assert_eq!(s.recheck(&f.env(), &b), Err(Error::Skill));
    assert!(Snapshot::restore(s.canonical(), s.digest(), &f.env()).is_err());
    Snapshot::restore_with_skills(
        s.canonical(),
        s.digest(),
        &f.env(),
        std::slice::from_ref(&release),
    )
    .unwrap();
    release.pin.release_id = Uuid::from_u128(23);
    assert!(matches!(
        Snapshot::restore_with_skills(
            s.canonical(),
            s.digest(),
            &f.env(),
            std::slice::from_ref(&release)
        ),
        Err(Error::Integrity)
    ));
    release.required_tools[0].effect = "write".into();
    assert!(matches!(with(&release), Err(Error::SkillTool)));
    release.scope.project = "foreign".into();
    assert!(matches!(with(&release), Err(Error::Skill)));
    for bad in ["latest", "1.*", "1.0.0-01", "1.0", "^1.2.0"] {
        let raw = edited(&source, |g| {
            g["nodes"]["risk"]["binding"]["version"] = json!(bad)
        });
        assert!(
            Draft::parse(&raw)
                .and_then(|d| d.selectors().map(|_| ()))
                .is_err()
        );
    }
    let forged = edited(&source, |g| {
        g["nodes"]["risk"]["binding"]["digest"] = json!("forged")
    });
    assert!(matches!(Draft::parse(&forged), Err(Error::Format)));
}

#[test]
fn workflow_selectors_deduplicate_without_accepting_version_conflicts() {
    let raw = edited(GUIDE, |g| {
        for key in ["writer", "review"] {
            let n = &mut g["nodes"][key];
            n.as_object_mut().unwrap().remove("instructions");
            n["kind"] = json!("skill");
            n["binding"] = json!({"name":"guide","version":"1.0.0"});
        }
    });
    assert_eq!(Draft::parse(&raw).unwrap().selectors().unwrap().len(), 1);
    let other = edited(&raw, |g| {
        g["nodes"]["review"]["binding"]["version"] = json!("2.0.0")
    });
    assert!(matches!(
        Draft::parse(&other).unwrap().selectors(),
        Err(Error::Skill)
    ));
}
