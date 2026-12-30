ALTER TABLE irminsul.project_roles DROP CONSTRAINT project_roles_role_check,
    ADD CHECK (role IN ('viewer','author','publisher','auditor','delivery','runtime','skill_reviewer','skill_maintainer'));

-- The only status transition is a single append. No application role can
-- read the reason or modify either the transition or the original release.
CREATE TABLE irminsul.skill_revocations (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    release_id uuid NOT NULL,
    event_id uuid NOT NULL,
    maintainer text NOT NULL,
    reason text NOT NULL CHECK (reason ~ '[^[:space:]]' AND length(reason)<=1024),
    revoked_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,project_id,release_id),
    UNIQUE (tenant_id,project_id,event_id),
    FOREIGN KEY (tenant_id,project_id,release_id) REFERENCES irminsul.skill_releases,
    FOREIGN KEY (tenant_id,project_id,event_id) REFERENCES irminsul.outbox
);

-- Only a trusted consumer freezer may create a pin. There is deliberately
-- no general INSERT grant or input path for consumer metadata.
CREATE TABLE irminsul.skill_bindings (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    release_id uuid NOT NULL,
    ordinal bigint GENERATED ALWAYS AS IDENTITY,
    kind text NOT NULL CHECK (kind IN ('agent','workflow')),
    consumer_version_id uuid NOT NULL,
    consumer_name text NOT NULL CHECK (consumer_name<>''),
    owner_id text NOT NULL CHECK (owner_id<>''),
    agent_version_id uuid GENERATED ALWAYS AS
        (CASE WHEN kind='agent' THEN consumer_version_id END) STORED,
    PRIMARY KEY (tenant_id,project_id,release_id,kind,consumer_version_id),
    UNIQUE (tenant_id,project_id,ordinal),
    FOREIGN KEY (tenant_id,project_id,release_id) REFERENCES irminsul.skill_releases,
    FOREIGN KEY (tenant_id,project_id,agent_version_id) REFERENCES irminsul.versions
);
CREATE INDEX skill_consumer ON irminsul.skill_bindings (tenant_id,project_id,kind,consumer_version_id);
CREATE INDEX skill_deployments ON irminsul.deployments (tenant_id,project_id,version_id);
CREATE INDEX skill_events ON irminsul.audit_events (tenant_id,project_id,source_sequence)
    WHERE starts_with(event_type,'skill_');

DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['skill_revocations','skill_bindings'] LOOP
        EXECUTE format('ALTER TABLE irminsul.%I ENABLE ROW LEVEL SECURITY',relation);
        EXECUTE format('ALTER TABLE irminsul.%I FORCE ROW LEVEL SECURITY',relation);
        EXECUTE format('CREATE POLICY write_status ON irminsul.%I FOR INSERT TO CURRENT_USER
                        WITH CHECK (irminsul.in_scope(tenant_id,project_id))',relation);
    END LOOP;
    FOREACH relation IN ARRAY ARRAY['skill_revocations','skill_bindings','deployments'] LOOP
        EXECUTE format('CREATE POLICY impact_read ON irminsul.%I FOR SELECT TO CURRENT_USER
                        USING (irminsul.in_scope(tenant_id,project_id))',relation);
    END LOOP;
END
$$;

-- Keep only the keys needed by the contributor boundary, reserved version
-- check and approval replay. Bytes are available through the active view.
REVOKE SELECT ON irminsul.skill_releases FROM irminsul_app;
GRANT SELECT (tenant_id,project_id,id,approval_event_id,reviewer,name,version,revision)
    ON irminsul.skill_releases TO irminsul_app;
ALTER POLICY read_registry ON irminsul.skill_releases
    USING (irminsul.has_role('author') OR irminsul.has_role('skill_reviewer'));

-- Owner views must check scope and permission explicitly, even when the
-- migration owner bypasses RLS. No caller visibility filter hides a revocation.
CREATE VIEW irminsul.skill_release_status WITH (security_barrier=true) AS
SELECT r.tenant_id,r.project_id,r.name,r.version,r.id AS release_id,r.digest,
       x.event_id AS revocation_id,
       x.event_id IS NULL AND irminsul.has_role('skill_maintainer') AS can_revoke
FROM irminsul.skill_releases r LEFT JOIN irminsul.skill_revocations x
 ON (r.tenant_id,r.project_id,r.id)=(x.tenant_id,x.project_id,x.release_id)
WHERE irminsul.in_scope(r.tenant_id,r.project_id)
  AND (irminsul.has_role('skill_maintainer') OR irminsul.has_role('auditor')
       OR (x.event_id IS NULL AND (irminsul.has_role('author') OR irminsul.has_role('skill_reviewer')
                                   OR irminsul.has_role('publisher'))));

CREATE OR REPLACE VIEW irminsul.skill_release_history WITH (security_invoker=false,security_barrier=true) AS
SELECT r.tenant_id,r.project_id,r.id,r.submission_id,r.approval_event_id,r.name,r.version,r.revision,
       r.digest,r.validation,r.source,r.author,r.reviewer,
       (extract(epoch FROM r.recorded_at)*1000000)::bigint AS recorded_at_micros,
       (extract(epoch FROM r.admitted_at)*1000000)::bigint AS admitted_at_micros,
       convert_from(r.content,'UTF8')::jsonb #>> '{metadata,changeSummary}' AS change_summary,r.content
FROM irminsul.skill_releases r JOIN irminsul.skill_release_status s
 ON (r.tenant_id,r.project_id,r.id)=(s.tenant_id,s.project_id,s.release_id)
WHERE s.revocation_id IS NULL AND (irminsul.has_role('skill_maintainer') OR irminsul.has_role('author')
       OR irminsul.has_role('skill_reviewer') OR irminsul.has_role('publisher'));

CREATE VIEW irminsul.skill_impact WITH (security_barrier=true) AS
SELECT b.tenant_id,b.project_id,b.release_id,b.ordinal,b.kind,b.consumer_version_id,b.consumer_name,b.owner_id,
       ARRAY(SELECT d.id FROM irminsul.deployments d
             WHERE (d.tenant_id,d.project_id,d.version_id)=(b.tenant_id,b.project_id,b.agent_version_id)
             ORDER BY d.id) AS deployment_ids
FROM irminsul.skill_bindings b JOIN irminsul.skill_release_status s USING (tenant_id,project_id,release_id);

-- An inbox derived from two immutable relations survives delivery retries.
-- One row per affected binding, newest evidence first.
CREATE VIEW irminsul.skill_owner_notices WITH (security_barrier=true) AS
SELECT x.tenant_id,x.project_id,x.release_id,x.event_id,r.name,r.version,a.source_sequence,
       (extract(epoch FROM x.revoked_at)*1000000)::bigint AS revoked_at_micros,
       b.kind,b.consumer_name,b.consumer_version_id,b.ordinal
FROM irminsul.skill_revocations x JOIN irminsul.skill_bindings b USING (tenant_id,project_id,release_id)
JOIN irminsul.skill_releases r ON (r.tenant_id,r.project_id,r.id)=(x.tenant_id,x.project_id,x.release_id)
JOIN irminsul.audit_events a ON (a.tenant_id,a.project_id,a.event_id)=(x.tenant_id,x.project_id,x.event_id)
WHERE irminsul.in_scope(x.tenant_id,x.project_id) AND irminsul.has_role() AND b.owner_id=irminsul.actor();
GRANT SELECT ON irminsul.skill_release_status, irminsul.skill_impact, irminsul.skill_owner_notices TO irminsul_app;

-- At READ COMMITTED the status check takes a new snapshot after any wait.
-- Both writes take the same lock before changing a release's consumer set.
CREATE FUNCTION irminsul.check_skill_binding() RETURNS trigger
LANGUAGE plpgsql SET search_path=pg_catalog AS $$
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'Skill binding requires read committed';
    END IF;
    PERFORM pg_advisory_xact_lock(hashtextextended(NEW.release_id::text,0));
    IF EXISTS (SELECT FROM irminsul.skill_revocations
        WHERE (tenant_id,project_id,release_id)=(NEW.tenant_id,NEW.project_id,NEW.release_id)) THEN
        RAISE EXCEPTION 'revoked Skill' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION irminsul.check_skill_binding() FROM PUBLIC;
CREATE TRIGGER check_skill_binding BEFORE INSERT ON irminsul.skill_bindings
    FOR EACH ROW EXECUTE FUNCTION irminsul.check_skill_binding();

-- Require matching, already enqueued evidence and a current locked grant.
-- The caller rolls the entire write back on any result except 'revoked'.
CREATE FUNCTION irminsul.revoke_skill(rid uuid, evidence uuid, note text) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
DECLARE
    t text := current_setting('irminsul.tenant',true);
    p text := current_setting('irminsul.project',true);
    who text := irminsul.actor();
BEGIN
    PERFORM 1 FROM irminsul.project_roles
        WHERE (tenant_id,project_id,actor_id,role)=(t,p,who,'skill_maintainer') FOR SHARE;
    IF NOT FOUND THEN RETURN 'forbidden'; END IF;
    IF current_setting('transaction_isolation') <> 'read committed' THEN RETURN 'incomplete'; END IF;
    PERFORM pg_advisory_xact_lock(hashtextextended(rid::text,0));
    IF NOT EXISTS (SELECT FROM irminsul.audit_events a JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
        JOIN irminsul.skill_releases r ON (r.tenant_id,r.project_id,r.id)=(t,p,rid)
        WHERE (a.tenant_id,a.project_id,a.event_id)=(t,p,evidence) AND a.actor_id=who
          AND a.event_type='skill_release_revoked' AND a.release_id=rid::text
          AND a.operation_id=evidence::text AND a.reason_code='maintainer_revoked'
          AND a.service='api' AND a.outcome='completed'
          AND (a.skill_name,a.skill_version,a.skill_revision,a.skill_digest,a.skill_source,a.skill_validation)
             =(r.name,r.version,r.revision,r.digest,r.source,r.validation))
        OR NOT EXISTS (SELECT FROM irminsul.idempotency_records
            WHERE (tenant_id,project_id,actor_id,action,response_ref)=(t,p,who,'skill_revoke',evidence::text))
        THEN RETURN 'incomplete'; END IF;
    INSERT INTO irminsul.skill_revocations (tenant_id,project_id,release_id,event_id,maintainer,reason)
        VALUES (t,p,rid,evidence,who,note) ON CONFLICT (tenant_id,project_id,release_id) DO NOTHING;
    IF NOT FOUND THEN RETURN 'conflict'; END IF;
    RETURN 'revoked';
END
$$;
REVOKE ALL ON FUNCTION irminsul.revoke_skill(uuid,uuid,text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION irminsul.revoke_skill(uuid,uuid,text) TO irminsul_app;
