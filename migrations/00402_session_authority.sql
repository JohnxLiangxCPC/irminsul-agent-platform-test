-- Bind opt-in to both actual grants. Deleting either clears just its pin,
-- even if the same principal is granted access again in that transaction.
-- Old sessions have no provable grant history and start inactive.
ALTER TABLE irminsul.memory_sessions
    ADD COLUMN author_grant text CHECK (author_grant='author'),
    ADD COLUMN connection_grant uuid,
    ADD COLUMN access_current boolean GENERATED ALWAYS AS
        (author_grant IS NOT NULL AND connection_grant IS NOT NULL) STORED,
    ADD FOREIGN KEY (tenant_id,project_id,subject_id,author_grant)
        REFERENCES irminsul.project_roles (tenant_id,project_id,actor_id,role)
        ON DELETE SET NULL (author_grant),
    ADD FOREIGN KEY (tenant_id,project_id,subject_id,connection_grant)
        REFERENCES irminsul.connection_grants (tenant_id,project_id,actor_id,connection_id)
        ON DELETE SET NULL (connection_grant);
CREATE INDEX session_grants ON irminsul.memory_sessions (tenant_id,project_id,subject_id);
GRANT INSERT (author_grant,connection_grant) ON irminsul.memory_sessions TO irminsul_app;
CREATE POLICY require_grants ON irminsul.memory_sessions AS RESTRICTIVE FOR INSERT TO irminsul_app
    WITH CHECK (author_grant IS NOT NULL AND EXISTS (
        SELECT FROM irminsul.connections c
        WHERE (c.tenant_id,c.project_id,c.id,c.slug)=
              (memory_sessions.tenant_id,memory_sessions.project_id,memory_sessions.connection_grant,'sandbox')
    ));

CREATE POLICY require_active_session ON irminsul.memory_bindings AS RESTRICTIVE FOR INSERT TO irminsul_app
    WITH CHECK (EXISTS (SELECT FROM irminsul.memory_sessions s WHERE
        (s.tenant_id,s.project_id,s.id)=(memory_bindings.tenant_id,memory_bindings.project_id,memory_bindings.session_id)
        AND s.access_current));
-- Allow the owner to revalidate references before and after fetching a
-- result. Only runtime has a policy granting access to the turn payloads.
CREATE POLICY own_bindings ON irminsul.memory_bindings FOR SELECT TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role('author')
        AND EXISTS (SELECT FROM irminsul.memory_sessions s WHERE
            (s.tenant_id,s.project_id,s.id,s.subject_id)=
            (memory_bindings.tenant_id,memory_bindings.project_id,memory_bindings.session_id,irminsul.actor())));

ALTER POLICY current_memory ON irminsul.memory_turns USING (
    irminsul.pending_erasure(tenant_id,project_id,session_id,generation) OR EXISTS (
        SELECT FROM irminsul.memory_sessions s
        WHERE (s.tenant_id,s.project_id,s.id,s.generation)=
              (memory_turns.tenant_id,memory_turns.project_id,memory_turns.session_id,memory_turns.generation)
          AND s.id::text=current_setting('irminsul.session',true)
          AND s.subject_id=current_setting('irminsul.subject',true)
          AND s.access_current AND s.revoked_at IS NULL AND s.expires_at>clock_timestamp()
          AND s.last_active+make_interval(secs=>s.idle_seconds)>clock_timestamp()
    )
);

CREATE OR REPLACE FUNCTION irminsul.memory_current(t text,p text,r uuid) RETURNS boolean LANGUAGE sql AS $$
    SELECT NOT EXISTS (
        SELECT FROM irminsul.memory_bindings b JOIN irminsul.memory_sessions s
          ON (s.tenant_id,s.project_id,s.id)=(b.tenant_id,b.project_id,b.session_id)
        WHERE (b.tenant_id,b.project_id,b.run_id)=(t,p,r)
          AND (NOT s.access_current OR s.generation<>b.generation OR s.revoked_at IS NOT NULL OR s.expires_at<=clock_timestamp()
            OR s.last_active+make_interval(secs=>s.idle_seconds)<=clock_timestamp()
            OR EXISTS (SELECT FROM unnest(array_append(b.dependencies,r)) src WHERE NOT EXISTS (
              SELECT FROM irminsul.memory_bindings grant_row WHERE
                (grant_row.tenant_id,grant_row.project_id,grant_row.session_id,grant_row.generation,grant_row.run_id)=
                (t,p,s.id,s.generation,src) AND grant_row.revoked_at IS NULL AND grant_row.valid_until>clock_timestamp()
            )))
    )
$$;

-- Offline reconciliation can remove a pin in a restored copy, but cannot
-- restore authority to any existing handle.
GRANT UPDATE (author_grant) ON irminsul.memory_sessions TO irminsul_app;
CREATE FUNCTION irminsul.prevent_repin() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'session requires fresh opt-in';
END
$$;
CREATE TRIGGER prevent_repin BEFORE UPDATE OF author_grant ON irminsul.memory_sessions
    FOR EACH ROW WHEN (NEW.author_grant IS NOT NULL) EXECUTE FUNCTION irminsul.prevent_repin();

-- A connection can leave the sandbox without deleting the grant row.
CREATE FUNCTION irminsul.unbind_sandbox() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE irminsul.memory_sessions SET connection_grant=NULL
    WHERE (tenant_id,project_id,connection_grant)=(OLD.tenant_id,OLD.project_id,OLD.id);
    RETURN NEW;
END
$$;
CREATE TRIGGER unbind_sandbox AFTER UPDATE OF slug ON irminsul.connections
    FOR EACH ROW WHEN (OLD.slug='sandbox' AND NEW.slug<>OLD.slug)
    EXECUTE FUNCTION irminsul.unbind_sandbox();
