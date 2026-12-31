use super::*;

const AI: &[u8] = include_bytes!("../../../../spec/fixtures/workflows/ai-guide.json");

fn review(decision: &str, score: i32) -> Value {
    json!({"decision":decision,"score":score,"reason":"private reason","feedback":"private correction"})
}

#[test]
fn r06_only_fixed_labels_in_their_score_bands_or_escalation() {
    let s = build(AI);
    for score in 0..=100 {
        for label in ["research", "revise", "approve", "escalate"] {
            let value = review(label, score);
            let valid = label == "escalate"
                || label
                    == match score {
                        0..=59 => "research",
                        60..=89 => "revise",
                        _ => "approve",
                    };
            let output = s.result("review", value.to_string().as_bytes());
            assert_eq!(output.is_ok(), valid, "{label} at {score}");
            let path = [
                observed(&s, "start", 1, json!({"brief":"work"})),
                observed(&s, "research", 2, json!({"notes":"notes"})),
                observed(&s, "writer", 3, json!({"draft":"draft"})),
                visit("review", 4, serde_json::from_value(value).unwrap()),
            ];
            // An independently restored prefix cannot evade the same check.
            let choice = s.decide("route", &path, Counter::default());
            if !valid {
                assert!(matches!(choice, Err(Error::Result)));
                continue;
            }
            let d = choice.unwrap();
            assert_eq!(d.rule, label);
            match d.action {
                Action::Next(id) => assert_eq!((label, id), ("approve", "approval")),
                Action::Review(r) => assert_eq!((label, r), ("escalate", Reason::Escalation)),
                Action::Reenter(plan) => {
                    assert_eq!(
                        plan.to,
                        if label == "research" {
                            "research"
                        } else {
                            "writer"
                        }
                    );
                    assert_eq!(plan.fields["comments"].source_visit, path[3].id);
                    assert_eq!(plan.counter.iteration, 2);
                    assert_eq!(plan.counter.best, Some(score));
                }
            }
        }
    }
}

#[test]
fn r06_no_targets_extra_fields_oversized_text_or_approval_authority() {
    let s = build(AI);
    for bad in [
        br#"{"decision":"approve","score":90,"reason":"x","feedback":"x","decis\u0069on":"approve"}"#.as_slice(),
        br#"{"decision":"approve","score":90.0,"reason":"x","feedback":"x"}"#,
        b"not JSON", b"{}", b"null",
    ]{
        assert_eq!(s.result("review",bad),Err(Error::Result))
    }
    for (field, bad) in [
        ("decision", json!("publish")),
        ("decision", json!("approval")),
        ("decision", json!("APPROVE")),
        ("score", json!(-1)),
        ("score", json!(101)),
        ("score", json!("95")),
        ("next", json!("writer")),
        ("target", json!("approval")),
        ("approved", json!(true)),
        ("feedback", json!(" ")),
        ("feedback", json!("a".repeat(513))),
        ("reason", json!("界".repeat(171))),
    ] {
        let mut v = review("approve", 95);
        v[field] = bad;
        assert_eq!(
            s.result("review", v.to_string().as_bytes()),
            Err(Error::Result)
        );
    }
    assert!(
        s.result("review", review("escalate", -1).to_string().as_bytes())
            .is_err()
    );
}

#[test]
fn r06_freeze_review_contract_and_require_the_declared_gate() {
    let mut f = Fixture::new();
    f.policy.gates.insert("route".into(), Gate::AiDecision);
    assert!(matches!(compile(GUIDE, &f.env()), Err(Error::Gate)));
    let (s, b) = compile(AI, &f.env()).unwrap();
    let bytes: Value = serde_json::from_slice(s.canonical()).unwrap();
    assert_eq!(bytes["runtimeCompatibility"], "irminsul-workflow/v1.2");
    Snapshot::restore(s.canonical(), s.digest(), &f.env()).unwrap();
    s.recheck(&f.env(), &b).unwrap();
    for (field, bad) in [
        ("/nodes/approval/kind", json!("output")),
        ("/nodes/route/routes/escalate", json!({"next":"approval"})),
        (
            "/nodes/route/routes/revise",
            json!({"reenter":"research_again"}),
        ),
        ("/nodes/route/source", json!("review.reason")),
        ("/nodes/review/fields/decision/values/0", json!("publish")),
        ("/nodes/review/fields/reason/maxBytes", json!(513)),
        ("/nodes/review/fields/score/max", json!(101)),
        ("/nodes/review/alias", json!("not-authorized")),
        ("/loops/revise_guide/returns/revise/to", json!("review")),
    ] {
        let doc = edited(AI, |g| *g.pointer_mut(field).unwrap() = bad);
        assert!(compile(&doc, &f.env()).is_err(), "{field}");
    }
    let swapped = edited(AI, |g| {
        let routes = &mut g["nodes"]["route"]["routes"];
        routes["research"] = json!({"reenter":"revise"});
        routes["revise"] = json!({"reenter":"research_again"});
    });
    reject(&swapped, Error::AiDecision);
    let mut altered = bytes;
    altered["workflow"]["spec"]["nodes"]["route"]["routes"]["approve"] =
        json!({"outcome":"review_required"});
    let altered = altered.to_string();
    assert!(Snapshot::restore(altered.as_bytes(), s.digest(), &f.env()).is_err());
}
