-- Provision irminsul_portal separately. Neither website can grant access.
GRANT USAGE ON SCHEMA irminsul TO irminsul_portal;

CREATE TABLE irminsul.portal_subjects (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    issuer text NOT NULL CHECK (issuer <> ''),
    external_subject text NOT NULL CHECK (external_subject <> ''),
    UNIQUE (issuer, external_subject)
);
CREATE TABLE irminsul.portal_memberships (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    subject_id uuid NOT NULL REFERENCES irminsul.portal_subjects,
    site text NOT NULL CHECK (site IN ('portal','studio')),
    display_name text NOT NULL CHECK (btrim(display_name) <> ''),
    studio_actor text,
    active boolean NOT NULL DEFAULT true,
    CHECK ((site='portal' AND studio_actor IS NULL) OR
           (site='studio' AND studio_actor IS NOT NULL AND btrim(studio_actor) <> '')),
    PRIMARY KEY (tenant_id, project_id, subject_id, site)
);
CREATE TABLE irminsul.portal_sessions (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    subject_id uuid NOT NULL,
    site text NOT NULL,
    token_hash bytea NOT NULL CHECK (octet_length(token_hash)=32),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_seen timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (site, token_hash),
    FOREIGN KEY (tenant_id, project_id, subject_id, site)
        REFERENCES irminsul.portal_memberships ON DELETE CASCADE
);
CREATE INDEX portal_session_expiry ON irminsul.portal_sessions(last_seen);
-- Provisioning can suspend a member without deleting their task references.
-- A changed mapping must never reassign an already-open browser session.
CREATE FUNCTION irminsul.close_web_sessions() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM irminsul.portal_sessions WHERE tenant_id=OLD.tenant_id
        AND project_id=OLD.project_id AND site=OLD.site AND subject_id=OLD.subject_id;
    RETURN NEW;
END
$$;
CREATE TRIGGER close_web_sessions BEFORE UPDATE OF active,studio_actor ON irminsul.portal_memberships
    FOR EACH ROW EXECUTE FUNCTION irminsul.close_web_sessions();

CREATE TABLE irminsul.portal_favorites (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    subject_id uuid NOT NULL,
    site text NOT NULL DEFAULT 'portal' CHECK (site='portal'),
    agent_id text NOT NULL CHECK (agent_id <> ''),
    PRIMARY KEY (tenant_id, project_id, subject_id, agent_id),
    FOREIGN KEY (tenant_id, project_id, subject_id, site)
        REFERENCES irminsul.portal_memberships ON DELETE CASCADE
);
-- Retain opaque references and the fingerprint only, never the prompt or answer.
CREATE TABLE irminsul.portal_tasks (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    subject_id uuid NOT NULL,
    site text NOT NULL DEFAULT 'portal' CHECK (site='portal'),
    ref uuid NOT NULL DEFAULT gen_random_uuid(),
    action text NOT NULL DEFAULT 'submit' CHECK (action <> ''),
    request_key text NOT NULL CHECK (request_key <> ''),
    fingerprint bytea NOT NULL CHECK (octet_length(fingerprint)=32),
    agent_id text NOT NULL CHECK (agent_id <> ''),
    platform_task_id text,
    submitted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, project_id, subject_id, ref),
    UNIQUE (tenant_id, project_id, subject_id, action, request_key),
    UNIQUE (tenant_id, project_id, platform_task_id),
    FOREIGN KEY (tenant_id, project_id, subject_id, site)
        REFERENCES irminsul.portal_memberships
);
-- Unauthenticated failures have no trusted project actor. Only the security
-- operator may read this stream. No request URLs or provider payloads.
CREATE TABLE irminsul.sign_in_failures (
    request_id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    site text NOT NULL,
    reason text NOT NULL CHECK (reason IN ('login','callback','origin','session','csrf','access'))
);

CREATE FUNCTION irminsul.web_site(s text) RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT CASE s WHEN 'portal' THEN current_user='irminsul_portal'
                  WHEN 'studio' THEN current_user='irminsul_app' ELSE false END
$$;

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['portal_subjects','portal_memberships','portal_sessions',
                                     'portal_tasks','portal_favorites','sign_in_failures'] LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY', relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY', relation);
    END LOOP;
    FOREACH relation IN ARRAY ARRAY['portal_favorites','portal_tasks'] LOOP
        EXECUTE format('CREATE POLICY owner_access ON irminsul.%I TO irminsul_portal
            USING (irminsul.in_scope(tenant_id,project_id) AND subject_id::text=irminsul.actor()
                   AND EXISTS (SELECT FROM irminsul.portal_memberships))
            WITH CHECK (irminsul.in_scope(tenant_id,project_id) AND subject_id::text=irminsul.actor()
                   AND EXISTS (SELECT FROM irminsul.portal_memberships))', relation);
    END LOOP;
END
$$;

GRANT SELECT ON irminsul.portal_subjects, irminsul.portal_memberships TO irminsul_portal, irminsul_app;
CREATE POLICY exact_identity ON irminsul.portal_subjects FOR SELECT TO irminsul_portal, irminsul_app
    USING (issuer=current_setting('irminsul.issuer',true)
           AND external_subject=current_setting('irminsul.subject',true));
CREATE POLICY membership ON irminsul.portal_memberships FOR SELECT TO irminsul_portal, irminsul_app
    USING (active AND irminsul.web_site(site) AND irminsul.in_scope(tenant_id,project_id)
           AND subject_id::text=irminsul.actor());

GRANT SELECT, INSERT (tenant_id,project_id,subject_id,site,token_hash), UPDATE (last_seen), DELETE
    ON irminsul.portal_sessions TO irminsul_portal, irminsul_app;
CREATE POLICY session_key ON irminsul.portal_sessions TO irminsul_portal, irminsul_app
    USING (irminsul.web_site(site)
        AND tenant_id=current_setting('irminsul.tenant',true)
        AND project_id=current_setting('irminsul.project',true)
        AND token_hash=decode(current_setting('irminsul.session_hash',true),'hex'))
    WITH CHECK (irminsul.web_site(site) AND irminsul.in_scope(tenant_id,project_id)
        AND subject_id::text=irminsul.actor()
        AND EXISTS (SELECT FROM irminsul.portal_memberships)
        AND token_hash=decode(current_setting('irminsul.session_hash',true),'hex'));

GRANT SELECT, INSERT, DELETE ON irminsul.portal_favorites TO irminsul_portal;
GRANT SELECT, INSERT, UPDATE (platform_task_id) ON irminsul.portal_tasks TO irminsul_portal;
GRANT INSERT (site,reason) ON irminsul.sign_in_failures TO irminsul_portal, irminsul_app;
CREATE POLICY rejection ON irminsul.sign_in_failures FOR INSERT TO irminsul_portal, irminsul_app
    WITH CHECK (irminsul.web_site(site));

GRANT INSERT (tenant_id, project_id, event_id, actor_id, service, event_type, reason_code, outcome, operation_id)
    ON irminsul.audit_events TO irminsul_portal;
GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_portal;
CREATE POLICY portal_event ON irminsul.audit_events FOR INSERT TO irminsul_portal
    WITH CHECK (irminsul.in_scope(tenant_id,project_id) AND actor_id=irminsul.actor()
        AND service='portal' AND EXISTS (SELECT FROM irminsul.portal_memberships));
CREATE POLICY portal_enqueue ON irminsul.outbox FOR INSERT TO irminsul_portal
    WITH CHECK (irminsul.in_scope(tenant_id,project_id)
        AND EXISTS (SELECT FROM irminsul.portal_memberships));
