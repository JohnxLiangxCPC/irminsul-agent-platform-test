-- Opt-in, single-hop delegation to an isolated PR reviewer.
ALTER TABLE irminsul.project_roles DROP CONSTRAINT project_roles_role_check,
    ADD CHECK (role IN ('viewer','author','publisher','auditor','delivery','runtime',
        'skill_reviewer','skill_maintainer','workflow','workflow_approver',
        'workflow_trigger','scheduler','webhook','workflow_delegate'));

ALTER TABLE irminsul.workflow_attempts
    DROP CONSTRAINT workflow_attempts_gateway_check,
    ADD CHECK (gateway IN ('llm','mcp','agent')),
    ADD COLUMN child_task uuid,
    ADD COLUMN child_version uuid,
    ADD CHECK (CASE WHEN gateway='agent' THEN child_task IS NOT NULL AND child_version IS NOT NULL
                    ELSE child_task IS NULL AND child_version IS NULL END),
    ADD UNIQUE (tenant_id,project_id,child_task);

-- A sandbox receipt is committed independently of the parent checkpoint.
-- No prompt, argument, result, key or credential is stored in this ledger.
CREATE TABLE irminsul.workflow_specialist_receipts (
    tenant_id text DEFAULT current_setting('irminsul.tenant'),
    project_id text DEFAULT current_setting('irminsul.project'),
    child_task uuid,
    runtime_task uuid NOT NULL DEFAULT gen_random_uuid(),
    accepted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id,project_id,child_task),
    UNIQUE (tenant_id,project_id,runtime_task),
    FOREIGN KEY (tenant_id,project_id,child_task) REFERENCES irminsul.workflow_attempts(tenant_id,project_id,child_task)
);
ALTER TABLE irminsul.workflow_specialist_receipts ENABLE ROW LEVEL SECURITY;
ALTER TABLE irminsul.workflow_specialist_receipts FORCE ROW LEVEL SECURITY;
GRANT SELECT,INSERT ON irminsul.workflow_specialist_receipts TO irminsul_app;
CREATE POLICY worker ON irminsul.workflow_specialist_receipts TO irminsul_app
    USING (irminsul.in_scope(tenant_id,project_id) AND current_user='irminsul_workflow' AND irminsul.has_role('workflow'));
