//! Distinct fixture capabilities. A caller cannot change the audience, task,
//! tenant or project on an individual request.

use crate::{
    Audience, Error, Gateway, Grant, Transport,
    catalog::{CatalogClient, identifier},
    session::Session,
};
use contracts::compatibility::InferenceEvidence;
use http::{Request, header::CONTENT_TYPE};
use serde::Deserialize;
use serde_json::json;

pub struct RuntimeClient<T>(CatalogClient<T>);

impl<T: Transport> RuntimeClient<T> {
    pub fn fixture(grant: Grant, transport: T) -> Result<Self, Error> {
        let session = Session::fixture(grant, Audience::Runtime, transport)?;
        Ok(Self(CatalogClient::scoped(session)))
    }

    pub fn catalog(&self) -> &CatalogClient<T> {
        &self.0
    }

    pub fn set_evidence(&mut self, alias: &str, evidence: &InferenceEvidence) {
        self.0.set_evidence(alias, evidence);
    }
}

pub struct UserClient<T>(Session<T>);

#[derive(Deserialize, serde::Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Submitted,
    Working,
    #[serde(rename = "cancel_requested")]
    CancelRequested,
    Completed,
    Cancelled,
    Failed,
    Unknown,
}

#[derive(Deserialize)]
pub struct TaskView {
    pub id: String,
    pub agent: String,
    pub status: TaskState,
    pub answer: Option<String>,
    preview: Option<contracts::rollout::PreviewPin>,
    operation: Option<String>,
}

impl TaskView {
    pub fn matches_preview(&self, pin: &contracts::rollout::PreviewPin, operation: &str) -> bool {
        self.agent == pin.name()
            && self.preview.as_ref() == Some(pin)
            && self.operation.as_deref() == Some(operation)
    }
}

impl<T: Transport> UserClient<T> {
    pub fn fixture(grant: Grant, transport: T) -> Result<Self, Error> {
        Ok(Self(Session::fixture(grant, Audience::User, transport)?))
    }

    pub fn access(&self) -> &crate::Access {
        &self.0.grant.access
    }

    /// The synthetic smoke principal has no management credentials. Reconnect
    /// by operation key after an uncertain result without submitting twice.
    #[cfg(feature = "publisher")]
    pub async fn smoke(
        &self,
        pin: &contracts::rollout::ReleasePin,
        lookup: bool,
    ) -> Result<contracts::rollout::SmokeReceipt, Error> {
        self.synthetic_smoke(pin, lookup, false).await
    }

    #[cfg(feature = "publisher")]
    pub async fn workflow_smoke(
        &self,
        pin: &contracts::rollout::ReleasePin,
        lookup: bool,
    ) -> Result<contracts::rollout::SmokeReceipt, Error> {
        self.synthetic_smoke(pin, lookup, true).await
    }

    #[cfg(feature = "publisher")]
    async fn synthetic_smoke(
        &self,
        pin: &contracts::rollout::ReleasePin,
        lookup: bool,
        workflow: bool,
    ) -> Result<contracts::rollout::SmokeReceipt, Error> {
        let a = self.access();
        if a.environment != "target-fixture"
            || a.connection_ref != "target-fixture"
            || a.actor != "smoke"
            || a.scope.tenant != "demo"
            || a.scope.project != "review"
        {
            return Err(Error::Denied);
        }
        let path = "/api/v1/tasks/smoke";
        let mut request = if lookup {
            Request::get(format!("{path}/{}", pin.job_id)).body(vec![])
        } else {
            Request::post(path)
                .header("idempotency-key", pin.job_id.to_string())
                .header(CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(pin).map_err(|_| Error::Binding)?)
        }
        .map_err(|_| Error::Binding)?;
        if workflow {
            request.headers_mut().insert(
                "x-fixture-alias",
                http::HeaderValue::from_static(contracts::rollout::WORKFLOW),
            );
        }
        let bytes = self.0.send(Gateway::Agent, request).await?;
        serde_json::from_slice(&bytes).map_err(|_| Error::Malformed)
    }

    /// A repeated operation reads the original gateway reference. It can never
    /// generate another task after a lost acknowledgement.
    pub async fn preview(
        &self,
        pin: &contracts::rollout::PreviewPin,
        key: &str,
        input: Option<&str>,
    ) -> Result<String, Error> {
        #[derive(Deserialize)]
        struct Receipt {
            id: String,
            agent: String,
            operation: String,
            preview: contracts::rollout::PreviewPin,
        }
        let access = self.access();
        if !identifier(key)
            || access.environment != "sandbox"
            || access.connection_ref != "sandbox"
            || access.scope.tenant != "demo"
            || access.scope.project != "review"
            || access.actor != "alice"
        {
            return Err(Error::Binding);
        }
        let req = match input {
            Some(input) => Request::post("/api/v1/tasks")
                .header("idempotency-key", key)
                .header(CONTENT_TYPE, "application/json")
                .body(
                    json!({"agent":pin.name(),"preview":pin,"input":input})
                        .to_string()
                        .into_bytes(),
                ),
            None => Request::get(format!("/api/v1/tasks/by-key/{key}")).body(Vec::new()),
        }
        .map_err(|_| Error::Binding)?;
        let bytes = self.0.send(Gateway::Agent, req).await?;
        let task: Receipt = serde_json::from_slice(&bytes).map_err(|_| Error::Malformed)?;
        if !identifier(&task.id)
            || task.agent != pin.name()
            || task.operation != key
            || task.preview != *pin
        {
            return Err(Error::Malformed);
        }
        Ok(task.id)
    }

    pub async fn submit(&self, agent: &str, input: &str, key: &str) -> Result<TaskView, Error> {
        if !identifier(agent) || input.trim().is_empty() || !identifier(key) {
            return Err(Error::Binding);
        }
        let req = Request::post("/api/v1/tasks")
            .header("idempotency-key", key)
            .header(CONTENT_TYPE, "application/json")
            .body(
                json!({"agent":agent,"input":input})
                    .to_string()
                    .into_bytes(),
            )
            .map_err(|_| Error::Binding)?;
        let view = self.task_request(req).await?;
        if view.agent != agent {
            return Err(Error::Malformed);
        }
        Ok(view)
    }

    pub async fn task(&self, id: &str) -> Result<TaskView, Error> {
        self.lookup(id, false).await
    }

    pub async fn cancel(&self, id: &str) -> Result<TaskView, Error> {
        self.lookup(id, true).await
    }

    async fn lookup(&self, id: &str, cancel: bool) -> Result<TaskView, Error> {
        if !identifier(id) {
            return Err(Error::Binding);
        }
        let path = format!("/api/v1/tasks/{id}");
        let req = if cancel {
            Request::post(format!("{path}/cancel"))
        } else {
            Request::get(path)
        }
        .body(vec![])
        .map_err(|_| Error::Binding)?;
        let view = self.task_request(req).await?;
        if view.id != id
            || (cancel && matches!(view.status, TaskState::Submitted | TaskState::Working))
        {
            return Err(Error::Malformed);
        }
        Ok(view)
    }

    async fn task_request(&self, req: Request<Vec<u8>>) -> Result<TaskView, Error> {
        let bytes = self.0.send(Gateway::Agent, req).await?;
        let task: TaskView = serde_json::from_slice(&bytes).map_err(|_| Error::Malformed)?;
        if !identifier(&task.id)
            || !identifier(&task.agent)
            || (task.status == TaskState::Completed) != task.answer.is_some()
            || task
                .answer
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.len() > 4096 || s.contains('\0'))
        {
            return Err(Error::Malformed);
        }
        Ok(task)
    }
}

#[cfg(feature = "publisher")]
mod admin;

#[cfg(feature = "publisher")]
pub use admin::{PublisherClient, Registration, RegistrationState};
