//! Operator CLI for a single private fixture project. No gateway writes.
use contracts::catalog::ProjectScope;
use serde_json::json;
use sqlx::PgPool;
use std::{env, net::SocketAddr};
use storage::{
    Identity,
    releases::{Receipt, ReleaseStore, Request},
};
use uuid::Uuid;

fn id(value: &str) -> Result<Uuid, &'static str> {
    value.parse().map_err(|_| "expected UUID")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
    let args: Vec<_> = env::args().skip(1).collect();
    let (version, request) = match args.as_slice() {
        [mode, version] if mode == "review-fixture" => (id(version)?, Request::Review),
        [mode, version, digest, expiry, key] if mode == "approve-fixture" => (
            id(version)?,
            Request::Approve {
                key: id(key)?,
                review_digest: digest,
                expires_at: expiry.parse().map_err(|_| "expected Unix expiry")?,
            },
        ),
        [mode, version, approval, key] if mode == "queue-fixture" => (
            id(version)?,
            Request::Queue {
                key: id(key)?,
                approval_id: id(approval)?,
            },
        ),
        _ => {
            return Err(
                "expected review-fixture VERSION, approve-fixture VERSION DIGEST EXPIRY KEY or queue-fixture VERSION APPROVAL KEY",
            );
        }
    };
    let runtime: SocketAddr = env::var("IRMINSUL_RUNTIME_BIND")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|addr: &SocketAddr| addr.ip().is_loopback() && addr.port() != 0)
        .ok_or("expected configured loopback runtime")?;
    let identity = Identity {
        scope: ProjectScope {
            tenant: "demo".into(),
            project: "review".into(),
        },
        actor: "publisher".into(),
    };
    let pool =
        PgPool::connect(&env::var("DATABASE_URL").map_err(|_| "missing publisher database")?)
            .await
            .map_err(|_| "publisher database unavailable")?;
    let receipt = ReleaseStore {
        pool: &pool,
        identity: &identity,
        runtime,
    }
    .apply(version, request)
    .await
    .map_err(|e| match e {
        storage::Error::Conflict => "review or request conflict",
        storage::Error::Forbidden | storage::Error::NotFound => {
            "missing version, access or valid approval"
        }
        storage::Error::Definition(_) => "unsupported frozen candidate",
        _ => "publisher storage or integrity failure",
    })?;
    let output = match receipt {
        Receipt::Review(review) => {
            json!({"manifest":review.manifest(),"reviewDigest":review.digest()})
        }
        Receipt::Approved(approval) => json!({"approvalId":approval}),
        Receipt::Queued(job) => json!({"jobId":job,"status":"queued"}),
    };
    println!("{output}");
    Ok(())
}
