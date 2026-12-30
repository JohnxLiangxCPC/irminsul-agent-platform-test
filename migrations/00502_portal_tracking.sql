-- Keep only verified coarse state and transition times. No answer, raw
-- gateway payload, usage details or upstream runtime identifier is indexed.
ALTER TABLE irminsul.portal_tasks
    ADD COLUMN observed text CHECK (observed IN
        ('pending','working','cancel_requested','completed','failed','canceled','unknown')),
    ADD COLUMN gateway_version bigint NOT NULL DEFAULT 0 CHECK (gateway_version >= 0),
    ADD COLUMN working_at timestamptz,
    ADD COLUMN finished_at timestamptz,
    ADD COLUMN cancel_key text CHECK (length(cancel_key) BETWEEN 1 AND 128),
    ADD COLUMN cancel_at timestamptz,
    ADD COLUMN cancel_outcome text CHECK (cancel_outcome IN ('pending','acknowledged','unknown','denied')),
    ADD CHECK ((cancel_key IS NULL) = (cancel_outcome IS NULL)),
    ADD CHECK (cancel_key IS NULL OR (submission='accepted' AND cancel_at IS NOT NULL)),
    ADD CHECK (observed IS NULL OR (submission='accepted' AND gateway_version>0));
CREATE UNIQUE INDEX portal_cancel_key ON irminsul.portal_tasks
    (tenant_id,project_id,subject_id,cancel_key) WHERE cancel_key IS NOT NULL;

GRANT UPDATE (observed,gateway_version,working_at,finished_at,cancel_key,cancel_at,cancel_outcome)
    ON irminsul.portal_tasks TO irminsul_portal;

CREATE VIEW irminsul.portal_task_index WITH (security_invoker=true) AS
    SELECT tenant_id,project_id,subject_id,ref AS reference,agent_id,platform_task_id,gateway_binding,
        submitted_at,gateway_version,cancel_outcome,
        to_char(submitted_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS submitted,
        to_char(working_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS started,
        to_char(cancel_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS cancellation,
        to_char(finished_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS finished,
        CASE
            WHEN submission IN ('denied','conflict') THEN 'denied'
            WHEN submission='unknown' OR (submission='pending' AND lease_until<=clock_timestamp()) THEN 'unknown'
            WHEN observed IN ('completed','failed','canceled') THEN observed
            WHEN cancel_outcome IN ('pending','acknowledged','unknown') THEN 'cancel_requested'
            ELSE coalesce(observed,'pending')
        END AS status
    FROM irminsul.portal_tasks WHERE action='submit';
GRANT SELECT ON irminsul.portal_task_index TO irminsul_portal;
