-- Public fixture writes require an independent approval and completed smoke.
-- 00300 generated approvals_check for expiry. 00403 generated
-- approvals_check1 for the allowed action and deployment binding.
ALTER TABLE irminsul.approvals DROP CONSTRAINT approvals_check1,
    ADD CONSTRAINT approval_destination CHECK (
        (action='register_private' AND environment='sandbox')
        OR (action IN ('promote_fixture','rollback_fixture') AND environment='target-fixture'
            AND target='review-public' AND alias='pr-summarizer'));
ALTER POLICY approve_fixture ON irminsul.approvals WITH CHECK (
    approved_by=irminsul.actor() AND expires_at>clock_timestamp()
    AND expires_at<=clock_timestamp()+interval '15 minutes'
    AND action IN ('promote_fixture','rollback_fixture')
    AND EXISTS (SELECT FROM irminsul.connections WHERE slug='sandbox')
    AND EXISTS (SELECT FROM irminsul.connections WHERE slug='target-fixture'));
ALTER POLICY stage_fixture ON irminsul.deployments WITH CHECK (
    state='pending' AND environment='target-fixture' AND target='review-public'
    AND alias='pr-summarizer' AND manifest->>'action' IN ('promote_fixture','rollback_fixture')
    AND manifest->>'visibility'='public' AND manifest->>'sourcePreview'=source_preview::text
    AND manifest->>'definitionDigest'=definition_digest AND manifest->>'eligible'='true'
    AND EXISTS (SELECT FROM irminsul.connections WHERE id=connection_id AND slug='target-fixture'));

ALTER TABLE irminsul.release_jobs
    DROP CONSTRAINT release_jobs_phase_check,
    DROP CONSTRAINT preview_evidence,
    ADD COLUMN smoke_receipt jsonb,
    ADD CONSTRAINT rollout_phase CHECK (phase IN ('register','validate','publish','status')
        OR (phase='smoke' AND action IN ('promote_fixture','rollback_fixture'))),
    ADD CONSTRAINT completed_evidence CHECK (
        (state<>'completed' AND smoke_receipt IS NULL)
        OR (state='completed' AND jsonb_array_length(receipts)=2 AND
            ((action='register_private' AND phase='status' AND smoke_receipt IS NULL)
             OR (phase='smoke' AND smoke_receipt IS NOT NULL AND smoke_receipt->>'taskId'='smoke-'||id::text))));
GRANT UPDATE (smoke_receipt) ON irminsul.release_jobs TO irminsul_app;

-- Recheck all pins when activating, reading a badge or reviewing a rollback.
CREATE FUNCTION irminsul.fixture_evidence(j irminsul.release_jobs, d irminsul.deployments)
RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT coalesce(
        (j.tenant_id,j.project_id,j.deployment_id,j.review_digest)=(d.tenant_id,d.project_id,d.id,d.review_digest)
        AND j.state='completed' AND j.phase='smoke' AND d.environment='target-fixture'
        AND j.action=d.manifest->>'action' AND d.definition_digest=d.manifest->>'definitionDigest'
        AND d.version_id::text=d.manifest->>'versionId'
        AND d.manifest->'requiredNodes'='["node-a","node-b"]'::jsonb
        AND jsonb_array_length(j.receipts)=2 AND j.receipts @> jsonb_build_array(
            jsonb_build_object('node','node-a','accepted',true,'revision',j.revision,'digest',d.definition_digest),
            jsonb_build_object('node','node-b','accepted',true,'revision',j.revision,'digest',d.definition_digest))
        AND j.smoke_receipt=jsonb_build_object('taskId','smoke-'||j.id::text,'completed',true,
            'pin',jsonb_build_object('jobId',j.id,'versionId',d.version_id,'digest',d.definition_digest,
                'registrationId',j.registration_id,'revision',j.revision)), false)
$$;

-- Permissive policies are ORed. Keep both the old and new row tests
-- disjoint across the two environments.
ALTER POLICY private_job ON irminsul.release_jobs WITH CHECK (
    action='register_private' AND state IN ('running','pending','unknown','completed','blocked')
    AND (state <> 'completed' OR EXISTS (
        SELECT FROM irminsul.deployments d
        WHERE (d.tenant_id,d.project_id,d.id) =
              (release_jobs.tenant_id,release_jobs.project_id,release_jobs.deployment_id)
          AND d.state='pending' AND d.environment='sandbox'
          AND d.manifest->'requiredNodes'='["node-a","node-b"]'::jsonb
          AND receipts @> jsonb_build_array(
              jsonb_build_object('node','node-a','accepted',true,'revision',revision,'digest',d.definition_digest),
              jsonb_build_object('node','node-b','accepted',true,'revision',revision,'digest',d.definition_digest))
    )));
CREATE POLICY fixture_job ON irminsul.release_jobs FOR UPDATE TO irminsul_app
    USING (state NOT IN ('completed','blocked') AND action IN ('promote_fixture','rollback_fixture')
        AND EXISTS (SELECT FROM irminsul.approvals a WHERE
            (a.tenant_id,a.project_id,a.id)=(release_jobs.tenant_id,release_jobs.project_id,release_jobs.approval_id)
            AND a.approved_by=irminsul.actor()))
    WITH CHECK (action IN ('promote_fixture','rollback_fixture') AND state<>'queued'
        AND EXISTS (SELECT FROM irminsul.approvals a JOIN irminsul.deployments d
            USING (tenant_id,project_id,version_id,definition_digest,environment,target,alias,review_digest)
            WHERE (a.tenant_id,a.project_id,a.id,d.id)=(release_jobs.tenant_id,release_jobs.project_id,
                release_jobs.approval_id,release_jobs.deployment_id)
              AND d.state='pending' AND d.manifest->>'action'=a.action AND a.expires_at>clock_timestamp()
              AND (phase<>'smoke' OR (d.manifest->'requiredNodes'='["node-a","node-b"]'::jsonb
                AND jsonb_array_length(receipts)=2 AND receipts @> jsonb_build_array(
                  jsonb_build_object('node','node-a','accepted',true,'revision',revision,'digest',d.definition_digest),
                  jsonb_build_object('node','node-b','accepted',true,'revision',revision,'digest',d.definition_digest))))));

CREATE POLICY fixture_result ON irminsul.deployments FOR UPDATE TO irminsul_app
    USING (environment='target-fixture' AND state IN ('pending','active'))
    WITH CHECK (environment='target-fixture' AND state IN ('active','draining','blocked')
        AND EXISTS (SELECT FROM irminsul.release_jobs j JOIN irminsul.approvals a
            ON (j.tenant_id,j.project_id,j.approval_id)=(a.tenant_id,a.project_id,a.id)
            WHERE (j.tenant_id,j.project_id,j.deployment_id)=(deployments.tenant_id,deployments.project_id,deployments.id)
              AND j.state=CASE deployments.state WHEN 'blocked' THEN 'blocked' ELSE 'completed' END
              AND (deployments.state='draining' OR a.approved_by=irminsul.actor())));
-- A retired route can never be reactivated in place. A replacement must
-- already have completed against this exact baseline before it can drain.
CREATE FUNCTION irminsul.guard_fixture_transition() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.state='active' AND NOT EXISTS (
        SELECT FROM irminsul.release_jobs j WHERE j.tenant_id=NEW.tenant_id AND j.project_id=NEW.project_id
            AND j.deployment_id=NEW.id AND irminsul.fixture_evidence(j,NEW)) THEN
        RAISE EXCEPTION 'missing fixture evidence';
    END IF;
    IF (OLD.state='pending' AND NEW.state IN ('active','blocked')) OR
       (OLD.state='active' AND NEW.state='draining' AND EXISTS (
            SELECT FROM irminsul.deployments d JOIN irminsul.release_jobs j
              ON (j.tenant_id,j.project_id,j.deployment_id)=(d.tenant_id,d.project_id,d.id)
            WHERE (d.tenant_id,d.project_id,d.environment,d.target,d.alias)=
                  (OLD.tenant_id,OLD.project_id,OLD.environment,OLD.target,OLD.alias)
              AND d.state='pending' AND irminsul.fixture_evidence(j,d)
              AND d.manifest#>>'{baseline,deploymentId}'=OLD.id::text)) THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'invalid fixture transition';
END
$$;
CREATE TRIGGER guard_fixture_transition BEFORE UPDATE ON irminsul.deployments
    FOR EACH ROW WHEN (OLD.environment='target-fixture')
    EXECUTE FUNCTION irminsul.guard_fixture_transition();
