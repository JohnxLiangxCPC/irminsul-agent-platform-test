-- Publishers may check one enrolled case but cannot read other actors' rows.
-- A migration owner without BYPASSRLS also needs scoped reads under FORCE RLS.
DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY[
        'project_roles','preview_evaluations','evaluation_projects','previews','preview_tasks',
        'runs','runtime_tasks','steps','audit_events','outbox'
    ] LOOP
        EXECUTE format('CREATE POLICY coverage_owner ON irminsul.%I FOR SELECT TO CURRENT_USER
                        USING (irminsul.in_scope(tenant_id,project_id))', relation);
    END LOOP;
END
$$;

CREATE INDEX evaluation_by_event ON irminsul.preview_evaluations (tenant_id,project_id,event_id);
CREATE INDEX evaluation_run_events ON irminsul.audit_events (tenant_id,project_id,run_id,source_sequence)
    WHERE service='agent-runtime';
CREATE INDEX evaluation_receipts ON irminsul.audit_events (tenant_id,project_id,operation_id)
    WHERE service='api' AND event_type='preview_result';

-- Return only a fixed issue code and an optional ordinal. No caller-supplied
-- task, operation, actor or scope can select the underlying journal.
CREATE FUNCTION irminsul.evaluation_coverage(assessment uuid) RETURNS jsonb
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog AS $$
WITH binding AS (
    SELECT e.*,p.evaluator,r.state,t.platform_task_id,t.subject_id,t.operation_id,
           pt.operation_id AS submission,v.job_id
    FROM irminsul.preview_evaluations e
    JOIN irminsul.evaluation_projects p USING (tenant_id,project_id)
    JOIN irminsul.runs r ON (r.tenant_id,r.project_id,r.id)=(e.tenant_id,e.project_id,e.run_id)
    JOIN irminsul.runtime_tasks t ON (t.tenant_id,t.project_id,t.id,t.version_id)=
        (r.tenant_id,r.project_id,r.runtime_task_id,e.version_id)
    JOIN irminsul.preview_tasks pt ON (pt.tenant_id,pt.project_id,pt.preview_id,pt.actor_id,pt.platform_task_id)=
        (e.tenant_id,e.project_id,e.preview_id,t.subject_id,t.platform_task_id)
    JOIN irminsul.previews v ON (v.tenant_id,v.project_id,v.id)=(e.tenant_id,e.project_id,e.preview_id)
    WHERE irminsul.in_scope(e.tenant_id,e.project_id) AND irminsul.has_role('publisher')
      AND e.event_id=assessment AND e.profile='pr-v1' AND pt.session_id IS NULL
      AND t.environment='sandbox' AND t.deployment='review-private'
), journal AS (
    SELECT s.* FROM binding b JOIN irminsul.steps s USING (tenant_id,project_id,run_id)
), expected(pos,issue,kind,step,operation,outcome) AS (
    SELECT 1,'admission','task_admitted',NULL::integer,operation_id,'queued' FROM binding
    UNION ALL SELECT 2,'claim','run_claimed',NULL,operation_id,'running' FROM binding
    UNION ALL SELECT 2*ordinal+1,'intent',action||'_intent',ordinal,operation_id::text,'intent' FROM journal
    UNION ALL SELECT 2*ordinal+2,'resolution','step_resolved',ordinal,operation_id::text,state FROM journal
    UNION ALL SELECT 3+2*(SELECT count(*) FROM journal),'terminal','run_'||state,NULL,operation_id,state FROM binding
), observed AS (
    -- Sequence numbers are global. Compare relative order within this run.
    SELECT row_number() OVER (ORDER BY a.source_sequence) AS pos,a.*,
           o.event_id IS NOT NULL AS enqueued
    FROM binding b JOIN irminsul.audit_events a ON (a.tenant_id,a.project_id,a.run_id)=
        (b.tenant_id,b.project_id,b.run_id::text)
    LEFT JOIN irminsul.outbox o ON (o.tenant_id,o.project_id,o.event_id)=(a.tenant_id,a.project_id,a.event_id)
    WHERE a.service='agent-runtime' AND a.event_type NOT IN ('task_queried','cancel_checked')
), gaps AS (
    SELECT pos,x.step,CASE
        WHEN x.issue IS NULL THEN 'sequence'
        WHEN (a.event_type,a.step,a.operation_id,a.outcome,a.attempt,a.version_id,a.environment,
              a.release_id,a.task_id,a.delegated_subject,a.actor_id) IS DISTINCT FROM
             (x.kind,x.step,x.operation,x.outcome,CASE WHEN x.step IS NOT NULL THEN 1 END,b.version_id,
              'sandbox'::text,'review-private'::text,b.platform_task_id,b.subject_id,b.evaluator)
          OR a.reason_code='' OR (x.issue='resolution' AND x.outcome='intent') THEN x.issue
        WHEN NOT a.enqueued THEN 'outbox'
    END AS issue
    FROM expected x FULL JOIN observed a USING (pos) CROSS JOIN binding b
    UNION ALL
    SELECT 0,NULL,CASE
        WHEN a.event_id IS NULL THEN 'submission'
        WHEN o.event_id IS NULL THEN 'outbox' END
    FROM binding b LEFT JOIN irminsul.audit_events a ON (a.tenant_id,a.project_id,a.event_id)=
        (b.tenant_id,b.project_id,b.submission)
        AND a.service='api' AND a.event_type='preview_submit' AND a.outcome='intent'
        AND a.environment='sandbox' AND a.actor_id=b.subject_id AND a.version_id=b.version_id
        AND a.release_id=b.job_id::text AND a.operation_id=b.submission::text
        AND a.source_sequence<(SELECT min(source_sequence) FROM observed)
    LEFT JOIN irminsul.outbox o ON (o.tenant_id,o.project_id,o.event_id)=(a.tenant_id,a.project_id,a.event_id)
    UNION ALL
    SELECT 1,NULL,CASE
        WHEN a.event_id IS NULL THEN 'receipt'
        WHEN o.event_id IS NULL THEN 'outbox' END
    FROM binding b LEFT JOIN irminsul.audit_events a ON (a.tenant_id,a.project_id,a.operation_id)=
        (b.tenant_id,b.project_id,b.submission::text)
        AND a.service='api' AND a.event_type='preview_result' AND a.outcome='accepted'
        AND a.environment='sandbox' AND a.actor_id=b.subject_id AND a.version_id=b.version_id
        AND a.release_id=b.job_id::text AND a.task_id=b.platform_task_id
        AND a.source_sequence>(SELECT min(source_sequence) FROM observed)
        AND a.source_sequence<(SELECT source_sequence FROM irminsul.audit_events
            WHERE (tenant_id,project_id,event_id)=(b.tenant_id,b.project_id,b.event_id))
    LEFT JOIN irminsul.outbox o ON (o.tenant_id,o.project_id,o.event_id)=(a.tenant_id,a.project_id,a.event_id)
    UNION ALL
    SELECT 4+2*(SELECT count(*) FROM journal),NULL,CASE
        WHEN a.event_id IS NULL THEN 'assessment'
        WHEN o.event_id IS NULL THEN 'outbox' END
    FROM binding b LEFT JOIN irminsul.audit_events a ON (a.tenant_id,a.project_id,a.event_id)=
        (b.tenant_id,b.project_id,b.event_id)
        AND a.service='evaluation' AND a.event_type='case_assessed' AND a.actor_id=b.evaluator
        AND a.environment='sandbox' AND a.release_id=b.preview_id::text AND a.version_id=b.version_id
        AND a.task_id=b.platform_task_id AND a.run_id=b.run_id::text AND a.reason_code=b.reason
        AND a.step IS NOT DISTINCT FROM b.failed_step
        AND a.outcome=CASE WHEN b.failed_step IS NULL THEN 'passed' ELSE 'blocked' END
        AND a.source_sequence>(SELECT max(source_sequence) FROM observed)
    LEFT JOIN irminsul.outbox o ON (o.tenant_id,o.project_id,o.event_id)=(a.tenant_id,a.project_id,a.event_id)
)
SELECT jsonb_build_object('issue',coalesce(g.issue,'complete'),'step',g.step,'steps',(SELECT count(*) FROM journal))
FROM binding LEFT JOIN (SELECT * FROM gaps WHERE issue IS NOT NULL ORDER BY pos LIMIT 1) g ON true
$$;
REVOKE ALL ON FUNCTION irminsul.evaluation_coverage(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION irminsul.evaluation_coverage(uuid) TO irminsul_app;
