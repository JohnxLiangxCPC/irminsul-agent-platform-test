//! Only submitted snapshots can cross the author/reviewer boundary.
//! A receipt identifies an immutable action, never the mutable queue state.
use super::{Comparison, Revision, SkillStore, Stored};
use crate::{Error, Role, ScopedTx, audit::Admission};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Submission {
    pub id: Uuid,
    pub ordinal: i64,
    #[sqlx(flatten)]
    #[serde(flatten)]
    pub head: Revision,
    pub submitted_by: String,
    pub submitted_at_micros: i64,
    pub status: String,
    pub eligible: bool,
    pub reviewer: Option<String>,
    pub decided_at_micros: Option<i64>,
    pub reason: Option<String>,
}

#[derive(Serialize)]
pub struct Review {
    pub submission: Submission,
    pub comparison: Comparison,
    pub baseline: Option<Baseline>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Baseline {
    Release,
    Submission,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub submission_id: Uuid,
    pub event_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submit {
    revision: i64,
    digest: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    RequestChanges,
    Reject,
    Approve,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decide {
    revision: i64,
    digest: String,
    decision: Decision,
    reason: Option<String>,
}

#[derive(Clone, Copy, Serialize)]
enum Action<'a> {
    Submit(&'a str),
    Decide(Uuid),
}

fn invalid() -> Error {
    Error::Skill(skills::Error::Format)
}

pub(super) fn decode<T: DeserializeOwned>(input: &[u8]) -> Result<T, Error> {
    if input.len() > 8192 || !input.trim_ascii_start().starts_with(b"{") {
        return Err(invalid());
    }
    serde_json::from_slice(input).map_err(|_| invalid())
}

pub(super) fn checked_reason(value: &str) -> Result<&str, Error> {
    let reason = value.trim();
    if reason.is_empty()
        || reason.chars().count() > 1024
        || definition::sensitive_text(reason)
        || reason
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err(invalid());
    }
    Ok(reason)
}

impl SkillStore<'_> {
    pub async fn submit(&self, name: &str, key: Uuid, input: &[u8]) -> Result<Receipt, Error> {
        self.review_write(Action::Submit(name), key, input).await
    }

    pub async fn decide(&self, id: Uuid, key: Uuid, input: &[u8]) -> Result<Receipt, Error> {
        self.review_write(Action::Decide(id), key, input).await
    }

    async fn review_write(
        &self,
        action: Action<'_>,
        key: Uuid,
        input: &[u8],
    ) -> Result<Receipt, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        sqlx::query("SAVEPOINT review_write")
            .execute(&mut *tx.tx)
            .await?;
        let result = tx.review_action(action, key, input).await;
        if let Err(ref failure) = result {
            let reason = match failure {
                Error::Forbidden => "role_denied",
                Error::SelfReview => "independence_required",
                Error::VersionReserved => "version_reserved",
                Error::CorruptVersion => "invalid_snapshot",
                Error::IncompleteWrite => "missing_evidence",
                Error::Database(_) if matches!(action, Action::Decide(_)) => {
                    "decision_write_failed"
                }
                Error::NotFound => "unknown_submission",
                Error::Skill(_) => "invalid_review",
                Error::InvalidKey => "invalid_key",
                Error::Conflict => "review_conflict",
                Error::StaleRevision => "stale_review",
                _ => return result,
            };
            sqlx::query("ROLLBACK TO SAVEPOINT review_write")
                .execute(&mut *tx.tx)
                .await?;
            tx.review_denial(reason).await?;
        }
        tx.commit().await?;
        result
    }

    pub async fn record_direct_release_denial(&self) -> Result<(), Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.review_denial("direct_release_denied").await?;
        tx.commit().await
    }

    /// No name selects the reviewer queue. The scoped history includes
    /// terminal decisions and is also available to the project authors.
    pub async fn submissions(
        &self,
        name: Option<&str>,
        before: Option<i64>,
    ) -> Result<Vec<Submission>, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.review_reader(name.is_none()).await?;
        let scope = &self.identity.scope;
        let rows = sqlx::query_as(
            "SELECT * FROM irminsul.skill_review_history
             WHERE tenant_id=$1 AND project_id=$2 AND ($4::bigint IS NULL OR ordinal<$4)
               AND CASE WHEN $3::text IS NULL THEN status='pending' AND irminsul.has_role('skill_reviewer')
                        ELSE name=$3 END
             ORDER BY ordinal DESC LIMIT 50",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(name)
        .bind(before)
        .fetch_all(&mut *tx.tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn review(&self, id: Uuid, full: bool) -> Result<Review, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        tx.review_reader(false).await?;
        let submission = match tx.submission(id).await {
            Err(Error::NotFound) => {
                tx.review_denial("unknown_submission").await?;
                tx.commit().await?;
                return Err(Error::NotFound);
            }
            result => result?,
        };
        let target = tx.submitted_snapshot(id).await?;
        let scope = &self.identity.scope;
        let (base, baseline) = if full {
            (None, None)
        } else if let Some(release) = tx.previous_release(&target.head).await? {
            (Some(release), Some(Baseline::Release))
        } else {
            let prior: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM irminsul.skill_submissions
                 WHERE tenant_id=$1 AND project_id=$2 AND name=$3 AND revision<$4
                 ORDER BY revision DESC LIMIT 1",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(&target.head.name)
            .bind(target.head.revision)
            .fetch_optional(&mut *tx.tx)
            .await?;
            match prior {
                Some(id) => (
                    Some(tx.submitted_snapshot(id).await?),
                    Some(Baseline::Submission),
                ),
                None => (None, None),
            }
        };
        let comparison = target.compare(base)?;
        tx.commit().await?;
        Ok(Review {
            submission,
            comparison,
            baseline,
        })
    }
}

impl ScopedTx {
    pub(super) async fn review_reader(&mut self, reviewer_only: bool) -> Result<(), Error> {
        match self.require_role(Role::SkillReviewer).await {
            Err(Error::Forbidden) if !reviewer_only => self.require_role(Role::Author).await,
            result => result,
        }
    }

    async fn review_denial(&mut self, reason: &str) -> Result<(), Error> {
        let event = self.new_event_id().await?;
        let scope = &self.identity.scope;
        // Do not disclose foreign IDs or copy client-provided text into delivery.
        sqlx::query(
            "INSERT INTO irminsul.audit_events
                (tenant_id,project_id,event_id,actor_id,service,event_type,operation_id,reason_code,outcome)
             VALUES ($1,$2,$3,$4,'api','skill_review_denied',$3::uuid::text,$5,'denied')",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(event)
        .bind(&self.identity.actor)
        .bind(reason)
        .execute(&mut *self.tx)
        .await?;
        self.enqueue(event).await
    }

    async fn submission(&mut self, id: Uuid) -> Result<Submission, Error> {
        let scope = &self.identity.scope;
        sqlx::query_as(
            "SELECT * FROM irminsul.skill_review_history WHERE tenant_id=$1 AND project_id=$2 AND id=$3",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(id)
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(Error::NotFound)
    }

    async fn submitted_snapshot(&mut self, id: Uuid) -> Result<Stored, Error> {
        let scope = &self.identity.scope;
        sqlx::query_as(
            "SELECT s.*,c.content FROM irminsul.skill_review_history s
             JOIN irminsul.skill_candidates c USING (tenant_id,project_id,name,revision,digest)
             WHERE s.tenant_id=$1 AND s.project_id=$2 AND s.id=$3",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(id)
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(Error::NotFound)
    }

    async fn review_action(
        &mut self,
        action: Action<'_>,
        key: Uuid,
        input: &[u8],
    ) -> Result<Receipt, Error> {
        let (role, operation) = match action {
            Action::Submit(_) => (Role::Author, "skill_submit"),
            Action::Decide(_) => (Role::SkillReviewer, "skill_decide"),
        };
        self.require_role(role).await?;
        if key.is_nil() {
            return Err(Error::InvalidKey);
        }
        let digest = Sha256::new()
            .chain_update(serde_json::to_vec(&action).expect("serializable action"))
            .chain_update(input)
            .finalize()
            .into();
        let event_id = self.new_event_id().await?;
        match self
            .reserve(operation, &key.to_string(), &digest, event_id)
            .await?
        {
            Admission::Conflict => return Err(Error::Conflict),
            Admission::Existing(original) => {
                let submission_id = match action {
                    Action::Submit(_) => original,
                    Action::Decide(id) => id,
                };
                let current = self.submission(submission_id).await?;
                let release_id =
                    if matches!(action, Action::Decide(_)) && current.status == "approve" {
                        Some(self.released(original).await?)
                    } else {
                        None
                    };
                return Ok(Receipt {
                    submission_id,
                    event_id: original,
                    release_id,
                });
            }
            Admission::New => {}
        }
        let (submission_id, release_id) = match action {
            Action::Submit(name) => {
                self.submit_skill(name, event_id, decode(input)?).await?;
                (event_id, None)
            }
            Action::Decide(id) => (id, self.decide_skill(id, event_id, decode(input)?).await?),
        };
        Ok(Receipt {
            submission_id,
            event_id,
            release_id,
        })
    }

    async fn submit_skill(&mut self, name: &str, id: Uuid, expected: Submit) -> Result<(), Error> {
        // Serialize with moves of this draft before loading the exact current bytes.
        let scope = &self.identity.scope;
        let current: i64 = sqlx::query_scalar(
            "SELECT revision FROM irminsul.skill_drafts
             WHERE tenant_id=$1 AND project_id=$2 AND name=$3 FOR UPDATE",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(name)
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(Error::NotFound)?;
        if current != expected.revision {
            return Err(Error::StaleRevision);
        }
        let package = self.snapshot(name, Some(current)).await?.checked()?;
        if package.digest() != expected.digest {
            return Err(Error::StaleRevision);
        }
        let scope = &self.identity.scope;
        let result = sqlx::query(
            "INSERT INTO irminsul.skill_submissions (tenant_id,project_id,id,name,revision,digest,submitted_by)
             VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT (tenant_id,project_id,name,revision) DO NOTHING",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(id)
        .bind(name)
        .bind(current)
        .bind(package.digest())
        .bind(&self.identity.actor)
        .execute(&mut *self.tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    async fn decide_skill(
        &mut self,
        id: Uuid,
        event: Uuid,
        request: Decide,
    ) -> Result<Option<Uuid>, Error> {
        let s = self.submission(id).await?;
        if s.status != "pending"
            || s.head.revision != request.revision
            || s.head.digest != request.digest
        {
            return Err(Error::StaleRevision);
        }
        if !s.eligible {
            return Err(Error::SelfReview);
        }
        let decision = match request.decision {
            Decision::RequestChanges => "request_changes",
            Decision::Reject => "reject",
            Decision::Approve => {
                if request.reason.is_some() {
                    return Err(invalid());
                }
                // Restore canonical bytes and rerun policy before the database
                // locks the same immutable revision and checks both evidence chains.
                self.submitted_snapshot(id).await?.checked()?;
                return self.admit_skill(id, &s.head, event).await.map(Some);
            }
        };
        let reason = checked_reason(request.reason.as_deref().unwrap_or_default())?;
        self.submitted_snapshot(id).await?.checked()?;
        let scope = &self.identity.scope;
        let result = sqlx::query(
            "INSERT INTO irminsul.skill_reviews
                (tenant_id,project_id,submission_id,event_id,reviewer,decision,reason)
             VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT (tenant_id,project_id,submission_id) DO NOTHING",
        )
        .bind(&scope.tenant)
        .bind(&scope.project)
        .bind(id)
        .bind(event)
        .bind(&self.identity.actor)
        .bind(decision)
        .bind(reason)
        .execute(&mut *self.tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(Error::StaleRevision);
        }
        Ok(None)
    }
}
