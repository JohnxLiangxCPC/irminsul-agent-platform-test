//! A private, fixture-only worker. Submission, lookup and cancellation are
//! accessible exclusively through the authenticated Agent Gateway binding.
pub mod gateway;
mod ingress;
mod plan;
mod specialist;
pub mod studio;
mod worker;

use contracts::{Uuid, pr};
use gateway::Gateways;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use storage::{
    Error, Identity,
    workflows::{Store, Version, WorkflowSkills},
};
use workflow::{Binding, Environment, Snapshot};

pub struct Runtime<G> {
    pool: PgPool,
    id: Identity,
    pub worker: Uuid,
    gateway: Arc<G>,
}

fn binding(b: &Binding) -> Value {
    let d = &b.deployment;
    json!({"digest":b.definition_digest,"tenant":d.scope.tenant,"project":d.scope.project,
        "connection":d.connection_ref,"policy":d.policy_version,"targets":d.targets,"limits":d.limits})
}

impl<G: Gateways> Runtime<G> {
    pub async fn new(pool: PgPool, gateway: Arc<G>) -> Result<Self, Error> {
        let id = Identity {
            scope: pr::fixture_catalog().scope,
            actor: "workflow-runtime".into(),
        };
        let mut store = Store::begin(&pool, &id).await?;
        let worker = store.uuid().await?;
        store.commit().await?;
        Ok(Self {
            pool,
            id,
            worker,
            gateway,
        })
    }

    async fn begin(&self) -> Result<Store, Error> {
        Store::begin(&self.pool, &self.id).await
    }

    /// Only a trusted private harness supplies the frozen candidate. There
    /// is no registration endpoint on the task listener.
    pub async fn register(&self, id: Uuid, bytes: &[u8]) -> Result<(), Error> {
        if id.is_nil() {
            return Err(Error::InvalidKey);
        }
        let mut db = self.begin().await?;
        let auth = self.gateway.authority();
        let (snapshot, b) = workflow::compile(
            bytes,
            &Environment {
                scope: &self.id.scope,
                catalog: &auth.catalog,
                schemas: &auth.schemas,
                policy: &auth.policy,
            },
        )
        .map_err(|_| Error::CorruptVersion)?;
        if snapshot.delegates() && !db.can_delegate("alice").await? {
            return Err(Error::Forbidden);
        }
        let connection_id = db
            .grant("alice", &b.deployment.connection_ref)
            .await?
            .ok_or(Error::Forbidden)?;
        db.register(
            id,
            Version {
                subject: "alice".into(),
                graph: snapshot.canonical().to_vec(),
                digest: snapshot.digest().into(),
                binding: binding(&b),
                connection_id,
            },
        )
        .await?;
        db.commit().await
    }

    /// Refresh subject permissions and the complete admitted deployment on
    /// every resume, immediately before sending and before accepting a result.
    async fn restore(
        &self,
        db: &mut Store,
        id: Uuid,
        subject: &str,
        lock_skills: bool,
    ) -> Result<(Snapshot, Binding, WorkflowSkills), Error> {
        let v = db.version(id).await?;
        let auth = self.gateway.authority();
        if subject != v.subject
            || db.grant(subject, &auth.catalog.connection_ref).await? != Some(v.connection_id)
        {
            return Err(Error::Forbidden);
        }
        let skills = db.workflow_skills(id, lock_skills).await?;
        let (snapshot, b) = Snapshot::restore_with_skills(
            &v.graph,
            &v.digest,
            &Environment {
                scope: &self.id.scope,
                catalog: &auth.catalog,
                schemas: &auth.schemas,
                policy: &auth.policy,
            },
            skills.releases(),
        )
        .map_err(|_| Error::CorruptVersion)?;
        if binding(&b) != v.binding || (snapshot.delegates() && !db.can_delegate(subject).await?) {
            return Err(Error::Forbidden);
        }
        Ok((snapshot, b, skills))
    }

    pub async fn private(self: Arc<Self>, id: Uuid, key: [u8; 32]) -> Result<axum::Router, Error> {
        let mut db = self.begin().await?;
        self.restore(&mut db, id, "alice", true).await?;
        db.commit().await?;
        Ok(a2a::workflow_fixture(id, key, ingress::Private(self)))
    }
}

// PostgreSQL jsonb rejects embedded NUL even when escaped in transport.
fn unsupported_text(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields
            .values()
            .any(|v| v.as_str().is_some_and(|s| s.contains('\0')))
    })
}
