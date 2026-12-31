-- A fork owns one checkpoint lease. Each outbound operation also has its
-- own identity, budget and receipt. No branch arguments or results live here.
ALTER TABLE irminsul.workflow_attempts
    DROP CONSTRAINT workflow_attempts_gateway_check,
    ADD CHECK (gateway IN ('llm','mcp','agent','parallel'));

CREATE TABLE irminsul.workflow_branches (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    run_id uuid,
    parent_attempt uuid,
    name text CHECK (name ~ '^[a-z][a-zA-Z0-9_-]{0,63}$'),
    operation_id uuid NOT NULL DEFAULT gen_random_uuid(),
    attempt_id uuid NOT NULL DEFAULT gen_random_uuid(),
    gateway text NOT NULL CHECK (gateway IN ('llm','mcp')),
    reserved_tokens integer NOT NULL CHECK (reserved_tokens >= 0),
    reserved_cost bigint NOT NULL CHECK (reserved_cost > 0),
    outcome text CHECK (outcome IN ('completed','invalid_result','denied','unavailable','not_started','stopped')),
    receipt uuid,
    tokens integer CHECK (tokens BETWEEN 0 AND reserved_tokens),
    cost bigint CHECK (cost BETWEEN 0 AND reserved_cost),
    PRIMARY KEY (tenant_id,project_id,run_id,parent_attempt,name),
    FOREIGN KEY (tenant_id,project_id,run_id,parent_attempt) REFERENCES irminsul.workflow_attempts,
    UNIQUE (tenant_id,project_id,operation_id),
    UNIQUE (tenant_id,project_id,attempt_id),
    CHECK (CASE WHEN outcome IS NULL OR outcome='stopped'
        THEN receipt IS NULL AND tokens IS NULL AND cost IS NULL
        ELSE tokens IS NOT NULL AND cost IS NOT NULL AND
            CASE WHEN outcome IN ('completed','invalid_result')
                THEN receipt IS NOT NULL AND receipt=attempt_id
                ELSE receipt IS NULL AND tokens=0 AND cost=0 END
        END)
);
ALTER TABLE irminsul.workflow_branches ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.workflow_branches FORCE ROW LEVEL SECURITY;
GRANT SELECT,INSERT,UPDATE(outcome,receipt,tokens,cost) ON irminsul.workflow_branches TO irminsul_app;
CREATE POLICY worker ON irminsul.workflow_branches TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id) AND current_user='irminsul_workflow' AND irminsul.has_role('workflow'));
