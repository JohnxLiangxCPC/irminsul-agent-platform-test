-- A frozen private candidate owns the bindings. Editable drafts have no
-- execution authority. No workflow login is needed to migrate V1.
ALTER TABLE irminsul.workflow_registrations
    ADD COLUMN skill_pins jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(skill_pins)='array'),
    ADD UNIQUE (tenant_id,project_id,candidate);

CREATE POLICY workflow_skill_read ON irminsul.workflow_edits FOR SELECT TO CURRENT_USER
    USING (irminsul.in_scope(tenant_id,project_id));
CREATE POLICY workflow_skill_read ON irminsul.workflow_registrations FOR SELECT TO CURRENT_USER
    USING (irminsul.in_scope(tenant_id,project_id));

-- Freeze one exact release per name even if multiple steps select it.
-- check_skill_binding takes the same transaction lock as revocation.
CREATE FUNCTION irminsul.bind_workflow_skills() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
DECLARE
    nodes jsonb;
    selected jsonb;
    pin jsonb;
    r irminsul.skill_releases%ROWTYPE;
    previous_name text;
    event uuid;
    n integer := 0;
BEGIN
    IF irminsul.in_scope(NEW.tenant_id,NEW.project_id) IS NOT TRUE
       OR NEW.author IS DISTINCT FROM irminsul.actor() OR NOT irminsul.has_role('author') THEN
        RAISE EXCEPTION 'invalid workflow author';
    END IF;
    SELECT e.document#>'{spec,nodes}' INTO STRICT nodes
        FROM irminsul.workflow_edits e
        WHERE (e.tenant_id,e.project_id,e.author,e.name,e.revision)=
              (NEW.tenant_id,NEW.project_id,NEW.author,NEW.name,NEW.revision);
    FOR selected IN
        SELECT choice FROM (SELECT DISTINCT value->'binding' AS choice
            FROM jsonb_each(nodes) WHERE value->>'kind'='skill') q
        ORDER BY (choice->>'name') COLLATE "C"
    LOOP
        pin := NEW.skill_pins->n;
        n := n+1;
        SELECT * INTO r FROM irminsul.skill_releases
            WHERE (tenant_id,project_id,name,version)=
                (NEW.tenant_id,NEW.project_id,selected->>'name',selected->>'version');
        IF NOT FOUND OR n>64 OR previous_name=r.name
           OR selected IS DISTINCT FROM jsonb_build_object('name',r.name,'version',r.version)
           OR pin IS DISTINCT FROM selected||jsonb_build_object('releaseId',r.id,'digest',r.digest)
           OR r.digest<>'sha256:'||encode(sha256(r.content),'hex')
           OR NOT EXISTS (SELECT FROM irminsul.audit_events a JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
              WHERE (a.tenant_id,a.project_id,a.event_id)=(r.tenant_id,r.project_id,r.id)
                AND a.event_type='skill_release_admitted' AND a.outcome='completed'
                AND (a.skill_name,a.skill_version,a.skill_revision,a.skill_digest)=(r.name,r.version,r.revision,r.digest))
           OR EXISTS (
              SELECT FROM jsonb_each(nodes) s
              CROSS JOIN jsonb_array_elements(convert_from(r.content,'UTF8')::jsonb#>'{spec,tools}') tool
              WHERE s.value->>'kind'='skill' AND s.value->'binding'=selected
                AND NOT EXISTS (SELECT FROM jsonb_each(nodes) m
                    WHERE m.value->>'kind'='mcpRead'
                      AND tool=jsonb_build_object('namespace',m.value->>'namespace','name',m.value->>'tool','effect','read')
                      AND EXISTS (SELECT FROM jsonb_each(s.value->'input') i
                                  WHERE i.value->>'from'=m.key||'.text'))) THEN
            RAISE EXCEPTION 'invalid workflow Skill pin' USING ERRCODE='23514';
        END IF;
        previous_name := r.name;
        INSERT INTO irminsul.skill_bindings
            (tenant_id,project_id,release_id,kind,consumer_version_id,consumer_name,owner_id)
            VALUES (r.tenant_id,r.project_id,r.id,'workflow',NEW.candidate,NEW.name,NEW.author);
        IF NOT FOUND THEN RAISE EXCEPTION 'missing workflow binding'; END IF;
        event := gen_random_uuid();
        INSERT INTO irminsul.audit_events
            (tenant_id,project_id,event_id,actor_id,service,event_type,release_id,operation_id,workflow,
             reason_code,outcome,skill_name,skill_version,skill_revision,skill_digest,skill_source,skill_validation)
            VALUES (r.tenant_id,r.project_id,event,NEW.author,'api','skill_bound',r.id::text,NEW.candidate::text,
                    jsonb_build_object('version',NEW.candidate),'exact_version','completed',
                    r.name,r.version,r.revision,r.digest,r.source,r.validation);
        IF NOT FOUND THEN RAISE EXCEPTION 'missing workflow binding audit'; END IF;
        INSERT INTO irminsul.outbox (tenant_id,project_id,event_id) VALUES (r.tenant_id,r.project_id,event);
        IF NOT FOUND THEN RAISE EXCEPTION 'missing workflow binding delivery'; END IF;
    END LOOP;
    IF n<>jsonb_array_length(NEW.skill_pins) THEN RAISE EXCEPTION 'unexpected workflow pins'; END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION irminsul.bind_workflow_skills() FROM PUBLIC;
CREATE TRIGGER bind_workflow_skills AFTER INSERT ON irminsul.workflow_registrations
    FOR EACH ROW EXECUTE FUNCTION irminsul.bind_workflow_skills();

-- Preserve immutable evidence after withdrawal without granting the worker
-- access to the registry or the maintainer's private reason.
CREATE VIEW irminsul.workflow_skill_evidence WITH (security_barrier=true) AS
SELECT b.tenant_id,b.project_id,b.consumer_version_id AS candidate,b.owner_id,
       r.id,r.name,r.version,r.revision,r.digest,r.source,r.validation,
       x.event_id IS NOT NULL AS revoked
FROM irminsul.skill_bindings b JOIN irminsul.skill_releases r
 ON (r.tenant_id,r.project_id,r.id)=(b.tenant_id,b.project_id,b.release_id)
LEFT JOIN irminsul.skill_revocations x
 ON (x.tenant_id,x.project_id,x.release_id)=(r.tenant_id,r.project_id,r.id)
WHERE b.kind='workflow' AND irminsul.in_scope(b.tenant_id,b.project_id)
 AND current_user='irminsul_workflow' AND irminsul.has_role('workflow');

CREATE VIEW irminsul.workflow_skill_packages WITH (security_barrier=true) AS
SELECT b.tenant_id,b.project_id,b.candidate,b.id,b.name,b.version,b.digest,r.content
FROM irminsul.workflow_skill_evidence b
JOIN irminsul.workflow_registrations c USING (tenant_id,project_id,candidate)
JOIN irminsul.workflow_edits e ON (e.tenant_id,e.project_id,e.author,e.name,e.revision)=
 (c.tenant_id,c.project_id,c.author,c.name,c.revision)
JOIN irminsul.skill_releases r ON (r.tenant_id,r.project_id,r.id)=(b.tenant_id,b.project_id,b.id)
JOIN irminsul.audit_events a ON (a.tenant_id,a.project_id,a.event_id)=(r.tenant_id,r.project_id,r.id)
JOIN irminsul.outbox o ON (o.tenant_id,o.project_id,o.event_id)=(r.tenant_id,r.project_id,r.id)
WHERE NOT b.revoked AND c.state IN ('pending','registered') AND c.author=b.owner_id
 AND a.event_type='skill_release_admitted' AND a.outcome='completed'
 AND (a.skill_name,a.skill_version,a.skill_revision,a.skill_digest)=(r.name,r.version,r.revision,r.digest)
 AND EXISTS (SELECT FROM irminsul.project_roles p
    WHERE (p.tenant_id,p.project_id,p.actor_id,p.role)=(e.tenant_id,e.project_id,e.author,'author'))
 AND EXISTS (SELECT FROM irminsul.connection_grants g
    WHERE (g.tenant_id,g.project_id,g.actor_id,g.connection_id)=(e.tenant_id,e.project_id,e.author,e.connection_id));
GRANT SELECT ON irminsul.workflow_skill_evidence,irminsul.workflow_skill_packages TO irminsul_app;
