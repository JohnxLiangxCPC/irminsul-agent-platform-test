use super::*;

#[derive(Default, Clone, Copy)]
pub struct Usage {
    pub tokens: i32,
    pub cost: i64,
}

pub struct Intent {
    pub child_version: Option<Uuid>,
    pub worker: Uuid,
    pub gateway: Option<&'static str>,
    pub reserve: Usage,
}

pub struct Next {
    pub node: String,
    pub region: Option<String>,
    pub iteration: i32,
    pub write: bool,
}

pub struct Transition {
    pub state: &'static str,
    pub reason: &'static str,
    pub rule: Option<String>,
    pub strategy: Option<&'static str>,
    pub backoff_ms: u32,
    pub next: Option<Next>,
    pub output: Option<Value>,
    pub cursor: Value,
    pub signal: Option<Uuid>,
    pub receipt: Option<Uuid>,
    pub usage: Option<Usage>,
}

impl Transition {
    pub fn stop(run: &Run, state: &'static str, reason: &'static str) -> Self {
        Self {
            state,
            reason,
            rule: None,
            strategy: None,
            backoff_ms: 0,
            next: None,
            output: None,
            cursor: run.cursor.clone(),
            signal: None,
            receipt: None,
            usage: None,
        }
    }
}

impl Store {
    pub(super) async fn event(
        &mut self,
        run: Option<Uuid>,
        visit: Option<Uuid>,
        kind: &str,
        reason: &str,
        outcome: &str,
        details: Value,
    ) -> Result<(), Error> {
        let event = self.uuid().await?;
        one(sqlx::query("INSERT INTO irminsul.audit_events(tenant_id,project_id,event_id,
            actor_id,delegated_subject,service,event_type,environment,release_id,task_id,run_id,operation_id,
            step,attempt,reason_code,outcome,workflow)
            SELECT current_setting('irminsul.tenant'),current_setting('irminsul.project'),$1,
            irminsul.actor(),r.subject,'workflow-runtime',$2,
            CASE WHEN r.release_id IS NULL THEN 'sandbox' ELSE 'target-fixture' END,
            coalesce(r.release_id::text,'workflow-private'),r.task_id,r.run_id::text,
            s.operation_id::text,r.attempts,
            (SELECT count(*)::integer FROM irminsul.workflow_attempts a WHERE a.run_id=r.run_id AND a.visit_id=s.visit_id),
            $3,$4,jsonb_strip_nulls(jsonb_build_object('trigger',CASE WHEN r.release_id IS NULL
               THEN coalesce(t.kind,'private') ELSE 'portal' END,'release',r.release_pin,
            'parentRun',r.parent_run,'parentVisit',r.parent_visit,'rootRun',r.root_run,'depth',r.depth,
            'childRun',(SELECT ch.run_id FROM irminsul.workflow_runs ch WHERE ch.parent_run=r.run_id AND ch.parent_visit=$7),
            'triggerId',t.trigger_id,'triggerEvent',e.event_key,'version',r.version_id,
            'region',s.region,'iteration',s.iteration,'visit',s.visit_id,'source',s.node,
            'approvalVisit',(SELECT a.visit_id FROM irminsul.workflow_approvals a WHERE a.run_id=r.run_id
              AND (a.visit_id=s.visit_id OR (s.operation_id=r.run_id AND a.write_attempt IS NOT NULL))),
            'revision',r.revision,'attempts',r.attempts,'tokens',r.tokens,'cost',r.cost,
            'elapsedMs',floor(extract(epoch FROM (clock_timestamp()-r.started_at))*1000)) || $5::jsonb)
            FROM (VALUES(1)) seed(n) LEFT JOIN irminsul.workflow_runs r ON r.run_id=$6
            LEFT JOIN irminsul.workflow_steps s ON s.run_id=r.run_id AND s.visit_id=$7
            LEFT JOIN irminsul.workflow_trigger_events e ON e.task_id::text=r.task_id
            LEFT JOIN irminsul.workflow_triggers t ON t.trigger_id=e.trigger_id
            WHERE ($6::uuid IS NULL OR s.visit_id IS NOT NULL)")
            .bind(event).bind(kind).bind(reason).bind(outcome).bind(details).bind(run).bind(visit)
            .execute(&mut *self.0.tx).await?.rows_affected())?;
        self.0.enqueue(event).await
    }

    pub async fn control(&mut self, r: &Run, reason: &'static str) -> Result<(), Error> {
        self.event(
            Some(r.run_id),
            Some(r.visit_id),
            "workflow_control",
            reason,
            &r.state,
            json!({}),
        )
        .await
    }

    pub(super) async fn checkpoint(&mut self, id: Uuid, cursor: Value) -> Result<(), Error> {
        one(sqlx::query("INSERT INTO irminsul.workflow_checkpoints(run_id,revision,visit_id,state,cursor,attempts,tokens,cost)
            SELECT run_id,revision,visit_id,state,$2,attempts,tokens,cost FROM irminsul.workflow_runs WHERE run_id=$1")
            .bind(id).bind(cursor).execute(&mut *self.0.tx).await?.rows_affected())
    }

    /// The persisted attempt UUID is the lease token. Do not return it to
    /// a dispatcher until the reservation, intent and outbox have committed.
    pub async fn reserve(&mut self, r: &Run, intent: Intent) -> Result<Uuid, Error> {
        self.reserve_count(r, intent, 1).await
    }

    pub(super) async fn reserve_count(
        &mut self,
        r: &Run,
        intent: Intent,
        count: i32,
    ) -> Result<Uuid, Error> {
        let attempt = self.uuid().await?;
        one(sqlx::query(
            "UPDATE irminsul.workflow_runs SET state='running',attempts=attempts+$6,
            tokens=tokens+$4,cost=cost+$5,fence=$3,due=clock_timestamp()+interval '30 seconds'
            WHERE run_id=$1 AND revision=$2 AND state IN ('ready','retry_wait')
            AND deadline>clock_timestamp() AND due<=clock_timestamp()",
        )
        .bind(r.run_id)
        .bind(r.revision)
        .bind(attempt)
        .bind(intent.reserve.tokens)
        .bind(intent.reserve.cost)
        .bind(count)
        .execute(&mut *self.0.tx)
        .await?
        .rows_affected())?;
        let child = if intent.child_version.is_some() {
            Some(self.uuid().await?)
        } else {
            None
        };
        one(sqlx::query("INSERT INTO irminsul.workflow_attempts(run_id,visit_id,attempt_id,revision,
            ordinal,worker,gateway,reserved_tokens,reserved_cost,child_task,child_version) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)")
            .bind(r.run_id).bind(r.visit_id).bind(attempt).bind(r.revision).bind(r.ordinal+1)
            .bind(intent.worker).bind(intent.gateway).bind(intent.reserve.tokens).bind(intent.reserve.cost).bind(child).bind(intent.child_version)
            .execute(&mut *self.0.tx).await?.rows_affected())?;
        self.event(
            Some(r.run_id),
            Some(r.visit_id),
            "workflow_intent",
            "reserved",
            "running",
            json!({"attemptId":attempt,"gateway":intent.gateway,"worker":intent.worker,"childTask":child,"childVersion":intent.child_version}),
        )
        .await?;
        Ok(attempt)
    }

    /// Recovery and cancellation retain the entire reservation for any
    /// unresolved attempt. Only a verified reply can release unused capacity.
    pub async fn advance(mut self, r: &Run, t: Transition) -> Result<(), Error> {
        self.advance_locked(r, t).await?;
        self.commit().await
    }

    pub(super) async fn advance_locked(&mut self, r: &Run, mut t: Transition) -> Result<(), Error> {
        if let Some(id) = r.child_run {
            self.collect(r, id).await?;
        }
        if r.parallel {
            t.usage = Some(self.close_parallel(r, t.next.is_some()).await?);
        }
        if r.state == "waiting" && r.child_run.is_none() {
            self.close_approval(r).await?;
        }
        let mut release = Usage::default();
        let event = if let Some(id) = r.fence {
            if let Some(actual) = t.usage {
                release.tokens = r.reserved_tokens.ok_or(Error::CorruptVersion)? - actual.tokens;
                release.cost = r.reserved_cost.ok_or(Error::CorruptVersion)? - actual.cost;
                if release.tokens < 0 || release.cost < 0 || actual.tokens < 0 || actual.cost < 0 {
                    return Err(Error::Conflict);
                }
            }
            one(sqlx::query(
                "UPDATE irminsul.workflow_attempts SET outcome=$3,tokens=$4,cost=$5,receipt=$6
                WHERE run_id=$1 AND attempt_id=$2 AND outcome IS NULL",
            )
            .bind(r.run_id)
            .bind(id)
            .bind(t.reason)
            .bind(t.usage.map(|u| u.tokens))
            .bind(t.usage.map(|u| u.cost))
            .bind(t.receipt)
            .execute(&mut *self.0.tx)
            .await?
            .rows_affected())?;
            id
        } else if let Some(signal) = t.signal {
            signal
        } else {
            self.uuid().await?
        };
        if let Some(output) = t.output {
            one(sqlx::query(
                "UPDATE irminsul.workflow_steps SET output=$3
                WHERE run_id=$1 AND visit_id=$2 AND output IS NULL",
            )
            .bind(r.run_id)
            .bind(r.visit_id)
            .bind(output)
            .execute(&mut *self.0.tx)
            .await?
            .rows_affected())?;
        }
        let next = if let Some(n) = &t.next {
            Some(
                sqlx::query_scalar::<_, Uuid>(
                    "INSERT INTO irminsul.workflow_steps(run_id,node,region,iteration,operation_id)
                VALUES($1,$2,$3,$4,CASE WHEN $5 THEN $1 ELSE gen_random_uuid() END) RETURNING visit_id",
                )
                .bind(r.run_id)
                .bind(&n.node)
                .bind(&n.region)
                .bind(n.iteration)
                .bind(n.write)
                .fetch_one(&mut *self.0.tx)
                .await?,
            )
        } else if t.state == "retry_wait" {
            Some(r.visit_id)
        } else {
            None
        };
        // Recheck the lease against database time even if processing the
        // result or obtaining the row lock took longer than expected.
        one(sqlx::query("UPDATE irminsul.workflow_runs SET revision=revision+1,fence=NULL,state=$4,
            tokens=tokens-$5,cost=cost-$6,visit_id=$7,due=clock_timestamp()+$8::bigint*interval '1 millisecond'
            WHERE run_id=$1 AND revision=$2 AND fence IS NOT DISTINCT FROM $3 AND state IN ('ready','running','retry_wait','waiting')
            AND ($4='timed_out' OR deadline>clock_timestamp())
            AND (fence IS NULL OR due>clock_timestamp() OR $9)")
            .bind(r.run_id).bind(r.revision).bind(r.fence).bind(t.state).bind(release.tokens).bind(release.cost)
            .bind(next.unwrap_or(r.visit_id)).bind(i64::from(t.backoff_ms))
            .bind(matches!(t.reason,"unresolved"|"cancel"|"deadline"))
            .execute(&mut *self.0.tx).await?.rows_affected())?;
        self.checkpoint(r.run_id, t.cursor).await?;
        one(sqlx::query(
            "INSERT INTO irminsul.workflow_transitions(run_id,source_event_id,revision,visit_id,
            next_visit,reason,rule,strategy) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
        )
        .bind(r.run_id)
        .bind(event)
        .bind(r.revision + 1)
        .bind(r.visit_id)
        .bind(next)
        .bind(t.reason)
        .bind(&t.rule)
        .bind(t.strategy)
        .execute(&mut *self.0.tx)
        .await?
        .rows_affected())?;
        self.event(
            Some(r.run_id),
            Some(r.visit_id),
            "workflow_transition",
            t.reason,
            t.state,
            json!({"sourceEvent":event,"responseId":t.signal,"attemptId":r.fence,"target":t.next.map(|n|n.node),
                "nextVisit":next,"rule":t.rule,"strategy":t.strategy,"gatewayReceipt":t.receipt,"childTask":r.child_task,"childVersion":r.child_version}),
        )
        .await
    }
}
