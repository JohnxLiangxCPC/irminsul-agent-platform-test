-- An editor revision has no execution authority. Only the workflow service
-- can acknowledge private registration and project a signed task outcome.
ALTER TABLE irminsul.workflow_versions ADD COLUMN subject text NOT NULL DEFAULT 'alice';

CREATE TABLE irminsul.workflow_edits (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    author text DEFAULT irminsul.actor(),
    name text NOT NULL,
    revision bigint NOT NULL CHECK (revision > 0),
    request_key uuid NOT NULL,
    connection_id uuid NOT NULL,
    document jsonb NOT NULL,
    digest text NOT NULL,
    PRIMARY KEY (tenant_id,project_id,author,name,revision),
    UNIQUE (tenant_id,project_id,author,request_key),
    FOREIGN KEY (tenant_id,project_id,connection_id) REFERENCES irminsul.connections
);

CREATE TABLE irminsul.workflow_registrations (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    author text DEFAULT irminsul.actor(),
    name text NOT NULL,
    revision bigint NOT NULL,
    candidate uuid DEFAULT gen_random_uuid(),
    state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','registered','refused')),
    requested_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,project_id,author,candidate),
    UNIQUE (tenant_id,project_id,author,name,revision),
    FOREIGN KEY (tenant_id,project_id,author,name,revision) REFERENCES irminsul.workflow_edits
);

CREATE TABLE irminsul.workflow_previews (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    author text DEFAULT irminsul.actor(),
    candidate uuid NOT NULL,
    task_id uuid DEFAULT gen_random_uuid(),
    request_key uuid NOT NULL,
    input jsonb NOT NULL,
    scenario text NOT NULL,
    run_id uuid,
    phase text NOT NULL DEFAULT 'queued' CHECK (phase IN
        ('queued','working','succeeded','cancelled','timed_out','review_required','failed')),
    submitted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    due timestamptz NOT NULL DEFAULT clock_timestamp(),
    activity jsonb,
    PRIMARY KEY (tenant_id,project_id,author,task_id),
    UNIQUE (tenant_id,project_id,author,request_key),
    FOREIGN KEY (tenant_id,project_id,author,candidate) REFERENCES irminsul.workflow_registrations,
    FOREIGN KEY (tenant_id,project_id,run_id) REFERENCES irminsul.workflow_runs
);
CREATE INDEX workflow_preview_pending ON irminsul.workflow_previews(tenant_id,project_id,due)
    WHERE phase IN ('queued','working');

CREATE TABLE irminsul.workflow_preview_stops (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    author text DEFAULT irminsul.actor(),
    task_id uuid NOT NULL,
    PRIMARY KEY (tenant_id,project_id,author,task_id),
    FOREIGN KEY (tenant_id,project_id,author,task_id) REFERENCES irminsul.workflow_previews
);

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['workflow_edits','workflow_registrations','workflow_previews','workflow_preview_stops']
    LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY',relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY',relation);
        EXECUTE format('GRANT SELECT,INSERT ON irminsul.%I TO irminsul_app',relation);
        EXECUTE format('CREATE POLICY scope ON irminsul.%I AS RESTRICTIVE TO irminsul_app
            USING (irminsul.in_scope(tenant_id,project_id))',relation);
        EXECUTE format('CREATE POLICY owner_read ON irminsul.%I FOR SELECT TO irminsul_app USING
            (author=irminsul.actor() AND irminsul.has_role(''author''))',relation);
        EXECUTE format('CREATE POLICY owner_write ON irminsul.%I FOR INSERT TO irminsul_app WITH CHECK
            (author=irminsul.actor() AND irminsul.has_role(''author''))',relation);
        EXECUTE format('CREATE POLICY service ON irminsul.%I TO irminsul_app
            USING (current_user=''irminsul_workflow'' AND irminsul.has_role(''workflow''))',relation);
    END LOOP;
END
$$;
CREATE POLICY pending ON irminsul.workflow_registrations AS RESTRICTIVE FOR INSERT TO irminsul_app
    WITH CHECK (state='pending');
CREATE POLICY fresh ON irminsul.workflow_previews AS RESTRICTIVE FOR INSERT TO irminsul_app
    WITH CHECK (phase='queued' AND activity IS NULL AND run_id IS NULL);
GRANT UPDATE(state) ON irminsul.workflow_registrations TO irminsul_app;
GRANT UPDATE(phase,run_id,due,activity) ON irminsul.workflow_previews TO irminsul_app;
