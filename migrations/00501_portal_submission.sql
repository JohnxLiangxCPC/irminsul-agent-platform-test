-- The Portal keeps no request body. A caller must supply the same text for
-- explicit replay. Older, unbound rows cannot acquire a replay lease.
ALTER TABLE irminsul.portal_tasks
    ADD COLUMN submission text NOT NULL DEFAULT 'unknown'
        CHECK (submission IN ('pending','accepted','unknown','denied','conflict')),
    ADD COLUMN attempt integer NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    ADD COLUMN lease_until timestamptz,
    ADD COLUMN gateway_binding bytea CHECK (octet_length(gateway_binding)=32);

UPDATE irminsul.portal_tasks SET submission='accepted' WHERE platform_task_id IS NOT NULL;
ALTER TABLE irminsul.portal_tasks
    ADD CHECK ((submission='accepted') = (platform_task_id IS NOT NULL)),
    ADD CHECK ((submission='pending') = (lease_until IS NOT NULL));
CREATE INDEX portal_recent ON irminsul.portal_tasks(tenant_id,project_id,subject_id,submitted_at DESC);

GRANT UPDATE (submission,attempt,lease_until) ON irminsul.portal_tasks TO irminsul_portal;
GRANT INSERT (task_id,attempt) ON irminsul.audit_events TO irminsul_portal;
