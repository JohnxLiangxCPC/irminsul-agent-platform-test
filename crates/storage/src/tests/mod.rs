mod drafts;
mod evidence;
mod portal;
mod sessions;
mod skill_drafts;
mod skill_reviews;

use super::*;
use sqlx::postgres::PgPoolOptions;

async fn app_pool(owner: &PgPool) -> PgPool {
    let password = std::env::var("IRMINSUL_TEST_PASSWORD").expect("use ci/with-postgres.sh");
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_app")
        .password(&password);
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap()
}

fn principal(tenant: &str, project: &str, actor: &str) -> Identity {
    Identity {
        scope: ProjectScope {
            tenant: tenant.into(),
            project: project.into(),
        },
        actor: actor.into(),
    }
}

async fn unscoped(pool: &PgPool, pid: i32) {
    let (backend, no_settings, agents, grants): (i32, bool, i64, i64) = sqlx::query_as(
        "SELECT pg_backend_pid(),
          nullif(current_setting('irminsul.tenant', true),'') IS NULL AND
          nullif(current_setting('irminsul.project', true),'') IS NULL AND
          irminsul.actor() IS NULL,
          (SELECT count(*) FROM irminsul.agents),
          (SELECT count(*) FROM irminsul.connections)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((backend, no_settings, agents, grants), (pid, true, 0, 0));
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn v02_isolation_on_reused_connection(owner: PgPool) -> Result<(), Error> {
    sqlx::raw_sql(include_str!("identities.sql"))
        .execute(&owner)
        .await?;
    let app = app_pool(&owner).await;
    let (pid, login, owns_table): (i32, String, bool) = sqlx::query_as(
        "SELECT pg_backend_pid(), current_user::text, relowner = current_user::regrole
         FROM pg_class WHERE oid = 'irminsul.agents'::regclass",
    )
    .fetch_one(&app)
    .await?;
    assert_eq!(login, "irminsul_app");
    assert!(!owns_table);
    unscoped(&app, pid).await;
    for (tenant, project, actor, connection, agent, role, rollback) in [
        ("north", "review", "alice", 1, 0x11, Role::Author, false),
        ("south", "review", "alice", 3, 0x12, Role::Viewer, true),
        ("north", "other", "alice", 4, 0x13, Role::Author, true),
        ("north", "review", "bob", 2, 0x11, Role::Viewer, false),
        ("south", "review", "alice", 3, 0x12, Role::Viewer, false),
    ] {
        let mut scoped = ScopedTx::begin(&app, &principal(tenant, project, actor)).await?;
        scoped.require_role(role).await?;
        assert!(matches!(
            scoped.require_role(Role::Publisher).await,
            Err(Error::Forbidden)
        ));
        let expected = Uuid::from_u128(connection);
        let (allowed, denied) = if actor == "bob" {
            ("restricted", "sandbox")
        } else {
            ("sandbox", "restricted")
        };
        assert_eq!(scoped.connection_id(allowed).await?, Some(expected));
        assert_eq!(scoped.connection_id(denied).await?, None);

        // Deliberately omit application filters to exercise both RLS boundaries.
        let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM irminsul.connections")
            .fetch_all(&mut *scoped.tx)
            .await?;
        assert_eq!(ids, [expected]);
        let agents: Vec<(i32, Uuid)> =
            sqlx::query_as("SELECT pg_backend_pid(),id FROM irminsul.agents")
                .fetch_all(&mut *scoped.tx)
                .await?;
        assert_eq!(agents, [(pid, Uuid::from_u128(agent))]);
        if rollback {
            scoped.rollback().await?;
        } else {
            scoped.commit().await?;
        }
        unscoped(&app, pid).await;
    }
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn membership_and_database_privileges_are_required(owner: PgPool) -> Result<(), Error> {
    sqlx::raw_sql(include_str!("identities.sql"))
        .execute(&owner)
        .await?;
    let app = app_pool(&owner).await;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&app)
        .await?;
    let alice = principal("north", "review", "alice");
    assert!(matches!(
        ScopedTx::begin(&owner, &alice).await,
        Err(Error::UnsafeRole)
    ));
    for unknown in [
        principal("north", "review", ""),
        principal("north", "review", "unknown"),
        principal("south", "review", "bob"),
        principal("north", "other", "bob"),
    ] {
        assert!(matches!(
            ScopedTx::begin(&app, &unknown).await,
            Err(Error::Forbidden)
        ));
        unscoped(&app, pid).await;
    }

    let mut publisher = ScopedTx::begin(&app, &principal("north", "review", "pat")).await?;
    publisher.require_role(Role::Publisher).await?;
    assert!(matches!(
        publisher.require_role(Role::Author).await,
        Err(Error::Forbidden)
    ));
    assert_eq!(publisher.connection_id("sandbox").await?, None);
    drop(publisher);
    unscoped(&app, pid).await;

    let mut scoped = ScopedTx::begin(&app, &alice).await?;
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id='alice'")
        .execute(&owner)
        .await?;
    assert_eq!(scoped.connection_id("sandbox").await?, None);
    sqlx::query("DELETE FROM irminsul.project_roles WHERE actor_id='alice'")
        .execute(&owner)
        .await?;
    assert!(matches!(
        scoped.require_role(Role::Author).await,
        Err(Error::Forbidden)
    ));
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.agents")
        .fetch_one(&mut *scoped.tx)
        .await?;
    assert_eq!(visible, 0);
    scoped.rollback().await?;
    unscoped(&app, pid).await;
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn rejected_writes_and_failed_transactions_leave_no_scope(
    owner: PgPool,
) -> Result<(), Error> {
    sqlx::raw_sql(include_str!("identities.sql"))
        .execute(&owner)
        .await?;
    let app = app_pool(&owner).await;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&app)
        .await?;
    for (actor, statement, expected) in [
        (
            "bob",
            "INSERT INTO irminsul.agents (tenant_id,project_id,slug) VALUES ('north','review','new')",
            "42501",
        ),
        (
            "alice",
            "INSERT INTO irminsul.agents (tenant_id,project_id,slug) VALUES ('south','review','new')",
            "42501",
        ),
        (
            "alice",
            "INSERT INTO irminsul.agents (tenant_id,project_id,slug) VALUES ('north','other','new')",
            "42501",
        ),
        (
            "alice",
            "INSERT INTO irminsul.agents (tenant_id,project_id,slug) VALUES ('north','review','same')",
            "23505",
        ),
        (
            "alice",
            "INSERT INTO irminsul.drafts (tenant_id,project_id,agent_id,definition,updated_by)
                  VALUES ('north','review','00000000-0000-0000-0000-000000000012','{}','alice')",
            "23503",
        ),
        (
            "alice",
            "INSERT INTO irminsul.project_roles VALUES ('north','review','alice','publisher')",
            "42501",
        ),
        (
            "alice",
            "UPDATE irminsul.versions SET content = '{}'",
            "42501",
        ),
        ("alice", "DELETE FROM irminsul.audit_events", "42501"),
        (
            "alice",
            "UPDATE irminsul.draft_changes SET revision = 9",
            "42501",
        ),
        ("alice", "DELETE FROM irminsul.draft_changes", "42501"),
        ("alice", "CREATE TABLE irminsul.forbidden (id int)", "42501"),
    ] {
        let mut scoped = ScopedTx::begin(&app, &principal("north", "review", actor)).await?;
        let error = sqlx::query(statement)
            .execute(&mut *scoped.tx)
            .await
            .unwrap_err();
        let database = error
            .as_database_error()
            .expect("PostgreSQL rejected the write");
        assert_eq!(database.code().as_deref(), Some(expected), "{statement}");
        scoped.rollback().await?;
        unscoped(&app, pid).await;
    }
    let alice = principal("north", "review", "alice");
    let mut scoped = ScopedTx::begin(&app, &alice).await?;
    sqlx::query("INSERT INTO irminsul.agents (tenant_id,project_id,slug) VALUES ('north','review','temporary')")
        .execute(&mut *scoped.tx).await?;
    scoped.rollback().await?;
    unscoped(&app, pid).await;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM irminsul.agents WHERE slug='temporary'")
            .fetch_one(&owner)
            .await?;
    assert_eq!(count, 0);
    Ok(())
}
