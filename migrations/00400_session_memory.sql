-- Session issuance and binding are separate from runtime access. The
-- restricted runtime cannot mint a verified end-user or context mapping.
CREATE TABLE irminsul.memory_sessions (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    audit_ref uuid NOT NULL DEFAULT gen_random_uuid(),
    subject_id text NOT NULL CHECK (length(subject_id) BETWEEN 1 AND 128),
    environment text NOT NULL CHECK (environment='sandbox'),
    version_id uuid NOT NULL,
    generation bigint NOT NULL DEFAULT 1 CHECK (generation > 0),
    max_turns integer NOT NULL DEFAULT 6 CHECK (max_turns BETWEEN 1 AND 6),
    max_tokens integer NOT NULL DEFAULT 2048 CHECK (max_tokens BETWEEN 1 AND 2048),
    idle_seconds integer NOT NULL DEFAULT 86400 CHECK (idle_seconds BETWEEN 1 AND 86400),
    created_at timestamptz NOT NULL DEFAULT now(),
    last_active timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL DEFAULT now() + interval '168 hours',
    revoked_at timestamptz,
    writer uuid,
    epoch bigint,
    lease_until timestamptz,
    PRIMARY KEY (tenant_id,project_id,id),
    FOREIGN KEY (tenant_id,project_id,version_id)
        REFERENCES irminsul.versions (tenant_id,project_id,id),
    FOREIGN KEY (tenant_id,project_id,writer)
        REFERENCES irminsul.runs (tenant_id,project_id,id),
    CHECK (expires_at > created_at AND expires_at <= created_at + interval '168 hours'),
    CHECK (num_nonnulls(writer,epoch,lease_until) IN (0,3))
);
CREATE INDEX memory_expiry ON irminsul.memory_sessions (tenant_id,project_id,expires_at)
    WHERE revoked_at IS NULL;
CREATE INDEX memory_idle ON irminsul.memory_sessions (tenant_id,project_id,last_active)
    WHERE revoked_at IS NULL;

-- The trusted issuer confirms a specific admitted task and generation. A
-- previous generation's mapping never authorizes a post-reset request.
CREATE TABLE irminsul.memory_bindings (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    session_id uuid NOT NULL,
    generation bigint NOT NULL CHECK (generation > 0),
    run_id uuid NOT NULL,
    valid_until timestamptz NOT NULL,
    dependencies uuid[] NOT NULL DEFAULT '{}' CHECK (cardinality(dependencies) <= 256),
    revoked_at timestamptz,
    PRIMARY KEY (tenant_id,project_id,run_id),
    UNIQUE (tenant_id,project_id,session_id,generation,run_id),
    FOREIGN KEY (tenant_id,project_id,session_id)
        REFERENCES irminsul.memory_sessions (tenant_id,project_id,id),
    FOREIGN KEY (tenant_id,project_id,run_id)
        REFERENCES irminsul.runs (tenant_id,project_id,id)
);

CREATE TABLE irminsul.memory_turns (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    session_id uuid NOT NULL,
    generation bigint NOT NULL,
    run_id uuid NOT NULL,
    ordinal bigint GENERATED ALWAYS AS IDENTITY,
    sources uuid[] NOT NULL CHECK (cardinality(sources) <= 256),
    nonce bytea NOT NULL CHECK (octet_length(nonce)=12),
    ciphertext bytea NOT NULL CHECK (octet_length(ciphertext) BETWEEN 17 AND 65536),
    PRIMARY KEY (tenant_id,project_id,run_id),
    FOREIGN KEY (tenant_id,project_id,session_id,generation,run_id)
        REFERENCES irminsul.memory_bindings (tenant_id,project_id,session_id,generation,run_id)
);
CREATE INDEX memory_recent ON irminsul.memory_turns (tenant_id,project_id,session_id,generation,ordinal DESC);

CREATE TABLE irminsul.deletion_markers (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    session_id uuid NOT NULL,
    generation bigint NOT NULL,
    action text NOT NULL CHECK (action IN ('memory_reset','memory_forget','memory_expire')),
    requested_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    erased_at timestamptz,
    PRIMARY KEY (tenant_id,project_id,session_id,generation),
    FOREIGN KEY (tenant_id,project_id,session_id)
        REFERENCES irminsul.memory_sessions (tenant_id,project_id,id)
);
CREATE INDEX memory_erasure ON irminsul.deletion_markers (tenant_id,project_id,requested_at)
    WHERE erased_at IS NULL;

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['memory_sessions','memory_bindings','memory_turns','deletion_markers'] LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY', relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY', relation);
        EXECUTE format('CREATE POLICY memory_scope ON irminsul.%I TO irminsul_app
            USING (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role(''runtime''))
            WITH CHECK (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role(''runtime''))', relation);
    END LOOP;
END
$$;
CREATE POLICY current_memory ON irminsul.memory_turns AS RESTRICTIVE TO irminsul_app
    USING (EXISTS (
        SELECT FROM irminsul.memory_sessions s
        WHERE (s.tenant_id,s.project_id,s.id,s.generation)=
              (memory_turns.tenant_id,memory_turns.project_id,memory_turns.session_id,memory_turns.generation)
          AND s.id::text=current_setting('irminsul.session',true)
          AND s.subject_id=current_setting('irminsul.subject',true)
          AND s.revoked_at IS NULL AND s.expires_at>clock_timestamp()
          AND s.last_active+make_interval(secs=>s.idle_seconds)>clock_timestamp()
    ));
GRANT SELECT ON irminsul.memory_sessions, irminsul.memory_bindings,
    irminsul.memory_turns, irminsul.deletion_markers TO irminsul_app;
GRANT INSERT ON irminsul.memory_turns, irminsul.deletion_markers TO irminsul_app;
-- Preserve every run's source references across lease renewals and handoffs.
GRANT UPDATE (dependencies) ON irminsul.memory_bindings TO irminsul_app;
GRANT UPDATE (writer,epoch,lease_until,generation,last_active,revoked_at)
    ON irminsul.memory_sessions TO irminsul_app;

ALTER TABLE irminsul.audit_events ADD COLUMN memory_ref uuid,
    ADD COLUMN memory_policy text, ADD COLUMN turn_count integer CHECK (turn_count >= 0);
