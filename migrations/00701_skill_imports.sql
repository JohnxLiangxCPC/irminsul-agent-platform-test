-- Provisioned by the operator. Never accept repository locations from a package or request.
CREATE TABLE irminsul.skill_git_sources (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    alias text NOT NULL CHECK (alias ~ '^[a-z][a-z0-9-]{0,62}$'),
    git_dir text NOT NULL CHECK (git_dir LIKE '/%'),
    PRIMARY KEY (tenant_id,project_id,alias)
);
ALTER TABLE irminsul.skill_git_sources ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.skill_git_sources FORCE ROW LEVEL SECURITY;
CREATE POLICY provision_source ON irminsul.skill_git_sources TO CURRENT_USER
    USING (true) WITH CHECK (true);
GRANT SELECT ON irminsul.skill_git_sources TO irminsul_app;
CREATE POLICY read_source ON irminsul.skill_git_sources FOR SELECT TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role('author'));

-- Earlier rows came exclusively from the Studio draft routes and passed v1 compilation.
ALTER TABLE irminsul.skill_candidates
    ADD COLUMN source text NOT NULL DEFAULT 'studio'
        CHECK (source IN ('studio','api') OR source ~ '^git:[a-z][a-z0-9-]{0,62}@([0-9a-f]{40}|[0-9a-f]{64})$'),
    ADD COLUMN validation text NOT NULL DEFAULT 'package-v1' CHECK (validation='package-v1');
GRANT INSERT (source) ON irminsul.skill_candidates TO irminsul_app;

CREATE OR REPLACE FUNCTION irminsul.record_skill_revision() RETURNS trigger
LANGUAGE plpgsql SET search_path=pg_catalog AS $$
BEGIN
    INSERT INTO irminsul.audit_events
        (tenant_id,project_id,event_id,actor_id,service,event_type,operation_id,
         reason_code,outcome,skill_name,skill_version,skill_revision,skill_digest,skill_source)
    VALUES (NEW.tenant_id,NEW.project_id,NEW.event_id,NEW.author,'api',
        CASE WHEN NEW.revision=1 THEN 'skill_draft_created' ELSE 'skill_draft_revised' END,
        NEW.event_id::text,'package_validated','completed',NEW.name,NEW.version,NEW.revision,NEW.digest,NEW.source);
    INSERT INTO irminsul.outbox (tenant_id,project_id,event_id)
        VALUES (NEW.tenant_id,NEW.project_id,NEW.event_id);
    RETURN NEW;
END
$$;
