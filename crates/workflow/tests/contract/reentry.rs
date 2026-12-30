use super::*;

fn prefix(s: &Snapshot, score: i32) -> Vec<Visit> {
    vec![
        observed(s, "start", 1, json!({"brief":"a guide"})),
        observed(s, "research", 2, json!({"notes":"STALE"})),
        observed(s, "writer", 3, json!({"draft":"v1"})),
        observed(
            s,
            "review",
            4,
            json!({"score":score,"feedback":"add rollback steps"}),
        ),
    ]
}

// Supply deterministic results at the compiler boundary. This does not
// stand in for gateway calls, persisted leases or checkpoint recovery.
fn walk(scores: &[i32]) -> (Vec<String>, Option<Reason>) {
    let s = build(GUIDE);
    let mut path = vec![observed(&s, "start", 1, json!({"brief":"a guide"}))];
    let mut history = vec![];
    let mut counter = Counter::default();
    let mut cursor = "research";
    let mut id = 1;
    for (index, score) in scores.iter().enumerate() {
        assert_eq!(counter.iteration, index as u32 + 1);
        for (node, value) in [
            ("research", json!({"notes":"plan"})),
            ("writer", json!({"draft":format!("draft-{index}")})),
            ("review", json!({"score":score,"feedback":"fix"})),
        ] {
            if node == "research" && cursor == "writer" {
                continue;
            }
            assert_eq!(cursor, node);
            let input = s.map(cursor, &path).unwrap();
            assert_eq!(input["brief"], "a guide");
            id += 1;
            path.push(observed(&s, node, id, value));
            history.push(node.to_owned());
            cursor = s.graph().nodes[cursor].next().unwrap();
        }
        assert_eq!(cursor, "route");
        let chosen = s.decide(cursor, &path, counter).unwrap();
        history.push(chosen.rule.to_owned());
        match chosen.action {
            Action::Reenter(plan) => {
                assert_eq!(plan.fields["candidate"].value, format!("draft-{index}"));
                assert_eq!(
                    plan.fields["comments"].source_visit,
                    path.last().unwrap().id
                );
                assert_eq!(plan.region, "revise_guide");
                path.truncate(plan.keep);
                cursor = plan.to;
                counter = plan.counter;
            }
            Action::Next(to) => {
                assert_eq!(index + 1, scores.len());
                assert_eq!(to, "done");
                path.push(visit("route", id + 1, Record::new()));
                let output = s.map(to, &path).unwrap();
                assert_eq!(output["draft"], format!("draft-{index}"));
                return (history, None);
            }
            Action::Review(reason) => {
                assert_eq!(index + 1, scores.len());
                return (history, Some(reason));
            }
        }
    }
    panic!("expected a terminal action")
}

#[test]
fn r01_only_superseded_steps_are_repeated() {
    let (trace, reason) = walk(&[65, 82, 95]);
    assert_eq!(reason, None);
    assert_eq!(
        trace,
        [
            "research", "writer", "review", "improve", "writer", "review", "improve", "writer",
            "review", "ready"
        ]
    );
}

#[test]
fn r01_each_valid_integer_selects_its_exact_band() {
    let s = build(GUIDE);
    for score in 0..=100 {
        let path = prefix(&s, score);
        let decision = s.decide("route", &path, Counter::default()).unwrap();
        match (score, decision.rule, decision.action) {
            (0..=59, "investigate", Action::Reenter(plan)) => {
                assert_eq!((plan.to, plan.keep), ("research", 1))
            }
            (60..=89, "improve", Action::Reenter(plan)) => {
                assert_eq!((plan.to, plan.keep), ("writer", 2))
            }
            (90..=100, "ready", Action::Next("done")) => {}
            _ => panic!("bad boundary {score}"),
        }
    }
}

#[test]
fn r02_all_targets_share_a_limit_and_only_a_new_best_resets_the_streak() {
    let (trace, reason) = walk(&[40, 61, 45, 70, 75]);
    assert_eq!(trace.iter().filter(|n| *n == "writer").count(), 5);
    assert_eq!(trace.iter().filter(|n| *n == "research").count(), 3);
    assert_eq!(reason, Some(Reason::Iterations));
    assert_eq!(walk(&[65, 65, 64, 65]).1, Some(Reason::NoImprovement));
    assert_eq!(walk(&[65, 65, 64, 66, 92]).1, None);
    assert_eq!(walk(&[40, 61, 45, 70, 99]).1, None);
}

#[test]
fn r03_no_cycles_skipped_entries_nested_loops_or_forged_returns() {
    for (path, value, error) in [
        ("/nodes/review/next", json!("writer"), Error::Graph),
        ("/nodes/writer/next", json!("absent"), Error::Graph),
        ("/nodes/start/next", json!("writer"), Error::Graph),
        ("/loops/revise_guide/entry", json!("writer"), Error::Region),
        ("/loops/revise_guide/exit", json!("missing"), Error::Region),
        (
            "/loops/revise_guide/returns/revise/to",
            json!("start"),
            Error::Region,
        ),
        (
            "/loops/revise_guide/returns/revise/to",
            json!("route"),
            Error::Region,
        ),
        (
            "/loops/revise_guide/returns/revise/from",
            json!("review"),
            Error::Region,
        ),
        (
            "/loops/revise_guide/returns/revise/carry/candidate",
            json!("review.missing"),
            Error::Mapping,
        ),
        (
            "/nodes/route/rules/1/action/reenter",
            json!("arbitrary"),
            Error::Region,
        ),
        (
            "/nodes/route/rules/0/action",
            json!({"outcome":"review_required"}),
            Error::Graph,
        ),
        ("/loops/revise_guide/maxIterations", json!(0), Error::Format),
        ("/loops/revise_guide/maxIterations", json!(6), Error::Format),
        ("/loops/revise_guide/onLimit", json!("retry"), Error::Format),
    ] {
        reject(
            &edited(GUIDE, |s| *s.pointer_mut(path).unwrap() = value),
            error,
        );
    }
    reject(
        &edited(GUIDE, |g| {
            g["loops"]["nested"] = g["loops"]["revise_guide"].clone()
        }),
        Error::Region,
    );
    reject(
        &edited(GUIDE, |g| {
            g["loops"]["revise_guide"]
                .as_object_mut()
                .unwrap()
                .remove("exit");
        }),
        Error::Format,
    );
    reject(
        &edited(GUIDE, |g| g["nodes"]["review"]["next"] = json!("done")),
        Error::Graph,
    );
}

#[test]
fn r03_all_context_modes_project_only_explicit_fields_and_source_visits() {
    for context in [
        json!({"mode":"feedback"}),
        json!({"mode":"replace"}),
        json!({"mode":"reset"}),
        json!({"mode":"append","maxEntries":3,"maxBytes":4096,"overflow":"drop_oldest"}),
        json!({"mode":"summarize","alias":"review-fast","maxOutputTokens":64,"maxBytes":512}),
    ] {
        let s = build(&edited(GUIDE, |g| {
            let region = &mut g["loops"]["revise_guide"];
            region["context"] = context.clone();
            if context["mode"] == "reset" {
                for edge in region["returns"].as_object_mut().unwrap().values_mut() {
                    edge.as_object_mut().unwrap().remove("carry");
                }
            }
        }));
        let path = prefix(&s, 30);
        let Action::Reenter(plan) = s.decide("route", &path, Counter::default()).unwrap().action
        else {
            panic!()
        };
        assert_eq!(json!(plan.context), context);
        assert_eq!(
            json!(s.map(plan.to, &path[..plan.keep]).unwrap()),
            json!({"brief":"a guide"})
        );
        if context["mode"] == "reset" {
            assert!(plan.fields.is_empty())
        } else {
            assert_eq!(plan.fields.len(), 2);
            assert_eq!(plan.fields["candidate"].value, "v1");
            assert_eq!(plan.fields["candidate"].source_visit, path[2].id);
            assert_eq!(plan.fields["comments"].value, "add rollback steps");
        }
        assert!(plan.fields.values().all(|v| v.value != "STALE"));
        assert_eq!(path[1].output["notes"], "STALE");
    }
    for (context, err) in [
        (json!({"mode":"reset"}), Error::Context),
        (json!({"mode":"append","maxEntries":1}), Error::Format),
        (
            json!({"mode":"summarize","alias":"unknown","maxOutputTokens":64,"maxBytes":512}),
            Error::Model,
        ),
    ] {
        reject(
            &edited(GUIDE, |g| g["loops"]["revise_guide"]["context"] = context),
            err,
        )
    }
}

#[test]
fn switch_rejects_overlap_and_invalid_scores_before_evaluating_default() {
    for test in [
        json!({"range":{"min":60,"max":90}}),
        json!({"equals":91}),
        json!({"range":{"min":78,"max":60}}),
        json!({"range":{"min":-1,"max":88}}),
        json!({"equals":"bad"}),
    ] {
        reject(
            &edited(GUIDE, |g| g["nodes"]["route"]["rules"][1]["test"] = test),
            Error::Rule,
        );
    }
    let s = build(&edited(GUIDE, |g| {
        g["nodes"]["route"]["rules"][1]["test"]["range"]["max"] = json!(87)
    }));
    let mut path = prefix(&s, 88);
    let decision = s.decide("route", &path, Counter::default()).unwrap();
    assert_eq!(decision.rule, "default");
    assert!(matches!(
        decision.action,
        Action::Review(Reason::DefaultHold)
    ));
    path[3].output.insert("score".into(), json!(101));
    assert_eq!(
        s.decide("route", &path, Counter::default()).err(),
        Some(Error::Result)
    );
}

#[test]
fn r03_reject_inactive_target_duplicate_visit_and_uncommitted_counter() {
    let s = build(GUIDE);
    let mut path = prefix(&s, 71);
    let stale = Counter {
        iteration: 2,
        ..Counter::default()
    };
    assert_eq!(s.decide("route", &path, stale).err(), Some(Error::Path));
    path[2].id = path[1].id;
    assert_eq!(
        s.decide("route", &path, Counter::default()).err(),
        Some(Error::Path)
    );
    path.remove(2);
    assert_eq!(
        s.decide("route", &path, Counter::default()).err(),
        Some(Error::Path)
    );
}

#[test]
fn reject_hidden_constant_decisions_and_score_limit_bypass() {
    reject(
        &edited(PR, |g| {
            g["nodes"]["risk"]["next"] = json!("flag");
            g["nodes"]["flag"] = json!({"kind":"map","input":{"ok":{"value":true}},"next":"copy"});
            g["nodes"]["copy"] =
                json!({"kind":"map","input":{"again":{"from":"flag.ok"}},"next":"check"});
            g["nodes"]["check"]["source"] = json!("copy.again");
            g["nodes"]["check"]["equals"] = json!(true);
        }),
        Error::Rule,
    );
    reject(
        &edited(GUIDE, |g| {
            g["loops"]["revise_guide"]
                .as_object_mut()
                .unwrap()
                .remove("score");
        }),
        Error::Region,
    );
    let s = build(GUIDE);
    for c in [
        Counter {
            iteration: 0,
            ..Counter::default()
        },
        Counter {
            iteration: 6,
            best: Some(86),
            stalled: 0,
        },
        Counter {
            iteration: 5,
            best: Some(86),
            stalled: 3,
        },
    ] {
        assert_eq!(
            s.decide("route", &prefix(&s, 95), c).err(),
            Some(Error::Path)
        );
    }
}

#[test]
fn disjoint_regions_can_run_in_sequence_and_have_independent_counters() {
    let data = edited(GUIDE, |g| {
        g["nodes"]["route"]["rules"][0]["action"]["next"] = json!("proof");
        g["loops"]["revise_guide"]["exit"] = json!("proof");
        g["nodes"]["proof"] = json!({
            "kind":"model","alias":"review-fast","instructions":"Check the draft for errors.",
            "fields":{"ok":{"type":"boolean"}},"input":{"text":{"from":"writer.draft"}},"next":"verify"
        });
        g["nodes"]["verify"] = json!({
            "kind":"condition","source":"proof.ok","equals":true,
            "then":{"next":"done"},"otherwise":{"reenter":"repeat"}
        });
        g["loops"]["proofread"] = json!({
            "entry":"proof","exit":"done","members":["proof","verify"],"maxIterations":2,
            "onLimit":"review_required","context":{"mode":"reset"},
            "returns":{"repeat":{"from":"verify","to":"proof"}}
        });
    });
    let s = build(&data);
    let mut path = prefix(&s, 95);
    path.push(visit("route", 5, Record::new()));
    path.push(observed(&s, "proof", 6, json!({"ok":false})));
    let Action::Reenter(next) = s
        .decide("verify", &path, Counter::default())
        .unwrap()
        .action
    else {
        panic!()
    };
    assert_eq!(
        (next.region, next.to, next.keep, next.counter.iteration),
        ("proofread", "proof", 5, 2)
    );
    path.truncate(next.keep);
    assert_eq!(json!(s.map("proof", &path).unwrap()), json!({"text":"v1"}));
    path.push(observed(&s, "proof", 7, json!({"ok":false})));
    assert!(matches!(
        s.decide("verify", &path, next.counter).unwrap().action,
        Action::Review(Reason::Iterations)
    ));
    path[5] = observed(&s, "proof", 8, json!({"ok":true}));
    assert!(matches!(
        s.decide("verify", &path, next.counter).unwrap().action,
        Action::Next("done")
    ));
    reject(
        &edited(&data, |g| {
            g["loops"]["proofread"]["returns"]["repeat"]["to"] = json!("writer")
        }),
        Error::Region,
    );
}
