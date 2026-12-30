//! Only a committed lease permits a send. Never hold the DB connection across
//! the HTTP request. Rechecking a completed submission is a local operation.
use super::{Account, Error, Evidence, Sessions, Uuid};
use sha2::{Digest, Sha256};

pub struct Lease {
    reference: Uuid,
    attempt: i32,
}

impl Lease {
    pub fn reference(&self) -> Uuid {
        self.reference
    }
}

pub enum Admission {
    Dispatch(Lease),
    Accepted(Uuid),
    Pending(Uuid),
    Unknown,
    Denied,
    Conflict,
    RateLimited,
}

pub enum Outcome<'a> {
    Accepted(&'a str),
    Unknown,
    Denied,
    Conflict,
    RateLimited,
}

#[derive(sqlx::FromRow)]
struct Existing {
    reference: Uuid,
    fingerprint: Vec<u8>,
    submission: String,
    same_gateway: Option<bool>,
    leased: Option<bool>,
}

impl Sessions {
    pub async fn reject_submission(
        &self,
        account: &Account,
        reason: &'static str,
    ) -> Result<(), Error> {
        let mut tx = self.owner(account).await?;
        self.record(
            &mut tx,
            account,
            Evidence {
                action: "task_rejected",
                reason,
                outcome: "denied",
                reference: None,
                platform: None,
                attempt: None,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn reserve_submission(
        &self,
        account: &Account,
        key: &str,
        agent: &str,
        text: &str,
        binding: &[u8; 32],
    ) -> Result<Admission, Error> {
        let mut tx = self.owner(account).await?;
        let scope = &self.scope;
        let digest = Sha256::digest(
            serde_json::json!([
                "submit",
                scope.tenant,
                scope.project,
                account.subject,
                agent,
                text
            ])
            .to_string(),
        );
        // Serialize the rolling quota and key reservation across all of this
        // owner's sessions, including the case where there is no row to lock.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 501))")
            .bind(account.subject.to_string())
            .execute(&mut *tx)
            .await?;
        let prior:Option<Existing>=sqlx::query_as(
            "SELECT ref AS reference,fingerprint,submission,gateway_binding=$5 AS same_gateway,
             lease_until>clock_timestamp() AS leased FROM irminsul.portal_tasks
             WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND action='submit' AND request_key=$4 FOR UPDATE")
            .bind(&scope.tenant).bind(&scope.project).bind(account.subject).bind(key)
            .bind(binding.as_slice()).fetch_optional(&mut *tx).await?;
        let (reference, attempt): (Uuid, i32) = if let Some(row) = prior {
            if row.fingerprint != digest.as_slice() {
                self.record(
                    &mut tx,
                    account,
                    Evidence {
                        action: "task_rejected",
                        reason: "key_conflict",
                        outcome: "denied",
                        reference: Some(row.reference),
                        platform: None,
                        attempt: None,
                    },
                )
                .await?;
                tx.commit().await?;
                return Ok(Admission::Conflict);
            }
            // A confirmed reference is private to its original authority too.
            // Never disclose it after an endpoint or credential replacement.
            if row.same_gateway != Some(true) {
                self.record(
                    &mut tx,
                    account,
                    Evidence {
                        action: "task_rejected",
                        reason: "binding_changed",
                        outcome: "denied",
                        reference: None,
                        platform: None,
                        attempt: None,
                    },
                )
                .await?;
                tx.commit().await?;
                return Ok(Admission::Unknown);
            }
            match row.submission.as_str() {
                "accepted" => return Ok(Admission::Accepted(row.reference)),
                "denied" => return Ok(Admission::Denied),
                "conflict" => return Ok(Admission::Conflict),
                "pending" if row.leased == Some(true) => {
                    return Ok(Admission::Pending(row.reference));
                }
                _ => (),
            }
            sqlx::query_as(
                "UPDATE irminsul.portal_tasks SET submission='pending',attempt=attempt+1,
                lease_until=clock_timestamp()+interval '15 seconds'
                WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND ref=$4
                  AND submission IN ('unknown','pending') RETURNING ref,attempt",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(account.subject)
            .bind(row.reference)
            .fetch_one(&mut *tx)
            .await?
        } else {
            let full: bool = sqlx::query_scalar(
                "SELECT count(*)>=10 FROM irminsul.portal_tasks
                WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND action='submit'
                AND submitted_at>clock_timestamp()-interval '1 minute'",
            )
            .bind(&scope.tenant)
            .bind(&scope.project)
            .bind(account.subject)
            .fetch_one(&mut *tx)
            .await?;
            if full {
                self.record(
                    &mut tx,
                    account,
                    Evidence {
                        action: "task_rejected",
                        reason: "rate_limit",
                        outcome: "denied",
                        reference: None,
                        platform: None,
                        attempt: None,
                    },
                )
                .await?;
                tx.commit().await?;
                return Ok(Admission::RateLimited);
            }
            sqlx::query_as("INSERT INTO irminsul.portal_tasks
                (tenant_id,project_id,subject_id,request_key,agent_id,fingerprint,gateway_binding,submission,attempt,lease_until)
                VALUES ($1,$2,$3,$4,$5,$6,$7,'pending',1,clock_timestamp()+interval '15 seconds') RETURNING ref,attempt")
                .bind(&scope.tenant).bind(&scope.project).bind(account.subject).bind(key).bind(agent)
                .bind(digest.as_slice()).bind(binding.as_slice()).fetch_one(&mut *tx).await?
        };
        self.record(
            &mut tx,
            account,
            Evidence {
                action: "task_intent",
                reason: if attempt == 1 { "submit" } else { "replay" },
                outcome: "pending",
                reference: Some(reference),
                platform: None,
                attempt: Some(attempt),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(Admission::Dispatch(Lease { reference, attempt }))
    }

    pub async fn confirmed(&self, account: &Account, reference: Uuid) -> Result<bool, Error> {
        let mut tx = self.owner(account).await?;
        let confirmed = sqlx::query_scalar(
            "SELECT submission='accepted' FROM irminsul.portal_tasks
            WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND ref=$4",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(account.subject)
        .bind(reference)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(confirmed)
    }

    pub async fn finish_submission(
        &self,
        account: &Account,
        lease: Lease,
        result: Outcome<'_>,
    ) -> Result<(), Error> {
        let mut tx = self.owner(account).await?;
        let (state, reason, platform) = match result {
            Outcome::Accepted(id) => ("accepted", "gateway_receipt", Some(id)),
            Outcome::Unknown => ("unknown", "unconfirmed", None),
            Outcome::Denied => ("denied", "gateway_denied", None),
            Outcome::RateLimited => ("unknown", "gateway_limit", None),
            Outcome::Conflict => ("conflict", "gateway_conflict", None),
        };
        let updated = sqlx::query(
            "UPDATE irminsul.portal_tasks SET submission=$6, platform_task_id=$7, lease_until=NULL
            WHERE tenant_id=$1 AND project_id=$2 AND subject_id=$3 AND ref=$4 AND attempt=$5
              AND submission='pending' AND lease_until>clock_timestamp()",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(account.subject)
        .bind(lease.reference)
        .bind(lease.attempt)
        .bind(state)
        .bind(platform)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.record(
            &mut tx,
            account,
            Evidence {
                action: "task_submission",
                reason,
                outcome: state,
                reference: Some(lease.reference),
                platform,
                attempt: Some(lease.attempt),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
