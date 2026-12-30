-- Only the verified Studio principal can choose a sandbox session. An
-- admission signed by the gateway and a matching receipt must both exist.
ALTER TABLE irminsul.preview_tasks
    ADD COLUMN session_id uuid,
    ADD COLUMN generation bigint,
    ADD CHECK ((session_id IS NULL) = (generation IS NULL)),
    ADD FOREIGN KEY (tenant_id,project_id,session_id)
        REFERENCES irminsul.memory_sessions (tenant_id,project_id,id);
CREATE POLICY runtime_receipts ON irminsul.preview_tasks FOR SELECT TO irminsul_app
    USING (irminsul.has_role('runtime'));

ALTER TABLE irminsul.deletion_markers
    ADD COLUMN receipt uuid NOT NULL DEFAULT gen_random_uuid(),
    ADD UNIQUE (tenant_id,project_id,receipt);

-- 00400 granted the runtime no INSERT on sessions or bindings. Preserve
-- this boundary when granting the shared application login new privileges.
CREATE POLICY own_sessions ON irminsul.memory_sessions TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role('author')
           AND subject_id=irminsul.actor());
CREATE POLICY issue_session ON irminsul.memory_sessions AS RESTRICTIVE FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('author') AND subject_id=irminsul.actor()
        AND EXISTS (SELECT FROM irminsul.versions v
            WHERE (v.tenant_id,v.project_id,v.id)=(memory_sessions.tenant_id,memory_sessions.project_id,memory_sessions.version_id)
              AND v.content #>> '{agent,spec,memory,mode}'='session'));
GRANT INSERT (tenant_id,project_id,id,subject_id,environment,version_id)
    ON irminsul.memory_sessions TO irminsul_app;

CREATE POLICY owner_receipts ON irminsul.deletion_markers TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role('author')
       AND EXISTS (SELECT FROM irminsul.memory_sessions s WHERE
            (s.tenant_id,s.project_id,s.id,s.subject_id)=
            (deletion_markers.tenant_id,deletion_markers.project_id,deletion_markers.session_id,irminsul.actor())));
CREATE POLICY cleanup_only ON irminsul.deletion_markers AS RESTRICTIVE FOR UPDATE TO irminsul_app
    USING (irminsul.has_role('runtime'));
GRANT UPDATE (erased_at) ON irminsul.deletion_markers TO irminsul_app;

GRANT INSERT (tenant_id,project_id,session_id,generation,run_id,valid_until)
    ON irminsul.memory_bindings TO irminsul_app;
CREATE POLICY studio_bind ON irminsul.memory_bindings FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role('author'));
CREATE POLICY confirmed_task ON irminsul.memory_bindings AS RESTRICTIVE FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('author') AND EXISTS (
        SELECT FROM irminsul.preview_activity a
        JOIN irminsul.preview_tasks t ON (t.tenant_id,t.project_id,t.actor_id,t.platform_task_id)=
            (a.tenant_id,a.project_id,a.subject_id,a.task_id)
        JOIN irminsul.memory_sessions s ON (s.tenant_id,s.project_id,s.id,s.generation,s.subject_id,s.version_id)=
            (t.tenant_id,t.project_id,t.session_id,t.generation,t.actor_id,a.version_id)
        WHERE a.kind='task_admitted' AND a.subject_id=irminsul.actor()
          AND (a.tenant_id,a.project_id,a.run_id,s.id,s.generation)=
            (memory_bindings.tenant_id,memory_bindings.project_id,memory_bindings.run_id,
             memory_bindings.session_id,memory_bindings.generation)
          AND s.revoked_at IS NULL AND memory_bindings.valid_until<=s.expires_at
    ));

-- Recheck the admitted run and its dependencies at the transport and
-- terminal boundaries. A task-only run has no binding.
CREATE FUNCTION irminsul.memory_current(t text,p text,r uuid) RETURNS boolean LANGUAGE sql AS $$
    SELECT NOT EXISTS (
        SELECT FROM irminsul.memory_bindings b JOIN irminsul.memory_sessions s
          ON (s.tenant_id,s.project_id,s.id)=(b.tenant_id,b.project_id,b.session_id)
        WHERE (b.tenant_id,b.project_id,b.run_id)=(t,p,r)
          AND (s.generation<>b.generation OR s.revoked_at IS NOT NULL OR s.expires_at<=clock_timestamp()
            OR s.last_active+make_interval(secs=>s.idle_seconds)<=clock_timestamp()
            OR EXISTS (SELECT FROM unnest(array_append(b.dependencies,r)) src WHERE NOT EXISTS (
              SELECT FROM irminsul.memory_bindings grant_row WHERE
                (grant_row.tenant_id,grant_row.project_id,grant_row.session_id,grant_row.generation,grant_row.run_id)=
                (t,p,s.id,s.generation,src) AND grant_row.revoked_at IS NULL AND grant_row.valid_until>clock_timestamp()
            )))
    )
$$;

-- Erase only generations already invalidated by a durable marker. Ordinary
-- reads still require the transaction-local owner and current generation.
CREATE FUNCTION irminsul.pending_erasure(t text,p text,h uuid,g bigint) RETURNS boolean LANGUAGE sql AS $$
    SELECT irminsul.has_role('runtime') AND irminsul.in_scope(t,p)
       AND current_setting('irminsul.cleanup',true)='on'
       AND EXISTS (SELECT FROM irminsul.deletion_markers d JOIN irminsul.memory_sessions s
         ON (s.tenant_id,s.project_id,s.id)=(d.tenant_id,d.project_id,d.session_id)
         WHERE (d.tenant_id,d.project_id,d.session_id,d.generation)=(t,p,h,g)
           AND d.erased_at IS NULL AND s.generation>g)
$$;
ALTER POLICY current_memory ON irminsul.memory_turns USING (
    irminsul.pending_erasure(tenant_id,project_id,session_id,generation) OR EXISTS (
        SELECT FROM irminsul.memory_sessions s
        WHERE (s.tenant_id,s.project_id,s.id,s.generation)=
              (memory_turns.tenant_id,memory_turns.project_id,memory_turns.session_id,memory_turns.generation)
          AND s.id::text=current_setting('irminsul.session',true)
          AND s.subject_id=current_setting('irminsul.subject',true)
          AND s.revoked_at IS NULL AND s.expires_at>clock_timestamp()
          AND s.last_active+make_interval(secs=>s.idle_seconds)>clock_timestamp()
    )
);
GRANT DELETE ON irminsul.memory_turns,irminsul.checkpoints TO irminsul_app;
CREATE POLICY erase_turns ON irminsul.memory_turns AS RESTRICTIVE FOR DELETE TO irminsul_app
    USING (irminsul.pending_erasure(tenant_id,project_id,session_id,generation));
CREATE POLICY erase_payload ON irminsul.checkpoints AS RESTRICTIVE FOR DELETE TO irminsul_app
    USING (EXISTS (SELECT FROM irminsul.memory_bindings b WHERE
        (b.tenant_id,b.project_id,b.run_id)=(checkpoints.tenant_id,checkpoints.project_id,checkpoints.run_id)
        AND irminsul.pending_erasure(b.tenant_id,b.project_id,b.session_id,b.generation)));

-- Restore can shorten a source grant but cannot reinstate it.
GRANT UPDATE (revoked_at) ON irminsul.memory_bindings TO irminsul_app;
CREATE FUNCTION irminsul.block_reinstatement() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.revoked_at IS NULL OR NEW.revoked_at>clock_timestamp() THEN
        RAISE EXCEPTION 'invalid revocation';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER prevent_reinstatement BEFORE UPDATE OF revoked_at ON irminsul.memory_bindings
    FOR EACH ROW WHEN (current_user='irminsul_app') EXECUTE FUNCTION irminsul.block_reinstatement();
