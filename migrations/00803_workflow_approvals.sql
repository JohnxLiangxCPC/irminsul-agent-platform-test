-- The isolated review grant conveys no release or production authority.
ALTER TABLE irminsul.project_roles DROP CONSTRAINT project_roles_role_check,
    ADD CHECK (role IN ('viewer','author','publisher','auditor','delivery','runtime',
        'skill_reviewer','skill_maintainer','workflow','workflow_approver'));
ALTER TABLE irminsul.workflow_runs DROP CONSTRAINT workflow_runs_state_check,
    ADD CHECK (state IN ('ready','running','retry_wait','waiting','succeeded','cancelled',
        'failed','timed_out','review_required','rejected'));
ALTER TABLE irminsul.workflow_previews DROP CONSTRAINT workflow_previews_phase_check,
    ADD CHECK (phase IN ('queued','working','succeeded','cancelled','timed_out','review_required','failed','rejected'));
CREATE INDEX workflow_waiting ON irminsul.workflow_runs(tenant_id,project_id,least(due,deadline))
    WHERE state='waiting';

CREATE TABLE irminsul.workflow_approvals (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    run_id uuid,
    visit_id uuid,
    actor text NOT NULL,
    version_id uuid NOT NULL,
    revision integer NOT NULL,
    action_digest text NOT NULL,
    draft text NOT NULL CHECK (octet_length(draft) BETWEEN 1 AND 4096),
    expires_at timestamptz NOT NULL,
    closed boolean NOT NULL DEFAULT false,
    write_attempt uuid,
    PRIMARY KEY (tenant_id,project_id,run_id,visit_id),
    FOREIGN KEY (tenant_id,project_id,run_id,visit_id) REFERENCES irminsul.workflow_steps,
    FOREIGN KEY (tenant_id,project_id,run_id,write_attempt) REFERENCES irminsul.workflow_attempts
);
-- One business operation (record this guide) per admitted task, across visits.
CREATE UNIQUE INDEX workflow_one_record ON irminsul.workflow_approvals(tenant_id,project_id,run_id)
    WHERE write_attempt IS NOT NULL;

CREATE TABLE irminsul.workflow_responses (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    run_id uuid,
    visit_id uuid,
    actor text NOT NULL DEFAULT irminsul.actor(),
    signal_id uuid NOT NULL DEFAULT gen_random_uuid(),
    request_key uuid NOT NULL,
    decision text NOT NULL CHECK (decision IN ('approve','return','reject')),
    feedback text,
    CHECK ((decision='return')=(feedback IS NOT NULL)),
    CHECK (octet_length(feedback) BETWEEN 1 AND 512 AND btrim(feedback)<>''),
    PRIMARY KEY (tenant_id,project_id,run_id,visit_id),
    UNIQUE (tenant_id,project_id,actor,request_key),
    FOREIGN KEY (tenant_id,project_id,run_id,visit_id) REFERENCES irminsul.workflow_approvals
);

-- The offline MCP target has an independent transaction. Loss of the reply
-- cannot undo a recorded guide or permit a second insert for the same task.
CREATE TABLE irminsul.workflow_sandbox_guides (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    run_id uuid,
    attempt_id uuid NOT NULL,
    draft text NOT NULL,
    PRIMARY KEY (tenant_id,project_id,run_id),
    FOREIGN KEY (tenant_id,project_id,run_id,attempt_id) REFERENCES irminsul.workflow_attempts
);

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['workflow_approvals','workflow_responses','workflow_sandbox_guides']
    LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY',relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY',relation);
        EXECUTE format('GRANT SELECT,INSERT ON irminsul.%I TO irminsul_app',relation);
        EXECUTE format('CREATE POLICY scope ON irminsul.%I AS RESTRICTIVE TO irminsul_app
            USING (irminsul.in_scope(tenant_id,project_id))',relation);
        EXECUTE format('CREATE POLICY service ON irminsul.%I TO irminsul_app
            USING (current_user=''irminsul_workflow'' AND irminsul.has_role(''workflow''))',relation);
    END LOOP;
END
$$;
GRANT UPDATE(closed,write_attempt) ON irminsul.workflow_approvals TO irminsul_app;
CREATE POLICY pending ON irminsul.workflow_approvals FOR SELECT TO irminsul_app USING
    (actor=irminsul.actor() AND irminsul.has_role('author') AND irminsul.has_role('workflow_approver')
     AND NOT closed AND expires_at>clock_timestamp()
     AND EXISTS (SELECT FROM irminsul.workflow_previews p JOIN irminsul.workflow_registrations c
        USING(tenant_id,project_id,author,candidate)
        JOIN irminsul.workflow_edits e USING(tenant_id,project_id,author,name,revision)
        JOIN irminsul.connection_grants g USING(tenant_id,project_id,connection_id)
        WHERE p.run_id=workflow_approvals.run_id AND p.candidate=workflow_approvals.version_id
        AND p.author=irminsul.actor() AND g.actor_id=p.author AND p.phase='working'
        AND NOT EXISTS (SELECT FROM irminsul.workflow_preview_stops s WHERE s.task_id=p.task_id)));
CREATE POLICY own_reply ON irminsul.workflow_responses FOR SELECT TO irminsul_app USING
    (actor=irminsul.actor() AND irminsul.has_role('author') AND irminsul.has_role('workflow_approver'));
CREATE POLICY respond ON irminsul.workflow_responses FOR INSERT TO irminsul_app WITH CHECK
    (actor=irminsul.actor() AND EXISTS (SELECT FROM irminsul.workflow_approvals a
        WHERE a.run_id=workflow_responses.run_id AND a.visit_id=workflow_responses.visit_id
          AND a.actor=workflow_responses.actor AND NOT a.closed AND a.expires_at>clock_timestamp()));
