use axum::body::{Body, to_bytes};
use celestia_client::{Access, Audience, Error, Gateway, Grant, Reply, Transport};
use contracts::catalog::ProjectScope;
use http::{Request, Response};
use mock_gateway::{Fixture, REVISION};
use tower::ServiceExt;

pub fn access() -> Access {
    Access {
        actor: "alice".into(),
        scope: ProjectScope {
            tenant: "demo".into(),
            project: "review".into(),
        },
        environment: "sandbox".into(),
        connection_ref: "engineering-sandbox".into(),
        revision: REVISION.into(),
    }
}

pub fn user(access: Access) -> Grant {
    Grant {
        access,
        audience: Audience::User,
        task_id: None,
        expires_at: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
    }
}

pub struct Offline(pub Fixture);

impl Transport for Offline {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        mut req: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        let access = &grant.access;
        assert!(req.uri().authority().is_none());
        let router = match gateway {
            Gateway::Llm => self.0.llm(),
            Gateway::Mcp => self.0.mcp(),
            Gateway::Agent => self.0.agent(),
            #[cfg(feature = "publisher")]
            Gateway::Management => self.0.management(),
        };
        if let Some(task) = &grant.task_id {
            let id = task.parse().unwrap();
            req.headers_mut().insert("x-fixture-task", id);
        }
        for (name, value) in [
            ("x-fixture-actor", &access.actor),
            ("x-fixture-tenant", &access.scope.tenant),
            ("x-fixture-project", &access.scope.project),
            ("x-fixture-environment", &access.environment),
            ("x-fixture-connection", &access.connection_ref),
            ("x-fixture-contract", &access.revision),
        ] {
            req.headers_mut().insert(name, value.parse().unwrap());
        }
        let response = router.oneshot(req.map(Body::from)).await.unwrap();
        let (parts, body) = response.into_parts();
        let revision = parts
            .headers
            .get("x-fixture-revision")
            .ok_or(Error::Binding)?
            .to_str()
            .unwrap()
            .to_owned();
        Ok(Reply {
            revision,
            response: Response::from_parts(parts, to_bytes(body, 262144).await.unwrap().to_vec()),
        })
    }
}
