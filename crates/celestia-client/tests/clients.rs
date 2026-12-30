mod support;

use celestia_client::{
    Audience, Error, Gateway, Grant, Reply, RuntimeClient, TaskState, Transport, UserClient,
    catalog::{
        CatalogClient,
        exchange::{Config, Exchange},
    },
};
use contracts::compatibility::{InferenceEvidence, Status as Evidence};
use http::{Request, Response};
use mock_gateway::{AGENT, Fault, Fixture, MODEL, Operation::*};
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use support::{Offline, access, user};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time,
};

fn delegated(id: &str) -> Grant {
    Grant {
        audience: Audience::Runtime,
        task_id: Some(id.into()),
        ..user(access())
    }
}

fn runtime<T: Transport>(id: &str, transport: T) -> RuntimeClient<T> {
    let mut client = RuntimeClient::fixture(delegated(id), transport).unwrap();
    client.set_evidence(
        MODEL,
        &InferenceEvidence {
            delegated_access: Evidence::FixturePass,
            text_inference: Evidence::FixturePass,
            tool_calling: Evidence::FixturePass,
        },
    );
    client
}

fn config() -> Config<'static> {
    Config {
        alias: MODEL,
        max_output_tokens: 512,
        max_tool_result_bytes: 1024,
        tools: vec![],
    }
}

#[test]
fn reject_wrong_audience_or_absent_task_at_construction() {
    let f = Fixture::default();
    let offline = || Offline(f.clone());
    let mut grant = delegated("task-1");
    grant.task_id = None;
    assert_eq!(
        UserClient::fixture(grant.clone(), offline()).err(),
        Some(Error::Denied)
    );
    assert_eq!(
        CatalogClient::fixture(grant.clone(), offline()).err(),
        Some(Error::Denied)
    );
    assert_eq!(
        RuntimeClient::fixture(grant, offline()).err(),
        Some(Error::Denied)
    );
    let mut wrong = delegated("task-1");
    wrong.audience = Audience::User;
    for invalid in [wrong, delegated(""), delegated("../other"), user(access())] {
        assert_eq!(
            RuntimeClient::fixture(invalid, offline()).err(),
            Some(Error::Denied)
        );
    }
    let mut admin = user(access());
    admin.access.actor = "publisher".into();
    assert_eq!(
        UserClient::fixture(admin, offline()).err(),
        Some(Error::Denied)
    );
    assert_eq!(
        f.attempts(Chat) + f.attempts(CallTool) + f.attempts(SubmitTask),
        0
    );
}

#[tokio::test]
async fn task_ownership_replay_and_cancel_stay_on_agent_gateway() {
    let f = Fixture::default();
    let owner = UserClient::fixture(user(access()), Offline(f.clone())).unwrap();
    let task = owner.submit(AGENT, "Read PR", "create-1").await.unwrap();
    assert_eq!(task.status, TaskState::Submitted);
    assert_eq!(
        owner.submit(AGENT, "Read PR", "create-1").await.unwrap().id,
        task.id
    );
    assert_eq!(
        owner.submit(AGENT, "Changed", "create-1").await.err(),
        Some(Error::Conflict)
    );
    let mut other = user(access());
    other.access.actor = "bob".into();
    let foreign = UserClient::fixture(other, Offline(f.clone())).unwrap();
    assert_eq!(foreign.task(&task.id).await.err(), Some(Error::NotFound));
    assert_eq!(foreign.cancel(&task.id).await.err(), Some(Error::NotFound));
    assert_eq!(owner.task("../other").await.err(), Some(Error::Binding));
    assert_eq!(f.attempts(GetTask), 1);
    assert_eq!(
        owner.cancel(&task.id).await.unwrap().status,
        TaskState::Cancelled
    );
    assert_eq!(
        owner.task(&task.id).await.unwrap().status,
        TaskState::Cancelled
    );
    let client = runtime(&task.id, Offline(f.clone()));
    let mut run = Exchange::new(&client, config(), "Read only", "Read PR").unwrap();
    assert_eq!(run.step().await, Err(Error::Denied));
    assert_eq!(f.attempts(Chat), 1);
    assert_eq!(f.attempts(CallTool) + f.attempts(Register), 0);
}

#[tokio::test(start_paused = true)]
async fn expired_grant_blocks_new_operations_locally() {
    let f = Fixture::default();
    let grant = delegated("task-1");
    let client = RuntimeClient::fixture(grant.clone(), Offline(f.clone())).unwrap();
    time::advance(Duration::from_secs(60)).await;
    assert_eq!(client.catalog().models().await.err(), Some(Error::Denied));
    assert_eq!(
        RuntimeClient::fixture(grant, Offline(f.clone())).err(),
        Some(Error::Denied)
    );
    assert_eq!(f.attempts(ListModels), 0);
}

#[tokio::test]
async fn gateway_denial_or_outage_never_triggers_another_route() {
    for (fault, expected) in [
        (Fault::Denied, Error::Denied),
        (Fault::Unavailable, Error::Unavailable),
    ] {
        let f = Fixture::default();
        let tasks = UserClient::fixture(user(access()), Offline(f.clone())).unwrap();
        let task = tasks.submit(AGENT, "Read PR", "submit").await.unwrap();
        let client = runtime(&task.id, Offline(f.clone()));
        let tools = client.catalog().tools("engineering").await.unwrap();
        let cfg = Config {
            tools: vec![&tools[0]],
            ..config()
        };
        let mut run = Exchange::new(&client, cfg, "Read only", "Read PR").unwrap();
        assert_eq!(run.step().await, Ok(None));
        f.inject(CallTool, fault);
        assert_eq!(run.step().await, Err(expected));
        assert_eq!(run.step().await, Err(Error::Closed));
        assert_eq!(
            (f.attempts(Chat), f.attempts(CallTool), f.upstream_reads()),
            (1, 1, 0)
        );
        assert_eq!(
            f.attempts(Register) + f.attempts(Status) + f.attempts(Publish),
            0
        );
    }
}

// Real loopback connection to one fixed listener. Advance the Tokio clock only
// once the listener has actually received the HTTP request.
struct Stalled<'a> {
    address: SocketAddr,
    attempts: &'a AtomicUsize,
    catalog: Offline,
}

impl Transport for Stalled<'_> {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        assert_eq!(grant.audience, Audience::Runtime);
        assert_eq!(gateway, Gateway::Llm);
        if req.uri() == "/v1/models" {
            return self.catalog.send(grant, gateway, req).await;
        }
        assert_eq!(req.uri(), "/v1/chat/completions");
        assert_eq!(self.attempts.fetch_add(1, Ordering::SeqCst), 0);
        let mut socket = TcpStream::connect(self.address).await.unwrap();
        let head = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\n\r\n",
            req.uri(),
            self.address,
            req.body().len()
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(req.body()).await.unwrap();
        socket.read_u8().await.unwrap();
        panic!("the stalled server should never answer")
    }
}

#[tokio::test]
async fn stalled_http_exchange_times_out_and_drops_the_only_connection() {
    let f = Fixture::default();
    let attempts = AtomicUsize::new(0);
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = runtime(
        "task-1",
        Stalled {
            address: socket.local_addr().unwrap(),
            attempts: &attempts,
            catalog: Offline(f.clone()),
        },
    );
    let mut run = Exchange::new(&client, config(), "Read only", "Read PR").unwrap();
    let server = async {
        let (mut stream, _) = socket.accept().await.unwrap();
        const LINE: &[u8] = b"POST /v1/chat/completions HTTP/1.1\r\n";
        let mut head = [0; LINE.len()];
        stream.read_exact(&mut head).await.unwrap();
        assert_eq!(head, LINE);
        time::pause();
        time::advance(Duration::from_secs(11)).await;
        let mut remainder = vec![];
        stream.read_to_end(&mut remainder).await.unwrap();
        assert!(!remainder.is_empty());
    };
    let (result, ()) = time::timeout(Duration::from_secs(20), async {
        tokio::join!(run.step(), server)
    })
    .await
    .expect("gateway connection was not released");
    assert_eq!(result, Err(Error::Timeout));
    assert_eq!(run.step().await, Err(Error::Closed));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(f.attempts(ListModels), 1);
    assert_eq!(
        f.attempts(CallTool) + f.attempts(SubmitTask) + f.attempts(Register),
        0
    );
}

struct Redirect(SocketAddr, AtomicUsize);

impl Transport for Redirect {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        req: Request<Vec<u8>>,
    ) -> Result<Reply, Error> {
        assert_eq!(self.1.fetch_add(1, Ordering::SeqCst), 0);
        assert_eq!(gateway, Gateway::Agent);
        assert_eq!(req.uri(), "/api/v1/tasks");
        Ok(Reply {
            revision: grant.access.revision.clone(),
            response: Response::builder()
                .status(307)
                .header("location", format!("http://{}/direct", self.0))
                .body(vec![])
                .unwrap(),
        })
    }
}

#[tokio::test]
async fn reject_redirect_without_connecting_to_direct_destination() {
    let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let transport = Redirect(trap.local_addr().unwrap(), AtomicUsize::new(0));
    let client = UserClient::fixture(user(access()), transport).unwrap();
    assert_eq!(
        client.submit(AGENT, "Read PR", "submit").await.err(),
        Some(Error::Unavailable)
    );
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[cfg(feature = "publisher")]
#[tokio::test]
async fn only_publisher_grant_can_read_scoped_registration() {
    use axum::body::Body;
    use celestia_client::{PublisherClient, RegistrationState};
    use tower::ServiceExt;
    let f = Fixture::default();
    let offline = || Offline(f.clone());
    let mut publisher = user(access());
    publisher.access.actor = "publisher".into();
    publisher.audience = Audience::Publisher;
    assert_eq!(
        UserClient::fixture(publisher.clone(), offline()).err(),
        Some(Error::Denied)
    );
    assert_eq!(
        RuntimeClient::fixture(publisher.clone(), offline()).err(),
        Some(Error::Denied)
    );
    assert_eq!(
        PublisherClient::fixture(user(access()), offline()).err(),
        Some(Error::Denied)
    );
    let seed = Request::post("/admin/v1/orgs/demo/projects/review/agents")
        .header("x-fixture-actor", "publisher")
        .header("idempotency-key", "seed")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"name":"candidate","digest":"digest-1"}"#))
        .unwrap();
    assert!(
        f.management()
            .oneshot(seed)
            .await
            .unwrap()
            .status()
            .is_success()
    );
    let client = PublisherClient::fixture(publisher, offline()).unwrap();
    assert_eq!(
        client.registration("../forbidden").await.err(),
        Some(Error::Binding)
    );
    assert_eq!(
        client.registration("registration-1").await.unwrap().status,
        RegistrationState::Registered
    );
    f.inject(Status, Fault::Denied);
    assert_eq!(
        client.registration("registration-1").await.err(),
        Some(Error::Denied)
    );
    assert_eq!(f.attempts(Status), 2);
    assert_eq!(
        f.attempts(Chat) + f.attempts(CallTool) + f.attempts(Publish),
        0
    );
}
