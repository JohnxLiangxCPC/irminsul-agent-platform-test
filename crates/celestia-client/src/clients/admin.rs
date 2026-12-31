use super::*;
pub use contracts::rollout::{Registration, RegistrationState};
use serde_json::Value;

pub struct PublisherClient<T>(Session<T>);

impl<T: Transport> PublisherClient<T> {
    pub fn fixture(grant: Grant, transport: T) -> Result<Self, Error> {
        Ok(Self(Session::fixture(
            grant,
            Audience::Publisher,
            transport,
        )?))
    }

    pub fn access(&self) -> &crate::Access {
        &self.0.grant.access
    }

    fn path(&self, segments: &[&str]) -> Result<String, Error> {
        let scope = &self.access().scope;
        if !identifier(&scope.tenant)
            || !identifier(&scope.project)
            || segments.iter().any(|s| !identifier(s))
        {
            return Err(Error::Binding);
        }
        let mut path = format!(
            "/admin/v1/orgs/{}/projects/{}/agents",
            scope.tenant, scope.project
        );
        for segment in segments {
            path.push('/');
            path.push_str(segment);
        }
        Ok(path)
    }

    async fn send(&self, req: Request<Vec<u8>>, id: Option<&str>) -> Result<Registration, Error> {
        let bytes = self.0.send(Gateway::Management, req).await?;
        let result: Registration = serde_json::from_slice(&bytes).map_err(|_| Error::Malformed)?;
        if !identifier(&result.id)
            || id.is_some_and(|id| result.id != id)
            || result.name.trim().is_empty()
            || result.digest.trim().is_empty()
            || result.visibility != if self.target() { "public" } else { "private" }
            || result.revision <= 0
            || !identifier(&result.operation)
        {
            return Err(Error::Malformed);
        }
        Ok(result)
    }

    pub async fn registration(&self, id: &str) -> Result<Registration, Error> {
        let req = Request::get(self.path(&[id])?)
            .body(vec![])
            .map_err(|_| Error::Binding)?;
        self.send(req, Some(id)).await
    }

    pub async fn by_operation(&self, key: &str) -> Result<Registration, Error> {
        let req = Request::get(self.path(&["by-key", key])?)
            .body(vec![])
            .map_err(|_| Error::Binding)?;
        let result = self.send(req, None).await?;
        if result.operation != key {
            return Err(Error::Malformed);
        }
        Ok(result)
    }

    fn target(&self) -> bool {
        self.access().environment == "target-fixture"
            && self.access().connection_ref == "target-fixture"
    }

    async fn post(&self, segments: &[&str], body: Value, key: &str) -> Result<Registration, Error> {
        if !identifier(key)
            || !(self.target()
                || self.access().environment == "sandbox"
                    && self.access().connection_ref == "sandbox")
        {
            return Err(Error::Binding);
        }
        let req = Request::post(self.path(segments)?)
            .header("idempotency-key", key)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string().into_bytes())
            .map_err(|_| Error::Binding)?;
        self.send(req, segments.first().copied()).await
    }

    pub async fn register_fixture(
        &self,
        name: &str,
        digest: &str,
        key: &str,
    ) -> Result<Registration, Error> {
        if !identifier(name)
            || if self.target() {
                !matches!(name, contracts::pr::AGENT | contracts::rollout::WORKFLOW)
            } else {
                !name.starts_with("pr-summarizer-preview-")
            }
            || !digest
                .strip_prefix("sha256:")
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(Error::Binding);
        }
        let result = self
            .post(&[], json!({"name":name, "digest":digest}), key)
            .await?;
        if result.name != name || result.digest != digest || result.operation != key {
            return Err(Error::Malformed);
        }
        Ok(result)
    }

    pub async fn validate_fixture(
        &self,
        id: &str,
        card: &Value,
        key: &str,
    ) -> Result<Registration, Error> {
        self.post(&[id, "validate"], json!({"agentCard":card}), key)
            .await
    }

    pub async fn publish_fixture(
        &self,
        id: &str,
        expires_at: i64,
        key: &str,
    ) -> Result<Registration, Error> {
        let payload = if self.target() {
            json!({})
        } else {
            json!({"expiresAt":expires_at})
        };
        self.post(&[id, "publish"], payload, key).await
    }
}
