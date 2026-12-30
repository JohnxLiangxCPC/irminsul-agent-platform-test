//! Optional scoped, single-use pagination for discovery tests.
use axum::http::{HeaderMap, StatusCode};
use std::collections::HashMap;

use crate::{Fixture, Operation, actor};

#[derive(PartialEq, Eq)]
struct Scope {
    operation: Operation,
    actor: String,
    binding: Vec<String>,
}

#[derive(Default)]
pub(super) struct Pages {
    enabled: bool,
    sequence: u64,
    issued: HashMap<String, Scope>,
}

impl Fixture {
    /// Simulate a first page with every row filtered out by project permissions.
    pub fn paginate_catalogs(&self) {
        self.0.lock().unwrap().pages.enabled = true;
    }

    pub fn change_read_schema(&self) {
        let mut world = self.0.lock().unwrap();
        world.changed_schema = true;
        world.pages.invalidate();
    }
}

impl Pages {
    pub fn invalidate(&mut self) {
        self.issued.clear();
    }

    pub fn next(
        &mut self,
        operation: Operation,
        headers: &HeaderMap,
        cursor: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        if !self.enabled {
            return if cursor.is_none() {
                Ok(None)
            } else {
                Err(StatusCode::BAD_REQUEST)
            };
        }
        let scope = Scope {
            operation,
            actor: actor(headers)?.to_owned(),
            binding: [
                "x-fixture-tenant",
                "x-fixture-project",
                "x-fixture-environment",
                "x-fixture-connection",
                "x-fixture-contract",
            ]
            .iter()
            .map(|key| {
                headers
                    .get(*key)
                    .and_then(|v| v.to_str().ok())
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
                    .ok_or(StatusCode::FORBIDDEN)
            })
            .collect::<Result<_, _>>()?,
        };
        if let Some(token) = cursor {
            if self.issued.get(token) != Some(&scope) {
                return Err(StatusCode::FORBIDDEN);
            }
            self.issued.remove(token);
            return Ok(None);
        }
        self.sequence += 1;
        let token = format!("page-{}", self.sequence);
        self.issued.insert(token.clone(), scope);
        Ok(Some(token))
    }
}
