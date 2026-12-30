-- The operator opts a synthetic project into the PR suite. Browser clients
-- cannot enable, disable or change the evaluator. V1 projects keep their gates.
CREATE TABLE irminsul.evaluation_projects (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    evaluator text NOT NULL CHECK (btrim(evaluator)<>''),
    PRIMARY KEY (tenant_id,project_id)
);
ALTER TABLE irminsul.evaluation_projects ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.evaluation_projects FORCE ROW LEVEL SECURITY;
GRANT SELECT ON irminsul.evaluation_projects TO irminsul_app;
CREATE POLICY evaluation_scope ON irminsul.evaluation_projects FOR SELECT TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id));

CREATE TABLE irminsul.preview_evaluations (
    tenant_id text NOT NULL,
    project_id text NOT NULL,
    preview_id uuid NOT NULL,
    version_id uuid NOT NULL,
    run_id uuid NOT NULL,
    event_id uuid NOT NULL,
    profile text NOT NULL CHECK (profile='pr-v1'),
    scenario text NOT NULL CHECK (scenario IN ('success','refusal','timeout','lostReply')),
    units bigint NOT NULL CHECK (units>=0),
    elapsed_us bigint NOT NULL CHECK (elapsed_us>=0),
    reason text NOT NULL CHECK (reason IN ('passed','tool_policy','output_shape','cost','latency','step_outcome')),
    failed_step integer CHECK (failed_step>=0),
    CHECK ((reason='passed')=(failed_step IS NULL)),
    PRIMARY KEY (tenant_id,project_id,preview_id,profile,scenario),
    UNIQUE (tenant_id,project_id,run_id),
    FOREIGN KEY (tenant_id,project_id) REFERENCES irminsul.evaluation_projects,
    FOREIGN KEY (tenant_id,project_id,preview_id,version_id)
        REFERENCES irminsul.previews (tenant_id,project_id,id,version_id),
    FOREIGN KEY (tenant_id,project_id,run_id) REFERENCES irminsul.runs,
    FOREIGN KEY (tenant_id,project_id,event_id) REFERENCES irminsul.audit_events
);
ALTER TABLE irminsul.preview_evaluations ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.preview_evaluations FORCE ROW LEVEL SECURITY;
GRANT SELECT, INSERT ON irminsul.preview_evaluations TO irminsul_app;
CREATE POLICY read_evaluation ON irminsul.preview_evaluations FOR SELECT TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id)
        AND (irminsul.has_role('publisher') OR irminsul.has_role('auditor')));
CREATE POLICY record_evaluation ON irminsul.preview_evaluations FOR INSERT TO irminsul_app
    WITH CHECK (irminsul.in_scope(tenant_id,project_id) AND irminsul.has_role('runtime')
        AND EXISTS (SELECT FROM irminsul.evaluation_projects WHERE evaluator=irminsul.actor()));
