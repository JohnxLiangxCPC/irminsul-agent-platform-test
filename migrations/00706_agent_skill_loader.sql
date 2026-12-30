-- A worker can verify a version but may read files only for a currently
-- leased task. No direct registry access is granted to runtime identities.
DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['versions','fixture_routes','connections','connection_grants'] LOOP
        EXECUTE format('CREATE POLICY skill_loader_read ON irminsul.%I FOR SELECT TO CURRENT_USER
                        USING (irminsul.in_scope(tenant_id,project_id))', relation);
    END LOOP;
END
$$;

CREATE POLICY withdrawal_cancel ON irminsul.runs FOR UPDATE TO CURRENT_USER
    USING (irminsul.in_scope(tenant_id,project_id))
    WITH CHECK (irminsul.in_scope(tenant_id,project_id) AND cancel_requested);
CREATE POLICY withdrawal_activity ON irminsul.preview_activity FOR INSERT TO CURRENT_USER
    WITH CHECK (irminsul.in_scope(tenant_id,project_id) AND kind IN ('run_cancelled','cancel_requested'));

-- The lock order follows the compiler and 00705. Check status in a fresh
-- statement after waiting for a competing withdrawal. Locks end at commit.
CREATE FUNCTION irminsul.agent_skills_current(vid uuid, expected text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
DECLARE
    t text := current_setting('irminsul.tenant',true);
    p text := current_setting('irminsul.project',true);
    doc json;
    pins jsonb;
    pin jsonb;
BEGIN
    IF NOT (irminsul.has_role('runtime') OR irminsul.has_role('author') OR irminsul.has_role('publisher'))
       OR current_setting('transaction_isolation') <> 'read committed' THEN RETURN false; END IF;
    SELECT content INTO doc FROM irminsul.versions
     WHERE (tenant_id,project_id,id,digest)=(t,p,vid,expected);
    IF NOT FOUND THEN RETURN false; END IF;
    pins := (doc->'skillPins')::jsonb;
    IF pins IS NULL THEN
        RETURN (doc#>>'{agent,apiVersion}') IS NOT DISTINCT FROM 'irminsul.celestia.dev/v1'
               AND doc#>'{agent,spec,skillBindings}' IS NULL;
    END IF;
    IF doc#>>'{agent,apiVersion}' IS DISTINCT FROM 'irminsul.celestia.dev/v1.1'
       OR doc->>'runtimeCompatibility' IS DISTINCT FROM 'irminsul-runtime/v1.1'
       OR jsonb_array_length(pins) NOT BETWEEN 1 AND 64
       OR expected <> 'sha256:'||encode(sha256(convert_to(doc::text,'UTF8')),'hex') THEN
        RETURN false;
    END IF;
    FOR pin IN SELECT value FROM jsonb_array_elements(pins) ORDER BY value->>'name' COLLATE "C" LOOP
        PERFORM pg_advisory_xact_lock_shared(hashtextextended(pin->>'releaseId',0));
    END LOOP;
    RETURN (pins = (
        SELECT jsonb_agg(jsonb_build_object('name',r.name,'version',r.version,'releaseId',r.id,'digest',r.digest)
                         ORDER BY r.name COLLATE "C")
        FROM irminsul.skill_bindings b JOIN irminsul.skill_releases r
          ON (r.tenant_id,r.project_id,r.id)=(b.tenant_id,b.project_id,b.release_id)
        JOIN irminsul.audit_events a ON (a.tenant_id,a.project_id,a.event_id)=(t,p,r.id)
        JOIN irminsul.outbox o ON (o.tenant_id,o.project_id,o.event_id)=(t,p,r.id)
        WHERE (b.tenant_id,b.project_id,b.kind,b.consumer_version_id)=(t,p,'agent',vid)
          AND a.event_type='skill_release_admitted' AND a.outcome='completed'
          AND (a.skill_name,a.skill_version,a.skill_digest,a.skill_revision)=(r.name,r.version,r.digest,r.revision)
          AND r.digest='sha256:'||encode(sha256(r.content),'hex')
          AND NOT EXISTS (SELECT FROM irminsul.skill_revocations x
                          WHERE (x.tenant_id,x.project_id,x.release_id)=(t,p,r.id))
    )) IS TRUE;
END
$$;
REVOKE ALL ON FUNCTION irminsul.agent_skills_current(uuid,text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION irminsul.agent_skills_current(uuid,text) TO irminsul_app;

-- Signed task admission supplies the subject and environment. Recheck
-- their grant and the exact deployment independently of any cached bytes.
CREATE FUNCTION irminsul.skill_run_current(rid uuid, worker uuid, epoch bigint, vid uuid, expected text)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
DECLARE
    t text := current_setting('irminsul.tenant',true);
    p text := current_setting('irminsul.project',true);
BEGIN
    IF NOT irminsul.has_role('runtime') OR NOT irminsul.agent_skills_current(vid,expected)
       THEN RETURN false; END IF;
    RETURN EXISTS (
        SELECT FROM irminsul.runs r JOIN irminsul.runtime_tasks k
          ON (k.tenant_id,k.project_id,k.id)=(r.tenant_id,r.project_id,r.runtime_task_id)
        JOIN irminsul.versions vdef ON (vdef.tenant_id,vdef.project_id,vdef.id)=(t,p,vid)
          AND vdef.content->'skillPins' IS NOT NULL
        JOIN irminsul.connection_grants g ON (g.tenant_id,g.project_id,g.actor_id)=(t,p,k.subject_id)
        JOIN irminsul.connections c ON (c.tenant_id,c.project_id,c.id,c.slug)=(t,p,g.connection_id,k.environment)
        WHERE (r.tenant_id,r.project_id,r.id,r.lease_owner,r.lease_epoch)=(t,p,rid,worker,epoch)
          AND k.version_id=vid AND r.state='running' AND r.lease_until>clock_timestamp()
          AND EXISTS (SELECT FROM irminsul.project_roles m
                      WHERE (m.tenant_id,m.project_id,m.actor_id)=(t,p,k.subject_id)
                        AND (k.environment='target-fixture' OR m.role='author'))
          AND ((k.environment='sandbox' AND k.deployment='review-private' AND EXISTS (
              SELECT FROM irminsul.previews v
              WHERE (v.tenant_id,v.project_id,v.version_id,v.definition_digest,v.subject_id,v.connection_id)=
                    (t,p,vid,expected,k.subject_id,c.id)
                AND v.state='preview' AND v.expires_at>extract(epoch FROM clock_timestamp())))
            OR (k.environment='target-fixture' AND EXISTS (
              SELECT FROM irminsul.fixture_routes f
              WHERE (f.tenant_id,f.project_id,f.job_id::text,f.version_id,f.definition_digest)=
                    (t,p,k.deployment,vid,expected))))
    );
END
$$;
REVOKE ALL ON FUNCTION irminsul.skill_run_current(uuid,uuid,bigint,uuid,text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION irminsul.skill_run_current(uuid,uuid,bigint,uuid,text) TO irminsul_app;

CREATE FUNCTION irminsul.runtime_skill_packages(rid uuid, worker uuid, epoch bigint, vid uuid, expected text)
RETURNS TABLE (id uuid,name text,version text,digest text,content bytea)
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
BEGIN
    IF irminsul.skill_run_current(rid,worker,epoch,vid,expected) IS NOT TRUE THEN RETURN; END IF;
    RETURN QUERY SELECT s.id,s.name,s.version,s.digest,s.content
        FROM irminsul.skill_bindings b JOIN irminsul.skill_releases s
          ON (s.tenant_id,s.project_id,s.id)=(b.tenant_id,b.project_id,b.release_id)
        JOIN irminsul.runs r ON (r.tenant_id,r.project_id,r.id)=(b.tenant_id,b.project_id,rid)
        WHERE irminsul.in_scope(b.tenant_id,b.project_id) AND b.agent_version_id=vid
          AND NOT r.cancel_requested AND r.lease_owner=worker AND r.lease_epoch=epoch AND r.lease_until>clock_timestamp()
        ORDER BY s.name COLLATE "C";
END
$$;
REVOKE ALL ON FUNCTION irminsul.runtime_skill_packages(uuid,uuid,bigint,uuid,text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION irminsul.runtime_skill_packages(uuid,uuid,bigint,uuid,text) TO irminsul_app;

-- Preserve the operation ID and fence of an in-flight request. Cancellation
-- is a request, never evidence that a remote operation failed or finished.
CREATE FUNCTION irminsul.cancel_skill_runs() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
DECLARE
    item record;
    pending boolean;
    ev uuid;
BEGIN
    FOR item IN
        SELECT r.id,k.environment,k.deployment,k.subject_id,k.version_id,k.platform_task_id,k.operation_id
        FROM irminsul.skill_bindings b JOIN irminsul.runtime_tasks k
          ON (k.tenant_id,k.project_id,k.version_id)=(b.tenant_id,b.project_id,b.agent_version_id)
        JOIN irminsul.runs r ON (r.tenant_id,r.project_id,r.runtime_task_id)=(k.tenant_id,k.project_id,k.id)
        WHERE (b.tenant_id,b.project_id,b.release_id)=(NEW.tenant_id,NEW.project_id,NEW.release_id)
          AND r.state IN ('queued','running') AND NOT r.cancel_requested
        ORDER BY r.id FOR UPDATE OF r
    LOOP
        SELECT EXISTS (SELECT FROM irminsul.steps
            WHERE (tenant_id,project_id,run_id)=(NEW.tenant_id,NEW.project_id,item.id)
              AND state='intent') INTO pending;
        UPDATE irminsul.runs SET cancel_requested=true,
            state=CASE WHEN pending THEN state ELSE 'cancelled' END,
            state_version=state_version+CASE WHEN pending THEN 0 ELSE 1 END,
            lease_owner=CASE WHEN pending THEN lease_owner END,
            lease_until=CASE WHEN pending THEN lease_until END
        WHERE (tenant_id,project_id,id)=(NEW.tenant_id,NEW.project_id,item.id);
        IF NOT FOUND THEN RAISE EXCEPTION 'missing Skill cancellation'; END IF;
        ev := gen_random_uuid();
        INSERT INTO irminsul.audit_events
            (tenant_id,project_id,event_id,actor_id,delegated_subject,service,event_type,
             version_id,environment,release_id,task_id,run_id,operation_id,reason_code,outcome,
             skill_name,skill_version,skill_revision,skill_digest,skill_source,skill_validation)
        SELECT NEW.tenant_id,NEW.project_id,ev,NEW.maintainer,item.subject_id,'agent-runtime',
            CASE WHEN pending THEN 'cancel_requested' ELSE 'run_cancelled' END,
            item.version_id,item.environment,item.deployment,item.platform_task_id,item.id::text,item.operation_id,
            'skill_revoked',CASE WHEN pending THEN 'running' ELSE 'cancelled' END,
            name,version,revision,digest,source,validation FROM irminsul.skill_releases
            WHERE (tenant_id,project_id,id)=(NEW.tenant_id,NEW.project_id,NEW.release_id);
        IF NOT FOUND THEN RAISE EXCEPTION 'missing Skill cancellation evidence'; END IF;
        INSERT INTO irminsul.outbox (tenant_id,project_id,event_id) VALUES (NEW.tenant_id,NEW.project_id,ev);
        IF NOT FOUND THEN RAISE EXCEPTION 'missing Skill cancellation delivery'; END IF;
    END LOOP;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION irminsul.cancel_skill_runs() FROM PUBLIC;
CREATE TRIGGER cancel_skill_runs AFTER INSERT ON irminsul.skill_revocations
    FOR EACH ROW EXECUTE FUNCTION irminsul.cancel_skill_runs();

-- Only the immutable metadata of a bound version is available for audit,
-- including when its package bytes have already been withdrawn.
CREATE VIEW irminsul.agent_skill_evidence WITH (security_barrier=true) AS
SELECT b.tenant_id,b.project_id,b.agent_version_id,r.id,r.name,r.version,r.digest,r.revision,r.source,r.validation
FROM irminsul.skill_bindings b JOIN irminsul.skill_releases r
  ON (r.tenant_id,r.project_id,r.id)=(b.tenant_id,b.project_id,b.release_id)
WHERE irminsul.in_scope(b.tenant_id,b.project_id) AND b.kind='agent'
  AND ((irminsul.has_role('publisher') AND NOT EXISTS (
      SELECT FROM irminsul.skill_revocations x
      WHERE (x.tenant_id,x.project_id,x.release_id)=(b.tenant_id,b.project_id,b.release_id)))
      OR (irminsul.has_role('runtime') AND EXISTS (
      SELECT FROM irminsul.runtime_tasks k
       WHERE (k.tenant_id,k.project_id,k.version_id)=(b.tenant_id,b.project_id,b.agent_version_id))));
GRANT SELECT ON irminsul.agent_skill_evidence TO irminsul_app;
