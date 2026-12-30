-- Runtime actors hold a service role. A delegated subject never becomes the
-- database principal and does not need author or publisher privileges.
ALTER TABLE irminsul.project_roles DROP CONSTRAINT project_roles_role_check,
    ADD CHECK (role IN ('viewer', 'author', 'publisher', 'auditor', 'delivery', 'runtime'));
ALTER TABLE irminsul.audit_events ADD COLUMN delegated_subject text;

CREATE TABLE irminsul.runtime_tasks (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    environment text NOT NULL,
    deployment text NOT NULL,
    version_id uuid NOT NULL,
    platform_task_id text NOT NULL,
    subject_id text NOT NULL,
    operation_id text NOT NULL,
    request_digest bytea NOT NULL CHECK (octet_length(request_digest) = 32),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, project_id, id),
    UNIQUE (tenant_id, project_id, environment, platform_task_id),
    UNIQUE (tenant_id, project_id, environment, subject_id, operation_id),
    FOREIGN KEY (tenant_id, project_id, version_id)
        REFERENCES irminsul.versions (tenant_id, project_id, id)
);

CREATE TABLE irminsul.runs (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    runtime_task_id uuid NOT NULL,
    state text NOT NULL DEFAULT 'queued' CHECK (state IN ('queued','running','completed','failed','cancelled','unknown')),
    state_version bigint NOT NULL DEFAULT 1 CHECK (state_version > 0),
    lease_epoch bigint NOT NULL DEFAULT 0 CHECK (lease_epoch >= 0),
    lease_owner uuid,
    lease_until timestamptz,
    deadline timestamptz NOT NULL,
    queued_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, project_id, id),
    UNIQUE (tenant_id, project_id, runtime_task_id),
    FOREIGN KEY (tenant_id, project_id, runtime_task_id)
        REFERENCES irminsul.runtime_tasks (tenant_id, project_id, id),
    CHECK ((lease_owner IS NULL) = (lease_until IS NULL)),
    CHECK ((state = 'running') = (lease_owner IS NOT NULL)),
    CHECK (lease_until <= deadline)
);
CREATE INDEX due_runs ON irminsul.runs (tenant_id, project_id, queued_at, id)
    WHERE state IN ('queued', 'running');

CREATE TABLE irminsul.steps (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    run_id uuid NOT NULL,
    ordinal integer NOT NULL CHECK (ordinal > 0),
    operation_id uuid NOT NULL,
    state text NOT NULL CHECK (state IN ('intent','completed','failed','unknown')),
    lease_epoch bigint NOT NULL CHECK (lease_epoch > 0),
    PRIMARY KEY (tenant_id, project_id, run_id, ordinal),
    UNIQUE (tenant_id, project_id, operation_id),
    FOREIGN KEY (tenant_id, project_id, run_id)
        REFERENCES irminsul.runs (tenant_id, project_id, id)
);

-- Ordinal zero holds the initial task input, separate from operational evidence.
CREATE TABLE irminsul.checkpoints (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    run_id uuid NOT NULL,
    ordinal integer NOT NULL CHECK (ordinal >= 0),
    payload text NOT NULL CHECK (octet_length(payload) BETWEEN 1 AND 65536),
    PRIMARY KEY (tenant_id, project_id, run_id, ordinal),
    FOREIGN KEY (tenant_id, project_id, run_id)
        REFERENCES irminsul.runs (tenant_id, project_id, id)
);

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['runtime_tasks','runs','steps','checkpoints'] LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY', relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY', relation);
        EXECUTE format('CREATE POLICY project_scope ON irminsul.%I AS RESTRICTIVE TO irminsul_app
            USING (irminsul.in_scope(tenant_id, project_id))
            WITH CHECK (irminsul.in_scope(tenant_id, project_id))', relation);
        EXECUTE format('CREATE POLICY runtime_only ON irminsul.%I TO irminsul_app
            USING (irminsul.has_role(''runtime'')) WITH CHECK (irminsul.has_role(''runtime''))', relation);
    END LOOP;
END
$$;
GRANT SELECT, INSERT ON irminsul.runtime_tasks, irminsul.runs, irminsul.checkpoints TO irminsul_app;
GRANT SELECT ON irminsul.steps TO irminsul_app;
GRANT UPDATE (lease_owner, lease_epoch, lease_until, state, state_version) ON irminsul.runs TO irminsul_app;
-- Only the immutable versions pinned by admitted tasks are readable by the runtime.
CREATE POLICY runtime_versions ON irminsul.versions FOR SELECT TO irminsul_app
    USING (irminsul.has_role('runtime') AND EXISTS (
        SELECT 1 FROM irminsul.runtime_tasks t
        WHERE (t.tenant_id, t.project_id, t.version_id) = (versions.tenant_id, versions.project_id, versions.id)
    ));
