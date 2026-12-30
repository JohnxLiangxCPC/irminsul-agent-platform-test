use sqlx::PgPool;

#[path = "support/skill_git.rs"]
mod skill_git;
use tokio::process::Command;

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires built sites, OpenSSL and local Chrome"]
async fn v17_separate_sites(owner: PgPool) {
    sqlx::raw_sql("INSERT INTO irminsul.project_roles VALUES
            ('north','review','author-17','author'),('north','review','author-17','skill_reviewer'),
            ('north','review','author-17','skill_maintainer'),('north','review','author-17','auditor'),
            ('north','review','reviewer-17','skill_reviewer');
        INSERT INTO irminsul.portal_subjects (issuer,external_subject)
            VALUES ('https://idp.test','user-portal'),('https://idp.test','user-studio'),('https://idp.test','user-peer');
        INSERT INTO irminsul.portal_memberships
            (tenant_id,project_id,site,subject_id,display_name,studio_actor)
            SELECT 'north','review','portal',id,'入口使用者',NULL FROM irminsul.portal_subjects WHERE external_subject='user-portal'
            UNION ALL SELECT 'north','review','studio',id,'測試作者','author-17' FROM irminsul.portal_subjects WHERE external_subject='user-studio'
            UNION ALL SELECT 'north','review','studio',id,'測試審核者','reviewer-17' FROM irminsul.portal_subjects WHERE external_subject='user-peer';")
        .execute(&owner).await.unwrap();
    let repo = skill_git::Repository::new();
    let rev = repo.commit(
        include_str!("../../../spec/fixtures/skills/code-review.json")
            .replace("github__read_pr", "github__list_files")
            .as_str(),
        "100644",
    );
    repo.register(&owner).await;
    repo.dirty();
    browser(&owner, "v17").await;
    let source: String = sqlx::query_scalar(
        "SELECT source FROM irminsul.skill_candidates
        WHERE name='code-review' AND revision=2",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(source, format!("git:review@{rev}"));
    let counts:(i64,i64,i64,i64)=sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.portal_sessions),
                (SELECT count(*) FROM irminsul.drafts WHERE updated_by='author-17'),
                (SELECT count(*) FROM irminsul.audit_events JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
                  WHERE event_type IN ('login','logout') AND service IN ('portal','studio')),
                (SELECT count(*) FROM irminsul.sign_in_failures WHERE reason='callback')",
    ).fetch_one(&owner).await.unwrap();
    assert_eq!((counts.0, counts.1, counts.2), (0, 1, 6));
    assert!(counts.3 >= 9);
    let review: Vec<(String, String)> = sqlx::query_as(
        "SELECT e.actor_id,e.reason_code FROM irminsul.audit_events e
         JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
         WHERE event_type LIKE 'skill_review_%' ORDER BY reason_code,actor_id",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(
        review,
        [
            ("reviewer-17".into(), "approve".into()),
            ("reviewer-17".into(), "approve".into()),
            ("reviewer-17".into(), "reject".into()),
            ("reviewer-17".into(), "request_changes".into()),
            ("reviewer-17".into(), "stale_review".into()),
            ("author-17".into(), "submitted".into()),
            ("author-17".into(), "submitted".into()),
            ("author-17".into(), "submitted".into()),
            ("author-17".into(), "submitted".into()),
            ("author-17".into(), "submitted".into()),
            ("author-17".into(), "superseded".into()),
        ]
    );
    let revisions: Vec<i64> = sqlx::query_scalar(
        "SELECT r.revision FROM irminsul.skill_releases r
        JOIN irminsul.audit_events a ON a.event_id=r.id AND a.event_type='skill_release_admitted'
        JOIN irminsul.outbox o ON o.event_id=a.event_id
        WHERE r.reviewer='reviewer-17' AND r.author='author-17' AND r.digest=a.skill_digest
        ORDER BY r.revision",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(revisions, [5, 6]);
    let revoked: (String, String) = sqlx::query_as(
        "SELECT x.maintainer,a.skill_version FROM irminsul.skill_revocations x
         JOIN irminsul.audit_events a USING (tenant_id,project_id,event_id)
         JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
         WHERE a.event_type='skill_release_revoked' AND x.reason='Private feedback · withdraw release'",
    ).fetch_one(&owner).await.unwrap();
    assert_eq!(revoked, ("author-17".into(), "1.2.0".into()));
    let safe:bool=sqlx::query_scalar("SELECT NOT EXISTS (
        SELECT FROM irminsul.audit_events e WHERE row_to_json(e)::text ~ 'fixture-secret|user-portal|user-studio|user-peer|@example|Summarize|Private feedback'
        UNION ALL SELECT FROM irminsul.sign_in_failures f WHERE row_to_json(f)::text ~ 'fixture-secret|user-portal|user-studio|user-peer|@example|Summarize|Private feedback')")
        .fetch_one(&owner).await.unwrap();
    assert!(safe);
}

#[path = "oidc/evidence.rs"]
mod evidence;

fn browser_command(owner: &PgPool, scenario: &str) -> Command {
    let opts = owner.connect_options();
    let url = |role: &str, password: &str| {
        format!(
            "postgres://{}:{}@{}:{}/{}",
            role,
            std::env::var(password).unwrap(),
            opts.get_host(),
            opts.get_port(),
            opts.get_database().unwrap()
        )
    };
    let mut command = Command::new("node");
    command
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .args(["tests/e2e/oidc/v17.mjs", env!("CARGO_BIN_EXE_api")])
        .env_clear()
        .env("OTEL_TRACES_EXPORTER", "none")
        .envs(
            ["HOME", "PATH", "LANG", "PORTAL_SCREENSHOTS"]
                .into_iter()
                .filter_map(|k| std::env::var_os(k).map(|v| (k, v))),
        )
        .env(
            "IRMINSUL_PORTAL_DATABASE_URL",
            url("irminsul_portal", "IRMINSUL_PORTAL_PASSWORD"),
        );
    if scenario != "v17" {
        command.arg(scenario);
    } else {
        command.env(
            "IRMINSUL_STUDIO_DATABASE_URL",
            url("irminsul_app", "IRMINSUL_TEST_PASSWORD"),
        );
    }
    command.kill_on_drop(true);
    command
}

async fn browser(owner: &PgPool, scenario: &str) {
    let status = browser_command(owner, scenario).status().await.unwrap();
    assert!(status.success());
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires built Portal, OpenSSL and local Chrome"]
async fn v18_published_agents(owner: PgPool) {
    sqlx::raw_sql(
        "INSERT INTO irminsul.portal_subjects (id,issuer,external_subject)
        VALUES ('00000000-0000-4000-8000-000000000018','https://idp.test','user-portal');
        INSERT INTO irminsul.portal_memberships (tenant_id,project_id,site,subject_id,display_name)
        SELECT 'north',p,'portal',id,'林小安' FROM irminsul.portal_subjects
        CROSS JOIN unnest(ARRAY['review','other']) p;",
    )
    .execute(&owner)
    .await
    .unwrap();
    browser(&owner, "v18").await;
    let saved: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id,agent_id FROM irminsul.portal_favorites ORDER BY project_id",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(
        saved,
        [
            ("other".into(), "report".into()),
            ("review".into(), "external-translate".into())
        ]
    );
    let events: (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE event_type='favorite_added'),
        count(*) FILTER (WHERE event_type='favorite_removed') FROM irminsul.audit_events
        JOIN irminsul.outbox USING (tenant_id,project_id,event_id) WHERE service='portal'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(events, (3, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires built Portal, OpenSSL and local Chrome"]
async fn v19_task_submission(owner: PgPool) {
    sqlx::raw_sql(
        "INSERT INTO irminsul.portal_subjects (id,issuer,external_subject)
        VALUES ('00000000-0000-4000-8000-000000000019','https://idp.test','user-portal');
        INSERT INTO irminsul.portal_memberships (tenant_id,project_id,site,subject_id,display_name)
        SELECT 'north','review','portal',id,'林小安' FROM irminsul.portal_subjects;",
    )
    .execute(&owner)
    .await
    .unwrap();
    browser(&owner, "v19").await;
    let tasks:Vec<(String,i32,Option<String>)>=sqlx::query_as(
        "SELECT submission,attempt,platform_task_id FROM irminsul.portal_tasks ORDER BY submitted_at"
    ).fetch_all(&owner).await.unwrap();
    assert_eq!(
        tasks,
        [
            ("accepted".into(), 2, Some("platform-1".into())),
            ("accepted".into(), 1, Some("platform-2".into())),
            ("denied".into(), 1, None),
        ]
    );
    let evidence:(i64,i64,i64,i64,i64)=sqlx::query_as(
        "SELECT count(*) FILTER(WHERE event_type='task_intent'),
         count(*) FILTER(WHERE outcome='unknown'),
         count(*) FILTER(WHERE event_type='task_submission' AND outcome='accepted' AND task_id=t.platform_task_id),
         count(*) FILTER(WHERE reason_code='key_conflict'),
         count(*) FILTER(WHERE reason_code='gateway_denied')
         FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
         JOIN irminsul.portal_tasks t ON e.tenant_id=t.tenant_id AND e.project_id=t.project_id
         AND e.actor_id=t.subject_id::text AND e.operation_id=t.ref::text"
    ).fetch_one(&owner).await.unwrap();
    assert_eq!(evidence, (4, 1, 2, 1, 1));
    let clean:bool=sqlx::query_scalar("SELECT NOT EXISTS(
        SELECT FROM irminsul.portal_tasks t WHERE row_to_json(t)::text ~ 'private-marker|onerror|ROLE_USER'
        UNION ALL SELECT FROM irminsul.audit_events e WHERE row_to_json(e)::text ~ 'private-marker|onerror|ROLE_USER'
        UNION ALL SELECT FROM irminsul.outbox o WHERE row_to_json(o)::text ~ 'private-marker|onerror|ROLE_USER'
    )").fetch_one(&owner).await.unwrap();
    assert!(clean);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires built Portal, OpenSSL and local Chrome"]
async fn v20_task_tracking(owner: PgPool) {
    sqlx::raw_sql(
        "INSERT INTO irminsul.portal_subjects (id,issuer,external_subject)
        VALUES ('00000000-0000-4000-8000-000000000020','https://idp.test','user-portal');
        INSERT INTO irminsul.portal_memberships (tenant_id,project_id,site,subject_id,display_name)
        SELECT 'north','review','portal',id,'林小安' FROM irminsul.portal_subjects;",
    )
    .execute(&owner)
    .await
    .unwrap();
    browser(&owner, "v20").await;
    let tasks: Vec<(String, String)> = sqlx::query_as(
        "SELECT observed,cancel_outcome FROM irminsul.portal_tasks WHERE cancel_key IS NOT NULL ORDER BY submitted_at",
    ).fetch_all(&owner).await.unwrap();
    assert_eq!(
        tasks,
        [
            ("canceled".into(), "unknown".into()),
            ("completed".into(), "acknowledged".into()),
        ]
    );
    let evidence: (i64,i64,i64) = sqlx::query_as(
        "SELECT count(*) FILTER(WHERE event_type='task_cancel_intent' AND outcome='pending'),
         count(*) FILTER(WHERE event_type='task_cancel_reply'),
         count(*) FILTER(WHERE event_type='task_result')
         FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
         JOIN irminsul.portal_tasks t ON e.tenant_id=t.tenant_id AND e.project_id=t.project_id
         AND e.actor_id=t.subject_id::text AND e.operation_id=t.ref::text AND e.task_id=t.platform_task_id"
    ).fetch_one(&owner).await.unwrap();
    assert_eq!((evidence.0, evidence.1), (2, 2));
    assert!(evidence.2 > 0);
    let clean:bool=sqlx::query_scalar("SELECT NOT EXISTS(
        SELECT FROM irminsul.portal_tasks t WHERE row_to_json(t)::text ~ 'private-answer|onerror|upstream-secret'
        UNION ALL SELECT FROM irminsul.audit_events e WHERE row_to_json(e)::text ~ 'private-answer|onerror|upstream-secret'
        UNION ALL SELECT FROM irminsul.outbox o WHERE row_to_json(o)::text ~ 'private-answer|onerror|upstream-secret'
    )").fetch_one(&owner).await.unwrap();
    assert!(clean);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires built Portal, OpenSSL and local Chrome"]
async fn v21_portal_scope(owner: PgPool) {
    sqlx::raw_sql(
        "INSERT INTO irminsul.portal_subjects (id,issuer,external_subject) VALUES
        ('00000000-0000-4000-8000-000000000021','https://idp.test','user-portal'),
        ('00000000-0000-4000-8000-000000000022','https://idp.test','user-peer');
        INSERT INTO irminsul.portal_memberships (tenant_id,project_id,site,subject_id,display_name)
        SELECT 'north',p,'portal',id,CASE WHEN external_subject='user-peer' THEN '林同事' ELSE '張小安' END
        FROM irminsul.portal_subjects CROSS JOIN unnest(ARRAY['review','other']) p;",
    )
    .execute(&owner)
    .await
    .unwrap();
    browser(&owner, "v21").await;
    // The requester gets the rejection. Even the audit row must not contain
    // the foreign owner's reference, task ID or supplied request data.
    let decisions: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT s.external_subject,e.project_id,e.reason_code
        FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
        JOIN irminsul.portal_subjects s ON s.id::text=e.actor_id
        WHERE e.service='portal' AND e.tenant_id='north' AND e.event_type='portal_denied'
        AND e.outcome='denied' AND e.task_id IS NULL AND e.operation_id=e.event_id::text",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    for (subject, project, reasons) in [
        (
            "user-peer",
            "review",
            &["task_read", "task_cancel", "memory", "export"][..],
        ),
        (
            "user-portal",
            "other",
            &["task_read", "task_cancel", "export"],
        ),
        (
            "user-portal",
            "review",
            &[
                "task_history",
                "task_read",
                "task_cancel",
                "task_submit",
                "catalog",
                "memory",
                "export",
            ],
        ),
    ] {
        for reason in reasons {
            assert!(
                decisions.contains(&(subject.into(), project.into(), (*reason).into())),
                "missing {project} {reason}"
            );
        }
    }
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.portal_tasks),
            (SELECT count(*) FROM irminsul.portal_tasks WHERE cancel_key IS NOT NULL),
            (SELECT count(*) FROM irminsul.memory_sessions),
            (SELECT count(*) FROM irminsul.memory_turns)",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(counts, (1, 0, 0, 0));
    let safe:bool=sqlx::query_scalar("SELECT NOT EXISTS (
        SELECT FROM irminsul.audit_events e WHERE row_to_json(e)::text ~ 'owner-only|private-memory|user-peer|user-portal'
        UNION ALL SELECT FROM irminsul.outbox o WHERE row_to_json(o)::text ~ 'owner-only|private-memory'
        UNION ALL SELECT FROM irminsul.sign_in_failures f WHERE row_to_json(f)::text ~ 'owner-only|private-memory'
        UNION ALL SELECT FROM irminsul.audit_events e WHERE e.actor_id='00000000-0000-4000-8000-000000000022'
        AND (e.task_id IS NOT NULL OR e.operation_id IN (SELECT ref::text FROM irminsul.portal_tasks)))")
        .fetch_one(&owner).await.unwrap();
    assert!(safe);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires built Portal, OpenSSL and local Chrome"]
async fn v22_portal_interactions(owner: PgPool) {
    // Simulate the idle deadline deterministically. Only the disposable
    // test database can age a session after the last keyboard action.
    sqlx::raw_sql(
        "INSERT INTO irminsul.portal_subjects (id,issuer,external_subject)
        VALUES ('00000000-0000-4000-8000-000000000023','https://idp.test','user-portal');
        INSERT INTO irminsul.portal_memberships (tenant_id,project_id,site,subject_id,display_name)
        SELECT 'north','review','portal',id,'林小安' FROM irminsul.portal_subjects;
        CREATE FUNCTION irminsul.v22_idle() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            UPDATE irminsul.portal_sessions SET last_seen=clock_timestamp()-interval '16 minutes'
              WHERE subject_id=NEW.subject_id AND tenant_id=NEW.tenant_id AND project_id=NEW.project_id;
            RETURN NEW;
        END $$;
        CREATE TRIGGER v22_expire AFTER INSERT ON irminsul.portal_favorites
            FOR EACH ROW EXECUTE FUNCTION irminsul.v22_idle();",
    )
    .execute(&owner)
    .await
    .unwrap();
    browser(&owner, "v22").await;
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.portal_tasks WHERE submission='accepted'),
         (SELECT count(*) FROM irminsul.audit_events WHERE event_type='task_intent'),
         (SELECT count(*) FROM irminsul.portal_favorites),
         (SELECT count(*) FROM irminsul.portal_sessions)",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(counts, (2, 2, 1, 0));
}
