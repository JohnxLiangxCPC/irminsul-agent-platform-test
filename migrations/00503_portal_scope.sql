-- Require both the existing owner policy and a live session for the same
-- subject and project. The session_key policy also matches the token digest.
DO $$
DECLARE relation text;
BEGIN
    FOREACH relation IN ARRAY ARRAY['portal_tasks','portal_favorites'] LOOP
        EXECUTE format('CREATE POLICY active_portal_session ON irminsul.%I
            AS RESTRICTIVE FOR ALL TO irminsul_portal USING (
                EXISTS (SELECT FROM irminsul.portal_sessions s
                    WHERE s.site=''portal'' AND s.subject_id::text=irminsul.actor()
                        AND irminsul.in_scope(s.tenant_id,s.project_id)
                        AND s.created_at>clock_timestamp()-interval ''8 hours''
                        AND s.last_seen>clock_timestamp()-interval ''15 minutes'')
            )', relation);
    END LOOP;
END
$$;
