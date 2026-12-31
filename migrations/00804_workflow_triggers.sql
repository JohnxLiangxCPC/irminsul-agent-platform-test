-- Trigger services are optional. Migrating a V1 site creates no new logins.
ALTER TABLE irminsul.project_roles DROP CONSTRAINT project_roles_role_check,
    ADD CHECK (role IN ('viewer','author','publisher','auditor','delivery','runtime',
        'skill_reviewer','skill_maintainer','workflow','workflow_approver',
        'workflow_trigger','scheduler','webhook'));

-- Enumerate local calendar days around the database instant, never 24-hour
-- offsets. Round-trip to skip gaps. PostgreSQL resolves an overlap once
-- using the post-transition offset. The window also spans skipped dates.
CREATE FUNCTION irminsul.daily_slots(zone_name text, wall time, anchor_time timestamptz)
RETURNS TABLE(previous_slot timestamptz, next_slot timestamptz)
LANGUAGE sql STABLE STRICT AS $$
    WITH days AS (
        SELECT (anchor_time AT TIME ZONE zone_name)::date + delta + wall AS local_time
        FROM generate_series(-4,4) days(delta)
    ), slots AS (
        SELECT local_time,local_time AT TIME ZONE zone_name AS instant FROM days
    )
    SELECT max(instant) FILTER (WHERE instant<=anchor_time),
           min(instant) FILTER (WHERE instant>anchor_time)
    FROM slots WHERE instant AT TIME ZONE zone_name=local_time
$$;

CREATE TABLE irminsul.workflow_triggers (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    trigger_id uuid DEFAULT gen_random_uuid(),
    author text NOT NULL DEFAULT irminsul.actor(),
    candidate uuid NOT NULL,
    request_key uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('daily','webhook')),
    wall time,
    zone_name text,
    missed text CHECK (missed IN ('skip','latest')),
    input jsonb,
    due timestamptz,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,project_id,trigger_id),
    UNIQUE (tenant_id,project_id,author,request_key),
    FOREIGN KEY (tenant_id,project_id,author,candidate) REFERENCES irminsul.workflow_registrations,
    CHECK (CASE WHEN kind='daily' THEN num_nonnulls(wall,zone_name,missed,input,due)=5
                ELSE num_nonnulls(wall,zone_name,missed,input,due)=0 END)
);
CREATE INDEX workflow_daily ON irminsul.workflow_triggers(tenant_id,project_id,due) WHERE kind='daily';

CREATE TABLE irminsul.workflow_trigger_stops (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    trigger_id uuid,
    PRIMARY KEY (tenant_id,project_id,trigger_id),
    FOREIGN KEY (tenant_id,project_id,trigger_id) REFERENCES irminsul.workflow_triggers
);

-- The source event is an authenticated delivery UUID or the UTC slot.
-- task_id is allocated once, before any Agent Gateway submission.
CREATE TABLE irminsul.workflow_trigger_events (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    trigger_id uuid NOT NULL,
    event_key text NOT NULL CHECK (octet_length(event_key) BETWEEN 1 AND 64),
    task_id uuid NOT NULL,
    payload bytea CHECK (octet_length(payload) BETWEEN 2 AND 131072),
    received_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','submitted','denied')),
    PRIMARY KEY (tenant_id,project_id,trigger_id,event_key),
    UNIQUE (tenant_id,project_id,task_id),
    FOREIGN KEY (tenant_id,project_id,trigger_id) REFERENCES irminsul.workflow_triggers
);
CREATE INDEX workflow_source_task ON irminsul.workflow_trigger_events(tenant_id,project_id,(task_id::text));
CREATE INDEX workflow_latest_event ON irminsul.workflow_trigger_events(tenant_id,project_id,trigger_id,received_at DESC);
CREATE INDEX workflow_pending_events ON irminsul.workflow_trigger_events(tenant_id,project_id,received_at)
    WHERE state='pending';

DO $$
DECLARE rel text;
BEGIN
    FOREACH rel IN ARRAY ARRAY['workflow_triggers','workflow_trigger_stops','workflow_trigger_events']
    LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY',rel);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY',rel);
        EXECUTE format('GRANT SELECT,INSERT ON irminsul.%I TO irminsul_app',rel);
        EXECUTE format('CREATE POLICY scope ON irminsul.%I AS RESTRICTIVE TO irminsul_app
            USING (irminsul.in_scope(tenant_id,project_id))',rel);
        EXECUTE format('CREATE POLICY workflow_read ON irminsul.%I FOR SELECT TO irminsul_app
            USING (current_user=''irminsul_workflow'' AND irminsul.has_role(''workflow''))',rel);
    END LOOP;
END
$$;
CREATE POLICY own ON irminsul.workflow_triggers FOR SELECT TO irminsul_app
    USING (author=irminsul.actor() AND irminsul.has_role('author'));
CREATE POLICY configure ON irminsul.workflow_triggers FOR INSERT TO irminsul_app
    WITH CHECK (author=irminsul.actor() AND irminsul.has_role('author') AND irminsul.has_role('workflow_trigger')
        AND EXISTS (SELECT FROM irminsul.workflow_registrations c
            WHERE c.candidate=workflow_triggers.candidate AND c.author=irminsul.actor() AND c.state='registered'));
CREATE POLICY sources ON irminsul.workflow_triggers FOR SELECT TO irminsul_app USING
    ((kind='daily' AND current_user='irminsul_scheduler' AND irminsul.has_role('scheduler'))
    OR (kind='webhook' AND current_user='irminsul_webhook' AND irminsul.has_role('webhook')));
GRANT UPDATE(due) ON irminsul.workflow_triggers TO irminsul_app;
CREATE POLICY schedule ON irminsul.workflow_triggers FOR UPDATE TO irminsul_app USING
    (kind='daily' AND current_user='irminsul_scheduler' AND irminsul.has_role('scheduler'));

CREATE POLICY visible ON irminsul.workflow_trigger_stops FOR SELECT TO irminsul_app
    USING (EXISTS (SELECT FROM irminsul.workflow_triggers t WHERE t.trigger_id=workflow_trigger_stops.trigger_id));
CREATE POLICY stop ON irminsul.workflow_trigger_stops FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('author') AND EXISTS (SELECT FROM irminsul.workflow_triggers t
        WHERE t.trigger_id=workflow_trigger_stops.trigger_id AND t.author=irminsul.actor()));

CREATE POLICY owner_results ON irminsul.workflow_trigger_events FOR SELECT TO irminsul_app
    USING (irminsul.has_role('author') AND EXISTS (SELECT FROM irminsul.workflow_triggers t
        WHERE t.trigger_id=workflow_trigger_events.trigger_id AND t.author=irminsul.actor()));
CREATE POLICY accept ON irminsul.workflow_trigger_events FOR INSERT TO irminsul_app
    WITH CHECK (state='pending' AND EXISTS (SELECT FROM irminsul.workflow_triggers t
        WHERE t.trigger_id=workflow_trigger_events.trigger_id
        AND ((t.kind='daily' AND payload IS NULL AND current_user='irminsul_scheduler' AND irminsul.has_role('scheduler'))
        OR (t.kind='webhook' AND payload IS NOT NULL AND current_user='irminsul_webhook' AND irminsul.has_role('webhook')))));
GRANT UPDATE(state) ON irminsul.workflow_trigger_events TO irminsul_app;
CREATE POLICY process ON irminsul.workflow_trigger_events FOR UPDATE TO irminsul_app
    USING (current_user='irminsul_workflow' AND irminsul.has_role('workflow') AND state='pending')
    WITH CHECK (state IN ('submitted','denied'));
