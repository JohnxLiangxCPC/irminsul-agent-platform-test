-- A runtime event may precede acknowledgement of the preview task. Project
-- only bounded step evidence. Visibility requires a matching active receipt.
CREATE TABLE irminsul.preview_activity (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    event_id uuid NOT NULL,
    source_sequence bigint NOT NULL,
    subject_id text NOT NULL,
    task_id text NOT NULL,
    version_id uuid NOT NULL,
    run_id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('task_admitted','model_intent','read_intent','step_resolved',
        'run_completed','run_failed','run_cancelled','run_unknown','cancel_requested')),
    step integer,
    operation_id uuid,
    reason_code text NOT NULL,
    outcome text NOT NULL,
    PRIMARY KEY (tenant_id,project_id,event_id),
    FOREIGN KEY (tenant_id,project_id,event_id) REFERENCES irminsul.audit_events (tenant_id,project_id,event_id),
    FOREIGN KEY (tenant_id,project_id,run_id) REFERENCES irminsul.runs (tenant_id,project_id,id),
    FOREIGN KEY (tenant_id,project_id,version_id) REFERENCES irminsul.versions (tenant_id,project_id,id)
);
CREATE INDEX activity_by_task ON irminsul.preview_activity (tenant_id,project_id,task_id,source_sequence);
CREATE UNIQUE INDEX admission_by_run ON irminsul.preview_activity (tenant_id,project_id,run_id)
    WHERE kind='task_admitted';

-- Preserve evidence for a preview that was already open at upgrade.
INSERT INTO irminsul.preview_activity
SELECT e.tenant_id,e.project_id,e.event_id,e.source_sequence,e.delegated_subject,e.task_id,
       e.version_id,r.id,e.event_type,e.step,
       CASE WHEN e.step IS NOT NULL THEN e.operation_id::uuid END,e.reason_code,e.outcome
FROM irminsul.audit_events e JOIN irminsul.runs r
  ON (e.tenant_id,e.project_id,e.run_id)=(r.tenant_id,r.project_id,r.id::text)
JOIN irminsul.runtime_tasks t ON (t.tenant_id,t.project_id,t.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
WHERE e.service='agent-runtime' AND e.environment='sandbox' AND e.release_id='review-private'
  AND (e.task_id,e.delegated_subject,e.version_id)=(t.platform_task_id,t.subject_id,t.version_id)
  AND e.event_type IN ('task_admitted','model_intent','read_intent','step_resolved',
      'run_completed','run_failed','run_cancelled','run_unknown','cancel_requested');

ALTER TABLE irminsul.preview_activity ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.preview_activity FORCE ROW LEVEL SECURITY;
GRANT SELECT, INSERT ON irminsul.preview_activity TO irminsul_app;
CREATE POLICY activity_scope ON irminsul.preview_activity AS RESTRICTIVE TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id))
    WITH CHECK (irminsul.in_scope(tenant_id,project_id));
CREATE POLICY project_activity ON irminsul.preview_activity FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('runtime') AND pg_trigger_depth()>0);
CREATE POLICY read_activity ON irminsul.preview_activity FOR SELECT TO irminsul_app
    USING (subject_id=irminsul.actor() AND irminsul.has_role('author') AND EXISTS (
        SELECT FROM irminsul.preview_tasks t JOIN irminsul.previews p
          ON (t.tenant_id,t.project_id,t.preview_id,t.actor_id)=(p.tenant_id,p.project_id,p.id,p.subject_id)
        JOIN irminsul.connections c ON (c.tenant_id,c.project_id,c.id)=(p.tenant_id,p.project_id,p.connection_id)
        WHERE (t.tenant_id,t.project_id,t.platform_task_id,t.actor_id,p.version_id)=
              (preview_activity.tenant_id,preview_activity.project_id,preview_activity.task_id,
               preview_activity.subject_id,preview_activity.version_id)
          AND c.slug='sandbox' AND p.state='preview' AND p.expires_at>extract(epoch FROM clock_timestamp())));

CREATE FUNCTION irminsul.project_preview_activity() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO irminsul.preview_activity VALUES (
        NEW.tenant_id,NEW.project_id,NEW.event_id,NEW.source_sequence,NEW.delegated_subject,NEW.task_id,
        NEW.version_id,NEW.run_id::uuid,NEW.event_type,NEW.step,
        CASE WHEN NEW.step IS NOT NULL THEN NEW.operation_id::uuid END,NEW.reason_code,NEW.outcome
    );
    RETURN NEW;
END
$$;
CREATE TRIGGER project_preview_activity AFTER INSERT ON irminsul.audit_events
    FOR EACH ROW WHEN (NEW.service='agent-runtime' AND NEW.environment='sandbox'
        AND NEW.release_id='review-private' AND NEW.event_type IN (
          'task_admitted','model_intent','read_intent','step_resolved',
          'run_completed','run_failed','run_cancelled','run_unknown','cancel_requested'))
    EXECUTE FUNCTION irminsul.project_preview_activity();
