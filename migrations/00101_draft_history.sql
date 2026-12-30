-- Follow-up to 001. A removed draft keeps its revision but no author content.
ALTER TABLE irminsul.drafts ADD COLUMN deleted_at timestamptz,
    ADD CONSTRAINT erased_draft CHECK (deleted_at IS NULL OR definition = '{}'::jsonb);
GRANT UPDATE (deleted_at) ON irminsul.drafts TO irminsul_app;

-- Authors can review field names without gaining access to the project audit stream.
CREATE TABLE irminsul.draft_changes (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    event_id uuid NOT NULL,
    agent_id uuid NOT NULL,
    revision bigint NOT NULL CHECK (revision > 0),
    ordinal bigint GENERATED ALWAYS AS IDENTITY,
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    actor_id text NOT NULL,
    action text NOT NULL CHECK (action IN ('draft_created', 'draft_updated', 'draft_deleted', 'version_frozen')),
    changed_fields text[] NOT NULL CHECK (
        changed_fields <@ ARRAY['model','instructions','tools','limits','memory','skills']::text[]
    ),
    version_id uuid,
    PRIMARY KEY (tenant_id, project_id, event_id),
    CHECK ((action = 'version_frozen') = (version_id IS NOT NULL)),
    FOREIGN KEY (tenant_id, project_id, event_id)
        REFERENCES irminsul.audit_events (tenant_id, project_id, event_id),
    FOREIGN KEY (tenant_id, project_id, agent_id)
        REFERENCES irminsul.agents (tenant_id, project_id, id),
    FOREIGN KEY (tenant_id, project_id, version_id)
        REFERENCES irminsul.versions (tenant_id, project_id, id)
);
CREATE INDEX draft_timeline ON irminsul.draft_changes (tenant_id, project_id, agent_id, ordinal);
ALTER TABLE irminsul.draft_changes ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.draft_changes FORCE ROW LEVEL SECURITY;
GRANT SELECT, INSERT ON irminsul.draft_changes TO irminsul_app;
CREATE POLICY project_scope ON irminsul.draft_changes AS RESTRICTIVE TO irminsul_app
    USING (irminsul.in_scope(tenant_id, project_id))
    WITH CHECK (irminsul.in_scope(tenant_id, project_id));
CREATE POLICY read_changes ON irminsul.draft_changes FOR SELECT TO irminsul_app
    USING (irminsul.has_role('author') OR irminsul.has_role('auditor'));
CREATE POLICY record_changes ON irminsul.draft_changes FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('author') AND actor_id = irminsul.actor());
