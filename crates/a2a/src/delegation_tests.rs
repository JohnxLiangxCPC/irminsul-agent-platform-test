use super::*;

struct Unused;
impl Ingress for Unused {
    async fn accept(&self, _: Submission) -> Result<Uuid, Failure> {
        unreachable!()
    }
    async fn task(&self, _: Lookup) -> Result<TaskStatus, Failure> {
        unreachable!()
    }
    fn report(&self, _: Failure) {
        unreachable!()
    }
}

#[test]
fn specialist_binds_parent_scope_budget_and_one_hop() {
    let version = Uuid::from_u128(4);
    let parent = Parent {
        task_id: "original".into(),
        run_id: Uuid::from_u128(5),
        version_id: Uuid::from_u128(6),
        visit_id: Uuid::from_u128(7),
        operation_id: Uuid::from_u128(8),
        attempt_id: Uuid::from_u128(9),
        depth: 1,
        tokens: 4096,
        cost: 4096,
    };
    let key = [42; 32];
    let endpoint = Endpoint {
        version,
        ingress: Unused,
        release: None,
        card: None,
        parent: Some(parent.clone()),
        key: hmac::Key::new(hmac::HMAC_SHA256, &key),
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let meta = json!({"caller":"agent-gateway","audience":"pr-reviewer","tenant":"demo","project":"review",
        "deployment":"reviewer-private","versionId":version,"subject":"author","environment":"sandbox",
        "platformTaskId":"child","expiresAt":now+30,"parent":parent});
    let signed = |metadata: Value, path: &str| {
        let bytes=json!({"jsonrpc":"2.0","id":"request","method":"SendMessage","params":{"metadata":metadata,
            "message":{"messageId":parent.operation_id,"role":"ROLE_USER","parts":[{"text":"{}"}]}}}).to_string();
        let mac = hmac::sign(
            &endpoint.key,
            format!("POST {path}\nA2A-Version: 1.0\n{bytes}").as_bytes(),
        );
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            format!("Fixture-HMAC {}", hex::encode(mac.as_ref()))
                .parse()
                .unwrap(),
        );
        h.insert("content-type", "application/json".parse().unwrap());
        h.insert("a2a-version", "1.0".parse().unwrap());
        endpoint.verify(&h, bytes.as_bytes())
    };
    assert!(signed(meta.clone(), SPECIALIST_PATH).is_ok());
    assert!(matches!(
        signed(meta.clone(), "/a2a/workflow"),
        Err(Failure::Unauthenticated)
    ));
    for (path, value) in [
        ("/project", json!("other")),
        ("/tenant", json!("other")),
        ("/versionId", json!(parent.version_id)),
        ("/subject", json!("unrelated")),
        ("/expiresAt", json!(now - 1)),
        ("/platformTaskId", json!("original")),
        ("/parent/taskId", json!("unexpected")),
        ("/parent/depth", json!(2)),
        ("/parent/tokens", json!(8192)),
        ("/parent/cost", json!(99999)),
        ("/parent/visitId", json!(parent.run_id)),
        ("/parent/operationId", json!(parent.attempt_id)),
        ("/parent/attemptId", json!(parent.run_id)),
        ("/parent/versionId", json!(version)),
        ("/parent/runId", json!(parent.version_id)),
    ] {
        let mut altered = meta.clone();
        *altered.pointer_mut(path).unwrap() = value;
        assert!(
            matches!(signed(altered, SPECIALIST_PATH), Err(Failure::Forbidden)),
            "{path}"
        );
    }
    let mut absent = meta;
    absent.as_object_mut().unwrap().remove("parent");
    assert!(matches!(
        signed(absent, SPECIALIST_PATH),
        Err(Failure::Forbidden)
    ));
}
