//! Local fixture promotion review. The API can record a reviewed job but has
//! neither a management client nor a way to mark the deployment active.
use super::*;
use contracts::rollout::{NODES, NodeAck};
pub use publication::promotion::FixtureTarget;
use publication::promotion::{ENV, Evidence, PROMOTE, ROLLBACK, TARGET, compare};
use serde_json::{Value, json};

#[derive(Clone, Copy, Serialize)]
pub enum Command<'a> {
    List,
    Review(Uuid),
    Approve {
        version: Uuid,
        #[serde(skip_serializing_if = "Option::is_none")]
        rollback_of: Option<Uuid>,
        key: Uuid,
        digest: &'a str,
        expires_at: i64,
    },
    Status(Uuid),
}

#[derive(sqlx::FromRow)]
struct Candidate {
    id: Uuid,
    version_id: Uuid,
    version: i64,
    definition_digest: String,
    approved_by: String,
    state: String,
    revision: Option<i64>,
    receipts: Value,
    test_event: Option<Uuid>,
    release_id: Option<Uuid>,
    rollback_of: Option<Uuid>,
}

// Never trust a registration response as a node receipt. Show only positive
// acknowledgements tied to the exact reviewed revision and definition.
fn applied(receipts: Value, revision: Option<i64>, digest: &str) -> Vec<String> {
    let Ok(nodes) = serde_json::from_value::<Vec<NodeAck>>(receipts) else {
        return vec![];
    };
    let mut applied = Vec::new();
    for ack in nodes {
        if Some(ack.revision) != revision
            || ack.digest != digest
            || !NODES.contains(&ack.node.as_str())
            || applied.contains(&ack.node)
        {
            return vec![];
        }
        if ack.accepted {
            applied.push(ack.node);
        }
    }
    applied.sort();
    applied
}

impl ReleaseStore<'_> {
    pub async fn promotion(
        &self,
        target: &FixtureTarget,
        command: Command<'_>,
    ) -> Result<Value, Error> {
        let mut tx = ScopedTx::begin(self.pool, self.identity).await?;
        let event = tx.new_event_id().await?;
        let (kind, key) = match command {
            Command::List => ("promotion_list", None),
            Command::Review(_) => ("promotion_review", None),
            Command::Approve {
                key,
                rollback_of: Some(_),
                ..
            } => ("rollback_queued", Some(key)),
            Command::Approve { key, .. } => ("promotion_queued", Some(key)),
            Command::Status(_) => ("promotion_status", None),
        };
        sqlx::query("SAVEPOINT promotion")
            .execute(&mut *tx.tx)
            .await?;
        let result = tx
            .evaluate_promotion(self.runtime, target, command, event)
            .await;
        match result {
            Ok((value, fresh)) => {
                let version = match command {
                    Command::Approve { version, .. } | Command::Review(version) => Some(version),
                    _ => None,
                };
                // The original admission already committed both decisions.
                if fresh {
                    tx.publication_event(event, kind, key, version, "authorized", ENV)
                        .await?;
                }
                tx.commit().await?;
                Ok(value)
            }
            Err(e) => {
                let code = match e {
                    Error::NotFound => "not_found",
                    Error::Forbidden => "scope_denied",
                    Error::Conflict => "review_conflict",
                    Error::Definition(_) | Error::CorruptVersion => "invalid_version",
                    Error::InvalidKey => "invalid_key",
                    _ => return Err(e),
                };
                sqlx::query("ROLLBACK TO SAVEPOINT promotion")
                    .execute(&mut *tx.tx)
                    .await?;
                tx.publication_event(event, kind, key, None, code, ENV)
                    .await?;
                tx.commit().await?;
                Err(e)
            }
        }
    }
}

impl ScopedTx {
    async fn evaluate_promotion(
        &mut self,
        runtime: SocketAddr,
        target: &FixtureTarget,
        command: Command<'_>,
        event: Uuid,
    ) -> Result<(Value, bool), Error> {
        self.require_role(Role::Publisher).await?;
        let sandbox = self
            .connection_id(ENVIRONMENT)
            .await?
            .ok_or(Error::Forbidden)?;
        let connection = self.connection_id(ENV).await?.ok_or(Error::Forbidden)?;
        if target.catalog.scope != self.identity.scope || target.catalog.connection_ref != ENV {
            return Err(Error::Forbidden);
        }
        if let Command::Status(job) = command {
            return Ok((self.promotion_status(job, sandbox, connection).await?, true));
        }
        if matches!(command, Command::List) {
            let rows = self.candidates(sandbox, connection, None).await?;
            let items = rows
                .into_iter()
                .map(|c| {
                    json!({
                        "previewId":c.id,"versionId":c.version_id,"version":c.version,
                        "definitionDigest":c.definition_digest,"approvedBy":c.approved_by,
                        "state":c.state,"tested":c.test_event.is_some(),"releaseId":c.release_id,
                        "nodes":applied(c.receipts,c.revision,&c.definition_digest)
                    })
                })
                .collect();
            return Ok((Value::Array(items), true));
        }
        let (version, approval) = match command {
            Command::Review(version) => (version, None),
            Command::Approve {
                version,
                rollback_of,
                key,
                digest,
                expires_at,
            } => {
                if key.is_nil() {
                    return Err(Error::InvalidKey);
                }
                let fingerprint = Sha256::digest(
                    serde_json::to_vec(&(sandbox, connection, command)).expect("typed command"),
                );
                match self
                    .reserve(
                        "promotion_queued",
                        &key.to_string(),
                        &fingerprint.into(),
                        event,
                    )
                    .await?
                {
                    Admission::Conflict => return Err(Error::Conflict),
                    Admission::Existing(job) => {
                        return Ok((
                            self.promotion_status(job, sandbox, connection).await?,
                            false,
                        ));
                    }
                    Admission::New => (),
                }
                (version, Some((key, digest, expires_at, rollback_of)))
            }
            _ => unreachable!(),
        };
        let c = self
            .candidates(sandbox, connection, Some(version))
            .await?
            .into_iter()
            .next()
            .ok_or(Error::NotFound)?;
        let review = self
            .compare_target(runtime, target, connection, &c, event)
            .await?;
        let Some((key, digest, expires_at, rollback_of)) = approval else {
            let expires_at: i64 = sqlx::query_scalar(
                "SELECT floor(extract(epoch FROM clock_timestamp()))::bigint+600",
            )
            .fetch_one(&mut *self.tx)
            .await?;
            let response = json!({"reviewDigest":review.digest(),"manifest":review.manifest(),"expiresAt":expires_at});
            return Ok((response, true));
        };
        if digest != review.digest()
            || review.manifest()["eligible"] != true
            || c.rollback_of != rollback_of
            || c.release_id != rollback_of
            || (rollback_of.is_some() && review.manifest()["baseline"].is_null())
        {
            return Err(Error::Conflict);
        }
        let approval = self.new_event_id().await?;
        self.stage_promotion(&c, &review, connection, expires_at, approval, event)
            .await?;
        self.publication_event(
            approval,
            if rollback_of.is_some() {
                "rollback_approved"
            } else {
                "promotion_approved"
            },
            Some(key),
            Some(version),
            "authorized",
            ENV,
        )
        .await?;
        Ok((
            self.promotion_status(event, sandbox, connection).await?,
            true,
        ))
    }

    async fn candidates(
        &mut self,
        sandbox: Uuid,
        connection: Uuid,
        version: Option<Uuid>,
    ) -> Result<Vec<Candidate>, Error> {
        let scope = &self.identity.scope;
        Ok(sqlx::query_as(
          "SELECT * FROM (SELECT DISTINCT ON (p.version_id) j.queued_at,p.id,p.version_id,v.version,p.definition_digest,a.approved_by,j.state,j.revision,j.receipts,
                  t.event_id AS test_event,
                  (SELECT q.id FROM irminsul.deployments d JOIN irminsul.release_jobs q
                     ON (q.tenant_id,q.project_id,q.deployment_id)=(d.tenant_id,d.project_id,d.id)
                   WHERE (d.tenant_id,d.project_id,d.source_preview,d.connection_id)=(p.tenant_id,p.project_id,p.id,$4)
                     AND q.action IN ('promote_fixture','rollback_fixture') ORDER BY q.queued_at DESC,q.id LIMIT 1) AS release_id,
                  (SELECT q.id FROM irminsul.deployments d JOIN irminsul.release_jobs q
                     ON (q.tenant_id,q.project_id,q.deployment_id)=(d.tenant_id,d.project_id,d.id)
                   WHERE (d.tenant_id,d.project_id,d.source_preview,d.connection_id)=(p.tenant_id,p.project_id,p.id,$4)
                     AND d.state='draining' AND irminsul.fixture_evidence(q,d)
                   ORDER BY q.queued_at DESC,q.id LIMIT 1) AS rollback_of
           FROM irminsul.previews p JOIN irminsul.release_jobs j
             ON (j.tenant_id,j.project_id,j.id,j.deployment_id)=(p.tenant_id,p.project_id,p.job_id,p.id)
           JOIN irminsul.approvals a ON (a.tenant_id,a.project_id,a.id)=(j.tenant_id,j.project_id,j.approval_id)
           JOIN irminsul.versions v ON (v.tenant_id,v.project_id,v.id,v.digest)=(p.tenant_id,p.project_id,p.version_id,p.definition_digest)
           LEFT JOIN irminsul.preview_tests t ON (t.tenant_id,t.project_id,t.preview_id,t.version_id)=
                (p.tenant_id,p.project_id,p.id,p.version_id)
           WHERE p.tenant_id=$1 AND p.project_id=$2 AND p.connection_id=$3
             AND j.action='register_private' AND ($5::uuid IS NULL OR p.version_id=$5)
             AND (j.state<>'completed' OR (p.state='preview' AND p.registration_id=j.registration_id AND p.revision=j.revision))
           ORDER BY p.version_id,j.queued_at DESC,j.id) latest ORDER BY queued_at DESC,id LIMIT 50"
        ).bind(&scope.tenant).bind(&scope.project).bind(sandbox).bind(connection).bind(version)
          .fetch_all(&mut *self.tx).await?)
    }

    pub(super) async fn recheck_target(
        &mut self,
        runtime: SocketAddr,
        target: &FixtureTarget,
        version: Uuid,
        event: Uuid,
    ) -> Result<Review, Error> {
        let sandbox = self
            .connection_id(ENVIRONMENT)
            .await?
            .ok_or(Error::Forbidden)?;
        let connection = self.connection_id(ENV).await?.ok_or(Error::Forbidden)?;
        let c = self
            .candidates(sandbox, connection, Some(version))
            .await?
            .into_iter()
            .next()
            .ok_or(Error::Conflict)?;
        self.compare_target(runtime, target, connection, &c, event)
            .await
    }

    // Use the same lock in target task admission. No HTTP in this transaction.
    pub(crate) async fn lock_fixture_route(&mut self) -> Result<(), Error> {
        let scope = &self.identity.scope;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!(
                "{}:{}:{ENV}:{TARGET}:{}",
                scope.tenant,
                scope.project,
                pr::AGENT
            ))
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    async fn compare_target(
        &mut self,
        address: SocketAddr,
        target: &FixtureTarget,
        connection: Uuid,
        c: &Candidate,
        event: Uuid,
    ) -> Result<Review, Error> {
        let (Receipt::Review(private), _) = self
            .prepare(address, c.version_id, Request::Review, event)
            .await?
        else {
            return Err(Error::CorruptVersion);
        };
        let p = &self.identity.scope;
        let content:String=sqlx::query_scalar(
            "SELECT v.content::text FROM irminsul.deployments d JOIN irminsul.versions v
              ON (v.tenant_id,v.project_id,v.id,v.digest)=(d.tenant_id,d.project_id,d.version_id,d.definition_digest)
             WHERE d.tenant_id=$1 AND d.project_id=$2 AND d.id=$3 AND d.version_id=$4
               AND d.review_digest=$5 AND d.manifest=$6 AND d.environment='sandbox' AND d.state='preview'"
        ).bind(&p.tenant).bind(&p.project).bind(c.id).bind(c.version_id).bind(private.digest()).bind(private.manifest())
            .fetch_optional(&mut *self.tx).await?.ok_or(Error::Conflict)?;
        if c.state != "completed"
            || applied(c.receipts.clone(), c.revision, &c.definition_digest) != NODES
        {
            return Err(Error::Conflict);
        }
        self.lock_fixture_route().await?;
        let p = &self.identity.scope;
        let active=sqlx::query_as(
            "SELECT id,version_id,definition_digest,review_digest FROM irminsul.deployments
             WHERE tenant_id=$1 AND project_id=$2 AND environment=$3 AND target=$4 AND alias=$5 AND state='active'"
        ).bind(&p.tenant).bind(&p.project).bind(ENV).bind(TARGET).bind(pr::AGENT)
         .fetch_optional(&mut *self.tx).await?;
        // Query after taking the same route lock used by approval and rollout.
        // No project row means V1. An enrolled project with no results gets {}.
        let evaluation: Option<Value> = sqlx::query_scalar(
            "SELECT coalesce(jsonb_object_agg(r.scenario, jsonb_build_object(
                 'event',r.event_id,'reason',r.reason,'step',r.failed_step,
                 'units',r.units,'elapsedUs',r.elapsed_us,
                 'audit',irminsul.evaluation_coverage(r.event_id)))
                 FILTER (WHERE r.scenario IS NOT NULL),'{}'::jsonb)
             FROM irminsul.evaluation_projects p LEFT JOIN irminsul.preview_evaluations r
               ON (p.tenant_id,p.project_id)=(r.tenant_id,r.project_id)
                AND r.preview_id=$3 AND r.version_id=$4 AND r.profile=$5
             WHERE p.tenant_id=$1 AND p.project_id=$2 GROUP BY p.tenant_id,p.project_id",
        )
        .bind(&p.tenant)
        .bind(&p.project)
        .bind(c.id)
        .bind(c.version_id)
        .bind(publication::evaluation::PROFILE)
        .fetch_optional(&mut *self.tx)
        .await?;
        Ok(compare(
            p,
            Frozen {
                id: c.version_id,
                content: &content,
                digest: &c.definition_digest,
            },
            Evidence {
                evaluation,
                rollback_of: c.rollback_of,
                source: c.id,
                test_event: c.test_event,
                review: &private,
                revision: c.revision,
                active,
            },
            connection,
            target,
        )?)
    }

    async fn stage_promotion(
        &mut self,
        c: &Candidate,
        review: &Review,
        connection: Uuid,
        expires: i64,
        approval: Uuid,
        job: Uuid,
    ) -> Result<(), Error> {
        let p = &self.identity.scope;
        let action = if c.rollback_of.is_some() {
            ROLLBACK
        } else {
            PROMOTE
        };
        let accepted=sqlx::query(
            "INSERT INTO irminsul.approvals
             (tenant_id,project_id,id,approved_by,version_id,definition_digest,environment,target,alias,action,review_digest,expires_at)
             SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,to_timestamp($12::bigint)
             WHERE $12::bigint>extract(epoch FROM clock_timestamp()) AND $12::bigint<=extract(epoch FROM clock_timestamp())+900"
        ).bind(&p.tenant).bind(&p.project).bind(approval).bind(&self.identity.actor).bind(c.version_id)
         .bind(&c.definition_digest).bind(ENV).bind(TARGET).bind(pr::AGENT).bind(action).bind(review.digest()).bind(expires)
         .execute(&mut *self.tx).await?;
        if accepted.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        let deployment:Uuid=sqlx::query_scalar(
            "INSERT INTO irminsul.deployments
             (tenant_id,project_id,environment,target,alias,version_id,definition_digest,connection_id,review_digest,manifest,source_preview)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) RETURNING id"
        ).bind(&p.tenant).bind(&p.project).bind(ENV).bind(TARGET).bind(pr::AGENT).bind(c.version_id)
         .bind(&c.definition_digest).bind(connection).bind(review.digest()).bind(review.manifest()).bind(c.id)
         .fetch_one(&mut *self.tx).await?;
        let queued = sqlx::query(
            "INSERT INTO irminsul.release_jobs
             (tenant_id,project_id,id,deployment_id,approval_id,action,review_digest)
             VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
        )
        .bind(&p.tenant)
        .bind(&p.project)
        .bind(job)
        .bind(deployment)
        .bind(approval)
        .bind(action)
        .bind(review.digest())
        .execute(&mut *self.tx)
        .await?;
        if queued.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    async fn promotion_status(
        &mut self,
        id: Uuid,
        sandbox: Uuid,
        connection: Uuid,
    ) -> Result<Value, Error> {
        let p = &self.identity.scope;
        let (mut result,receipts,revision,digest,verified):(Value,Value,Option<i64>,String,bool)=sqlx::query_as(
          "SELECT jsonb_build_object('releaseId',j.id,'state',j.state,'versionId',d.version_id,
              'definitionDigest',d.definition_digest,'reviewDigest',j.review_digest,'approvalId',a.id,
              'approvedBy',a.approved_by,'expiresAt',extract(epoch FROM a.expires_at)::bigint,
              'target',d.target,'environment',d.environment,'alias',d.alias,
              'action',j.action,'phase',j.phase,'deployment',d.state,'registrationId',j.registration_id,
              'revision',j.revision,'smokeTask',j.smoke_receipt->>'taskId'),
              j.receipts,j.revision,d.definition_digest,irminsul.fixture_evidence(j,d)
           FROM irminsul.release_jobs j JOIN irminsul.deployments d
             ON (d.tenant_id,d.project_id,d.id)=(j.tenant_id,j.project_id,j.deployment_id)
           JOIN irminsul.approvals a ON (a.tenant_id,a.project_id,a.id)=(j.tenant_id,j.project_id,j.approval_id)
           JOIN irminsul.previews p ON (p.tenant_id,p.project_id,p.id)=(d.tenant_id,d.project_id,d.source_preview)
           WHERE j.tenant_id=$1 AND j.project_id=$2 AND j.id=$3 AND p.connection_id=$4 AND d.connection_id=$5
              AND j.action IN ('promote_fixture','rollback_fixture') AND d.environment='target-fixture'"
        ).bind(&p.tenant).bind(&p.project).bind(id).bind(sandbox).bind(connection)
         .fetch_optional(&mut *self.tx).await?.ok_or(Error::NotFound)?;
        let nodes = applied(receipts.clone(), revision, &digest);
        if matches!(result["deployment"].as_str(), Some("active" | "draining"))
            && (!verified || nodes != NODES)
        {
            return Err(Error::Conflict);
        }
        result["rejectedNodes"] = json!(
            receipts
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| {
                    let node = n["node"].as_str()?;
                    (NODES.contains(&node)
                        && n["accepted"] == false
                        && n["digest"] == digest
                        && n["revision"].as_i64() == revision)
                        .then_some(node)
                })
                .collect::<Vec<_>>()
        );
        result["nodes"] = json!(nodes);
        Ok(result)
    }
}
