-- Expose only verified target pins to the runtime. It cannot read the
-- publisher's approval, source preview, private manifest or connection.
CREATE TABLE irminsul.fixture_routes (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    job_id uuid NOT NULL,
    deployment_id uuid NOT NULL,
    version_id uuid NOT NULL,
    definition_digest text NOT NULL,
    registration_id text NOT NULL,
    revision bigint NOT NULL CHECK (revision>0),
    active boolean NOT NULL,
    PRIMARY KEY (tenant_id,project_id,job_id),
    UNIQUE (tenant_id,project_id,deployment_id),
    FOREIGN KEY (tenant_id,project_id,job_id) REFERENCES irminsul.release_jobs (tenant_id,project_id,id),
    FOREIGN KEY (tenant_id,project_id,deployment_id) REFERENCES irminsul.deployments (tenant_id,project_id,id),
    FOREIGN KEY (tenant_id,project_id,version_id,definition_digest)
        REFERENCES irminsul.versions (tenant_id,project_id,id,digest)
);
-- This isolated target has one alias per project.
CREATE UNIQUE INDEX active_fixture_route ON irminsul.fixture_routes(tenant_id,project_id) WHERE active;
INSERT INTO irminsul.fixture_routes
SELECT d.tenant_id,d.project_id,j.id,d.id,d.version_id,d.definition_digest,j.registration_id,j.revision,d.state='active'
FROM irminsul.deployments d JOIN irminsul.release_jobs j
  ON (j.tenant_id,j.project_id,j.deployment_id)=(d.tenant_id,d.project_id,d.id)
WHERE d.state IN ('active','draining') AND irminsul.fixture_evidence(j,d);

ALTER TABLE irminsul.fixture_routes ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.fixture_routes FORCE ROW LEVEL SECURITY;
GRANT SELECT,INSERT,UPDATE(active) ON irminsul.fixture_routes TO irminsul_app;
CREATE POLICY route_scope ON irminsul.fixture_routes AS RESTRICTIVE TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id)) WITH CHECK (irminsul.in_scope(tenant_id,project_id));
CREATE POLICY read_route ON irminsul.fixture_routes FOR SELECT TO irminsul_app
    USING (irminsul.has_role('runtime') OR irminsul.has_role('publisher'));
CREATE POLICY activate_route ON irminsul.fixture_routes FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('publisher') AND pg_trigger_depth()>0 AND active);
CREATE POLICY drain_route ON irminsul.fixture_routes FOR UPDATE TO irminsul_app
    USING (irminsul.has_role('publisher') AND pg_trigger_depth()>0 AND active)
    WITH CHECK (NOT active);

CREATE FUNCTION irminsul.project_fixture_route() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.state='active' THEN
        INSERT INTO irminsul.fixture_routes
        SELECT NEW.tenant_id,NEW.project_id,j.id,NEW.id,NEW.version_id,NEW.definition_digest,
               j.registration_id,j.revision,true
          FROM irminsul.release_jobs j
         WHERE (j.tenant_id,j.project_id,j.deployment_id)=(NEW.tenant_id,NEW.project_id,NEW.id)
           AND irminsul.fixture_evidence(j,NEW);
    ELSE
        UPDATE irminsul.fixture_routes SET active=false
         WHERE (tenant_id,project_id,deployment_id)=(NEW.tenant_id,NEW.project_id,NEW.id) AND active;
    END IF;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'missing verified fixture route';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER project_fixture_route AFTER UPDATE OF state ON irminsul.deployments
    FOR EACH ROW WHEN (NEW.environment='target-fixture' AND NEW.state IN ('active','draining'))
    EXECUTE FUNCTION irminsul.project_fixture_route();

-- Within target-fixture, runtime_tasks.deployment is the immutable release
-- job UUID, matching audit_events.release_id even after the alias moves.
CREATE POLICY require_active_fixture ON irminsul.runtime_tasks AS RESTRICTIVE FOR INSERT TO irminsul_app
    WITH CHECK (environment<>'target-fixture' OR EXISTS (
        SELECT FROM irminsul.fixture_routes f
        WHERE (f.tenant_id,f.project_id,f.job_id::text,f.version_id)=
              (runtime_tasks.tenant_id,runtime_tasks.project_id,runtime_tasks.deployment,runtime_tasks.version_id)
          AND f.active));
