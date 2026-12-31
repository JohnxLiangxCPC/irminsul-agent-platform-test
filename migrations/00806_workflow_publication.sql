-- The worker owns private proof. The publisher can only read a scoped,
-- redacted projection of a successful, manually submitted gateway preview.
CREATE TABLE irminsul.workflow_checks (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    version_id uuid,
    profile text NOT NULL,
    delegated boolean NOT NULL,
    nodes jsonb NOT NULL,
    binding jsonb NOT NULL,
    checked_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,project_id,version_id),
    FOREIGN KEY (tenant_id,project_id,version_id) REFERENCES irminsul.workflow_versions
);
ALTER TABLE irminsul.workflow_checks ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.workflow_checks FORCE ROW LEVEL SECURITY;
GRANT SELECT,INSERT ON irminsul.workflow_checks TO irminsul_app;
CREATE POLICY worker ON irminsul.workflow_checks TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id) AND current_user='irminsul_workflow' AND irminsul.has_role('workflow'));

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['workflow_checks','workflow_versions','workflow_previews',
        'workflow_runs','workflow_attempts','workflow_specialist_receipts','connection_grants','connections']
    LOOP
        EXECUTE format('CREATE POLICY proof_owner ON irminsul.%I FOR SELECT TO CURRENT_USER
            USING (irminsul.in_scope(tenant_id,project_id))',relation);
    END LOOP;
END
$$;

CREATE FUNCTION irminsul.workflow_tested(wanted uuid) RETURNS jsonb
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=pg_catalog AS $$
    SELECT jsonb_build_object('version',v.version_id,'digest',v.digest,'revision',c.revision,
        'nodes',q.nodes,'profile',q.profile,'delegated',q.delegated,'limits',v.binding->'limits',
        'binding','sha256:'||encode(sha256(convert_to(v.binding::text,'UTF8')),'hex'),
        'connection',v.connection_id,'event',a.event_id)
    FROM irminsul.workflow_versions v
    JOIN irminsul.workflow_checks q USING(tenant_id,project_id,version_id)
    JOIN irminsul.workflow_registrations c ON (c.tenant_id,c.project_id,c.author,c.candidate)=
        (v.tenant_id,v.project_id,v.subject,v.version_id)
    JOIN irminsul.workflow_edits e ON (e.tenant_id,e.project_id,e.author,e.name,e.revision)=
        (c.tenant_id,c.project_id,c.author,c.name,c.revision)
    JOIN irminsul.workflow_previews p ON (p.tenant_id,p.project_id,p.author,p.candidate)=
        (c.tenant_id,c.project_id,c.author,c.candidate)
    JOIN irminsul.workflow_runs r ON (r.tenant_id,r.project_id,r.subject,r.version_id,r.run_id,r.task_id)=
        (p.tenant_id,p.project_id,p.author,p.candidate,p.run_id,p.task_id::text)
    JOIN irminsul.audit_events a ON (a.tenant_id,a.project_id,a.delegated_subject,a.run_id,a.task_id)=
        (r.tenant_id,r.project_id,r.subject,r.run_id::text,r.task_id)
    JOIN irminsul.outbox o ON (o.tenant_id,o.project_id,o.event_id)=(a.tenant_id,a.project_id,a.event_id)
    WHERE irminsul.in_scope(v.tenant_id,v.project_id) AND irminsul.has_role('publisher')
        AND v.version_id=wanted AND v.subject<>irminsul.actor()
        AND v.digest='sha256:'||encode(sha256(v.graph),'hex') AND q.binding=v.binding
        AND e.digest=v.digest AND e.connection_id=v.connection_id
        AND EXISTS (SELECT FROM irminsul.audit_events b JOIN irminsul.outbox x USING(tenant_id,project_id,event_id)
            WHERE (b.tenant_id,b.project_id)=(v.tenant_id,v.project_id) AND b.service='workflow-runtime'
            AND b.event_type='workflow_registered' AND b.outcome='verified' AND b.workflow->>'version'=wanted::text
            AND b.source_sequence<a.source_sequence)
        AND (NOT q.delegated OR EXISTS (
            SELECT FROM irminsul.workflow_attempts d JOIN irminsul.workflow_specialist_receipts s
                USING(tenant_id,project_id,child_task)
            WHERE (d.tenant_id,d.project_id,d.run_id)=(r.tenant_id,r.project_id,r.run_id)
            AND d.gateway='agent' AND d.receipt=s.runtime_task))
        AND c.state='registered' AND c.skill_pins='[]' AND p.phase='succeeded' AND p.scenario='default'
        AND p.submitted_at>=q.checked_at AND p.submitted_at<q.checked_at+interval '15 minutes'
        AND r.state='succeeded' AND a.service='workflow-runtime' AND a.event_type='workflow_transition'
        AND a.actor_id='workflow-runtime' AND a.environment='sandbox' AND a.release_id='workflow-private'
        AND a.outcome='succeeded' AND a.workflow->>'trigger'='private'
        AND a.workflow->>'version'=wanted::text AND a.workflow->>'revision'=r.revision::text
        AND EXISTS (SELECT FROM irminsul.project_roles m
            WHERE (m.tenant_id,m.project_id,m.actor_id,m.role)=(v.tenant_id,v.project_id,v.subject,'author'))
        AND (NOT q.delegated OR (irminsul.has_role('workflow_delegate') AND EXISTS (
            SELECT FROM irminsul.project_roles m WHERE (m.tenant_id,m.project_id,m.actor_id,m.role)=
                (v.tenant_id,v.project_id,v.subject,'workflow_delegate'))))
        AND EXISTS (SELECT FROM irminsul.connection_grants g WHERE
            (g.tenant_id,g.project_id,g.actor_id,g.connection_id)=(v.tenant_id,v.project_id,v.subject,v.connection_id))
        AND (SELECT count(DISTINCT s.slug) FROM irminsul.connections s
            JOIN irminsul.connection_grants g ON (s.tenant_id,s.project_id,s.id)=(g.tenant_id,g.project_id,g.connection_id)
            WHERE (s.tenant_id,s.project_id,g.actor_id)=(v.tenant_id,v.project_id,irminsul.actor())
            AND ((s.slug='sandbox' AND s.id=v.connection_id) OR s.slug='target-fixture'))=2
    ORDER BY a.source_sequence LIMIT 1
$$;
REVOKE ALL ON FUNCTION irminsul.workflow_tested(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION irminsul.workflow_tested(uuid) TO irminsul_app;

-- V1 jobs reference agent versions. Keep that FK intact and record workflow
-- approvals, fenced attempts and their route separately under the same publisher.
CREATE TABLE irminsul.workflow_publications (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    id uuid,
    version_id uuid NOT NULL,
    approved_by text NOT NULL DEFAULT irminsul.actor(),
    request_key uuid NOT NULL,
    review_digest text NOT NULL,
    manifest jsonb NOT NULL,
    expires_at bigint NOT NULL,
    state text NOT NULL DEFAULT 'queued' CHECK (state IN
        ('queued','running','pending','unknown','blocked','active','draining')),
    phase text NOT NULL DEFAULT 'register' CHECK (phase IN ('register','validate','publish','status','smoke')),
    attempt_id uuid,
    lease_until timestamptz,
    registration_id text,
    revision bigint CHECK (revision>0),
    receipts jsonb,
    smoke_receipt jsonb,
    PRIMARY KEY (tenant_id,project_id,id),
    FOREIGN KEY (tenant_id,project_id,version_id) REFERENCES irminsul.workflow_checks,
    UNIQUE (tenant_id,project_id,approved_by,request_key),
    CHECK ((attempt_id IS NOT NULL)=(state='running') AND (lease_until IS NOT NULL)=(state='running')),
    CHECK (state NOT IN ('active','draining') OR (phase='smoke' AND registration_id IS NOT NULL
        AND revision IS NOT NULL AND receipts IS NOT NULL AND smoke_receipt IS NOT NULL))
);
CREATE UNIQUE INDEX workflow_one_active ON irminsul.workflow_publications(tenant_id,project_id)
    WHERE state='active';
ALTER TABLE irminsul.workflow_publications ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.workflow_publications FORCE ROW LEVEL SECURITY;
GRANT SELECT,INSERT,UPDATE(state,phase,attempt_id,lease_until,registration_id,revision,receipts,smoke_receipt)
    ON irminsul.workflow_publications TO irminsul_app;
CREATE POLICY scope ON irminsul.workflow_publications AS RESTRICTIVE TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role('publisher'));
CREATE POLICY publisher_read ON irminsul.workflow_publications FOR SELECT TO irminsul_app USING (true);
CREATE POLICY approved ON irminsul.workflow_publications FOR INSERT TO irminsul_app
    WITH CHECK (approved_by=irminsul.actor() AND state='queued' AND phase='register'
        AND expires_at>extract(epoch FROM clock_timestamp()) AND registration_id IS NULL
        AND revision IS NULL AND receipts IS NULL AND smoke_receipt IS NULL);
CREATE POLICY dispatch ON irminsul.workflow_publications FOR UPDATE TO irminsul_app
    USING ((approved_by=irminsul.actor() AND state NOT IN ('active','draining','blocked')) OR state='active')
    WITH CHECK ((approved_by=irminsul.actor() AND state NOT IN ('queued','draining')) OR state='draining');
