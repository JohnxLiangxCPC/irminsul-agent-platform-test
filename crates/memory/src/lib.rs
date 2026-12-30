//! Session policy and storage port. Only a trusted runtime can supply an
//! admitted run. A scope is a lookup request, never proof of authorization.
use contracts::{Uuid, catalog::ProjectScope};
use std::collections::BTreeSet;

#[derive(Clone, PartialEq, Eq)]
pub struct Scope {
    pub project: ProjectScope,
    pub user: String,
    pub environment: String,
    pub agent: Uuid,
    pub version: Uuid,
    pub session: Uuid,
    pub generation: i64,
    pub run: Uuid,
    pub lease_epoch: i64,
}

#[derive(Default)]
pub enum Mode<'a> {
    #[default]
    Task,
    Session(&'a Scope),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Failure {
    Denied,
    Busy,
    TooLarge,
    Unavailable,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Append {
    Stored,
    Replayed,
    Skipped,
}

/// No system, tool or intermediate message channel. Keep content out of Debug.
#[derive(Clone, PartialEq, Eq)]
pub struct Pair {
    pub user: String,
    pub answer: String,
}

/// A trusted, local classifier returns the approved redaction or None.
/// A store must first match the submitted pair to a committed completion.
pub type Reviewer = fn(&Pair) -> Option<Pair>;

#[derive(Clone)]
pub struct Turn {
    pub run: Uuid,
    pub text: Pair,
    /// Every source run inherited from context, including indirect dependencies.
    pub sources: Vec<Uuid>,
}

pub const MAX_SOURCES: usize = 256;
pub const MAX_TURNS: usize = 6;
pub const MAX_CONTEXT: usize = 2048;

#[derive(Clone, Copy)]
pub struct Limits {
    pub turns: usize,
    pub context_tokens: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            turns: MAX_TURNS,
            context_tokens: MAX_CONTEXT,
        }
    }
}

/// Costs include role and framing overhead, using the target model's tokenizer.
/// Current tool requests and replies are reserved as complete pairs.
#[derive(Clone, Copy)]
pub struct Budget {
    pub model_tokens: usize,
    pub instructions: usize,
    pub schemas: usize,
    pub input: usize,
    pub output: usize,
    pub pending_pairs: usize,
    pub count: fn(&Pair) -> usize,
}

impl Budget {
    fn remaining(&self, cap: usize) -> Result<usize, Failure> {
        [
            self.instructions,
            self.schemas,
            self.input,
            self.output,
            self.pending_pairs,
        ]
        .into_iter()
        .try_fold(self.model_tokens.min(cap), usize::checked_sub)
        .ok_or(Failure::TooLarge)
    }

    /// The store supplies authorized turns newest first. Stop at the first
    /// overflow rather than splicing an older answer into a broken exchange.
    pub fn select(
        &self,
        limits: Limits,
        newest: impl IntoIterator<Item = Turn>,
    ) -> Result<Vec<Turn>, Failure> {
        let mut left = self.remaining(limits.context_tokens.min(MAX_CONTEXT))?;
        let mut selected = Vec::new();
        for turn in newest.into_iter().take(limits.turns.min(MAX_TURNS)) {
            let cost = (self.count)(&turn.text);
            if cost == 0 {
                return Err(Failure::TooLarge);
            }
            let Some(rest) = left.checked_sub(cost) else {
                break;
            };
            left = rest;
            selected.push(turn);
        }
        selected.reverse();
        Ok(selected)
    }
}

/// Preserve dependencies across repeated loads by the same writer. Never
/// silently discard a reference when the provenance limit is reached.
pub fn sources(previous: &[Uuid], turns: &[Turn]) -> Result<Vec<Uuid>, Failure> {
    let mut ids = BTreeSet::from_iter(previous.iter().copied());
    for turn in turns {
        ids.insert(turn.run);
        ids.extend(turn.sources.iter().copied());
    }
    if ids.len() > MAX_SOURCES {
        return Err(Failure::TooLarge);
    }
    Ok(ids.into_iter().collect())
}

/// Scope includes the expected generation, run ID and worker fence. Load
/// rechecks the grant and acquires or renews the writer before inference.
pub trait MemoryStore {
    fn load(
        &self,
        scope: &Scope,
        budget: Budget,
    ) -> impl Future<Output = Result<Vec<Turn>, Failure>> + Send;
    fn append(
        &self,
        scope: &Scope,
        completed: &Pair,
    ) -> impl Future<Output = Result<Append, Failure>> + Send;
    fn reset(&self, scope: &Scope) -> impl Future<Output = Result<i64, Failure>> + Send;
    fn forget(&self, scope: &Scope) -> impl Future<Output = Result<i64, Failure>> + Send;
    fn expire_batch(&self, now: i64) -> impl Future<Output = Result<usize, Failure>> + Send;
}

impl Mode<'_> {
    pub async fn context(
        &self,
        store: &impl MemoryStore,
        budget: Budget,
    ) -> Result<Vec<Turn>, Failure> {
        match self {
            Self::Task => {
                budget.remaining(budget.model_tokens)?;
                Ok(Vec::new())
            }
            Self::Session(scope) => store.load(scope, budget).await,
        }
    }

    pub async fn record(
        &self,
        store: &impl MemoryStore,
        completed: &Pair,
    ) -> Result<Append, Failure> {
        match self {
            Self::Task => Ok(Append::Skipped),
            Self::Session(scope) => store.append(scope, completed).await,
        }
    }
}

#[cfg(test)]
mod tests;
