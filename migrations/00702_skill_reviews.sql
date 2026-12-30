-- One project grant for independent Skill review. Other roles do not imply it.
ALTER TABLE irminsul.project_roles DROP CONSTRAINT project_roles_role_check,
    ADD CHECK (role IN ('viewer','author','publisher','auditor','delivery','runtime','skill_reviewer'));

ALTER TABLE irminsul.audit_events ADD COLUMN skill_validation text
    CHECK (skill_validation='package-v1');

CREATE TABLE irminsul.skill_submissions (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    id uuid NOT NULL,
    ordinal bigint GENERATED ALWAYS AS IDENTITY,
    name text NOT NULL,
    revision bigint NOT NULL,
    digest text NOT NULL,
    submitted_by text NOT NULL,
    submitted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    contributors text[] NOT NULL,
    PRIMARY KEY (tenant_id,project_id,id),
    UNIQUE (tenant_id,project_id,name,revision),
    FOREIGN KEY (tenant_id,project_id,name,revision) REFERENCES irminsul.skill_candidates,
    FOREIGN KEY (tenant_id,project_id,id) REFERENCES irminsul.outbox DEFERRABLE INITIALLY DEFERRED
);
CREATE INDEX skill_queue_order ON irminsul.skill_submissions (tenant_id,project_id,ordinal);

-- A single immutable outcome closes a submission. An edit and a concurrent
-- decision contend on the same key. Approval needs the later admission transaction.
CREATE TABLE irminsul.skill_reviews (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    submission_id uuid NOT NULL,
    event_id uuid NOT NULL,
    reviewer text NOT NULL,
    decided_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    decision text NOT NULL CHECK (decision IN ('request_changes','reject','superseded')),
    reason text,
    CHECK (CASE WHEN decision='superseded' THEN reason IS NULL
                ELSE reason IS NOT NULL AND reason ~ '[^[:space:]]' AND length(reason)<=1024 END),
    PRIMARY KEY (tenant_id,project_id,submission_id),
    UNIQUE (tenant_id,project_id,event_id),
    FOREIGN KEY (tenant_id,project_id,submission_id) REFERENCES irminsul.skill_submissions,
    FOREIGN KEY (tenant_id,project_id,event_id) REFERENCES irminsul.outbox DEFERRABLE INITIALLY DEFERRED
);

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['skill_submissions','skill_reviews'] LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY',relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY',relation);
        EXECUTE format('GRANT SELECT ON irminsul.%I TO irminsul_app',relation);
        EXECUTE format('CREATE POLICY project_scope ON irminsul.%I AS RESTRICTIVE TO irminsul_app
            USING (irminsul.in_scope(tenant_id,project_id))
            WITH CHECK (irminsul.in_scope(tenant_id,project_id))',relation);
        EXECUTE format('CREATE POLICY read_reviews ON irminsul.%I FOR SELECT TO irminsul_app
            USING (irminsul.has_role(''author'') OR irminsul.has_role(''skill_reviewer''))',relation);
    END LOOP;
END
$$;

GRANT INSERT (tenant_id,project_id,id,name,revision,digest,submitted_by)
    ON irminsul.skill_submissions TO irminsul_app;
GRANT INSERT (tenant_id,project_id,submission_id,event_id,reviewer,decision,reason)
    ON irminsul.skill_reviews TO irminsul_app;
CREATE POLICY submit_skill ON irminsul.skill_submissions FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.has_role('author') AND submitted_by=irminsul.actor());

-- Reviewers see only explicitly submitted bytes, never an intervening draft.
CREATE POLICY read_submitted ON irminsul.skill_candidates FOR SELECT TO irminsul_app
    USING (irminsul.has_role('skill_reviewer') AND EXISTS (
        SELECT FROM irminsul.skill_submissions s WHERE (s.tenant_id,s.project_id,s.name,s.revision,s.digest)
            = (skill_candidates.tenant_id,skill_candidates.project_id,skill_candidates.name,
               skill_candidates.revision,skill_candidates.digest)));

CREATE POLICY decide_skill ON irminsul.skill_reviews FOR INSERT TO irminsul_app
    WITH CHECK (reviewer=irminsul.actor() AND EXISTS (
        SELECT FROM irminsul.skill_submissions s
        WHERE (s.tenant_id,s.project_id,s.id)=(skill_reviews.tenant_id,skill_reviews.project_id,skill_reviews.submission_id)
          AND CASE WHEN skill_reviews.decision='superseded' THEN
              irminsul.has_role('author') AND EXISTS (
                  SELECT FROM irminsul.skill_candidates c
                  WHERE (c.tenant_id,c.project_id,c.name,c.revision)=(s.tenant_id,s.project_id,s.name,s.revision+1)
                    AND c.author=irminsul.actor())
          ELSE irminsul.has_role('skill_reviewer') AND s.submitted_by<>irminsul.actor()
               AND irminsul.actor()<>ALL(s.contributors) END));

-- Resolve the contributor set on the server. A second author saving the same
-- content or importing a replacement cannot make an earlier author independent.
CREATE FUNCTION irminsul.prepare_skill_submission() RETURNS trigger
LANGUAGE plpgsql SET search_path=pg_catalog AS $$
BEGIN
    PERFORM 1 FROM irminsul.skill_drafts d
        WHERE (d.tenant_id,d.project_id,d.name,d.revision)=(NEW.tenant_id,NEW.project_id,NEW.name,NEW.revision)
        FOR UPDATE;
    IF NOT FOUND OR NOT EXISTS (SELECT FROM irminsul.skill_candidates c
        WHERE (c.tenant_id,c.project_id,c.name,c.revision,c.digest)=
              (NEW.tenant_id,NEW.project_id,NEW.name,NEW.revision,NEW.digest)) THEN
        RAISE EXCEPTION 'stale Skill submission' USING ERRCODE='23514';
    END IF;
    SELECT array_agg(DISTINCT author) INTO NEW.contributors FROM irminsul.skill_candidates
        WHERE (tenant_id,project_id,name)=(NEW.tenant_id,NEW.project_id,NEW.name) AND revision<=NEW.revision;
    RETURN NEW;
END
$$;
CREATE TRIGGER prepare_skill_submission BEFORE INSERT ON irminsul.skill_submissions
    FOR EACH ROW EXECUTE FUNCTION irminsul.prepare_skill_submission();

-- AFTER INSERT avoids emitting an event for a losing ON CONFLICT attempt.
CREATE FUNCTION irminsul.record_skill_review() RETURNS trigger
LANGUAGE plpgsql SET search_path=pg_catalog AS $$
DECLARE
    submission uuid;
    event uuid;
    action text;
BEGIN
    IF TG_TABLE_NAME='skill_submissions' THEN
        submission:=NEW.id;
        event:=NEW.id;
        action:='submitted';
    ELSE
        submission:=NEW.submission_id;
        event:=NEW.event_id;
        action:=NEW.decision;
    END IF;
    INSERT INTO irminsul.audit_events
        (tenant_id,project_id,event_id,actor_id,service,event_type,operation_id,reason_code,outcome,
         skill_name,skill_version,skill_revision,skill_digest,skill_source,skill_validation)
    SELECT s.tenant_id,s.project_id,event,irminsul.actor(),'api','skill_review_'||action,submission::text,
        action,'completed',c.name,c.version,c.revision,c.digest,c.source,c.validation
    FROM irminsul.skill_submissions s JOIN irminsul.skill_candidates c
        USING (tenant_id,project_id,name,revision,digest)
    WHERE (s.tenant_id,s.project_id,s.id)=(NEW.tenant_id,NEW.project_id,submission);
    IF NOT FOUND THEN
        RAISE EXCEPTION 'missing Skill review evidence' USING ERRCODE='23514';
    END IF;
    INSERT INTO irminsul.outbox (tenant_id,project_id,event_id)
        VALUES (NEW.tenant_id,NEW.project_id,event);
    RETURN NEW;
END
$$;
CREATE TRIGGER record_skill_submission AFTER INSERT ON irminsul.skill_submissions
    FOR EACH ROW EXECUTE FUNCTION irminsul.record_skill_review();
CREATE TRIGGER record_skill_review AFTER INSERT ON irminsul.skill_reviews
    FOR EACH ROW EXECUTE FUNCTION irminsul.record_skill_review();

CREATE FUNCTION irminsul.supersede_skill_submission() RETURNS trigger
LANGUAGE plpgsql SET search_path=pg_catalog AS $$
BEGIN
    INSERT INTO irminsul.skill_reviews
        (tenant_id,project_id,submission_id,event_id,reviewer,decision)
    SELECT tenant_id,project_id,id,gen_random_uuid(),NEW.author,'superseded'
    FROM irminsul.skill_submissions
    WHERE (tenant_id,project_id,name,revision)=(NEW.tenant_id,NEW.project_id,NEW.name,NEW.revision-1)
    ON CONFLICT (tenant_id,project_id,submission_id) DO NOTHING;
    RETURN NEW;
END
$$;
CREATE TRIGGER supersede_skill_submission AFTER INSERT ON irminsul.skill_candidates
    FOR EACH ROW EXECUTE FUNCTION irminsul.supersede_skill_submission();

CREATE VIEW irminsul.skill_review_history WITH (security_invoker=true) AS
SELECT s.tenant_id,s.project_id,s.id,s.ordinal,s.name,s.revision,s.digest,c.version,c.author,
       c.source,c.validation,(extract(epoch FROM c.recorded_at)*1000000)::bigint AS recorded_at_micros,
       s.submitted_by,(extract(epoch FROM s.submitted_at)*1000000)::bigint AS submitted_at_micros,
       coalesce(r.decision,'pending') AS status,r.reason,
       CASE WHEN r.decision<>'superseded' THEN r.reviewer END AS reviewer,
       (extract(epoch FROM r.decided_at)*1000000)::bigint AS decided_at_micros,
       r.decision IS NULL AND irminsul.has_role('skill_reviewer')
         AND s.submitted_by<>irminsul.actor() AND irminsul.actor()<>ALL(s.contributors) AS eligible
FROM irminsul.skill_submissions s JOIN irminsul.skill_candidates c
    USING (tenant_id,project_id,name,revision,digest)
LEFT JOIN irminsul.skill_reviews r ON (r.tenant_id,r.project_id,r.submission_id)=(s.tenant_id,s.project_id,s.id);
GRANT SELECT ON irminsul.skill_review_history TO irminsul_app;
