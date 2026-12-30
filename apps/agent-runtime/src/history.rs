//! Synthetic sandbox tokenizer: one token per serialized UTF-8 byte,
//! including role delimiters and tool messages. Never persist model requests.
use celestia_client::Error;
use memory::{Budget, Failure, MemoryStore, Pair, Scope};
use serde_json::{Value, json};
use storage::memory::Sessions;

pub(crate) struct History<'a> {
    pub store: Sessions<'a>,
    pub scope: Scope,
}

fn messages(pair: &Pair) -> [Value; 2] {
    [
        json!({"role":"user","content":pair.user}),
        json!({"role":"assistant","content":pair.answer}),
    ]
}

impl History<'_> {
    pub async fn enrich(&self, body: &mut Vec<u8>) -> Result<(), Error> {
        let mut request: Value = serde_json::from_slice(body).map_err(|_| Error::Binding)?;
        let output = request["max_tokens"].as_u64().ok_or(Error::Binding)? as usize;
        // The untouched wire request already includes instructions, schemas,
        // current input and all pending tool pairs. Count those bytes once.
        let budget = Budget {
            model_tokens: memory::MAX_CONTEXT,
            instructions: 0,
            schemas: 0,
            input: body.len(),
            pending_pairs: 0,
            output,
            // The two brackets cost exactly as much as the two extra commas.
            count: |pair| serde_json::to_vec(&messages(pair)).map_or(0, |v| v.len()),
        };
        let turns = self
            .store
            .load(&self.scope, budget)
            .await
            .map_err(|e| match e {
                Failure::TooLarge => Error::ContextLimit,
                Failure::Unavailable => Error::Unavailable,
                Failure::Busy => Error::Conflict,
                Failure::Denied => Error::Denied,
            })?;
        let current = request["messages"].as_array_mut().ok_or(Error::Binding)?;
        if current.first().is_none_or(|v| v["role"] != "system") {
            return Err(Error::Binding);
        }
        current.splice(1..1, turns.iter().flat_map(|turn| messages(&turn.text)));
        *body = serde_json::to_vec(&request).map_err(|_| Error::Binding)?;
        if body.len() + output > memory::MAX_CONTEXT {
            return Err(Error::ContextLimit);
        }
        Ok(())
    }

    pub async fn record(&self, user: &str, answer: &str) -> Result<(), storage::Error> {
        self.store
            .append(
                &self.scope,
                &Pair {
                    user: user.into(),
                    answer: answer.into(),
                },
            )
            .await
            .map(|_| ())
            .map_err(|e| match e {
                Failure::Unavailable => storage::Error::IncompleteWrite,
                _ => storage::Error::StaleRevision,
            })
    }
}
