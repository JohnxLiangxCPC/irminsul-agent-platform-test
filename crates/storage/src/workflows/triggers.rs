//! Trigger intake and Agent Gateway submission are separate transactions.
//! Timers and authenticated senders can only enqueue an immutable event.
use super::*;

pub enum Trigger {
    Daily {
        time: String,
        zone: String,
        missed: String,
        input: Value,
    },
    Webhook,
}

pub(super) async fn serialize(tx: &mut ScopedTx, id: Uuid) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text,8332))")
        .bind(id)
        .execute(&mut *tx.tx)
        .await?;
    Ok(())
}

impl Editor {
    pub async fn configure(
        &mut self,
        candidate: Uuid,
        key: Uuid,
        trigger: Trigger,
    ) -> Result<Uuid, Error> {
        self.authorized(candidate).await?;
        if !sqlx::query_scalar::<_, bool>("SELECT irminsul.has_role('workflow_trigger')")
            .fetch_one(&mut *self.tx.tx)
            .await?
        {
            return Err(Error::Forbidden);
        }
        let (kind, wall, zone, policy, input) = match trigger {
            Trigger::Webhook => ("webhook", None, None, None, None),
            Trigger::Daily {
                time,
                zone,
                missed,
                input,
            } => {
                if !matches!(missed.as_str(),"skip"|"latest") ||
                    !sqlx::query_scalar::<_,bool>("SELECT $1::text ~ '^([01][0-9]|2[0-3]):[0-5][0-9]$'
                        AND ($2::text='UTC' OR ($2 LIKE '%/%' AND $2 NOT LIKE 'posix/%' AND $2 NOT LIKE 'right/%'))
                        AND EXISTS (SELECT FROM pg_timezone_names WHERE name=$2)")
                        .bind(&time).bind(&zone).fetch_one(&mut *self.tx.tx).await? {
                    return Err(Error::InvalidKey)
                }
                ("daily", Some(time), Some(zone), Some(missed), Some(input))
            }
        };
        sqlx::query("INSERT INTO irminsul.workflow_triggers(candidate,request_key,kind,wall,zone_name,missed,input,due)
            VALUES($1,$2,$3,$4::text::time,$5,$6,$7,(SELECT next_slot FROM
                irminsul.daily_slots($5,$4::text::time,clock_timestamp()))) ON CONFLICT DO NOTHING")
            .bind(candidate).bind(key).bind(kind).bind(&wall).bind(&zone).bind(&policy).bind(&input)
            .execute(&mut *self.tx.tx).await?;
        sqlx::query_scalar("SELECT trigger_id FROM irminsul.workflow_triggers
            WHERE candidate=$1 AND request_key=$2 AND kind=$3 AND wall IS NOT DISTINCT FROM $4::text::time
            AND zone_name IS NOT DISTINCT FROM $5 AND missed IS NOT DISTINCT FROM $6 AND input IS NOT DISTINCT FROM $7")
            .bind(candidate).bind(key).bind(kind).bind(wall).bind(zone).bind(policy).bind(input)
            .fetch_optional(&mut *self.tx.tx).await?.ok_or(Error::Conflict)
    }

    pub async fn triggers(&mut self, candidate: Uuid) -> Result<Vec<Value>, Error> {
        self.authorized(candidate).await?;
        Ok(sqlx::query_scalar("SELECT jsonb_strip_nulls(jsonb_build_object('id',t.trigger_id,'kind',t.kind,
            'time',to_char(t.wall,'HH24:MI'),'zone',t.zone_name,'missed',t.missed,'due',t.due,
            'enabled',s.trigger_id IS NULL,'state',coalesce(p.phase,e.state),'task',p.task_id))
            FROM irminsul.workflow_triggers t LEFT JOIN irminsul.workflow_trigger_stops s USING(tenant_id,project_id,trigger_id)
            LEFT JOIN LATERAL (SELECT task_id,state FROM irminsul.workflow_trigger_events
                WHERE trigger_id=t.trigger_id ORDER BY received_at DESC LIMIT 1) e ON true
            LEFT JOIN irminsul.workflow_previews p ON p.task_id=e.task_id AND p.author=t.author
            WHERE t.candidate=$1 ORDER BY t.created_at DESC")
            .bind(candidate).fetch_all(&mut *self.tx.tx).await?)
    }

    pub async fn disable_trigger(&mut self, candidate: Uuid, id: Uuid) -> Result<(), Error> {
        self.authorized(candidate).await?;
        serialize(&mut self.tx, id).await?;
        let n = sqlx::query(
            "INSERT INTO irminsul.workflow_trigger_stops(trigger_id)
            SELECT trigger_id FROM irminsul.workflow_triggers WHERE trigger_id=$1 AND candidate=$2
            ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(candidate)
        .execute(&mut *self.tx.tx)
        .await?
        .rows_affected();
        if n == 0 {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

pub struct Intake(ScopedTx);

impl Intake {
    pub async fn ready(pool: &PgPool, role: &'static str) -> bool {
        if !matches!(role, "scheduler" | "webhook") || !crate::deployment::ready(pool).await {
            return false;
        }
        let Ok(db) = Self::begin(pool, role).await else {
            return false;
        };
        db.0.commit().await.is_ok()
    }

    async fn begin(pool: &PgPool, role: &'static str) -> Result<Self, Error> {
        let identity = Identity {
            scope: contracts::pr::fixture_catalog().scope,
            actor: format!("workflow-{role}"),
        };
        let mut tx = ScopedTx::begin(pool, &identity).await?;
        if !sqlx::query_scalar::<_, bool>(
            "SELECT current_user='irminsul_'||$1 AND irminsul.has_role($1)",
        )
        .bind(role)
        .fetch_one(&mut *tx.tx)
        .await?
        {
            return Err(Error::Forbidden);
        }
        Ok(Self(tx))
    }

    async fn note(
        &mut self,
        id: Uuid,
        task: Option<Uuid>,
        reason: &'static str,
        outcome: &'static str,
    ) -> Result<(), Error> {
        let event: Uuid = sqlx::query_scalar("SELECT gen_random_uuid()")
            .fetch_one(&mut *self.0.tx)
            .await?;
        one(sqlx::query("INSERT INTO irminsul.audit_events(tenant_id,project_id,event_id,actor_id,service,
            event_type,environment,task_id,operation_id,reason_code,outcome,workflow)
            VALUES(current_setting('irminsul.tenant'),current_setting('irminsul.project'),$1,irminsul.actor(),
                irminsul.actor(),'workflow_trigger','sandbox',$2,$3,$4,$5,
                jsonb_build_object('triggerId',$3::text,'version',
                    (SELECT candidate FROM irminsul.workflow_triggers WHERE trigger_id=$3::text::uuid)))")
            .bind(event).bind(task.map(|x|x.to_string())).bind(id.to_string()).bind(reason).bind(outcome)
            .execute(&mut *self.0.tx).await?.rows_affected())?;
        self.0.enqueue(event).await
    }

    async fn enqueue(
        &mut self,
        id: Uuid,
        event: &str,
        payload: Option<&[u8]>,
    ) -> Result<Option<Uuid>, Error> {
        let task: Uuid = sqlx::query_scalar("SELECT gen_random_uuid()")
            .fetch_one(&mut *self.0.tx)
            .await?;
        let n=sqlx::query("INSERT INTO irminsul.workflow_trigger_events(trigger_id,event_key,task_id,payload)
            SELECT trigger_id,$2,$3,$4 FROM irminsul.workflow_triggers t WHERE trigger_id=$1
            AND NOT EXISTS(SELECT FROM irminsul.workflow_trigger_stops s WHERE s.trigger_id=t.trigger_id)
            ON CONFLICT DO NOTHING")
            .bind(id).bind(event).bind(task).bind(payload).execute(&mut *self.0.tx).await?.rows_affected();
        Ok((n == 1).then_some(task))
    }

    /// A missed minute either expires or coalesces to the latest valid
    /// occurrence. No backlog proportional to the duration of an outage.
    pub async fn tick(pool: &PgPool) -> Result<bool, Error> {
        let mut db = Self::begin(pool, "scheduler").await?;
        let id:Option<Uuid>=sqlx::query_scalar("SELECT trigger_id FROM irminsul.workflow_triggers t
            WHERE kind='daily' AND due<=statement_timestamp()
            AND NOT EXISTS(SELECT FROM irminsul.workflow_trigger_stops s WHERE s.trigger_id=t.trigger_id)
            ORDER BY due,trigger_id LIMIT 1 FOR UPDATE SKIP LOCKED")
            .fetch_optional(&mut *db.0.tx).await?;
        let Some(id) = id else {
            db.0.commit().await?;
            return Ok(false);
        };
        serialize(&mut db.0, id).await?;
        let (slot, deliver): (String, bool) = sqlx::query_as(
            "WITH slot AS (
            SELECT trigger_id,previous_slot,next_slot FROM irminsul.workflow_triggers t
            CROSS JOIN LATERAL irminsul.daily_slots(t.zone_name,t.wall,statement_timestamp())
            WHERE t.trigger_id=$1)
            UPDATE irminsul.workflow_triggers t SET due=slot.next_slot FROM slot
            WHERE slot.trigger_id=t.trigger_id
            RETURNING extract(epoch FROM slot.previous_slot)::bigint::text,
              (t.missed='latest' OR statement_timestamp()<slot.previous_slot+interval '1 minute')",
        )
        .bind(id)
        .fetch_one(&mut *db.0.tx)
        .await?;
        if deliver {
            let task = db.enqueue(id, &slot, None).await?;
            db.note(
                id,
                task,
                "daily",
                if task.is_some() { "queued" } else { "ignored" },
            )
            .await?;
        } else {
            db.note(id, None, "missed", "skipped").await?;
        }
        db.0.commit().await?;
        Ok(true)
    }

    pub async fn webhook(
        pool: &PgPool,
        id: Uuid,
        delivery: Option<(Uuid, i64, &[u8])>,
    ) -> Result<Uuid, Error> {
        let mut db = Self::begin(pool, "webhook").await?;
        let result = if let Some((event, stamp, body)) = delivery {
            serialize(&mut db.0, id).await?;
            let now: i64 =
                sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                    .fetch_one(&mut *db.0.tx)
                    .await?;
            if now.abs_diff(stamp) > 300 {
                Err(Error::Forbidden)
            } else {
                db.enqueue(id, &event.to_string(), Some(body))
                    .await?
                    .ok_or(Error::Conflict)
            }
        } else {
            Err(Error::Forbidden)
        };
        let reason = match result {
            Ok(_) => "webhook",
            Err(Error::Conflict) => "duplicate_or_inactive",
            _ => "authentication",
        };
        db.note(
            id,
            result.as_ref().ok().copied(),
            reason,
            if result.is_ok() { "queued" } else { "denied" },
        )
        .await?;
        db.0.commit().await?;
        result
    }
}
