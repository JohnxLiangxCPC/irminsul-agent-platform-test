//! Only the workflow login can turn a trigger event into a queued private
//! task. Only signed Agent Gateway admission may create the run.
use super::*;

#[derive(sqlx::FromRow)]
pub struct TriggerEvent {
    pub trigger_id: Uuid,
    pub candidate: Uuid,
    pub task_id: Uuid,
    pub author: String,
    pub body: Vec<u8>,
    pub kind: String,
    pub event_key: String,
}

impl Store {
    pub async fn next_event(&mut self) -> Result<Option<TriggerEvent>, Error> {
        Ok(sqlx::query_as("SELECT trigger_id,candidate,task_id,author,kind,event_key,
            coalesce(e.payload,convert_to(t.input::text,'UTF8')) AS body
            FROM irminsul.workflow_trigger_events e JOIN irminsul.workflow_triggers t
            USING(tenant_id,project_id,trigger_id)
            WHERE e.state='pending' ORDER BY received_at,task_id LIMIT 1 FOR UPDATE OF e SKIP LOCKED")
            .fetch_optional(&mut *self.0.tx).await?)
    }

    async fn active_trigger(&mut self, id: Uuid, author: &str) -> Result<bool, Error> {
        triggers::serialize(&mut self.0, id).await?;
        let active: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS(
            SELECT FROM irminsul.workflow_trigger_stops WHERE trigger_id=$1)",
        )
        .bind(id)
        .fetch_one(&mut *self.0.tx)
        .await?;
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(author)
            .execute(&mut *self.0.tx)
            .await?;
        let allowed: bool = sqlx::query_scalar("SELECT irminsul.has_role('workflow_trigger')")
            .fetch_one(&mut *self.0.tx)
            .await?;
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(&self.0.identity.actor)
            .execute(&mut *self.0.tx)
            .await?;
        Ok(active && allowed)
    }

    pub async fn stage_event(mut self, e: TriggerEvent, input: Option<Value>) -> Result<(), Error> {
        let state = if let Some(input) = input
            && self.active_trigger(e.trigger_id, &e.author).await?
        {
            one(sqlx::query("INSERT INTO irminsul.workflow_previews(author,candidate,task_id,request_key,input,scenario)
                VALUES($1,$2,$3,gen_random_uuid(),$4,'default')")
                .bind(&e.author).bind(e.candidate).bind(e.task_id).bind(input)
                .execute(&mut *self.0.tx).await?.rows_affected())?;
            "submitted"
        } else {
            "denied"
        };
        one(sqlx::query("UPDATE irminsul.workflow_trigger_events SET state=$2 WHERE task_id=$1 AND state='pending'")
            .bind(e.task_id).bind(state).execute(&mut *self.0.tx).await?.rows_affected())?;
        self.event(
            None,
            None,
            "workflow_trigger_delivery",
            "trigger_checked",
            state,
            json!({"trigger":e.kind,"triggerId":e.trigger_id,"sourceEvent":e.event_key,
                "version":e.candidate,"task":e.task_id}),
        )
        .await?;
        self.commit().await
    }

    pub(super) async fn verify_trigger(&mut self, a: &Admission<'_>) -> Result<(), Error> {
        let Some((id,matched))=sqlx::query_as::<_,(Uuid,Option<bool>)>(
            "SELECT trigger_id,e.state='submitted' AND t.candidate=$2 AND t.author=$3 AND p.input=$4
            AND p.phase='queued' AND p.author=t.author AND p.candidate=t.candidate
            FROM irminsul.workflow_trigger_events e JOIN irminsul.workflow_triggers t USING(tenant_id,project_id,trigger_id)
            LEFT JOIN irminsul.workflow_previews p ON p.task_id=e.task_id AND p.author=t.author
            WHERE e.task_id::text=$1")
            .bind(a.task).bind(a.version).bind(a.subject).bind(&a.input)
            .fetch_optional(&mut *self.0.tx).await? else{return Ok(())};
        if matched != Some(true)
            || a.message != a.task
            || !self.active_trigger(id, a.subject).await?
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
}
