//! Scoped gateway adapters. Applications supply the authorized transport.
//! Executable pins require gateway-v1 evidence. Stateless listings are inspection-only.

use contracts::catalog::ProjectScope;
use http::{Request, Response};
use thiserror::Error;

pub mod catalog;

/// Verified by the caller. No address or credential may come from an agent definition.
#[derive(Clone, PartialEq, Eq)]
pub struct Access {
    pub scope: ProjectScope,
    pub actor: String,
    pub environment: String,
    pub connection_ref: String,
    pub revision: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gateway {
    Llm,
    Mcp,
}

pub struct Reply {
    pub revision: String,
    pub response: Response<Vec<u8>>,
}

/// Resolve only the selected gateway for this access scope. Requests have relative paths.
/// Implementations must bound reads and never forward credentials across gateways.
pub trait Transport {
    fn send(
        &self,
        access: &Access,
        gateway: Gateway,
        request: Request<Vec<u8>>,
    ) -> impl Future<Output = Result<Reply, Error>> + Send;
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("unsupported binding or invalid project scope")]
    Binding,
    #[error("gateway access denied")]
    Denied,
    #[error("gateway unavailable")]
    Unavailable,
    #[error("gateway timed out")]
    Timeout,
    #[error("exchange ended or an earlier attempt has no usable result")]
    Closed,
    #[error("exchange limit exceeded")]
    Limit,
    #[error("invalid tool arguments")]
    InvalidArguments,
    #[error("invalid gateway response")]
    Malformed,
    #[error("invalid or excessive catalog pagination")]
    Pagination,
    #[error("tool is no longer authorized")]
    Revoked,
    #[error("tool schema or target changed")]
    Changed,
}
