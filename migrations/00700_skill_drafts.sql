-- The mutable head holds no package content. Candidate revisions are private
-- snapshots. A proposed semantic version can recur until registry admission.
CREATE TABLE irminsul.skill_drafts (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    name text NOT NULL CHECK (name ~ '^[a-z][a-z0-9-]{0,62}$'),
    revision bigint NOT NULL DEFAULT 1 CHECK (revision > 0),
    PRIMARY KEY (tenant_id,project_id,name)
);

CREATE TABLE irminsul.skill_candidates (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    name text NOT NULL,
    revision bigint NOT NULL CHECK (revision > 0),
    version text NOT NULL CHECK (length(version) BETWEEN 1 AND 128
        AND version ~ '^[0-9]+[.][0-9]+[.][0-9]+([-+][0-9A-Za-z.+-]+)?$'),
    content bytea NOT NULL CHECK (octet_length(content) BETWEEN 1 AND 131072),
    digest text NOT NULL CHECK (digest='sha256:'||encode(sha256(content),'hex')),
    author text NOT NULL,
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    event_id uuid NOT NULL,
    PRIMARY KEY (tenant_id,project_id,name,revision),
    UNIQUE (tenant_id,project_id,event_id),
    FOREIGN KEY (tenant_id,project_id,name) REFERENCES irminsul.skill_drafts,
    FOREIGN KEY (tenant_id,project_id,event_id) REFERENCES irminsul.outbox
);

-- Neither an initial insert nor a pointer advance can commit alone.
ALTER TABLE irminsul.skill_drafts ADD FOREIGN KEY (tenant_id,project_id,name,revision)
    REFERENCES irminsul.skill_candidates DEFERRABLE INITIALLY DEFERRED;

CREATE FUNCTION irminsul.advance_skill_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.revision <> OLD.revision + 1 THEN
        RAISE EXCEPTION 'invalid Skill revision transition' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER advance_skill_revision BEFORE UPDATE ON irminsul.skill_drafts
    FOR EACH ROW EXECUTE FUNCTION irminsul.advance_skill_revision();

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['skill_drafts','skill_candidates'] LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY', relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY', relation);
        EXECUTE format('GRANT SELECT ON irminsul.%I TO irminsul_app', relation);
        EXECUTE format('CREATE POLICY project_scope ON irminsul.%I AS RESTRICTIVE TO irminsul_app
            USING (irminsul.in_scope(tenant_id,project_id))
            WITH CHECK (irminsul.in_scope(tenant_id,project_id))', relation);
        EXECUTE format('CREATE POLICY read_staging ON irminsul.%I FOR SELECT TO irminsul_app
            USING (irminsul.has_role(''author''))', relation);
    END LOOP;
END
$$;
GRANT INSERT (tenant_id,project_id,name), UPDATE (revision) ON irminsul.skill_drafts TO irminsul_app;
GRANT INSERT (tenant_id,project_id,name,revision,version,content,digest,author,event_id)
    ON irminsul.skill_candidates TO irminsul_app;
CREATE POLICY start_draft ON irminsul.skill_drafts FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('author') AND revision=1);
CREATE POLICY advance_draft ON irminsul.skill_drafts FOR UPDATE TO irminsul_app
    USING (irminsul.has_role('author')) WITH CHECK (irminsul.has_role('author'));
CREATE POLICY append_candidate ON irminsul.skill_candidates FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('author') AND author=irminsul.actor()
        AND EXISTS (SELECT FROM irminsul.skill_drafts d
            WHERE (d.tenant_id,d.project_id,d.name,d.revision) =
                (skill_candidates.tenant_id,skill_candidates.project_id,skill_candidates.name,skill_candidates.revision)));

ALTER TABLE irminsul.audit_events
    ADD COLUMN skill_name text,
    ADD COLUMN skill_version text,
    ADD COLUMN skill_revision bigint,
    ADD COLUMN skill_digest text,
    ADD COLUMN skill_source text;

-- Run under the restricted writer. A missing audit or outbox insert fails
-- the entire revision, including the head change and idempotency reservation.
CREATE FUNCTION irminsul.record_skill_revision() RETURNS trigger
LANGUAGE plpgsql SET search_path=pg_catalog AS $$
BEGIN
    INSERT INTO irminsul.audit_events
        (tenant_id,project_id,event_id,actor_id,service,event_type,operation_id,
         reason_code,outcome,skill_name,skill_version,skill_revision,skill_digest,skill_source)
    VALUES (NEW.tenant_id,NEW.project_id,NEW.event_id,NEW.author,'api',
        CASE WHEN NEW.revision=1 THEN 'skill_draft_created' ELSE 'skill_draft_revised' END,
        NEW.event_id::text,'package_validated','completed',NEW.name,NEW.version,NEW.revision,NEW.digest,'studio');
    INSERT INTO irminsul.outbox (tenant_id,project_id,event_id)
        VALUES (NEW.tenant_id,NEW.project_id,NEW.event_id);
    RETURN NEW;
END
$$;
CREATE TRIGGER record_skill_revision BEFORE INSERT ON irminsul.skill_candidates
    FOR EACH ROW EXECUTE FUNCTION irminsul.record_skill_revision();
