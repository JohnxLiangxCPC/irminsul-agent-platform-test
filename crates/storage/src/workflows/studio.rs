//! Private, author-owned revisions. The Studio login never reads worker tables.
//! Only the fixture gateway can populate the task projection.
use super::*;
use crate::Role;

pub struct Editor {
    pub(super) tx: ScopedTx,
    connection: Uuid,
}

#[derive(sqlx::FromRow, serde::Serialize)]
pub struct Revision {
    pub revision: i64,
    pub digest: String,
    pub document: Value,
    pub candidate: Option<Uuid>,
    pub state: Option<String>,
    pub skill_pins: Value,
}
#[derive(sqlx::FromRow, serde::Serialize)]
pub struct Preview {
    pub task_id: Uuid,
    pub workflow_name: String,
    pub workflow_revision: i64,
    pub candidate: Uuid,
    pub run_id: Option<Uuid>,
    pub phase: String,
    pub activity: Option<Value>,
    pub stopping: bool,
}

impl Editor {
    pub async fn begin(pool: &PgPool, identity: &Identity) -> Result<Self, Error> {
        let mut tx = ScopedTx::begin(pool, identity).await?;
        tx.require_role(Role::Author).await?;
        let connection = tx.connection_id("sandbox").await?.ok_or(Error::Forbidden)?;
        Ok(Self { tx, connection })
    }
    pub async fn finish(
        mut self,
        action: &'static str,
        outcome: &'static str,
        reference: Option<Uuid>,
    ) -> Result<(), Error> {
        let event: Uuid = sqlx::query_scalar("SELECT gen_random_uuid()")
            .fetch_one(&mut *self.tx.tx)
            .await?;
        one(sqlx::query(
            "INSERT INTO irminsul.audit_events(tenant_id,project_id,event_id,actor_id,service,
            event_type,environment,operation_id,reason_code,outcome)
            VALUES(current_setting('irminsul.tenant'),current_setting('irminsul.project'),$1,
            irminsul.actor(),'api',$2,'sandbox',$3,'private_workflow',$4)",
        )
        .bind(event)
        .bind(action)
        .bind(reference.map(|id| id.to_string()))
        .bind(outcome)
        .execute(&mut *self.tx.tx)
        .await?
        .rows_affected())?;
        self.tx.enqueue(event).await?;
        self.tx.commit().await
    }
    pub async fn revisions(
        &mut self,
        name: &str,
        revision: Option<i64>,
    ) -> Result<Vec<Revision>, Error> {
        Ok(sqlx::query_as(
            "SELECT e.revision,e.digest,e.document,r.candidate,r.state,
             coalesce((SELECT c.skill_pins FROM irminsul.workflow_registrations c
                JOIN irminsul.workflow_edits d USING(tenant_id,project_id,author,name,revision)
                WHERE c.name=e.name AND c.revision<=e.revision AND d.connection_id=e.connection_id
                ORDER BY c.revision DESC LIMIT 1),'[]'::jsonb) AS skill_pins
            FROM irminsul.workflow_edits e LEFT JOIN irminsul.workflow_registrations r
            USING(tenant_id,project_id,author,name,revision)
            WHERE e.name=$1 AND e.connection_id=$2 AND ($3::bigint IS NULL OR e.revision=$3)
            ORDER BY e.revision DESC LIMIT 2",
        )
        .bind(name)
        .bind(self.connection)
        .bind(revision)
        .fetch_all(&mut *self.tx.tx)
        .await?)
    }
    async fn current(&mut self, name: &str) -> Result<i64, Error> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,8330))")
            .bind(name)
            .execute(&mut *self.tx.tx)
            .await?;
        Ok(sqlx::query_scalar(
            "SELECT coalesce(max(revision),0) FROM irminsul.workflow_edits WHERE name=$1",
        )
        .bind(name)
        .fetch_one(&mut *self.tx.tx)
        .await?)
    }
    pub async fn save(
        &mut self,
        name: &str,
        expected: i64,
        key: Uuid,
        document: Value,
        digest: &str,
    ) -> Result<i64, Error> {
        let current = self.current(name).await?;
        let replay: Option<bool> = sqlx::query_scalar(
            "SELECT name=$1 AND revision=$2 AND document=$3 AND connection_id=$4
            FROM irminsul.workflow_edits WHERE request_key=$5",
        )
        .bind(name)
        .bind(expected + 1)
        .bind(&document)
        .bind(self.connection)
        .bind(key)
        .fetch_optional(&mut *self.tx.tx)
        .await?;
        if let Some(same) = replay {
            return if same {
                Ok(expected + 1)
            } else {
                Err(Error::Conflict)
            };
        }
        if current != expected {
            return Err(Error::StaleRevision);
        }
        one(sqlx::query("INSERT INTO irminsul.workflow_edits(name,revision,request_key,connection_id,document,digest)
            VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING")
            .bind(name).bind(expected+1).bind(key).bind(self.connection).bind(document).bind(digest)
            .execute(&mut *self.tx.tx).await?.rows_affected())?;
        Ok(expected + 1)
    }
    pub async fn freeze(
        &mut self,
        name: &str,
        revision: i64,
        pins: &[definition::SkillPin],
    ) -> Result<Uuid, Error> {
        if self.current(name).await? != revision {
            return Err(Error::StaleRevision);
        }
        let head = self
            .revisions(name, Some(revision))
            .await?
            .pop()
            .ok_or(Error::NotFound)?;
        if let Some(id) = head.candidate {
            return Ok(id);
        }
        Ok(sqlx::query_scalar(
            "INSERT INTO irminsul.workflow_registrations(name,revision,skill_pins)
            VALUES($1,$2,$3) RETURNING candidate",
        )
        .bind(name)
        .bind(revision)
        .bind(json!(pins))
        .fetch_one(&mut *self.tx.tx)
        .await?)
    }
    pub async fn authorized(&mut self, candidate: Uuid) -> Result<Value, Error> {
        sqlx::query_scalar(
            "SELECT e.document FROM irminsul.workflow_registrations r
            JOIN irminsul.workflow_edits e USING(tenant_id,project_id,author,name,revision)
            WHERE r.candidate=$1 AND r.state='registered' AND e.connection_id=$2",
        )
        .bind(candidate)
        .bind(self.connection)
        .fetch_optional(&mut *self.tx.tx)
        .await?
        .ok_or(Error::NotFound)
    }
    pub async fn submit(
        &mut self,
        candidate: Uuid,
        key: Uuid,
        input: Value,
        scenario: &str,
    ) -> Result<Uuid, Error> {
        self.authorized(candidate).await?;
        sqlx::query(
            "INSERT INTO irminsul.workflow_previews(candidate,request_key,input,scenario)
            VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        )
        .bind(candidate)
        .bind(key)
        .bind(&input)
        .bind(scenario)
        .execute(&mut *self.tx.tx)
        .await?;
        sqlx::query_scalar(
            "SELECT task_id FROM irminsul.workflow_previews
            WHERE candidate=$1 AND request_key=$2 AND input=$3 AND scenario=$4",
        )
        .bind(candidate)
        .bind(key)
        .bind(input)
        .bind(scenario)
        .fetch_optional(&mut *self.tx.tx)
        .await?
        .ok_or(Error::Conflict)
    }
    pub async fn preview(&mut self, id: Uuid, cancel: bool) -> Result<Preview, Error> {
        let mut row: Preview = sqlx::query_as(
            "SELECT p.task_id,p.candidate,p.run_id,p.phase,p.activity,
            r.name AS workflow_name,r.revision AS workflow_revision,
            (s.task_id IS NOT NULL) AS stopping FROM irminsul.workflow_previews p
            JOIN irminsul.workflow_registrations r USING(tenant_id,project_id,author,candidate)
            LEFT JOIN irminsul.workflow_preview_stops s USING(tenant_id,project_id,author,task_id)
            WHERE p.task_id=$1",
        )
        .bind(id)
        .fetch_optional(&mut *self.tx.tx)
        .await?
        .ok_or(Error::NotFound)?;
        let doc = self.authorized(row.candidate).await?;
        if doc["spec"]["nodes"]
            .as_object()
            .is_some_and(|nodes| nodes.values().any(|n| n["kind"] == "specialist"))
            && !self.can_delegate().await?
        {
            return Err(Error::Forbidden);
        }
        if cancel && matches!(row.phase.as_str(), "queued" | "working") {
            sqlx::query("INSERT INTO irminsul.workflow_preview_stops(task_id) VALUES($1) ON CONFLICT DO NOTHING")
                .bind(id).execute(&mut *self.tx.tx).await?;
            row.stopping = true;
        }
        Ok(row)
    }
}

#[derive(sqlx::FromRow)]
pub struct Candidate {
    pub revision: i64,
    pub candidate: Uuid,
    pub author: String,
    pub document: Value,
    pub digest: String,
    pub connection_id: Uuid,
}

#[derive(sqlx::FromRow)]
pub struct Task {
    pub candidate: Uuid,
    pub author: String,
    pub task_id: Uuid,
    pub run_id: Option<Uuid>,
    pub input: Value,
    pub cancelling: bool,
    pub expires_at: i64,
}

impl Store {
    pub async fn candidate(&mut self) -> Result<Option<Candidate>, Error> {
        Ok(sqlx::query_as(
            "SELECT candidate,author,revision,document,digest,connection_id
            FROM irminsul.workflow_registrations r JOIN irminsul.workflow_edits e
            USING(tenant_id,project_id,author,name,revision)
            WHERE r.state='pending' ORDER BY requested_at LIMIT 1 FOR UPDATE OF r SKIP LOCKED",
        )
        .fetch_optional(&mut *self.0.tx)
        .await?)
    }
    pub async fn private_checks(
        &mut self,
        version: Uuid,
        profile: &str,
        delegated: bool,
        nodes: Value,
    ) -> Result<(), Error> {
        one(sqlx::query(
            "INSERT INTO irminsul.workflow_checks(version_id,profile,delegated,nodes,binding)
            SELECT version_id,$2,$3,$4,binding FROM irminsul.workflow_versions WHERE version_id=$1",
        )
        .bind(version)
        .bind(profile)
        .bind(delegated)
        .bind(nodes)
        .execute(&mut *self.0.tx)
        .await?
        .rows_affected())
    }
    pub async fn acknowledge(mut self, id: Uuid, ok: bool) -> Result<(), Error> {
        if !ok {
            self.unbound(id, "registration_refused").await?
        }
        one(sqlx::query("UPDATE irminsul.workflow_registrations SET state=$2 WHERE candidate=$1 AND state='pending'")
            .bind(id).bind(if ok{"registered"}else{"refused"}).execute(&mut *self.0.tx).await?.rows_affected())?;
        self.commit().await
    }
    pub async fn task(&mut self) -> Result<Option<Task>, Error> {
        Ok(sqlx::query_as("SELECT candidate,author,task_id,p.run_id,p.input,(s.task_id IS NOT NULL) AS cancelling,
            floor(extract(epoch FROM p.submitted_at))::bigint+240 AS expires_at
            FROM irminsul.workflow_previews p LEFT JOIN irminsul.workflow_preview_stops s
            USING(tenant_id,project_id,author,task_id)
            JOIN irminsul.workflow_registrations r USING(tenant_id,project_id,author,candidate)
            WHERE p.phase IN ('queued','working') AND r.state='registered' AND p.due<=clock_timestamp()
            ORDER BY p.due LIMIT 1 FOR UPDATE OF p SKIP LOCKED")
            .fetch_optional(&mut *self.0.tx).await?)
    }
    pub async fn admitted(&mut self, t: &Task) -> Result<Option<Uuid>, Error> {
        Ok(sqlx::query_scalar("SELECT run_id FROM irminsul.workflow_runs WHERE task_id=$1 AND subject=$2 AND version_id=$3")
            .bind(t.task_id.to_string()).bind(&t.author).bind(t.candidate).fetch_optional(&mut *self.0.tx).await?)
    }
    pub async fn scenario(&mut self, r: &Run) -> Result<String, Error> {
        Ok(sqlx::query_scalar(
            "SELECT scenario FROM irminsul.workflow_previews WHERE
            task_id::text=$1 AND candidate=$2 AND author=$3",
        )
        .bind(&r.root_task)
        .bind(r.root_version)
        .bind(&r.subject)
        .fetch_optional(&mut *self.0.tx)
        .await?
        .unwrap_or_default())
    }
    pub async fn project(
        mut self,
        t: &Task,
        run: Option<Uuid>,
        phase: &str,
        activity: Option<Value>,
    ) -> Result<(), Error> {
        one(sqlx::query("UPDATE irminsul.workflow_previews SET run_id=$2,phase=$3,activity=$4,
            due=clock_timestamp()+interval '120 milliseconds' WHERE task_id=$1 AND author=$5 AND candidate=$6")
            .bind(t.task_id).bind(run).bind(phase).bind(activity).bind(&t.author).bind(t.candidate)
            .execute(&mut *self.0.tx).await?.rows_affected())?;
        if phase == "failed" {
            self.unbound(t.candidate, "preview_failed").await?
        }
        self.commit().await
    }
    /// Only gateway answers and controlled visit metadata leave the runtime.
    pub async fn child_history(&mut self, root: &Run) -> Result<Vec<Value>, Error> {
        let rows:Vec<(Uuid,Value)>=sqlx::query_as("SELECT run_id,jsonb_build_object(
            'run',run_id,'parent',parent_run,'parentVisit',parent_visit,'version',version_id,'depth',depth,
            'state',state,'attempts',attempts,'tokens',tokens,'cost',cost)
            FROM irminsul.workflow_runs WHERE root_run=$1 AND subject=$2 ORDER BY started_at,run_id LIMIT 100")
            .bind(root.run_id).bind(&root.subject).fetch_all(&mut *self.0.tx).await?;
        let mut children = Vec::new();
        for (id, mut summary) in rows {
            summary["visits"] = json!(self.visits(id).await?);
            children.push(summary);
        }
        Ok(children)
    }

    pub async fn history(&mut self, r: &Run) -> Result<Vec<Value>, Error> {
        self.visits(r.run_id).await
    }

    async fn visits(&mut self, id: Uuid) -> Result<Vec<Value>, Error> {
        Ok(sqlx::query_scalar("SELECT jsonb_build_object('node',s.node,'region',s.region,'iteration',s.iteration,
            'visit',s.visit_id,'operation',s.operation_id,'revision',c.revision,'state',coalesce(after.state,r.state),
            'attempt',a.ordinal,'attemptId',a.attempt_id,'gateway',a.gateway,'receipt',a.receipt,'childTask',a.child_task,'childVersion',a.child_version,
            'branches',COALESCE((SELECT jsonb_agg(jsonb_build_object('name',b.name,'operation',b.operation_id,
                'attemptId',b.attempt_id,'gateway',b.gateway,'outcome',b.outcome,'receipt',b.receipt,
                'tokens',coalesce(b.tokens,b.reserved_tokens),'cost',coalesce(b.cost,b.reserved_cost))
                ORDER BY b.name COLLATE \"C\") FROM irminsul.workflow_branches b
                WHERE b.run_id=r.run_id AND b.parent_attempt=a.attempt_id),'[]'),
            'signal',CASE WHEN c.state='waiting' AND tr.rule IS NOT NULL THEN tr.source_event_id END,
            'reason',tr.reason,'rule',tr.rule,'strategy',tr.strategy,'target',dest.node,
            'attempts',coalesce(after.attempts,r.attempts),'tokens',coalesce(after.tokens,r.tokens),
            'cost',coalesce(after.cost,r.cost))
            FROM irminsul.workflow_runs r JOIN irminsul.workflow_checkpoints c USING(tenant_id,project_id,run_id)
            JOIN irminsul.workflow_steps s ON s.run_id=r.run_id AND s.visit_id=c.visit_id
            LEFT JOIN irminsul.workflow_attempts a ON a.run_id=r.run_id AND a.revision=c.revision
            LEFT JOIN irminsul.workflow_transitions tr ON tr.run_id=r.run_id AND tr.revision=c.revision+1
            LEFT JOIN irminsul.workflow_steps dest ON dest.run_id=r.run_id AND dest.visit_id=tr.next_visit
            LEFT JOIN irminsul.workflow_checkpoints after ON after.run_id=r.run_id AND after.revision=tr.revision
            WHERE r.run_id=$1 AND c.state IN ('ready','retry_wait','waiting') ORDER BY c.revision LIMIT 201")
            .bind(id).fetch_all(&mut *self.0.tx).await?)
    }
}
