-- Portal users receive neither author rights nor access to private runs.
ALTER TABLE irminsul.project_roles DROP CONSTRAINT project_roles_role_check,
    ADD CHECK (role IN ('viewer','author','publisher','auditor','delivery','runtime',
        'skill_reviewer','skill_maintainer','workflow','workflow_approver',
        'workflow_trigger','scheduler','webhook','workflow_delegate','workflow_user'));

-- Existing column-level grants do not allow a worker to update a binding.
ALTER TABLE irminsul.workflow_runs
    ADD COLUMN release_pin jsonb,
    ADD COLUMN release_id uuid GENERATED ALWAYS AS ((release_pin->>'jobId')::uuid) STORED,
    ADD CHECK (release_pin IS NULL OR (release_id IS NOT NULL
        AND release_pin->>'versionId' IS NOT NULL AND release_pin->>'versionId'=version_id::text)),
    ADD FOREIGN KEY (tenant_id,project_id,release_id) REFERENCES irminsul.workflow_publications;

CREATE POLICY route_owner ON irminsul.portal_memberships FOR SELECT TO CURRENT_USER
    USING (irminsul.in_scope(tenant_id,project_id));
CREATE POLICY route_owner ON irminsul.workflow_publications FOR SELECT TO CURRENT_USER
    USING (irminsul.in_scope(tenant_id,project_id));

-- Return only review material for an authorized route. NULL selects the
-- current alias. A specific release may also be draining. Rust replays the
-- exact comparison against the configured target and verifies both ACKs.
CREATE FUNCTION irminsul.workflow_route(viewer text, wanted uuid)
RETURNS TABLE(id uuid,version_id uuid,registration_id text,revision bigint,manifest jsonb,
    review_digest text,receipts jsonb,smoke_receipt jsonb,proof jsonb,connection_id uuid)
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
DECLARE
    publisher text;
    original text := irminsul.actor();
BEGIN
    IF session_user <> 'irminsul_workflow' OR original IS DISTINCT FROM 'workflow-runtime'
        OR NOT irminsul.has_role('workflow') OR NOT irminsul.in_scope('demo','review')
    THEN RETURN; END IF;

    SELECT w.id,w.version_id,w.registration_id,w.revision,w.manifest,w.review_digest,
        w.receipts,w.smoke_receipt,c.id,w.approved_by
    INTO id,version_id,registration_id,revision,manifest,review_digest,
        receipts,smoke_receipt,connection_id,publisher
    FROM irminsul.workflow_publications w
    JOIN irminsul.portal_memberships p USING(tenant_id,project_id)
    JOIN irminsul.project_roles m USING(tenant_id,project_id)
    JOIN irminsul.connection_grants g USING(tenant_id,project_id,actor_id)
    JOIN irminsul.connections c ON (c.tenant_id,c.project_id,c.id)=(g.tenant_id,g.project_id,g.connection_id)
    WHERE w.tenant_id='demo' AND w.project_id='review' AND c.slug='target-fixture'
        AND p.site='portal' AND p.active AND p.subject_id::text=viewer
        AND m.actor_id=viewer AND m.role='workflow_user'
        AND (w.manifest->'delegated'='false' OR EXISTS (
            SELECT FROM irminsul.project_roles d WHERE (d.tenant_id,d.project_id,d.actor_id,d.role)=
                (w.tenant_id,w.project_id,viewer,'workflow_delegate')))
        AND ((wanted IS NULL AND w.state='active')
             OR (w.id=wanted AND w.state IN ('active','draining')));
    IF NOT FOUND THEN RETURN; END IF;

    PERFORM set_config('irminsul.actor',publisher,true);
    proof := irminsul.workflow_tested(version_id);
    PERFORM set_config('irminsul.actor',original,true);
    IF proof IS NOT NULL THEN RETURN NEXT; END IF;
END
$$;
REVOKE ALL ON FUNCTION irminsul.workflow_route(text,uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION irminsul.workflow_route(text,uuid) TO irminsul_app;
