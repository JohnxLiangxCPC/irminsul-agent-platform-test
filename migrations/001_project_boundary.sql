-- The deployment provisions irminsul_app separately from the migration owner.
CREATE SCHEMA irminsul;
REVOKE ALL ON SCHEMA irminsul FROM PUBLIC;
GRANT USAGE ON SCHEMA irminsul TO irminsul_app;

CREATE TABLE irminsul.project_roles (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    actor_id text NOT NULL,
    role text NOT NULL CHECK (role IN ('viewer', 'author', 'publisher', 'auditor', 'delivery')),
    PRIMARY KEY (tenant_id, project_id, actor_id, role)
);

CREATE TABLE irminsul.connections (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    slug text NOT NULL CHECK (slug <> ''),
    secret_ref text NOT NULL CHECK (secret_ref ~ '^secret://[a-zA-Z0-9_/-]+$'),
    PRIMARY KEY (tenant_id, project_id, id),
    UNIQUE (tenant_id, project_id, slug)
);

CREATE TABLE irminsul.connection_grants (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    actor_id text NOT NULL,
    connection_id uuid NOT NULL,
    PRIMARY KEY (tenant_id, project_id, actor_id, connection_id),
    FOREIGN KEY (tenant_id, project_id, connection_id)
        REFERENCES irminsul.connections (tenant_id, project_id, id)
);

CREATE TABLE irminsul.agents (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    slug text NOT NULL CHECK (slug <> ''),
    PRIMARY KEY (tenant_id, project_id, id),
    UNIQUE (tenant_id, project_id, slug)
);

CREATE TABLE irminsul.drafts (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    agent_id uuid NOT NULL,
    revision bigint NOT NULL DEFAULT 1 CHECK (revision > 0),
    definition jsonb NOT NULL CHECK (jsonb_typeof(definition) = 'object'),
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, project_id, agent_id),
    FOREIGN KEY (tenant_id, project_id, agent_id)
        REFERENCES irminsul.agents (tenant_id, project_id, id)
);

CREATE TABLE irminsul.versions (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    agent_id uuid NOT NULL,
    version bigint NOT NULL CHECK (version > 0),
    -- Preserve the exact serialized bytes used for the frozen digest.
    content json NOT NULL CHECK (json_typeof(content) = 'object'),
    digest text NOT NULL CHECK (digest ~ '^sha256:[0-9a-f]{64}$'),
    frozen_by text NOT NULL,
    frozen_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, project_id, id),
    UNIQUE (tenant_id, project_id, agent_id, version),
    FOREIGN KEY (tenant_id, project_id, agent_id)
        REFERENCES irminsul.agents (tenant_id, project_id, id)
);

CREATE TABLE irminsul.audit_events (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    event_id uuid NOT NULL DEFAULT gen_random_uuid(),
    source_sequence bigint GENERATED ALWAYS AS IDENTITY,
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    actor_id text NOT NULL,
    service text NOT NULL,
    event_type text NOT NULL,
    version_id uuid,
    environment text,
    release_id text,
    task_id text,
    run_id text,
    operation_id text,
    step integer,
    attempt integer,
    reason_code text NOT NULL,
    outcome text NOT NULL,
    PRIMARY KEY (tenant_id, project_id, event_id),
    FOREIGN KEY (tenant_id, project_id, version_id)
        REFERENCES irminsul.versions (tenant_id, project_id, id)
);

CREATE TABLE irminsul.outbox (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    event_id uuid NOT NULL,
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    delivered_at timestamptz,
    PRIMARY KEY (tenant_id, project_id, event_id),
    FOREIGN KEY (tenant_id, project_id, event_id)
        REFERENCES irminsul.audit_events (tenant_id, project_id, event_id)
);

CREATE TABLE irminsul.idempotency_records (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    actor_id text NOT NULL,
    action text NOT NULL,
    request_key text NOT NULL CHECK (request_key <> ''),
    request_digest text NOT NULL,
    response_ref text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, project_id, actor_id, action, request_key)
);

-- Missing settings and the empty values left by SET LOCAL both fail closed.
CREATE FUNCTION irminsul.actor() RETURNS text LANGUAGE sql STABLE AS $$
    SELECT nullif(current_setting('irminsul.actor', true), '')
$$;

CREATE FUNCTION irminsul.in_scope(t text, p text) RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT t = nullif(current_setting('irminsul.tenant', true), '')
       AND p = nullif(current_setting('irminsul.project', true), '')
       AND irminsul.actor() IS NOT NULL
$$;

-- Invoker privileges and the project_roles policy restrict this lookup to the caller.
CREATE FUNCTION irminsul.has_role(wanted text DEFAULT NULL)
RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT EXISTS (SELECT FROM irminsul.project_roles
                   WHERE irminsul.in_scope(tenant_id, project_id)
                     AND actor_id = irminsul.actor() AND (wanted IS NULL OR role = wanted))
$$;

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY[
        'project_roles', 'connections', 'connection_grants', 'agents', 'drafts',
        'versions', 'audit_events', 'outbox', 'idempotency_records'
    ] LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY', relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY', relation);
        EXECUTE format('CREATE POLICY project_scope ON irminsul.%I AS RESTRICTIVE
                        TO irminsul_app USING (irminsul.in_scope(tenant_id, project_id))
                        WITH CHECK (irminsul.in_scope(tenant_id, project_id))', relation);
    END LOOP;
END
$$;

-- Provisioning owns membership and connections. Application callers cannot self-grant.
GRANT SELECT ON irminsul.project_roles, irminsul.connections, irminsul.connection_grants
    TO irminsul_app;
CREATE POLICY own_roles ON irminsul.project_roles FOR SELECT TO irminsul_app
    USING (actor_id = irminsul.actor());
CREATE POLICY own_grants ON irminsul.connection_grants FOR SELECT TO irminsul_app
    USING (actor_id = irminsul.actor() AND irminsul.has_role());
CREATE POLICY granted_connections ON irminsul.connections FOR SELECT TO irminsul_app
    USING (EXISTS (SELECT FROM irminsul.connection_grants g
                   WHERE (g.tenant_id, g.project_id, g.connection_id) =
                         (connections.tenant_id, connections.project_id, connections.id)));

GRANT SELECT, INSERT ON irminsul.agents, irminsul.drafts, irminsul.versions,
    irminsul.audit_events, irminsul.idempotency_records TO irminsul_app;
GRANT UPDATE (definition, revision, updated_by, updated_at) ON irminsul.drafts TO irminsul_app;
CREATE POLICY read_agents ON irminsul.agents FOR SELECT TO irminsul_app
    USING (irminsul.has_role());
CREATE POLICY create_agents ON irminsul.agents FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('author'));
CREATE POLICY edit_drafts ON irminsul.drafts TO irminsul_app
    USING (irminsul.has_role('author'))
    WITH CHECK (irminsul.has_role('author') AND updated_by = irminsul.actor());
CREATE POLICY read_versions ON irminsul.versions FOR SELECT TO irminsul_app
    USING (irminsul.has_role('author') OR irminsul.has_role('publisher'));
CREATE POLICY freeze_versions ON irminsul.versions FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('author') AND frozen_by = irminsul.actor());
CREATE POLICY own_requests ON irminsul.idempotency_records TO irminsul_app
    USING (actor_id = irminsul.actor() AND irminsul.has_role());

-- No UPDATE, DELETE or TRUNCATE privilege on versions or evidence.
CREATE POLICY append_evidence ON irminsul.audit_events FOR INSERT TO irminsul_app
    WITH CHECK (actor_id = irminsul.actor() AND irminsul.has_role());
CREATE POLICY read_evidence ON irminsul.audit_events FOR SELECT TO irminsul_app
    USING (irminsul.has_role('auditor') OR irminsul.has_role('delivery'));

GRANT SELECT, INSERT (tenant_id, project_id, event_id),
      UPDATE (attempts, next_attempt_at, delivered_at) ON irminsul.outbox TO irminsul_app;
CREATE POLICY enqueue ON irminsul.outbox FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role());
CREATE POLICY deliver ON irminsul.outbox TO irminsul_app
    USING (irminsul.has_role('delivery'));
