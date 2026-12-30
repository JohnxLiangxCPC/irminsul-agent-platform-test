-- Preserve the existing V1 draft history. The private selectors are a
-- separate changed field and never become public capability names.
ALTER TABLE irminsul.draft_changes DROP CONSTRAINT draft_changes_changed_fields_check,
    ADD CHECK (changed_fields <@ ARRAY['model','instructions','tools','limits','memory','skills','skillBindings']::text[]);

CREATE POLICY skill_consumer_read ON irminsul.agents FOR SELECT TO CURRENT_USER
    USING (irminsul.in_scope(tenant_id,project_id));

CREATE POLICY skill_consumer_read ON irminsul.drafts FOR SELECT TO CURRENT_USER
    USING (irminsul.in_scope(tenant_id,project_id));

-- The caller cannot insert into skill_bindings. Derive each consumer from
-- the just-frozen version and the protected project draft. The 00704 trigger
-- takes the release lock and rechecks terminal status before every insert.
CREATE FUNCTION irminsul.bind_agent_skills() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
DECLARE
    frozen jsonb := NEW.content::jsonb;
    agent jsonb := frozen->'agent';
    selectors jsonb := agent#>'{spec,skillBindings}';
    pins jsonb := frozen->'skillPins';
    selected jsonb;
    pin jsonb;
    r irminsul.skill_releases%ROWTYPE;
    previous_name text;
    event uuid;
BEGIN
    IF irminsul.in_scope(NEW.tenant_id,NEW.project_id) IS NOT TRUE OR NEW.frozen_by IS DISTINCT FROM irminsul.actor()
       OR NOT irminsul.has_role('author')
       OR agent->>'apiVersion' IS DISTINCT FROM 'irminsul.celestia.dev/v1.1'
       OR frozen->>'runtimeCompatibility' IS DISTINCT FROM 'irminsul-runtime/v1.1'
       OR NEW.digest<>'sha256:'||encode(sha256(convert_to(NEW.content::text,'UTF8')),'hex')
       OR jsonb_typeof(selectors) IS DISTINCT FROM 'array' OR jsonb_typeof(pins) IS DISTINCT FROM 'array'
       OR jsonb_array_length(selectors) NOT BETWEEN 1 AND 64
       OR jsonb_array_length(selectors)<>jsonb_array_length(pins)
       OR NOT EXISTS (SELECT FROM irminsul.agents a JOIN irminsul.drafts d
            ON (a.tenant_id,a.project_id,a.id)=(d.tenant_id,d.project_id,d.agent_id)
            WHERE (a.tenant_id,a.project_id,a.id)=(NEW.tenant_id,NEW.project_id,NEW.agent_id)
              AND a.slug=agent#>>'{metadata,name}' AND d.definition=agent AND d.deleted_at IS NULL) THEN
        RAISE EXCEPTION 'invalid private consumer' USING ERRCODE='23514';
    END IF;
    FOR i IN 0..jsonb_array_length(pins)-1 LOOP
        selected := selectors->i;
        pin := pins->i;
        SELECT * INTO r FROM irminsul.skill_releases
            WHERE (tenant_id,project_id,name,version)=
                  (NEW.tenant_id,NEW.project_id,selected->>'name',selected->>'version');
        IF NOT FOUND OR previous_name COLLATE "C" >= r.name COLLATE "C"
           OR NOT EXISTS (SELECT FROM irminsul.audit_events a JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
                         WHERE (a.tenant_id,a.project_id,a.event_id)=(r.tenant_id,r.project_id,r.id)
                           AND a.event_type='skill_release_admitted' AND a.outcome='completed'
                           AND (a.skill_name,a.skill_version,a.skill_revision,a.skill_digest)=(r.name,r.version,r.revision,r.digest))
           OR selected<>jsonb_build_object('name',r.name,'version',r.version)
           OR pin<>selected||jsonb_build_object('releaseId',r.id,'digest',r.digest)
           OR (agent#>'{spec,tools}' @> (convert_from(r.content,'UTF8')::jsonb#>'{spec,tools}')) IS NOT TRUE THEN
            RAISE EXCEPTION 'invalid Skill pin' USING ERRCODE='23514';
        END IF;
        previous_name := r.name;
        INSERT INTO irminsul.skill_bindings
            (tenant_id,project_id,release_id,kind,consumer_version_id,consumer_name,owner_id)
            VALUES (r.tenant_id,r.project_id,r.id,'agent',NEW.id,agent#>>'{metadata,name}',NEW.frozen_by);
        IF NOT FOUND THEN RAISE EXCEPTION 'missing Skill binding'; END IF;

        event := gen_random_uuid();
        INSERT INTO irminsul.audit_events
            (tenant_id,project_id,event_id,actor_id,service,event_type,version_id,release_id,operation_id,
             reason_code,outcome,skill_name,skill_version,skill_revision,skill_digest,skill_source,skill_validation)
            VALUES (r.tenant_id,r.project_id,event,NEW.frozen_by,'api','skill_bound',NEW.id,r.id::text,NEW.id::text,
                    'exact_version','completed',r.name,r.version,r.revision,r.digest,r.source,r.validation);
        INSERT INTO irminsul.outbox (tenant_id,project_id,event_id) VALUES (r.tenant_id,r.project_id,event);
        IF NOT FOUND THEN RAISE EXCEPTION 'missing Skill binding evidence'; END IF;
    END LOOP;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION irminsul.bind_agent_skills() FROM PUBLIC;
CREATE TRIGGER bind_agent_skills AFTER INSERT ON irminsul.versions
    FOR EACH ROW WHEN (NEW.content->'skillPins' IS NOT NULL
        OR NEW.content#>'{agent,spec,skillBindings}' IS NOT NULL
        OR NEW.content#>>'{agent,apiVersion}'='irminsul.celestia.dev/v1.1')
    EXECUTE FUNCTION irminsul.bind_agent_skills();
