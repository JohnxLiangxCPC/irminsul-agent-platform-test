-- One private invocation per parent visit. Child rows inherit the existing
-- workflow RLS policies. Lineage, caps and deadlines are immutable to workers.
ALTER TABLE irminsul.workflow_runs
    ADD COLUMN parent_run uuid,
    ADD COLUMN parent_visit uuid,
    ADD COLUMN root_run uuid,
    ADD COLUMN depth integer NOT NULL DEFAULT 0 CHECK (depth BETWEEN 0 AND 2),
    ADD COLUMN attempt_cap integer CHECK (attempt_cap BETWEEN 1 AND 100),
    ADD COLUMN token_cap integer CHECK (token_cap BETWEEN 0 AND 100000),
    ADD COLUMN cost_cap bigint CHECK (cost_cap >= 0),
    ADD UNIQUE (tenant_id,project_id,parent_run,parent_visit),
    ADD FOREIGN KEY (tenant_id,project_id,parent_run,parent_visit)
        REFERENCES irminsul.workflow_steps,
    ADD FOREIGN KEY (tenant_id,project_id,root_run)
        REFERENCES irminsul.workflow_runs,
    ADD CHECK (
        CASE WHEN depth=0 THEN num_nonnulls(parent_run,parent_visit,root_run,attempt_cap,token_cap,cost_cap)=0
        ELSE num_nonnulls(parent_run,parent_visit,root_run,attempt_cap,token_cap,cost_cap)=6
             AND parent_run<>run_id AND root_run<>run_id AND release_id IS NULL
             AND attempts<=attempt_cap AND tokens<=token_cap AND cost<=cost_cap
        END
    );
CREATE INDEX workflow_family ON irminsul.workflow_runs(tenant_id,project_id,root_run)
    WHERE root_run IS NOT NULL;
