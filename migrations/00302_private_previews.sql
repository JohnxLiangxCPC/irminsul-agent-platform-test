-- Authors receive only the approved private binding. They cannot read
-- deployments, publisher credentials, approval records or release manifests.
CREATE TABLE irminsul.previews (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL,
    job_id uuid NOT NULL,
    version_id uuid NOT NULL,
    definition_digest text NOT NULL,
    connection_id uuid NOT NULL,
    subject_id text NOT NULL CHECK (subject_id='alice'),
    expires_at bigint NOT NULL,
    state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','preview','blocked')),
    registration_id text,
    revision bigint,
    PRIMARY KEY (tenant_id,project_id,id),
    UNIQUE (tenant_id,project_id,job_id),
    FOREIGN KEY (tenant_id,project_id,id) REFERENCES irminsul.deployments (tenant_id,project_id,id),
    FOREIGN KEY (tenant_id,project_id,job_id) REFERENCES irminsul.release_jobs (tenant_id,project_id,id),
    FOREIGN KEY (tenant_id,project_id,version_id,definition_digest)
        REFERENCES irminsul.versions (tenant_id,project_id,id,digest),
    CHECK (state<>'preview' OR (registration_id IS NOT NULL AND revision IS NOT NULL AND revision>0))
);

CREATE TABLE irminsul.preview_tasks (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    preview_id uuid NOT NULL,
    actor_id text NOT NULL,
    operation_id uuid NOT NULL,
    platform_task_id text NOT NULL,
    PRIMARY KEY (tenant_id,project_id,actor_id,operation_id),
    UNIQUE (tenant_id,project_id,platform_task_id),
    FOREIGN KEY (tenant_id,project_id,preview_id) REFERENCES irminsul.previews (tenant_id,project_id,id)
);

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['previews','preview_tasks'] LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY', relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY', relation);
        EXECUTE format('CREATE POLICY project_scope ON irminsul.%I AS RESTRICTIVE TO irminsul_app
            USING (irminsul.in_scope(tenant_id,project_id))
            WITH CHECK (irminsul.in_scope(tenant_id,project_id))', relation);
    END LOOP;
END
$$;
GRANT SELECT,INSERT ON irminsul.previews,irminsul.preview_tasks TO irminsul_app;
GRANT UPDATE (state,registration_id,revision) ON irminsul.previews TO irminsul_app;
CREATE POLICY preview_read ON irminsul.previews FOR SELECT TO irminsul_app
    USING (irminsul.has_role('publisher') OR
        (irminsul.has_role('author') AND subject_id=irminsul.actor()
        AND expires_at>extract(epoch FROM clock_timestamp()) AND EXISTS (
          SELECT FROM irminsul.connections c WHERE (c.tenant_id,c.project_id,c.id)=
          (previews.tenant_id,previews.project_id,previews.connection_id) AND c.slug='sandbox')));
CREATE POLICY preview_issue ON irminsul.previews FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('publisher') AND state='pending' AND EXISTS (
        SELECT FROM irminsul.release_jobs j JOIN irminsul.deployments d
          ON (d.tenant_id,d.project_id,d.id)=(j.tenant_id,j.project_id,j.deployment_id)
        JOIN irminsul.approvals a ON (a.tenant_id,a.project_id,a.id)=(j.tenant_id,j.project_id,j.approval_id)
        WHERE (j.tenant_id,j.project_id,j.id,d.id,d.version_id,d.definition_digest,d.connection_id)=
          (previews.tenant_id,previews.project_id,previews.job_id,previews.id,previews.version_id,
           previews.definition_digest,previews.connection_id)
        AND j.state='queued' AND a.approved_by=irminsul.actor()
        AND previews.expires_at<=extract(epoch FROM least(a.expires_at,j.queued_at+interval '15 minutes'))));
CREATE POLICY preview_result ON irminsul.previews FOR UPDATE TO irminsul_app
    USING (irminsul.has_role('publisher') AND state='pending')
    WITH CHECK (irminsul.has_role('publisher') AND EXISTS (
        SELECT FROM irminsul.release_jobs j JOIN irminsul.deployments d
          ON (d.tenant_id,d.project_id,d.id)=(j.tenant_id,j.project_id,j.deployment_id)
        WHERE (j.tenant_id,j.project_id,j.id,d.id,d.state)=
          (previews.tenant_id,previews.project_id,previews.job_id,previews.id,previews.state)
        AND ((j.state='completed' AND d.state='preview' AND j.registration_id=previews.registration_id
              AND j.revision=previews.revision AND previews.expires_at>extract(epoch FROM clock_timestamp()))
          OR (j.state='blocked' AND d.state='blocked'))));
CREATE POLICY own_tasks ON irminsul.preview_tasks TO irminsul_app
    USING (actor_id=irminsul.actor() AND irminsul.has_role('author') AND EXISTS (
        SELECT FROM irminsul.previews p WHERE (p.tenant_id,p.project_id,p.id,p.subject_id)=
          (preview_tasks.tenant_id,preview_tasks.project_id,preview_tasks.preview_id,preview_tasks.actor_id)
          AND p.state='preview' AND p.expires_at>extract(epoch FROM clock_timestamp())));
