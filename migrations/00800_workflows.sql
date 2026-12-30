ALTER TABLE irminsul.project_roles DROP CONSTRAINT project_roles_role_check,
    ADD CHECK (role IN ('viewer','author','publisher','auditor','delivery','runtime','skill_reviewer','skill_maintainer','workflow'));
ALTER TABLE irminsul.audit_events ADD COLUMN workflow jsonb;

-- Private registrations pin both the immutable definition and its resolved deployment.
CREATE TABLE irminsul.workflow_versions (
    tenant_id text NOT NULL DEFAULT current_setting('irminsul.tenant'),
    project_id text NOT NULL DEFAULT current_setting('irminsul.project'),
    version_id uuid NOT NULL,
    graph bytea NOT NULL,
    digest text NOT NULL,
    binding jsonb NOT NULL,
    connection_id uuid NOT NULL,
    PRIMARY KEY (tenant_id,project_id,version_id),
    FOREIGN KEY (tenant_id,project_id,connection_id)
        REFERENCES irminsul.connections (tenant_id,project_id,id)
);

CREATE TABLE irminsul.workflow_runs (
    tenant_id text NOT NULL DEFAULT current_setting('irminsul.tenant'),
    project_id text NOT NULL DEFAULT current_setting('irminsul.project'),
    run_id uuid NOT NULL DEFAULT gen_random_uuid(),
    version_id uuid NOT NULL,
    subject text NOT NULL,
    task_id text NOT NULL,
    message_id text NOT NULL,
    input jsonb NOT NULL,
    deadline timestamptz NOT NULL,
    started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    due timestamptz NOT NULL DEFAULT clock_timestamp(),
    revision integer NOT NULL DEFAULT 0 CHECK (revision >= 0),
    state text NOT NULL DEFAULT 'ready' CHECK (state IN
        ('ready','running','retry_wait','succeeded','cancelled','failed','timed_out','review_required')),
    visit_id uuid NOT NULL DEFAULT gen_random_uuid(),
    fence uuid,
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 100),
    tokens integer NOT NULL DEFAULT 0 CHECK (tokens BETWEEN 0 AND 100000),
    cost bigint NOT NULL DEFAULT 0 CHECK (cost >= 0),
    PRIMARY KEY (tenant_id,project_id,run_id),
    UNIQUE (tenant_id,project_id,task_id),
    UNIQUE (tenant_id,project_id,subject,message_id),
    CHECK ((state='running') = (fence IS NOT NULL)),
    FOREIGN KEY (tenant_id,project_id,version_id)
        REFERENCES irminsul.workflow_versions
);
CREATE INDEX workflow_queue ON irminsul.workflow_runs(tenant_id,project_id,least(due,deadline))
    WHERE state IN ('ready','running','retry_wait');

CREATE TABLE irminsul.workflow_steps (
    tenant_id text NOT NULL DEFAULT current_setting('irminsul.tenant'),
    project_id text NOT NULL DEFAULT current_setting('irminsul.project'),
    run_id uuid NOT NULL,
    visit_id uuid NOT NULL DEFAULT gen_random_uuid(),
    operation_id uuid NOT NULL DEFAULT gen_random_uuid(),
    node text NOT NULL,
    region text,
    iteration integer NOT NULL CHECK (iteration BETWEEN 1 AND 5),
    output jsonb,
    PRIMARY KEY (tenant_id,project_id,run_id,visit_id),
    UNIQUE (tenant_id,project_id,operation_id),
    FOREIGN KEY (tenant_id,project_id,run_id) REFERENCES irminsul.workflow_runs
);
ALTER TABLE irminsul.workflow_runs ADD FOREIGN KEY (tenant_id,project_id,run_id,visit_id)
    REFERENCES irminsul.workflow_steps DEFERRABLE INITIALLY DEFERRED;

CREATE TABLE irminsul.workflow_attempts (
    tenant_id text NOT NULL DEFAULT current_setting('irminsul.tenant'),
    project_id text NOT NULL DEFAULT current_setting('irminsul.project'),
    run_id uuid NOT NULL,
    visit_id uuid NOT NULL,
    attempt_id uuid NOT NULL,
    revision integer NOT NULL,
    ordinal integer NOT NULL CHECK (ordinal BETWEEN 1 AND 5),
    worker uuid NOT NULL,
    gateway text CHECK (gateway IN ('llm','mcp')),
    reserved_tokens integer NOT NULL,
    reserved_cost bigint NOT NULL,
    started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    outcome text,
    tokens integer,
    cost bigint,
    receipt uuid,
    PRIMARY KEY (tenant_id,project_id,run_id,attempt_id),
    UNIQUE (tenant_id,project_id,run_id,revision),
    UNIQUE (tenant_id,project_id,run_id,visit_id,ordinal),
    FOREIGN KEY (tenant_id,project_id,run_id,visit_id) REFERENCES irminsul.workflow_steps
);

CREATE TABLE irminsul.workflow_checkpoints (
    tenant_id text NOT NULL DEFAULT current_setting('irminsul.tenant'),
    project_id text NOT NULL DEFAULT current_setting('irminsul.project'),
    run_id uuid NOT NULL,
    revision integer NOT NULL,
    visit_id uuid NOT NULL,
    state text NOT NULL,
    cursor jsonb NOT NULL,
    attempts integer NOT NULL,
    tokens integer NOT NULL,
    cost bigint NOT NULL,
    PRIMARY KEY (tenant_id,project_id,run_id,revision),
    FOREIGN KEY (tenant_id,project_id,run_id,visit_id) REFERENCES irminsul.workflow_steps
);

CREATE TABLE irminsul.workflow_transitions (
    tenant_id text NOT NULL DEFAULT current_setting('irminsul.tenant'),
    project_id text NOT NULL DEFAULT current_setting('irminsul.project'),
    run_id uuid NOT NULL,
    source_event_id uuid NOT NULL,
    revision integer NOT NULL,
    visit_id uuid NOT NULL,
    next_visit uuid,
    reason text NOT NULL,
    rule text,
    strategy text,
    PRIMARY KEY (tenant_id,project_id,run_id,source_event_id),
    UNIQUE (tenant_id,project_id,run_id,revision),
    FOREIGN KEY (tenant_id,project_id,run_id,revision) REFERENCES irminsul.workflow_checkpoints,
    FOREIGN KEY (tenant_id,project_id,run_id,visit_id) REFERENCES irminsul.workflow_steps,
    FOREIGN KEY (tenant_id,project_id,run_id,next_visit) REFERENCES irminsul.workflow_steps
);

-- No workflow login is required to migrate a V1 installation. The opt-in
-- service needs a separate login AND local project membership.
DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['workflow_versions','workflow_runs','workflow_steps',
        'workflow_attempts','workflow_transitions','workflow_checkpoints']
    LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY',relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY',relation);
        EXECUTE format('GRANT SELECT,INSERT ON irminsul.%I TO irminsul_app',relation);
        EXECUTE format('CREATE POLICY project_scope ON irminsul.%I AS RESTRICTIVE TO irminsul_app
            USING (irminsul.in_scope(tenant_id,project_id))',relation);
        EXECUTE format('CREATE POLICY workflow_service ON irminsul.%I TO irminsul_app
            USING (current_user=''irminsul_workflow'' AND irminsul.has_role(''workflow''))',relation);
    END LOOP;
END
$$;
GRANT UPDATE (state,visit_id,revision,due,fence,attempts,tokens,cost)
    ON irminsul.workflow_runs TO irminsul_app;
GRANT UPDATE (output) ON irminsul.workflow_steps TO irminsul_app;
GRANT UPDATE (outcome,tokens,cost,receipt) ON irminsul.workflow_attempts TO irminsul_app;
