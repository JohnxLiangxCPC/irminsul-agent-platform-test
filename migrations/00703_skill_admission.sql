-- A release owns its verified bytes. Both foreign keys to the outbox must
-- be satisfied before approval and its separate admission event can commit.
CREATE TABLE irminsul.skill_releases (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL,
    submission_id uuid NOT NULL,
    approval_event_id uuid NOT NULL,
    name text NOT NULL,
    version text NOT NULL,
    revision bigint NOT NULL,
    content bytea NOT NULL CHECK (octet_length(content) BETWEEN 1 AND 131072),
    digest text NOT NULL CHECK (digest='sha256:'||encode(sha256(content),'hex')),
    validation text NOT NULL CHECK (validation='package-v1'),
    source text NOT NULL,
    author text NOT NULL,
    recorded_at timestamptz NOT NULL,
    reviewer text NOT NULL,
    admitted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,project_id,id),
    UNIQUE (tenant_id,project_id,name,version),
    UNIQUE (tenant_id,project_id,name,revision),
    UNIQUE (tenant_id,project_id,submission_id),
    UNIQUE (tenant_id,project_id,approval_event_id),
    FOREIGN KEY (tenant_id,project_id,submission_id) REFERENCES irminsul.skill_reviews,
    FOREIGN KEY (tenant_id,project_id,approval_event_id) REFERENCES irminsul.skill_reviews(tenant_id,project_id,event_id),
    FOREIGN KEY (tenant_id,project_id,id) REFERENCES irminsul.outbox DEFERRABLE INITIALLY DEFERRED
);
ALTER TABLE irminsul.skill_releases ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.skill_releases FORCE ROW LEVEL SECURITY;
GRANT SELECT ON irminsul.skill_releases TO irminsul_app;
CREATE POLICY project_scope ON irminsul.skill_releases AS RESTRICTIVE TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id));
CREATE POLICY read_registry ON irminsul.skill_releases FOR SELECT TO irminsul_app
    USING (irminsul.has_role('author') OR irminsul.has_role('skill_reviewer') OR irminsul.has_role('publisher'));

ALTER TABLE irminsul.skill_reviews
    DROP CONSTRAINT skill_reviews_decision_check,
    DROP CONSTRAINT skill_reviews_check,
    ADD CHECK (decision IN ('request_changes','reject','superseded','approve')),
    ADD CHECK (CASE WHEN decision IN ('superseded','approve') THEN reason IS NULL
                    ELSE reason IS NOT NULL AND reason ~ '[^[:space:]]' AND length(reason)<=1024 END);
CREATE POLICY approval_only_via_admission ON irminsul.skill_reviews AS RESTRICTIVE FOR INSERT TO irminsul_app
    WITH CHECK (decision<>'approve');

-- The deployment migration owner is also subject to forced row security.
-- SELECT FOR UPDATE/SHARE needs an update policy even though no row changes.
DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['skill_drafts','skill_candidates','skill_submissions',
        'skill_reviews','skill_releases','idempotency_records'] LOOP
        EXECUTE format('CREATE POLICY admission_read ON irminsul.%I FOR SELECT TO CURRENT_USER
                        USING (irminsul.in_scope(tenant_id,project_id))',relation);
    END LOOP;
    FOREACH relation IN ARRAY ARRAY['skill_drafts','skill_submissions','project_roles'] LOOP
        EXECUTE format('CREATE POLICY admission_lock ON irminsul.%I FOR UPDATE TO CURRENT_USER
                        USING (irminsul.in_scope(tenant_id,project_id)) WITH CHECK (false)',relation);
    END LOOP;
    FOREACH relation IN ARRAY ARRAY['skill_reviews','skill_releases','audit_events','outbox'] LOOP
        EXECUTE format('CREATE POLICY admission_write ON irminsul.%I FOR INSERT TO CURRENT_USER
                        WITH CHECK (irminsul.in_scope(tenant_id,project_id))',relation);
    END LOOP;
END
$$;

-- No caller supplies release content, reviewer identity or package metadata.
-- The scoped writer must also enqueue the release event before commit.
CREATE FUNCTION irminsul.admit_skill(sid uuid, expected_revision bigint, expected_digest text,
    approval uuid, release uuid) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
DECLARE
    t text := current_setting('irminsul.tenant',true);
    p text := current_setting('irminsul.project',true);
    who text := irminsul.actor();
    s irminsul.skill_submissions%ROWTYPE;
    c irminsul.skill_candidates%ROWTYPE;
BEGIN
    IF NOT irminsul.has_role('skill_reviewer') THEN RETURN 'forbidden'; END IF;
    -- Take the same head lock as editing and submission, before locking the submission.
    PERFORM 1 FROM irminsul.skill_drafts d JOIN irminsul.skill_submissions x
        USING (tenant_id,project_id,name,revision)
        WHERE (x.tenant_id,x.project_id,x.id)=(t,p,sid) FOR UPDATE OF d;
    IF NOT FOUND THEN RETURN 'stale'; END IF;
    SELECT * INTO s FROM irminsul.skill_submissions
        WHERE (tenant_id,project_id,id)=(t,p,sid) FOR NO KEY UPDATE;
    IF NOT FOUND OR s.revision IS DISTINCT FROM expected_revision OR s.digest IS DISTINCT FROM expected_digest
        OR EXISTS (SELECT FROM irminsul.skill_reviews WHERE (tenant_id,project_id,submission_id)=(t,p,sid))
        THEN RETURN 'stale'; END IF;
    PERFORM 1 FROM irminsul.project_roles
        WHERE (tenant_id,project_id,actor_id,role)=(t,p,who,'skill_reviewer') FOR SHARE;
    IF NOT FOUND OR who=s.submitted_by OR who=ANY(s.contributors) THEN RETURN 'forbidden'; END IF;
    SELECT * INTO c FROM irminsul.skill_candidates
        WHERE (tenant_id,project_id,name,revision,digest)=(t,p,s.name,s.revision,s.digest);
    IF NOT FOUND OR c.author=who OR c.validation<>'package-v1'
        OR c.digest<>'sha256:'||encode(sha256(c.content),'hex')
        OR NOT EXISTS (SELECT FROM irminsul.idempotency_records
            WHERE (tenant_id,project_id,actor_id,action,response_ref)=(t,p,who,'skill_decide',approval::text))
        OR NOT EXISTS (SELECT FROM irminsul.audit_events a JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
            WHERE (a.tenant_id,a.project_id,a.event_id)=(t,p,c.event_id)
              AND a.actor_id=c.author AND a.reason_code='package_validated' AND a.outcome='completed'
              AND (a.skill_name,a.skill_version,a.skill_revision,a.skill_digest)=(c.name,c.version,c.revision,c.digest))
        OR NOT EXISTS (SELECT FROM irminsul.audit_events a JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
            WHERE (a.tenant_id,a.project_id,a.event_id)=(t,p,sid)
              AND a.actor_id=s.submitted_by AND a.event_type='skill_review_submitted' AND a.outcome='completed'
              AND (a.skill_name,a.skill_version,a.skill_revision,a.skill_digest,a.skill_source,a.skill_validation)
                 =(c.name,c.version,c.revision,c.digest,c.source,c.validation))
        THEN RETURN 'incomplete'; END IF;
    IF EXISTS (SELECT FROM irminsul.skill_releases WHERE (tenant_id,project_id,name,version)=(t,p,c.name,c.version))
        THEN RETURN 'reserved'; END IF;
    INSERT INTO irminsul.skill_reviews (tenant_id,project_id,submission_id,event_id,reviewer,decision)
        VALUES (t,p,sid,approval,who,'approve')
        ON CONFLICT (tenant_id,project_id,submission_id) DO NOTHING;
    IF NOT FOUND THEN RETURN 'stale'; END IF;
    INSERT INTO irminsul.skill_releases (tenant_id,project_id,id,submission_id,approval_event_id,name,
        version,revision,content,digest,validation,source,author,recorded_at,reviewer)
        VALUES (t,p,release,sid,approval,c.name,c.version,c.revision,c.content,c.digest,c.validation,
                c.source,c.author,c.recorded_at,who);
    IF NOT FOUND THEN RAISE EXCEPTION 'missing Skill release'; END IF;
    RETURN 'admitted';
END
$$;
REVOKE ALL ON FUNCTION irminsul.admit_skill(uuid,bigint,text,uuid,uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION irminsul.admit_skill(uuid,bigint,text,uuid,uuid) TO irminsul_app;

-- Start a new contributor set only at a release, never at a return or rejection.
CREATE OR REPLACE FUNCTION irminsul.prepare_skill_submission() RETURNS trigger
LANGUAGE plpgsql SET search_path=pg_catalog AS $$
DECLARE baseline bigint;
BEGIN
    PERFORM 1 FROM irminsul.skill_drafts d
        WHERE (d.tenant_id,d.project_id,d.name,d.revision)=(NEW.tenant_id,NEW.project_id,NEW.name,NEW.revision)
        FOR UPDATE;
    IF NOT FOUND OR NOT EXISTS (SELECT FROM irminsul.skill_candidates c
        WHERE (c.tenant_id,c.project_id,c.name,c.revision,c.digest)=
              (NEW.tenant_id,NEW.project_id,NEW.name,NEW.revision,NEW.digest)) THEN
        RAISE EXCEPTION 'stale Skill submission' USING ERRCODE='23514';
    END IF;
    SELECT coalesce(max(revision),0) INTO baseline FROM irminsul.skill_releases
        WHERE (tenant_id,project_id,name)=(NEW.tenant_id,NEW.project_id,NEW.name);
    SELECT array_agg(DISTINCT author) INTO NEW.contributors FROM irminsul.skill_candidates
        WHERE (tenant_id,project_id,name)=(NEW.tenant_id,NEW.project_id,NEW.name)
          AND revision>baseline AND revision<=NEW.revision;
    RETURN NEW;
END
$$;

CREATE VIEW irminsul.skill_release_history WITH (security_invoker=true) AS
SELECT tenant_id,project_id,id,submission_id,approval_event_id,name,version,revision,digest,validation,
       source,author,reviewer,(extract(epoch FROM recorded_at)*1000000)::bigint AS recorded_at_micros,
       (extract(epoch FROM admitted_at)*1000000)::bigint AS admitted_at_micros,
       convert_from(content,'UTF8')::jsonb #>> '{metadata,changeSummary}' AS change_summary
FROM irminsul.skill_releases;
GRANT SELECT ON irminsul.skill_release_history TO irminsul_app;

-- An unrelated outbox UUID must never stand in for the release event, even
-- if a caller invokes the admission function without its normal API wrapper.
CREATE FUNCTION irminsul.verify_skill_admission() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
BEGIN
    IF NOT EXISTS (
        SELECT FROM irminsul.audit_events a JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
         WHERE (a.tenant_id,a.project_id,a.event_id)=(NEW.tenant_id,NEW.project_id,NEW.id)
           AND a.event_type='skill_release_admitted' AND a.service='api' AND a.outcome='completed'
           AND a.reason_code='admitted' AND a.actor_id=NEW.reviewer
           AND a.operation_id=NEW.submission_id::text AND a.release_id=NEW.id::text
           AND (a.skill_name,a.skill_version,a.skill_revision,a.skill_digest,a.skill_source,a.skill_validation)
             =(NEW.name,NEW.version,NEW.revision,NEW.digest,NEW.source,NEW.validation)
    ) THEN
        RAISE EXCEPTION 'missing Skill admission evidence' USING ERRCODE='23514';
    END IF;
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION irminsul.verify_skill_admission() FROM PUBLIC;
CREATE CONSTRAINT TRIGGER verify_skill_admission AFTER INSERT ON irminsul.skill_releases
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION irminsul.verify_skill_admission();
