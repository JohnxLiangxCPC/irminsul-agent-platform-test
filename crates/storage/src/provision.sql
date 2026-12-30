-- Run only on the isolated database, under the migration connection lock.
GRANT SELECT (version, success, checksum) ON public._sqlx_migrations TO irminsul_app, irminsul_portal;
-- These temporary insert policies exist only in this transaction. Repeated
-- startup never changes a disabled membership or replaces a subject.
CREATE POLICY bootstrap ON irminsul.project_roles FOR INSERT TO irminsul_migrator WITH CHECK (true);
CREATE POLICY bootstrap ON irminsul.portal_subjects FOR INSERT TO irminsul_migrator WITH CHECK (true);
CREATE POLICY bootstrap ON irminsul.portal_memberships FOR INSERT TO irminsul_migrator WITH CHECK (true);
INSERT INTO irminsul.project_roles VALUES
 ('demo','review','author','author'), ('demo','review','publisher','publisher'),
 ('demo','review','agent-runtime','runtime') ON CONFLICT DO NOTHING;
INSERT INTO irminsul.portal_subjects(id,issuer,external_subject) VALUES
 ('00000000-0000-4000-8000-000000000037','https://idp.localhost:8310','user-portal'),
 ('00000000-0000-4000-8000-000000000038','https://idp.localhost:8310','user-studio')
 ON CONFLICT DO NOTHING;
INSERT INTO irminsul.portal_memberships(tenant_id,project_id,subject_id,site,display_name,studio_actor)
 VALUES ('demo','review','00000000-0000-4000-8000-000000000037','portal','Portal tester',NULL),
        ('demo','review','00000000-0000-4000-8000-000000000038','studio','Studio tester','author')
 ON CONFLICT DO NOTHING;
DROP POLICY bootstrap ON irminsul.project_roles;
DROP POLICY bootstrap ON irminsul.portal_subjects;
DROP POLICY bootstrap ON irminsul.portal_memberships;
-- Pin the isolated route to version 1. Rust verifies the exact compiled
-- bytes and ID on every startup, including a volume that already exists.
CREATE POLICY bootstrap ON irminsul.agents TO irminsul_migrator USING (true);
CREATE POLICY bootstrap ON irminsul.versions TO irminsul_migrator USING (true);
INSERT INTO irminsul.agents (tenant_id,project_id,slug)
 VALUES ('demo','review','pr-summarizer') ON CONFLICT DO NOTHING;
