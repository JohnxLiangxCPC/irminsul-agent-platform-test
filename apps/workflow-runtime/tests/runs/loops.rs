use super::*;

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r01_typed_returns_boundaries_and_evidence(owner: PgPool) {
    let c = Case::new(&owner, GUIDE, &[65, 82, 95]).await;
    let id = c.start(guide()).await;
    assert_eq!(c.drain(id).await, "succeeded");
    assert_eq!(
        c.gateway.names(),
        [
            "research", "writer", "review", "writer", "review", "writer", "review"
        ]
    );
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*),count(DISTINCT visit_id),
        count(*) FILTER (WHERE node='writer'),count(*) FILTER (WHERE node='review')
        FROM irminsul.workflow_steps WHERE run_id=$1",
    )
    .bind(id)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(counts, (12, 12, 3, 3));
    let targets:Vec<(String,String,i32)>=sqlx::query_as("SELECT t.rule,s.node,s.iteration
        FROM irminsul.workflow_transitions t JOIN irminsul.workflow_steps s ON s.visit_id=t.next_visit
        WHERE t.run_id=$1 AND t.reason='return' ORDER BY t.revision").bind(id).fetch_all(&owner).await.unwrap();
    assert_eq!(
        targets,
        vec![
            ("improve".into(), "writer".into(), 2),
            ("improve".into(), "writer".into(), 3)
        ]
    );
    let events:Vec<Value>=sqlx::query_scalar("SELECT to_jsonb(e) FROM irminsul.audit_events e
        JOIN irminsul.outbox USING(tenant_id,project_id,event_id) WHERE run_id=$1 ORDER BY source_sequence")
        .bind(id.to_string()).fetch_all(&owner).await.unwrap();
    assert_eq!(events.len(), 25);
    let evidence = json!(events).to_string();
    for forbidden in [
        "synthetic-private-input",
        "private-feedback",
        "Recovery guide",
        "Check the previous",
    ] {
        assert!(!evidence.contains(forbidden))
    }
    let first = &events
        .iter()
        .find(|e| e["reason_code"] == "return")
        .unwrap()["workflow"];
    assert_eq!(first["iteration"], 1);
    assert_eq!(first["revision"], 5);
    assert_eq!(first["version"], json!(c.version));
    assert_eq!(first["source"], "route");
    assert_eq!(first["target"], "writer");
    assert_eq!(first["strategy"], "feedback");
    assert_eq!(first["rule"], "improve");
    assert_eq!(first["region"], "revise_guide");
    assert_eq!(
        events
            .iter()
            .filter(|e| e["workflow"]["gatewayReceipt"].is_string())
            .count(),
        7
    );
    for (score, node) in [
        (0, "research"),
        (59, "research"),
        (60, "writer"),
        (89, "writer"),
        (90, "done"),
        (100, "done"),
    ] {
        let c = Case::new(&owner, GUIDE, &[score, 95]).await;
        let id = c.start(guide()).await;
        for _ in 0..5 {
            c.step().await
        }
        assert_eq!(
            c.active(id).await,
            (node.into(), if node == "done" { 1 } else { 2 })
        );
        assert_eq!(c.gateway.names(), ["research", "writer", "review"]);
        assert_eq!(c.drain(id).await, "succeeded");
        assert_eq!(
            c.gateway.calls().len(),
            match node {
                "research" => 6,
                "writer" => 5,
                _ => 3,
            }
        );
        c.pool.close().await;
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r02_one_counter_and_stalled_reviews(owner: PgPool) {
    for (scores, reason, research) in [
        (vec![40, 61, 45, 70, 75], "iteration_limit", 3),
        (vec![65, 65, 64, 65], "no_improvement", 1),
    ] {
        let c = Case::new(&owner, GUIDE, &scores).await;
        let id = c.start(guide()).await;
        assert_eq!(c.drain(id).await, "review_required");
        let terminal = c.rpc_ok("CancelTask", json!(id)).await;
        assert_eq!(terminal["metadata"]["outcome"], "review_required");
        assert!(terminal.get("artifacts").is_none());
        assert_eq!(c.last(id).await, reason);
        assert_eq!(c.active(id).await, ("route".into(), scores.len() as i32));
        let calls = c.gateway.calls();
        assert_eq!(calls.len(), scores.len() * 2 + research);
        for step in ["writer", "review"] {
            let iterations: Vec<_> = calls
                .iter()
                .filter(|r| r.node == step)
                .map(|r| r.iteration)
                .collect();
            assert_eq!(iterations, (1..=scores.len() as i32).collect::<Vec<_>>());
        }
        assert!(!c.restart().await.tick().await.unwrap());
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn r03_context_and_immutable_history(owner: PgPool) {
    for mode in [
        json!({"mode":"feedback"}),
        json!({"mode":"reset"}),
        json!({"mode":"replace"}),
        json!({"mode":"append","maxEntries":1,"maxBytes":1024,"overflow":"drop_oldest"}),
        json!({"mode":"append","maxEntries":1,"maxBytes":1024,"overflow":"review_required"}),
        json!({"mode":"summarize","maxOutputTokens":64,"alias":"review-fast","maxBytes":512}),
    ] {
        let source = change(GUIDE, |g| {
            let region = &mut g["loops"]["revise_guide"];
            region["context"] = mode.clone();
            for edge in region["returns"].as_object_mut().unwrap().values_mut() {
                if mode["mode"] == "reset" {
                    edge.as_object_mut().unwrap().remove("carry");
                } else {
                    edge["carry"].as_object_mut().unwrap().remove("candidate");
                }
            }
        });
        let c = Case::new(&owner, &source, &[65, 82, 95]).await;
        let id = c.start(guide()).await;
        let overflow = mode["overflow"] == "review_required";
        assert_eq!(
            c.drain(id).await,
            if overflow {
                "review_required"
            } else {
                "succeeded"
            }
        );
        if overflow {
            assert_eq!(c.last(id).await, "context_limit")
        }
        let calls = c.gateway.calls();
        let summary = mode["mode"] == "summarize";
        assert_eq!(
            calls.len(),
            if overflow {
                5
            } else if summary {
                9
            } else {
                7
            }
        );
        for req in &calls {
            if req.node == "writer" && req.iteration > 1 {
                let fields = json!({"comments":if req.iteration==2{"private-feedback-65"}else{"private-feedback-82"}});
                assert_eq!(
                    req.context,
                    match mode["mode"].as_str().unwrap() {
                        "reset" => Value::Null,
                        "append" => json!([fields]),
                        "summarize" => json!({"summary":"Review the recovery steps."}),
                        _ => fields,
                    }
                );
                assert!(
                    !json!([req.input, req.context])
                        .to_string()
                        .contains("Recovery guide")
                );
            } else {
                assert_eq!(req.context, Value::Null);
            }
            if req.node == "route" {
                assert!(matches!(req.call, Call::Summary { .. }));
                assert_eq!(
                    req.input.as_object().unwrap().keys().collect::<Vec<_>>(),
                    ["comments"]
                );
            }
        }
        let old: String = sqlx::query_scalar(
            "SELECT output->>'draft' FROM irminsul.workflow_steps
            WHERE run_id=$1 AND node='writer' AND iteration=1",
        )
        .bind(id)
        .fetch_one(&owner)
        .await
        .unwrap();
        assert_eq!(old, "Recovery guide 1");
        if summary {
            let (tokens,cost,origin):(i32,i64,Uuid)=sqlx::query_as("SELECT r.tokens,r.cost,
                (c.cursor->'sources'->>'comments')::uuid FROM irminsul.workflow_runs r
                JOIN irminsul.workflow_checkpoints c USING(run_id) WHERE r.run_id=$1 AND c.revision=5")
                .bind(id).fetch_one(&owner).await.unwrap();
            assert_eq!((tokens, cost), (179, 179));
            assert_eq!(origin, calls[2].visit);
        }
        c.pool.close().await;
    }
}
