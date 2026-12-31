-- Disposable W05-C study. These objects exist only in the test database.
-- Replace notes and grants by deleting and reissuing them with fresh IDs.
CREATE TABLE review_notes (
    tenant_id text NOT NULL, project_id text NOT NULL, number integer NOT NULL,
    note uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    approved boolean NOT NULL, body text NOT NULL,
    UNIQUE (tenant_id,project_id,number)
);
CREATE TABLE review_readers (
    note uuid REFERENCES review_notes ON DELETE CASCADE,
    subject text NOT NULL, reviewer uuid,
    permission uuid UNIQUE NOT NULL DEFAULT gen_random_uuid(),
    PRIMARY KEY (note,subject)
);
CREATE FUNCTION require_replacement() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Replace the source or permission with a new generation';
END $$;
CREATE TRIGGER immutable_note BEFORE UPDATE ON review_notes
    FOR EACH ROW EXECUTE FUNCTION require_replacement();
CREATE TRIGGER immutable_permission BEFORE UPDATE ON review_readers
    FOR EACH ROW EXECUTE FUNCTION require_replacement();

-- A pin connects the immutable read attempt to one permission generation.
-- Erasing either source removes the pin, never the historical usage receipt.
CREATE TABLE review_pins (
    tenant_id text, project_id text, run_id uuid, attempt_id uuid NOT NULL,
    permission uuid NOT NULL REFERENCES review_readers(permission) ON DELETE CASCADE,
    PRIMARY KEY (tenant_id,project_id,run_id),
    FOREIGN KEY (tenant_id,project_id,run_id,attempt_id) REFERENCES irminsul.workflow_attempts
);

-- Only the test gateway can resolve a note. Derive caller and PR from the
-- admitted task. A document reference alone has no authority.
CREATE VIEW permitted_reviews WITH (security_barrier) AS
SELECT r.tenant_id,r.project_id,r.run_id,r.subject,r.task_id,r.version_id,r.visit_id,
       r.fence,r.state,n.number,g.permission,g.reviewer,p.attempt_id AS reference,
       a.gateway,a.child_version,
       -- Reserve at most the encoded length of the UUID reference, including quotes.
       CASE WHEN a.gateway='llm' AND p.attempt_id IS NOT NULL
                 AND octet_length(to_json(n.body)::text)<=38 THEN n.body END AS body
FROM irminsul.workflow_runs r
JOIN review_notes n USING(tenant_id,project_id)
JOIN review_readers g ON g.note=n.note AND g.subject=r.subject
LEFT JOIN review_pins p ON (p.tenant_id,p.project_id,p.run_id,p.permission)=
                           (r.tenant_id,r.project_id,r.run_id,g.permission)
LEFT JOIN irminsul.workflow_attempts a ON (a.tenant_id,a.project_id,a.run_id,a.attempt_id)=
                                        (r.tenant_id,r.project_id,r.run_id,r.fence)
WHERE current_user='irminsul_workflow' AND irminsul.has_role('workflow')
  AND irminsul.in_scope(r.tenant_id,r.project_id) AND r.depth=0 AND r.release_id IS NULL
  AND n.approved AND r.input=jsonb_build_object('repository','demo/review','number',n.number)
  AND (r.state<>'running' OR least(r.deadline,r.due)>clock_timestamp());

GRANT SELECT ON permitted_reviews TO irminsul_workflow;
GRANT INSERT ON review_pins TO irminsul_workflow;
ALTER TABLE review_pins ENABLE ROW LEVEL SECURITY;
ALTER TABLE review_pins FORCE ROW LEVEL SECURITY;
CREATE POLICY bind_read ON review_pins FOR INSERT TO irminsul_workflow WITH CHECK (
    EXISTS (SELECT FROM permitted_reviews v
            WHERE (v.tenant_id,v.project_id,v.run_id,v.permission,v.fence)=
                  (review_pins.tenant_id,review_pins.project_id,review_pins.run_id,
                   review_pins.permission,review_pins.attempt_id)
              AND v.gateway='mcp' AND v.state='running')
);

-- Keep pending visits visible for cancellation and settlement. A resume or
-- signed lookup needs the same live permission to see any derived output.
CREATE POLICY valid_source ON irminsul.workflow_steps AS RESTRICTIVE FOR SELECT
TO irminsul_workflow USING (
    output IS NULL OR node='start' OR EXISTS (
        SELECT FROM permitted_reviews v
        WHERE (v.tenant_id,v.project_id,v.run_id)=
              (workflow_steps.tenant_id,workflow_steps.project_id,workflow_steps.run_id)
          AND v.reference IS NOT NULL
    )
);

-- Enforce the separate report-sharing grant at child admission as well.
CREATE POLICY approved_reviewer ON irminsul.workflow_specialist_receipts AS RESTRICTIVE
FOR INSERT TO irminsul_workflow WITH CHECK (
    EXISTS (SELECT FROM permitted_reviews v JOIN irminsul.workflow_attempts a
            ON (a.tenant_id,a.project_id,a.run_id,a.attempt_id)=
               (v.tenant_id,v.project_id,v.run_id,v.fence)
            WHERE (a.tenant_id,a.project_id,a.child_task)=
                  (workflow_specialist_receipts.tenant_id,workflow_specialist_receipts.project_id,
                   workflow_specialist_receipts.child_task)
              AND v.reference IS NOT NULL AND v.reviewer=v.child_version)
);

INSERT INTO irminsul.project_roles VALUES ('demo','review','alice','workflow_delegate');
INSERT INTO review_notes(tenant_id,project_id,number,approved,body) VALUES
    ('demo','review',123,true,'retry change'),
    ('demo','review',124,true,'release note'),
    ('demo','review',125,false,'unapproved'),
    ('demo','review',126,true,'private to bob'),
    ('other','review',127,true,'foreign tenant'),
    ('demo','other',128,true,'foreign project'),
    ('demo','review',129,true,'retry change'),
    ('demo','review',130,true,repeat('x',37));
INSERT INTO review_readers(note,subject,reviewer)
SELECT note,CASE WHEN number=126 THEN 'bob' ELSE 'alice' END,
       CASE WHEN number NOT IN (124,129) THEN 'e8317627-353a-4112-8ab5-dfac2df5bed1'::uuid END
FROM review_notes;
