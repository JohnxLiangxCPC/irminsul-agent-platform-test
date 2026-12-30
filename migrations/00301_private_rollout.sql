-- A committed attempt is the dispatch fence. If the publisher disappears,
-- another worker may inspect the same operation, never assume it failed.
ALTER TABLE irminsul.release_jobs
    ADD COLUMN phase text NOT NULL DEFAULT 'register'
        CHECK (phase IN ('register','validate','publish','status')),
    ADD COLUMN attempt_id uuid,
    ADD COLUMN lease_until timestamptz,
    ADD COLUMN registration_id text,
    ADD COLUMN revision bigint CHECK (revision > 0),
    ADD COLUMN receipts jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(receipts)='array'),
    ADD CONSTRAINT initial_phase CHECK (state<>'queued' OR (phase='register' AND receipts='[]'::jsonb)),
    ADD CONSTRAINT attempt_fence CHECK (
        (state='running' AND attempt_id IS NOT NULL AND lease_until IS NOT NULL)
        OR (state<>'running' AND attempt_id IS NULL AND lease_until IS NULL)),
    ADD CONSTRAINT registration_pin CHECK (
        (phase='register' AND registration_id IS NULL AND revision IS NULL)
        OR (phase<>'register' AND registration_id IS NOT NULL AND revision IS NOT NULL)),
    ADD CONSTRAINT preview_evidence CHECK (state<>'completed' OR
        (phase='status' AND jsonb_array_length(receipts)=2));

GRANT UPDATE (phase, state, attempt_id, lease_until, registration_id, revision, receipts)
    ON irminsul.release_jobs TO irminsul_app;
GRANT UPDATE (state) ON irminsul.deployments TO irminsul_app;

-- The existing restrictive project and publisher policies also apply to updates.
CREATE POLICY private_job ON irminsul.release_jobs FOR UPDATE TO irminsul_app
    USING (state NOT IN ('completed','blocked') AND EXISTS (
        SELECT FROM irminsul.approvals a WHERE
        (a.tenant_id,a.project_id,a.id)=(release_jobs.tenant_id,release_jobs.project_id,release_jobs.approval_id)
        AND a.approved_by=irminsul.actor() AND a.action='register_private'))
    WITH CHECK (state IN ('running','pending','unknown','completed','blocked')
        AND (state <> 'completed' OR EXISTS (
            SELECT FROM irminsul.deployments d
            WHERE (d.tenant_id,d.project_id,d.id) =
                  (release_jobs.tenant_id,release_jobs.project_id,release_jobs.deployment_id)
              AND d.state='pending'
              AND d.manifest->'requiredNodes'='["node-a","node-b"]'::jsonb
              AND receipts @> jsonb_build_array(
                  jsonb_build_object('node','node-a','accepted',true,'revision',revision,'digest',d.definition_digest),
                  jsonb_build_object('node','node-b','accepted',true,'revision',revision,'digest',d.definition_digest))
        )));
CREATE POLICY private_result ON irminsul.deployments FOR UPDATE TO irminsul_app
    USING (state='pending' AND environment='sandbox' AND manifest->>'visibility'='private')
    WITH CHECK (state IN ('blocked','preview') AND EXISTS (
        SELECT FROM irminsul.release_jobs j JOIN irminsul.approvals a
          ON (j.tenant_id,j.project_id,j.approval_id)=(a.tenant_id,a.project_id,a.id)
        WHERE (j.tenant_id,j.project_id,j.deployment_id)=(deployments.tenant_id,deployments.project_id,deployments.id)
        AND a.approved_by=irminsul.actor()
        AND j.state=CASE deployments.state WHEN 'preview' THEN 'completed' ELSE 'blocked' END));
