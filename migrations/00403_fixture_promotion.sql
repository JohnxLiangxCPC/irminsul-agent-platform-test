-- Publishers need proof of completion, never the task, actor or answer.
ALTER TABLE irminsul.previews ADD UNIQUE (tenant_id,project_id,id,version_id);
CREATE TABLE irminsul.preview_tests (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    preview_id uuid NOT NULL,
    version_id uuid NOT NULL,
    event_id uuid NOT NULL,
    PRIMARY KEY (tenant_id,project_id,preview_id,version_id),
    FOREIGN KEY (tenant_id,project_id,preview_id,version_id)
        REFERENCES irminsul.previews (tenant_id,project_id,id,version_id),
    FOREIGN KEY (tenant_id,project_id,event_id)
        REFERENCES irminsul.preview_activity (tenant_id,project_id,event_id)
);
INSERT INTO irminsul.preview_tests
SELECT DISTINCT ON (a.tenant_id,a.project_id,t.preview_id)
       a.tenant_id,a.project_id,t.preview_id,a.version_id,a.event_id
FROM irminsul.preview_activity a JOIN irminsul.preview_tasks t
  ON (t.tenant_id,t.project_id,t.actor_id,t.platform_task_id)=
     (a.tenant_id,a.project_id,a.subject_id,a.task_id)
WHERE a.kind='run_completed'
ORDER BY a.tenant_id,a.project_id,t.preview_id,a.source_sequence;

ALTER TABLE irminsul.preview_tests ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.preview_tests FORCE ROW LEVEL SECURITY;
GRANT SELECT,INSERT ON irminsul.preview_tests TO irminsul_app;
CREATE POLICY read_test ON irminsul.preview_tests FOR SELECT TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role('publisher'));
CREATE POLICY record_test ON irminsul.preview_tests FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role('runtime')
        AND pg_trigger_depth()>0);
CREATE FUNCTION irminsul.record_preview_test() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO irminsul.preview_tests
    SELECT tenant_id,project_id,preview_id,NEW.version_id,NEW.event_id
      FROM irminsul.preview_tasks WHERE (tenant_id,project_id,actor_id,platform_task_id)=
        (NEW.tenant_id,NEW.project_id,NEW.subject_id,NEW.task_id)
    ON CONFLICT DO NOTHING;
    RETURN NEW;
END
$$;
CREATE TRIGGER record_preview_test AFTER INSERT ON irminsul.preview_activity
    FOR EACH ROW WHEN (NEW.kind='run_completed') EXECUTE FUNCTION irminsul.record_preview_test();

-- Separate the public fixture queue from private registration. Nothing in
-- this migration grants a worker permission to activate or publish a route.
ALTER TABLE irminsul.approvals DROP CONSTRAINT approvals_action_check,
    ADD CHECK ((action='register_private' AND environment='sandbox')
        OR (action='promote_fixture' AND environment='target-fixture'
            AND target='review-public' AND alias='pr-summarizer'));
ALTER TABLE irminsul.deployments ADD COLUMN source_preview uuid,
    ADD FOREIGN KEY (tenant_id,project_id,source_preview,version_id)
        REFERENCES irminsul.preview_tests (tenant_id,project_id,preview_id,version_id),
    ADD CHECK ((environment='target-fixture') = (source_preview IS NOT NULL));
CREATE POLICY approve_fixture ON irminsul.approvals FOR INSERT TO irminsul_app
    WITH CHECK (approved_by=irminsul.actor() AND expires_at>clock_timestamp()
        AND expires_at<=clock_timestamp()+interval '15 minutes' AND action='promote_fixture'
        AND EXISTS (SELECT FROM irminsul.connections WHERE slug='sandbox')
        AND EXISTS (SELECT FROM irminsul.connections WHERE slug='target-fixture'));
CREATE POLICY stage_fixture ON irminsul.deployments FOR INSERT TO irminsul_app
    WITH CHECK (state='pending' AND environment='target-fixture' AND target='review-public'
        AND alias='pr-summarizer' AND manifest->>'action'='promote_fixture'
        AND manifest->>'visibility'='public' AND manifest->>'sourcePreview'=source_preview::text
        AND manifest->>'definitionDigest'=definition_digest AND manifest->>'eligible'='true'
        AND EXISTS (SELECT FROM irminsul.connections WHERE id=connection_id AND slug='target-fixture'));
