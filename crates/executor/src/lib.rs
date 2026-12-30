//! One task-local conversation. A durable journal fences every action.
//! An uncertain reply ends this execution. Only reconciliation can resolve it.
use definition::Limits;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Model,
    Read,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    ModelLimit,
    ToolLimit,
    Deadline,
    ContextLimit,
    PayloadLimit,
    ToolDenied,
    AccessDenied,
    BindingChanged,
    InvalidArguments,
    MalformedReply,
    GatewayUnavailable,
    Unconfirmed,
}

impl Stop {
    pub fn code(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::ModelLimit => "model_limit",
            Self::ToolLimit => "tool_limit",
            Self::Deadline => "deadline",
            Self::ContextLimit => "context_limit",
            Self::PayloadLimit => "payload_limit",
            Self::ToolDenied => "tool_denied",
            Self::AccessDenied => "access_denied",
            Self::BindingChanged => "binding_changed",
            Self::InvalidArguments => "invalid_arguments",
            Self::MalformedReply => "malformed_reply",
            Self::GatewayUnavailable => "gateway_unavailable",
            Self::Unconfirmed => "unconfirmed",
        }
    }
}

pub type Outcome = Result<String, Stop>;

pub trait Clock {
    /// Time left under the tightest wall deadline, including queue time.
    fn remaining(&self) -> Duration;
}

pub trait Conversation {
    fn next(&self) -> Result<Action, Stop>;
    /// Perform just the proposed action within the supplied window.
    fn dispatch(&mut self, window: Duration) -> impl Future<Output = Result<Option<String>, Stop>>;
}

pub trait Journal {
    type Error;
    /// Return only after committing the intent and acquiring a fresh lease window.
    fn intent(
        &mut self,
        ordinal: u32,
        action: Action,
    ) -> impl Future<Output = Result<(), Self::Error>>;
    fn completed(&mut self) -> impl Future<Output = Result<(), Self::Error>>;
    /// Resolve any outstanding intent, persist the optional answer and close the run atomically.
    fn finish(&mut self, result: &Outcome) -> impl Future<Output = Result<(), Self::Error>>;
}

pub async fn execute<J: Journal>(
    conversation: &mut impl Conversation,
    journal: &mut J,
    clock: &impl Clock,
    limits: Limits,
) -> Result<Outcome, J::Error> {
    let (mut models, mut reads) = (0, 0);
    let result = loop {
        let before = clock.remaining();
        if before.is_zero() {
            break Err(Stop::Deadline);
        }
        let action = match conversation.next() {
            Ok(Action::Model) if models >= limits.max_model_calls => break Err(Stop::ModelLimit),
            Ok(Action::Read) if reads >= limits.max_tool_calls => break Err(Stop::ToolLimit),
            Ok(action) => action,
            Err(reason) => break Err(reason),
        };
        match action {
            Action::Model => models += 1,
            Action::Read => reads += 1,
        }
        journal.intent(models + reads, action).await?;
        // Allow at most ten seconds of the renewed 15-second lease, including
        // the intent transaction. Reserve time for the terminal write.
        let remaining = clock.remaining();
        let window = Duration::from_secs(10)
            .saturating_sub(before.saturating_sub(remaining))
            .min(remaining.saturating_sub(Duration::from_millis(100)));
        if window.is_zero() {
            break Err(Stop::Deadline);
        }
        match conversation.dispatch(window).await {
            Ok(None) => journal.completed().await?,
            Ok(Some(answer))
                if answer.is_empty() || answer.len() > 65536 || answer.contains('\0') =>
            {
                break Err(Stop::PayloadLimit);
            }
            Ok(Some(answer)) => break Ok(answer),
            Err(reason) => break Err(reason),
        }
    };
    journal.finish(&result).await?;
    Ok(result)
}
