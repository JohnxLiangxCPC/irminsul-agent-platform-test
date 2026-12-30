//! Deterministic two-run double for the same behavior suite as PostgreSQL.
use super::*;
use std::sync::Mutex;

struct Fake {
    bindings: [Scope; 2],
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    writer: Option<Uuid>,
    complete: bool,
    turn: Option<Turn>,
    invalid: bool,
}

impl MemoryStore for Fake {
    async fn load(&self, s: &Scope, b: Budget) -> Result<Vec<Turn>, Failure> {
        let mut state = self.state.lock().unwrap();
        if state.invalid || !self.bindings.contains(s) {
            return Err(Failure::Denied);
        }
        if state.writer.is_some_and(|id| id != s.run) {
            return Err(Failure::Busy);
        }
        state.writer = Some(s.run);
        b.select(Limits::default(), state.turn.clone())
    }
    async fn append(&self, s: &Scope, p: &Pair) -> Result<Append, Failure> {
        let mut state = self.state.lock().unwrap();
        if state.invalid || !state.complete || s != &self.bindings[0] || p != &pair() {
            return Err(Failure::Denied);
        }
        if state.turn.is_some() {
            return Ok(Append::Replayed);
        }
        if state.writer != Some(s.run) {
            return Err(Failure::Denied);
        }
        state.turn = review(p).map(|text| Turn {
            run: s.run,
            text,
            sources: Vec::new(),
        });
        state.writer = None;
        Ok(if state.turn.is_some() {
            Append::Stored
        } else {
            Append::Skipped
        })
    }
    async fn reset(&self, s: &Scope) -> Result<i64, Failure> {
        let mut state = self.state.lock().unwrap();
        if state.invalid || !self.bindings.contains(s) {
            return Err(Failure::Denied);
        }
        state.invalid = true;
        state.turn = None;
        Ok(s.generation + 1)
    }
    async fn forget(&self, s: &Scope) -> Result<i64, Failure> {
        self.reset(s).await
    }
    async fn expire_batch(&self, _: i64) -> Result<usize, Failure> {
        Ok(0)
    }
}

#[tokio::test]
async fn in_memory_contract() {
    let a = Scope {
        project: principal("north", "review", "agent-runtime").scope,
        user: "alice".into(),
        environment: "sandbox".into(),
        agent: Uuid::from_u128(1),
        version: Uuid::from_u128(2),
        session: Uuid::from_u128(3),
        generation: 1,
        run: Uuid::from_u128(4),
        lease_epoch: 1,
    };
    let b = Scope {
        run: Uuid::from_u128(5),
        ..a.clone()
    };
    let store = Fake {
        bindings: [a.clone(), b.clone()],
        state: Mutex::default(),
    };
    contract(&store, &a, &b, async || {
        store.state.lock().unwrap().complete = true
    })
    .await;
}
