use super::{app_pool, principal};
use crate::{
    Identity, ScopedTx,
    drafts::DraftStore,
    memory::{ContentKey, Sessions},
    runtime::{Execution, Lease, Queue, Submission},
};
use ::memory::{Append, Budget, Failure, Limits, MemoryStore, Mode, Pair, Scope, Turn};
use contracts::pr;
use definition::Policy;
use executor::{Action, Journal};
use sqlx::PgPool;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

mod archive;
mod fake;
mod fencing;
mod restore;

const YAML: &str = include_str!("../../../../spec/fixtures/pr-summarizer.yaml");

fn pair() -> Pair {
    Pair {
        user: "Summarize PR 123.".into(),
        answer: "Synthetic answer: five to three.".into(),
    }
}
fn review(text: &Pair) -> Option<Pair> {
    (text == &pair()).then(|| Pair {
        user: "Summarize PR.".into(),
        answer: text.answer.clone(),
    })
}
fn budget() -> Budget {
    Budget {
        model_tokens: 4096,
        instructions: 100,
        schemas: 20,
        input: 30,
        output: 512,
        pending_pairs: 0,
        count: |_| 20,
    }
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

struct Fixture {
    owner: PgPool,
    pool: PgPool,
    service: Identity,
    session: Uuid,
    agent: Uuid,
    version: Uuid,
    key: ContentKey,
}

impl Fixture {
    async fn new(owner: PgPool) -> Self {
        sqlx::raw_sql(include_str!("identities.sql"))
            .execute(&owner)
            .await
            .unwrap();
        sqlx::query("INSERT INTO irminsul.project_roles VALUES ('north','review','agent-runtime','runtime')")
            .execute(&owner).await.unwrap();
        let pool = app_pool(&owner).await;
        let service = principal("north", "review", "agent-runtime");
        let author = principal("north", "review", "alice");
        let drafts = DraftStore {
            pool: &pool,
            identity: &author,
        };
        let mut catalog = pr::fixture_catalog();
        catalog.scope = service.scope.clone();
        let policy = Policy {
            allow_session: true,
            ..Policy::default()
        };
        let draft = drafts
            .create("make", &YAML.replace("mode: task", "mode: session"))
            .await
            .unwrap();
        let version = drafts
            .freeze("freeze", draft, &catalog, &policy)
            .await
            .unwrap();
        let session = sqlx::query_scalar(
            "INSERT INTO irminsul.memory_sessions (tenant_id,project_id,subject_id,environment,version_id,author_grant,connection_grant)
             VALUES ('north','review','alice','sandbox',$1,'author','00000000-0000-0000-0000-000000000001') RETURNING id"
        ).bind(version.version_id).fetch_one(&owner).await.unwrap();
        let key = ContentKey::new(&[7; 32]);
        Self {
            owner,
            pool,
            service,
            session,
            agent: draft.agent_id,
            version: version.version_id,
            key,
        }
    }

    fn queue(&self) -> Queue<'_> {
        Queue {
            pool: &self.pool,
            service: &self.service,
        }
    }
    fn store(&self) -> Sessions<'_> {
        Sessions {
            pool: &self.pool,
            service: &self.service,
            key: &self.key,
            review,
            alarm: || {},
        }
    }

    async fn task(&self, n: u128) -> (Scope, Lease) {
        let mapping = self
            .queue()
            .admit(&Submission {
                environment: "sandbox".into(),
                deployment: pr::DEPLOYMENT.into(),
                agent: pr::AGENT.into(),
                version_id: self.version,
                platform_task_id: format!("task-{n}"),
                subject: "alice".into(),
                operation_id: format!("message-{n}"),
                input: pair().user,
                expires_at: now() + 300,
            })
            .await
            .unwrap();
        // Stand in for the independent binding issuer, never the runtime login.
        let generation = sqlx::query_scalar(
            "INSERT INTO irminsul.memory_bindings (tenant_id,project_id,session_id,generation,run_id,valid_until)
             SELECT tenant_id,project_id,id,generation,$2,now()+interval '5 minutes'
             FROM irminsul.memory_sessions WHERE id=$1 RETURNING generation"
        ).bind(self.session).bind(mapping.run_id).fetch_one(&self.owner).await.unwrap();
        let lease = self
            .queue()
            .claim(Uuid::from_u128(n))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lease.run_id, mapping.run_id);
        (
            Scope {
                project: self.service.scope.clone(),
                user: lease.subject.clone(),
                environment: lease.environment.clone(),
                agent: self.agent,
                version: lease.version_id,
                session: self.session,
                generation,
                run: lease.run_id,
                lease_epoch: lease.lease_epoch,
            },
            lease,
        )
    }

    async fn complete(&self, lease: &mut Lease, answer: String) {
        let queue = self.queue();
        let mut journal = Execution::new(&queue, lease);
        journal.intent(1, Action::Model).await.unwrap();
        journal.finish(&Ok(answer)).await.unwrap();
    }

    async fn stored(&self) -> Scope {
        let (first, mut lease) = self.task(1).await;
        assert!(
            self.store()
                .load(&first, budget())
                .await
                .unwrap()
                .is_empty()
        );
        self.complete(&mut lease, pair().answer).await;
        assert_eq!(
            self.store().append(&first, &pair()).await,
            Ok(Append::Stored)
        );
        first
    }
}

async fn contract(store: &impl MemoryStore, a: &Scope, b: &Scope, mut finish: impl AsyncFnMut()) {
    assert!(
        Mode::default()
            .context(store, budget())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        Mode::default().record(store, &pair()).await,
        Ok(Append::Skipped)
    );
    let mode = Mode::Session(a);
    assert!(mode.context(store, budget()).await.unwrap().is_empty());
    assert!(matches!(store.load(b, budget()).await, Err(Failure::Busy)));
    assert_eq!(mode.record(store, &pair()).await, Err(Failure::Denied));
    finish().await;
    assert_eq!(mode.record(store, &pair()).await, Ok(Append::Stored));
    assert_eq!(mode.record(store, &pair()).await, Ok(Append::Replayed));
    assert!(
        Mode::default()
            .context(store, budget())
            .await
            .unwrap()
            .is_empty()
    );
    let turns = store.load(b, budget()).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].run, a.run);
    assert_eq!(turns[0].text.user, "Summarize PR.");
    assert_eq!(turns[0].text.answer, pair().answer);
    assert!(
        store
            .load(
                b,
                Budget {
                    model_tokens: 662,
                    ..budget()
                }
            )
            .await
            .unwrap()
            .is_empty()
    );
    let foreign = Scope {
        user: "bob".into(),
        ..b.clone()
    };
    assert!(matches!(
        store.load(&foreign, budget()).await,
        Err(Failure::Denied)
    ));
    assert_eq!(store.reset(b).await, Ok(2));
    assert!(matches!(
        store.load(b, budget()).await,
        Err(Failure::Denied)
    ));
    assert_eq!(store.forget(b).await, Err(Failure::Denied));
    assert_eq!(store.expire_batch(now()).await, Ok(0));
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn postgres_memory_contract(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let (a, mut lease) = t.task(1).await;
    let (b, _) = t.task(2).await;
    contract(&t.store(), &a, &b, async || {
        t.complete(&mut lease, pair().answer).await
    })
    .await;
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn binding_needs_an_admitted_owner_version_and_active_lease(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let (s, _) = t.task(1).await;
    let foreign = Uuid::from_u128(17);
    let mut project = s.project.clone();
    project.tenant = "south".into();
    let store = t.store();
    for bad in [
        Scope {
            project,
            ..s.clone()
        },
        Scope {
            environment: "live".into(),
            ..s.clone()
        },
        Scope {
            user: "bob".into(),
            ..s.clone()
        },
        Scope {
            agent: foreign,
            ..s.clone()
        },
        Scope {
            version: foreign,
            ..s.clone()
        },
        Scope {
            session: foreign,
            ..s.clone()
        },
        Scope {
            run: foreign,
            ..s.clone()
        },
        Scope {
            generation: 2,
            ..s.clone()
        },
        Scope {
            lease_epoch: 2,
            ..s.clone()
        },
    ] {
        assert!(matches!(
            store.load(&bad, budget()).await,
            Err(Failure::Denied)
        ));
    }
    assert!(store.load(&s, budget()).await.unwrap().is_empty());
    sqlx::query("UPDATE irminsul.memory_bindings SET revoked_at=now() WHERE run_id=$1")
        .bind(s.run)
        .execute(&t.owner)
        .await
        .unwrap();
    assert!(matches!(
        store.load(&s, budget()).await,
        Err(Failure::Denied)
    ));
    // Even an issued mapping cannot reassign the authenticated task's subject.
    sqlx::query("UPDATE irminsul.memory_bindings SET revoked_at=NULL")
        .execute(&t.owner)
        .await
        .unwrap();
    sqlx::raw_sql("INSERT INTO irminsul.project_roles VALUES ('north','review','bob','author');
        INSERT INTO irminsul.connection_grants VALUES ('north','review','bob','00000000-0000-0000-0000-000000000001');
        UPDATE irminsul.memory_sessions SET subject_id='bob'")
        .execute(&t.owner)
        .await
        .unwrap();
    let changed = Scope {
        user: "bob".into(),
        ..s
    };
    assert!(matches!(
        store.load(&changed, budget()).await,
        Err(Failure::Denied)
    ));
    let denials:i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
         WHERE e.event_type='memory_read' AND outcome='denied' AND memory_policy='sandbox-v1'"
    ).fetch_one(&t.owner).await.unwrap();
    assert_eq!(denials, 11);
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn durable_provenance_filters_dependent_answers_on_each_load(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let first = t.stored().await;
    let (second, mut lease) = t.task(2).await;
    let store = t.store();
    assert_eq!(store.load(&second, budget()).await.unwrap().len(), 1);
    t.complete(&mut lease, pair().answer).await;
    assert_eq!(store.append(&second, &pair()).await, Ok(Append::Stored));
    let (third, _) = t.task(3).await;
    let turns = store.load(&third, budget()).await.unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].sources, [first.run]);
    sqlx::query("UPDATE irminsul.memory_bindings SET revoked_at=now() WHERE run_id=$1")
        .bind(first.run)
        .execute(&t.owner)
        .await
        .unwrap();
    assert!(store.load(&third, budget()).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn authenticated_content_and_role_isolation_on_reused_connection(owner: PgPool) {
    let t = Fixture::new(owner).await;
    t.stored().await;
    let (second, mut lease) = t.task(2).await;
    let store = t.store();
    let wrong = ContentKey::new(&[6; 32]);
    let other = Sessions {
        key: &wrong,
        ..t.store()
    };
    assert!(matches!(
        other.load(&second, budget()).await,
        Err(Failure::Unavailable)
    ));
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    let turns = store.load(&second, budget()).await.unwrap();
    assert_eq!(turns.len(), 1);
    t.complete(&mut lease, pair().answer).await;
    assert_eq!(store.append(&second, &pair()).await, Ok(Append::Stored));
    let (third, _) = t.task(3).await;
    for actor in ["alice", "agent-runtime"] {
        let mut tx = ScopedTx::begin(&t.pool, &principal("north", "review", actor))
            .await
            .unwrap();
        let row:(i32,i64,bool)=sqlx::query_as(
            "SELECT pg_backend_pid(),count(*),nullif(current_setting('irminsul.subject',true),'') IS NULL
             FROM irminsul.memory_turns"
        ).fetch_one(&mut *tx.tx).await.unwrap();
        assert_eq!(row, (pid, 0, true));
        tx.rollback().await.unwrap();
    }
    let safe: bool = sqlx::query_scalar(
        "SELECT bool_and(position(convert_to('Synthetic answer','UTF8') in ciphertext)=0)
         FROM irminsul.memory_turns",
    )
    .fetch_one(&t.owner)
    .await
    .unwrap();
    assert!(safe);
    sqlx::query(
        "UPDATE irminsul.memory_turns a SET nonce=b.nonce,ciphertext=b.ciphertext
         FROM irminsul.memory_turns b WHERE a.ordinal>b.ordinal",
    )
    .execute(&t.owner)
    .await
    .unwrap();
    assert!(matches!(
        store.load(&third, budget()).await,
        Err(Failure::Unavailable)
    ));
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn no_unclassified_or_substituted_answer_can_be_retained(owner: PgPool) {
    let t = Fixture::new(owner).await;
    let (s, mut lease) = t.task(1).await;
    let store = t.store();
    store.load(&s, budget()).await.unwrap();
    let unknown = Pair {
        user: pair().user,
        answer: "UNCLASSIFIED_MARKER".into(),
    };
    t.complete(&mut lease, unknown.answer.clone()).await;
    assert_eq!(store.append(&s, &pair()).await, Err(Failure::Denied));
    assert_eq!(store.append(&s, &unknown).await, Ok(Append::Skipped));
    let rows: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.memory_turns),
         count(*) FILTER (WHERE event_type='memory_append' AND outcome='skipped'),
         count(*) FILTER (WHERE row_to_json(e)::text LIKE '%UNCLASSIFIED_MARKER%' OR
                           row_to_json(e)::text LIKE '%Summarize PR 123%')
         FROM irminsul.audit_events e",
    )
    .fetch_one(&t.owner)
    .await
    .unwrap();
    assert_eq!(rows, (0, 1, 0));
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn missing_outbox_rolls_back_the_turn_and_withholds_history(owner: PgPool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ALARMS: AtomicUsize = AtomicUsize::new(0);
    let t = Fixture::new(owner).await;
    let (s, mut lease) = t.task(1).await;
    let (other, _) = t.task(2).await;
    let store = Sessions {
        alarm: || {
            ALARMS.fetch_add(1, Ordering::SeqCst);
        },
        ..t.store()
    };
    store.load(&s, budget()).await.unwrap();
    t.complete(&mut lease, pair().answer).await;
    sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app")
        .execute(&t.owner)
        .await
        .unwrap();
    assert_eq!(store.append(&s, &pair()).await, Err(Failure::Unavailable));
    let saved: i64 = sqlx::query_scalar("SELECT count(*) FROM irminsul.memory_turns")
        .fetch_one(&t.owner)
        .await
        .unwrap();
    assert_eq!(saved, 0);
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&t.owner)
        .await
        .unwrap();
    assert_eq!(store.append(&s, &pair()).await, Ok(Append::Stored));
    sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app")
        .execute(&t.owner)
        .await
        .unwrap();
    assert!(matches!(
        store.load(&other, budget()).await,
        Err(Failure::Unavailable)
    ));
    assert_eq!(ALARMS.load(Ordering::SeqCst), 2);
}
