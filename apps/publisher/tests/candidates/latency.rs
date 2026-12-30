//! Serial, warm Studio preview measurements. Only duration aggregates leave this test.
use super::super::runs::get;
use super::*;
use std::{collections::BTreeMap, sync::Mutex};

const WARMUP: u128 = 10;
const SAMPLES: u128 = 100;

#[derive(Default)]
struct Report(BTreeMap<&'static str, Vec<Duration>>);

fn percentiles(values: &mut [Duration]) -> [Duration; 3] {
    assert!(!values.is_empty());
    values.sort_unstable();
    [50, 95, 99].map(|p| values[(values.len() * p).div_ceil(100) - 1])
}

#[test]
fn nearest_rank_uses_the_full_sample() {
    let mut values: Vec<_> = (1..=101).rev().map(Duration::from_micros).collect();
    assert_eq!(
        percentiles(&mut values),
        [51, 96, 100].map(Duration::from_micros)
    );
    assert_eq!(percentiles(&mut values[..1]), [Duration::from_micros(1); 3]);
}

impl Report {
    fn add(&mut self, name: &'static str, elapsed: Duration) {
        self.0.entry(name).or_default().push(elapsed);
    }

    fn print(self) {
        assert_eq!(self.0.len(), 10);
        for (name, mut values) in self.0 {
            let per_run = match name {
                "memory_lookup" => 2,
                "audit_commit" => 3,
                _ => 1,
            };
            assert_eq!(values.len(), SAMPLES as usize * per_run, "{name}");
            let [p50, p95, p99] = percentiles(&mut values).map(|d| d.as_secs_f64() * 1000.0);
            println!(
                "F12 {name} n={} ms median={p50:.3} p95={p95:.3} p99={p99:.3}",
                values.len()
            );
        }
    }

    // Compare timestamps from the same PostgreSQL clock. The audit event and
    // outbox entry must share the inserting transaction. Use immutable rows.
    async fn database(&mut self, owner: &PgPool, task: &str) {
        let (queue, lookups, commits): (i64, Vec<i64>, Vec<i64>) = sqlx::query_as(
            "WITH events AS (
                SELECT event_type,turn_count,outcome,probe_started_at,recorded_at,
                       pg_xact_commit_timestamp(e.xmin) AS committed
                FROM irminsul.audit_events e
                JOIN irminsul.outbox o USING (tenant_id,project_id,event_id)
                WHERE e.tenant_id='demo' AND e.project_id='review' AND service='agent-runtime'
                  AND e.task_id=$1 AND e.xmin=o.xmin
             )
             SELECT
               (SELECT (extract(epoch FROM c.committed-a.committed)*1000000)::bigint
                FROM events a CROSS JOIN events c
                WHERE a.event_type='task_admitted' AND c.event_type='run_claimed'),
               ARRAY(SELECT (extract(epoch FROM recorded_at-probe_started_at)*1000000)::bigint
                     FROM events WHERE event_type='memory_read' AND turn_count=1 AND outcome='allowed'),
               ARRAY(SELECT (extract(epoch FROM committed-recorded_at)*1000000)::bigint
                     FROM events WHERE event_type IN ('model_intent','read_intent') AND outcome='intent')"
        )
        .bind(task)
        .fetch_one(owner)
        .await
        .unwrap();
        assert_eq!(lookups.len(), 2);
        assert_eq!(commits.len(), 3);
        let duration = |us: i64| Duration::from_micros(us.try_into().expect("negative interval"));
        self.add("queue", duration(queue));
        for lookup in lookups {
            self.add("memory_lookup", duration(lookup));
        }
        for commit in commits {
            self.add("audit_commit", duration(commit));
        }
    }
}

struct Call {
    elapsed: Duration,
    finished: Instant,
    name: &'static str,
}

type Calls = Arc<Mutex<Vec<Call>>>;

struct Timed {
    wire: Wire,
    calls: Calls,
}

impl Transport for Timed {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: HttpRequest<Vec<u8>>,
    ) -> Result<Reply, ClientError> {
        let name = match gateway {
            Gateway::Agent if req.method() == "POST" => "agent_submit",
            Gateway::Agent => "agent_status",
            Gateway::Llm if req.uri().path() == "/v1/chat/completions" => "model",
            Gateway::Mcp
                if serde_json::from_slice::<Value>(req.body()).unwrap()["method"]
                    == "tools/call" =>
            {
                "mcp_read"
            }
            _ => return self.wire.send(grant, gateway, req).await,
        };
        let before = Instant::now();
        let result = self.wire.send(grant, gateway, req).await?;
        let finished = Instant::now();
        self.calls.lock().unwrap().push(Call {
            name,
            finished,
            elapsed: finished - before,
        });
        Ok(result)
    }
}

async fn execute(t: &Test, secret: &ContentKey, calls: Calls) {
    let answer = Runtime {
        pool: t.pool.clone(),
        security: |_| panic!("unexpected runtime alarm"),
    }
    .run_session_fixture(
        key(101),
        Timed {
            wire: Wire::Worker(t.f.clone()),
            calls,
        },
        &policy(),
        secret,
        approve_pair,
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert!(answer == ANSWER);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires the disposable PostgreSQL cluster with commit timestamps"]
async fn f12_latency(owner: PgPool) {
    let enabled: String = sqlx::query_scalar("SHOW track_commit_timestamp")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(
        enabled, "on",
        "set IRMINSUL_TEST_TRACK_COMMITS=1 for ci/with-postgres.sh"
    );
    // Test database only. Capture BEGIN without a new round trip or a production migration.
    sqlx::query("ALTER TABLE irminsul.audit_events ADD COLUMN probe_started_at timestamptz DEFAULT transaction_timestamp()")
        .execute(&owner).await.unwrap();
    let t = sandbox(&owner).await;
    let (id, _) = t.open().await;
    let path = format!("/api/v1/previews/{id}/tasks");
    let secret = ContentKey::new(&[8; 32]);
    let mut report = Report::default();
    for i in 0..WARMUP + SAMPLES {
        // Prime a fresh session so each measured run loads exactly one prior exchange.
        let api = routes(&t, "alice");
        let n = 1000 + i * 3;
        let (code, session) = post(
            api.clone(),
            "/api/v1/sessions",
            n,
            Some(json!({"versionId":t.version,"optIn":true})),
        )
        .await;
        assert_eq!(code, 201);
        let prompt = json!({"input":PR,"session":session});
        assert_eq!(post(api, &path, n + 1, Some(prompt.clone())).await.0, 202);
        execute(&t, &secret, Calls::default()).await;

        let calls = Calls::default();
        let who = actor("alice");
        let client = UserClient::fixture(
            Test::grant(&who),
            Timed {
                wire: Wire::Studio(t.gateway.clone()),
                calls: calls.clone(),
            },
        )
        .unwrap();
        let studio = api::previews::router::<Timed>(t.pool.clone())
            .layer(Extension(Arc::new(client)))
            .layer(Extension(who))
            .layer(Extension(SandboxSessions));
        let start = Instant::now();
        let (code, receipt) = post(studio.clone(), &path, n + 2, Some(prompt)).await;
        assert_eq!(code, 202);
        let task = receipt["platformTaskId"].as_str().unwrap();
        execute(&t, &secret, calls.clone()).await;
        let (code, done) = get(studio, task).await;
        let total = start.elapsed();
        assert_eq!(code, 200);
        assert!(done["answer"] == ANSWER && done["status"] == "completed");
        assert_eq!(done["platformTaskId"], task);
        if i >= WARMUP {
            report.add("end_to_end", total);
            report.database(&owner, task).await;
            let trace = calls.lock().unwrap();
            assert_eq!(
                trace.iter().map(|c| c.name).collect::<Vec<_>>(),
                ["agent_submit", "model", "mcp_read", "model", "agent_status"]
            );
            report.add("first_model_response", trace[1].finished - start);
            for (call, name) in trace.iter().zip([
                "agent_submit",
                "model_first",
                "mcp_read",
                "model_final",
                "agent_status",
            ]) {
                report.add(name, call.elapsed);
            }
        }
    }
    assert_eq!(t.f.upstream_reads(), (2 * (WARMUP + SAMPLES)) as u64);
    report.print();
}
