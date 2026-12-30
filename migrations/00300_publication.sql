-- A reviewed scope can authorize one job. The immutable job FK is the
-- consumption record. No application role can reset an approval for reuse.
ALTER TABLE irminsul.versions ADD UNIQUE (tenant_id, project_id, id, digest);

CREATE TABLE irminsul.approvals (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL,
    approved_by text NOT NULL,
    version_id uuid NOT NULL,
    definition_digest text NOT NULL,
    environment text NOT NULL,
    target text NOT NULL,
    alias text NOT NULL,
    action text NOT NULL CHECK (action = 'register_private'),
    review_digest text NOT NULL CHECK (review_digest ~ '^sha256:[0-9a-f]{64}$'),
    approved_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL CHECK (expires_at > approved_at),
    PRIMARY KEY (tenant_id, project_id, id),
    UNIQUE (tenant_id, project_id, id, action, review_digest),
    FOREIGN KEY (tenant_id, project_id, version_id, definition_digest)
        REFERENCES irminsul.versions (tenant_id, project_id, id, digest)
);

CREATE TABLE irminsul.deployments (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    environment text NOT NULL,
    target text NOT NULL,
    alias text NOT NULL,
    version_id uuid NOT NULL,
    definition_digest text NOT NULL,
    connection_id uuid NOT NULL,
    review_digest text NOT NULL CHECK (review_digest ~ '^sha256:[0-9a-f]{64}$'),
    manifest jsonb NOT NULL CHECK (jsonb_typeof(manifest) = 'object'),
    state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','preview','active','draining','retired','blocked')),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, project_id, id),
    UNIQUE (tenant_id, project_id, id, review_digest),
    FOREIGN KEY (tenant_id, project_id, version_id, definition_digest)
        REFERENCES irminsul.versions (tenant_id, project_id, id, digest),
    FOREIGN KEY (tenant_id, project_id, connection_id)
        REFERENCES irminsul.connections (tenant_id, project_id, id)
);
CREATE UNIQUE INDEX one_active_binding ON irminsul.deployments
    (tenant_id, project_id, environment, target, alias) WHERE state='active';

CREATE TABLE irminsul.release_jobs (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL,
    deployment_id uuid NOT NULL,
    approval_id uuid NOT NULL,
    action text NOT NULL,
    review_digest text NOT NULL,
    state text NOT NULL DEFAULT 'queued' CHECK (state IN ('queued','running','pending','blocked','completed','unknown')),
    queued_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, project_id, id),
    UNIQUE (tenant_id, project_id, approval_id),
    UNIQUE (tenant_id, project_id, action, review_digest),
    FOREIGN KEY (tenant_id, project_id, deployment_id, review_digest)
        REFERENCES irminsul.deployments (tenant_id, project_id, id, review_digest),
    FOREIGN KEY (tenant_id, project_id, approval_id, action, review_digest)
        REFERENCES irminsul.approvals (tenant_id, project_id, id, action, review_digest)
);

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['approvals','deployments','release_jobs'] LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY', relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY', relation);
        EXECUTE format('CREATE POLICY project_scope ON irminsul.%I AS RESTRICTIVE TO irminsul_app
            USING (irminsul.in_scope(tenant_id, project_id) AND irminsul.has_role(''publisher''))
            WITH CHECK (irminsul.in_scope(tenant_id, project_id) AND irminsul.has_role(''publisher''))', relation);
        EXECUTE format('CREATE POLICY read_publication ON irminsul.%I FOR SELECT TO irminsul_app USING (true)', relation);
    END LOOP;
END
$$;
GRANT SELECT, INSERT ON irminsul.approvals, irminsul.deployments, irminsul.release_jobs TO irminsul_app;
CREATE POLICY approve ON irminsul.approvals FOR INSERT TO irminsul_app
    WITH CHECK (approved_by = irminsul.actor() AND expires_at > clock_timestamp() AND environment='sandbox');
CREATE POLICY prepare_deployment ON irminsul.deployments FOR INSERT TO irminsul_app
    WITH CHECK (state='pending' AND environment='sandbox' AND manifest->>'visibility'='private'
      AND EXISTS (SELECT FROM irminsul.connections c
        WHERE (c.tenant_id,c.project_id,c.id)=(deployments.tenant_id,deployments.project_id,deployments.connection_id)));
CREATE POLICY enqueue_release ON irminsul.release_jobs FOR INSERT TO irminsul_app
    WITH CHECK (state='queued' AND EXISTS (
        SELECT FROM irminsul.approvals a JOIN irminsul.deployments d
        USING (tenant_id,project_id,version_id,definition_digest,environment,target,alias,review_digest)
        WHERE (a.tenant_id,a.project_id,a.id,d.id) =
              (release_jobs.tenant_id,release_jobs.project_id,release_jobs.approval_id,release_jobs.deployment_id)
          AND a.approved_by=irminsul.actor() AND a.expires_at>clock_timestamp()
    ));
