use super::*;
use crate::portal::{SessionUse, Sessions, Site};

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn web_sessions_recheck_scope_on_one_connection(owner: PgPool) {
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_portal")
        .password(&std::env::var("IRMINSUL_PORTAL_PASSWORD").unwrap());
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    // The Portal cannot read, export, append, reset or erase sandbox memory,
    // even if given a valid runtime ID. It cannot read audit payloads either.
    let exposed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM unnest(ARRAY['memory_sessions','memory_bindings',
             'memory_turns','deletion_markers','audit_events','outbox']) r
         WHERE has_any_column_privilege('irminsul.' || r,'SELECT')
           OR (r NOT IN ('audit_events','outbox') AND
              (has_any_column_privilege('irminsul.' || r,'INSERT,UPDATE')
                OR has_table_privilege('irminsul.' || r,'DELETE'))))",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!exposed);
    let scope = principal("north", "one", "unused").scope;
    for wrong in [owner.clone(), app_pool(&owner).await] {
        assert!(matches!(
            Sessions::new(wrong, Site::Portal, scope.clone()).await,
            Err(Error::UnsafeRole)
        ));
    }
    assert!(
        sqlx::query("SELECT * FROM irminsul.drafts")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("SELECT * FROM irminsul.sign_in_failures")
            .execute(&pool)
            .await
            .is_err()
    );
    sqlx::raw_sql(
        "INSERT INTO irminsul.portal_subjects (issuer,external_subject)
            VALUES ('idp','alice'),('other','alice'),('idp','bob');
        INSERT INTO irminsul.portal_memberships (tenant_id,project_id,subject_id,site,display_name)
        SELECT 'north',p,id,'portal',external_subject FROM irminsul.portal_subjects
        CROSS JOIN unnest(ARRAY['one','two']) p WHERE issuer='idp';",
    )
    .execute(&owner)
    .await
    .unwrap();
    let sessions = Sessions::new(pool.clone(), Site::Portal, scope.clone())
        .await
        .unwrap();
    let other = Sessions::new(
        pool.clone(),
        Site::Portal,
        ProjectScope {
            project: "two".into(),
            ..scope
        },
    )
    .await
    .unwrap();
    let hash = &[1u8; 32];
    assert!(matches!(
        sessions.login("other", "alice", hash).await,
        Err(Error::Forbidden)
    ));
    sessions.login("idp", "alice", hash).await.unwrap();
    assert!(
        other
            .resolve(hash, SessionUse::Activity)
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query("UPDATE irminsul.portal_sessions SET last_seen=now()-interval '10 minutes'")
        .execute(&owner)
        .await
        .unwrap();
    let account = sessions
        .resolve(hash, SessionUse::Poll)
        .await
        .unwrap()
        .unwrap();
    let idle: bool = sqlx::query_scalar(
        "SELECT last_seen < now()-interval '9 minutes' FROM irminsul.portal_sessions",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(idle, "automatic refresh must not extend the idle deadline");
    let alice = account.subject;
    sessions.login("idp", "bob", &[2; 32]).await.unwrap();
    let bob = sessions
        .resolve(&[2; 32], SessionUse::Activity)
        .await
        .unwrap()
        .unwrap()
        .subject;
    assert_ne!(alice, bob);
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    for (project, id, digest, allowed, commit) in [
        ("one", alice, 1u8, true, true),
        ("one", bob, 2, false, false),
        ("two", alice, 1, false, true),
        ("one", alice, 2, false, true),
        ("one", alice, 0, false, false),
    ] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('irminsul.tenant','north',true),set_config('irminsul.project',$1,true),
           set_config('irminsul.actor',$2,true),set_config('irminsul.session_hash',encode($3,'hex'),true)")
            .bind(project).bind(id.to_string()).bind([digest;32].as_slice()).execute(&mut *tx).await.unwrap();
        if allowed {
            sqlx::query(
                "INSERT INTO irminsul.portal_favorites (tenant_id,project_id,subject_id,agent_id)
                VALUES ('north','one',$1,'sample')",
            )
            .bind(alice)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query("INSERT INTO irminsul.portal_tasks (tenant_id,project_id,subject_id,agent_id,request_key,fingerprint)
                VALUES ('north','one',$1,'sample','key',$2)").bind(alice).bind(hash.as_slice()).execute(&mut *tx).await.unwrap();
        }
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM irminsul.portal_tasks),
            (SELECT count(*) FROM irminsul.portal_favorites)",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(counts, if allowed { (1, 1) } else { (0, 0) });
        if commit {
            tx.commit().await.unwrap()
        } else {
            tx.rollback().await.unwrap()
        }
        let clean:(i32,bool,i64,i64)=sqlx::query_as("SELECT pg_backend_pid(),irminsul.actor() IS NULL,
            (SELECT count(*) FROM irminsul.portal_sessions),(SELECT count(*) FROM irminsul.portal_tasks)")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(clean, (pid, true, 0, 0));
    }
    assert!(
        sessions
            .catalog_favorites(&account)
            .await
            .unwrap()
            .contains("sample")
    );
    sqlx::query(
        "REVOKE INSERT (tenant_id,project_id,event_id) ON irminsul.outbox FROM irminsul_portal",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(matches!(
        sessions.catalog_favorites(&account).await,
        Err(Error::Database(_))
    ));
    let catalog_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.audit_events WHERE event_type='catalog_read'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(
        catalog_events, 1,
        "failed delivery reservation must roll back the read"
    );
    sqlx::query(
        "GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_portal",
    )
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query("UPDATE irminsul.portal_memberships SET active=false WHERE subject_id=$1")
        .bind(alice)
        .execute(&owner)
        .await
        .unwrap();
    assert!(matches!(
        sessions.catalog_favorites(&account).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        sessions.favorite(&account, "sample", true).await,
        Err(Error::Forbidden)
    ));
    assert!(
        sessions
            .resolve(hash, SessionUse::Activity)
            .await
            .unwrap()
            .is_none()
    );
    for (key, statement) in [
        (
            2,
            "UPDATE irminsul.portal_sessions SET last_seen=now()-interval '16 minutes'",
        ),
        (
            3,
            "UPDATE irminsul.portal_sessions SET created_at=now()-interval '9 hours'",
        ),
    ] {
        if key == 3 {
            sessions.login("idp", "bob", &[key; 32]).await.unwrap();
        }
        sqlx::query(statement).execute(&owner).await.unwrap();
        assert!(
            sessions
                .resolve(&[key; 32], SessionUse::Poll)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn web_login_requires_evidence_and_a_current_studio_role(owner: PgPool) {
    sqlx::raw_sql("INSERT INTO irminsul.portal_subjects (issuer,external_subject) VALUES ('idp','alice');
        INSERT INTO irminsul.portal_memberships (tenant_id,project_id,subject_id,site,display_name,studio_actor)
            SELECT 'north','one',id,'studio','Author','author' FROM irminsul.portal_subjects;
        INSERT INTO irminsul.project_roles VALUES ('north','one','author','author');
        REVOKE INSERT ON irminsul.outbox FROM irminsul_app;")
        .execute(&owner).await.unwrap();
    let sessions = Sessions::new(
        app_pool(&owner).await,
        Site::Studio,
        principal("north", "one", "unused").scope,
    )
    .await
    .unwrap();
    let key = &[7u8; 32];
    assert!(matches!(
        sessions.login("idp", "alice", key).await,
        Err(Error::Database(_))
    ));
    let count: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM irminsul.portal_sessions)+
        (SELECT count(*) FROM irminsul.audit_events)",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(count, 0);
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    sessions.login("idp", "alice", key).await.unwrap();
    assert!(
        sessions
            .resolve(key, SessionUse::Activity)
            .await
            .unwrap()
            .is_some()
    );
    sqlx::query("DELETE FROM irminsul.project_roles WHERE actor_id='author'")
        .execute(&owner)
        .await
        .unwrap();
    assert!(
        sessions
            .resolve(key, SessionUse::Activity)
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        sessions.login("idp", "alice", key).await,
        Err(Error::Forbidden)
    ));
    sqlx::query("INSERT INTO irminsul.project_roles VALUES ('north','one','author','author')")
        .execute(&owner)
        .await
        .unwrap();
    assert!(
        sessions
            .resolve(key, SessionUse::Activity)
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn submission_requires_durable_evidence_and_a_current_lease(owner: PgPool) {
    use crate::portal::submissions::{Admission, Outcome};
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_portal")
        .password(&std::env::var("IRMINSUL_PORTAL_PASSWORD").unwrap());
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    let sessions = Sessions::new(
        pool,
        Site::Portal,
        principal("north", "one", "unused").scope,
    )
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO irminsul.portal_subjects (issuer,external_subject) VALUES ('idp','member');
        INSERT INTO irminsul.portal_memberships (tenant_id,project_id,subject_id,site,display_name)
        SELECT 'north','one',id,'portal','Member' FROM irminsul.portal_subjects;",
    )
    .execute(&owner)
    .await
    .unwrap();
    let login = &[1u8; 32];
    sessions.login("idp", "member", login).await.unwrap();
    let account = sessions
        .resolve(login, SessionUse::Activity)
        .await
        .unwrap()
        .unwrap();
    let reserve = || sessions.reserve_submission(&account, "key", "test", "text", &[7; 32]);
    let revoke =
        "REVOKE INSERT (tenant_id,project_id,event_id) ON irminsul.outbox FROM irminsul_portal";
    let restore =
        "GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_portal";
    sqlx::query(revoke).execute(&owner).await.unwrap();
    assert!(reserve().await.is_err());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM irminsul.portal_tasks")
            .fetch_one(&owner)
            .await
            .unwrap(),
        0
    );
    sqlx::query(restore).execute(&owner).await.unwrap();
    let Admission::Dispatch(stale) = reserve().await.unwrap() else {
        panic!()
    };
    let reference = stale.reference();
    assert!(matches!(reserve().await.unwrap(),Admission::Pending(id) if id==reference));
    sqlx::query("UPDATE irminsul.portal_tasks SET lease_until=now()-interval '1 minute'")
        .execute(&owner)
        .await
        .unwrap();
    assert!(matches!(
        sessions
            .reserve_submission(&account, "key", "test", "text", &[8; 32])
            .await
            .unwrap(),
        Admission::Unknown
    ));
    let Admission::Dispatch(retry) = reserve().await.unwrap() else {
        panic!()
    };
    assert!(
        sessions
            .finish_submission(&account, stale, Outcome::Accepted("late"))
            .await
            .is_err()
    );
    sqlx::query(revoke).execute(&owner).await.unwrap();
    assert!(
        sessions
            .finish_submission(&account, retry, Outcome::Accepted("original"))
            .await
            .is_err()
    );
    assert!(!sessions.confirmed(&account, reference).await.unwrap());
    sqlx::query(restore).execute(&owner).await.unwrap();
    sqlx::query("UPDATE irminsul.portal_tasks SET lease_until=now()-interval '1 minute'")
        .execute(&owner)
        .await
        .unwrap();
    let Admission::Dispatch(recovered) = reserve().await.unwrap() else {
        panic!()
    };
    assert_eq!(recovered.reference(), reference);
    sessions
        .finish_submission(&account, recovered, Outcome::Accepted("original"))
        .await
        .unwrap();
    assert!(matches!(
        sessions
            .reserve_submission(&account, "key", "test", "text", &[8; 32])
            .await
            .unwrap(),
        Admission::Unknown
    ));
    for n in 1..10 {
        assert!(matches!(
            sessions
                .reserve_submission(&account, &n.to_string(), "test", "text", &[7; 32])
                .await
                .unwrap(),
            Admission::Dispatch(_)
        ));
    }
    assert!(matches!(
        sessions
            .reserve_submission(&account, "extra", "test", "text", &[7; 32])
            .await
            .unwrap(),
        Admission::RateLimited
    ));
    assert!(matches!(reserve().await.unwrap(),Admission::Accepted(id) if id==reference));
    assert!(matches!(
        sessions
            .reserve_submission(&account, "key", "other", "text", &[7; 32])
            .await
            .unwrap(),
        Admission::Conflict
    ));
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn portal_tracking_fences_cancellation_and_stale_reads(owner: PgPool) {
    use crate::portal::{
        submissions::{Admission, Outcome},
        tracking::{CancelReply, Cancellation},
    };
    let options = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("irminsul_portal")
        .password(&std::env::var("IRMINSUL_PORTAL_PASSWORD").unwrap());
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    let sessions = Sessions::new(
        pool,
        Site::Portal,
        principal("north", "one", "unused").scope,
    )
    .await
    .unwrap();
    sqlx::raw_sql("INSERT INTO irminsul.portal_subjects (issuer,external_subject) VALUES ('idp','member'),('idp','other');
        INSERT INTO irminsul.portal_memberships (tenant_id,project_id,subject_id,site,display_name)
        SELECT 'north','one',id,'portal','Member' FROM irminsul.portal_subjects;").execute(&owner).await.unwrap();
    let login = &[1u8; 32];
    let second = &[2u8; 32];
    sessions.login("idp", "member", login).await.unwrap();
    sessions.login("idp", "other", second).await.unwrap();
    let account = sessions
        .resolve(login, SessionUse::Activity)
        .await
        .unwrap()
        .unwrap();
    let outsider = sessions
        .resolve(second, SessionUse::Activity)
        .await
        .unwrap()
        .unwrap();
    let binding = &[7u8; 32];
    let allowed = ["test".to_owned()];
    let mut ids = Vec::new();
    for i in 0..7 {
        let key = format!("id-{i}");
        let Admission::Dispatch(lease) = sessions
            .reserve_submission(&account, &key, "test", "text", binding)
            .await
            .unwrap()
        else {
            panic!()
        };
        ids.push(lease.reference());
        sessions
            .finish_submission(&account, lease, Outcome::Accepted(&key))
            .await
            .unwrap();
    }
    let history = sessions
        .history(&account, binding, &allowed, Some("pending"), None)
        .await
        .unwrap();
    assert_eq!(history.len(), 7);
    assert_eq!(history[5].reference, ids[1]);
    assert_eq!(
        sessions
            .history(&account, binding, &allowed, None, Some(ids[1]))
            .await
            .unwrap()[0]
            .reference,
        ids[0]
    );
    assert!(
        sessions
            .history(&outsider, binding, &allowed, None, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        sessions.owned_task(&outsider, ids[0], binding).await,
        Err(Error::NotFound)
    ));
    assert!(
        sessions
            .owned_task(&account, ids[0], &[9; 32])
            .await
            .is_err()
    );
    let task = &history[0];
    let reserve = || sessions.request_cancel(&account, task, binding, "cancel1");
    let revoke =
        "REVOKE INSERT (tenant_id,project_id,event_id) ON irminsul.outbox FROM irminsul_portal";
    let restore =
        "GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_portal";
    sqlx::query(revoke).execute(&owner).await.unwrap();
    assert!(reserve().await.is_err());
    sqlx::query(restore).execute(&owner).await.unwrap();
    let (a, b) = tokio::join!(reserve(), reserve());
    assert!(matches!(
        (a.unwrap(), b.unwrap()),
        (Cancellation::Send, Cancellation::Reconcile)
            | (Cancellation::Reconcile, Cancellation::Send)
    ));
    assert!(matches!(
        sessions
            .request_cancel(&account, &history[1], binding, "cancel1")
            .await
            .unwrap(),
        Cancellation::Conflict
    ));
    let observed =
        |version, state| sessions.observe_task(&account, task, binding, version, state, true);
    sqlx::query(revoke).execute(&owner).await.unwrap();
    assert!(observed(4, "completed").await.is_err());
    sqlx::query(restore).execute(&owner).await.unwrap();
    assert_eq!(
        sessions
            .owned_task(&account, task.reference, binding)
            .await
            .unwrap()
            .status,
        "cancel_requested"
    );
    assert_eq!(observed(4, "completed").await.unwrap().status, "completed");
    sessions
        .cancel_reply(&account, task, "cancel1", CancelReply::Unknown)
        .await
        .unwrap();
    assert!(observed(3, "working").await.is_err());
    assert!(observed(5, "canceled").await.is_err());
    assert_eq!(
        sessions
            .owned_task(&account, task.reference, binding)
            .await
            .unwrap()
            .status,
        "completed"
    );
    assert!(matches!(reserve().await.unwrap(), Cancellation::Reconcile));

    // Membership changes while a lookup is in flight. Reinstating the grant
    // must not revive the session or admit a delayed reply.
    sqlx::query("UPDATE irminsul.portal_memberships SET active=false WHERE subject_id=$1")
        .bind(account.subject)
        .execute(&owner)
        .await
        .unwrap();
    sqlx::query("UPDATE irminsul.portal_memberships SET active=true WHERE subject_id=$1")
        .bind(account.subject)
        .execute(&owner)
        .await
        .unwrap();
    assert!(matches!(
        observed(6, "completed").await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        sessions
            .history(&account, binding, &allowed, None, None)
            .await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        sessions
            .request_cancel(&account, &history[1], binding, "late")
            .await,
        Err(Error::Forbidden)
    ));
    sessions.denied(&account, "task_read").await.unwrap();
    let failures: i64 =
        sqlx::query_scalar("SELECT count(*) FROM irminsul.sign_in_failures WHERE reason='session'")
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(failures, 1);
}
