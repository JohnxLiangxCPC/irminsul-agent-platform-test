use sqlx::PgPool;
use tokio::process::Command;

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires built sites, OpenSSL and local Chrome"]
async fn v17_separate_sites(owner: PgPool) {
    sqlx::raw_sql("INSERT INTO irminsul.project_roles VALUES ('north','review','author-17','author');
        INSERT INTO irminsul.portal_subjects (issuer,external_subject)
            VALUES ('https://idp.test','user-portal'),('https://idp.test','user-studio');
        INSERT INTO irminsul.portal_memberships
            (tenant_id,project_id,site,subject_id,display_name,studio_actor)
            SELECT 'north','review','portal',id,'入口使用者',NULL FROM irminsul.portal_subjects WHERE external_subject='user-portal'
            UNION ALL SELECT 'north','review','studio',id,'測試作者','author-17' FROM irminsul.portal_subjects WHERE external_subject='user-studio';")
        .execute(&owner).await.unwrap();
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
    let status = Command::new("node")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .args(["tests/e2e/oidc/v17.mjs", env!("CARGO_BIN_EXE_api")])
        .env_clear()
        .envs(
            ["HOME", "PATH", "LANG"]
                .into_iter()
                .filter_map(|k| std::env::var_os(k).map(|v| (k, v))),
        )
        .env(
            "IRMINSUL_PORTAL_DATABASE_URL",
            url("irminsul_portal", "IRMINSUL_PORTAL_PASSWORD"),
        )
        .env(
            "IRMINSUL_STUDIO_DATABASE_URL",
            url("irminsul_app", "IRMINSUL_TEST_PASSWORD"),
        )
        .kill_on_drop(true)
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let counts:(i64,i64,i64,i64)=sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.portal_sessions),
                (SELECT count(*) FROM irminsul.drafts WHERE updated_by='author-17'),
                (SELECT count(*) FROM irminsul.audit_events JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
                  WHERE event_type IN ('login','logout') AND service IN ('portal','studio')),
                (SELECT count(*) FROM irminsul.sign_in_failures WHERE reason='callback')",
    ).fetch_one(&owner).await.unwrap();
    assert_eq!((counts.0, counts.1, counts.2), (0, 1, 4));
    assert!(counts.3 >= 9);
    let safe:bool=sqlx::query_scalar("SELECT NOT EXISTS (
        SELECT FROM irminsul.audit_events e WHERE row_to_json(e)::text ~ 'fixture-secret|user-portal|user-studio|@example|Summarize'
        UNION ALL SELECT FROM irminsul.sign_in_failures f WHERE row_to_json(f)::text ~ 'fixture-secret|user-portal|user-studio|@example|Summarize')")
        .fetch_one(&owner).await.unwrap();
    assert!(safe);
}
