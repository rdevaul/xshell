//! How a tool call ended, as a value rather than as words in its result.
//!
//! A tool's result is text for the model. Before this type the only sign of
//! a failure was that the text began with `tool error:`, which a tool's own
//! output can also begin with, so a reader of events or audit records could
//! not tell the two apart (F26).

use serde::{Deserialize, Serialize};

/// How a tool call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    /// The tool ran to its end. A shell command that exits with a status
    /// other than zero is `ok`: the tool ran, and the status is in the
    /// result.
    Ok,
    /// The tool ran, or was about to, and failed.
    Error,
    /// The call was not run: it was denied, blocked by policy, not offered
    /// to this agent, or beyond a limit.
    Refused,
    /// The turn was cancelled while the tool ran, and xshell stopped it.
    Cancelled,
    /// The tool ran past its time limit, and xshell stopped it.
    TimedOut,
    /// xshell stopped waiting for the tool and cannot tell whether it took
    /// effect or is still running.
    Unknown,
}

impl ToolOutcome {
    /// The name used in events and audit records.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Refused => "refused",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Unknown => "unknown",
        }
    }
}

/// A tool's result: the text the model is given, and how the call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutput {
    pub text: String,
    pub outcome: ToolOutcome,
}

impl ToolOutput {
    pub(crate) fn new(outcome: ToolOutcome, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            outcome,
        }
    }

    pub(crate) fn ok(text: impl Into<String>) -> Self {
        Self::new(ToolOutcome::Ok, text)
    }

    pub(crate) fn error(text: impl Into<String>) -> Self {
        Self::new(ToolOutcome::Error, text)
    }

    pub(crate) fn refused(text: impl Into<String>) -> Self {
        Self::new(ToolOutcome::Refused, text)
    }

    /// The result for a tool that failed with `error`: the usual
    /// `tool error:` text, and the outcome the error was marked with, or
    /// `error` when it carries no mark.
    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        let outcome = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<Ended>())
            .map_or(ToolOutcome::Error, |ended| ended.outcome);
        Self::new(outcome, format!("tool error: {error:#}"))
    }
}

/// An error that says how the call ended, for failures that are not plain
/// errors: a cancelled or timed-out command, or work xshell gave up on.
#[derive(Debug)]
struct Ended {
    outcome: ToolOutcome,
    message: String,
}

impl std::fmt::Display for Ended {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Ended {}

/// An error with `message` that [`ToolOutput::from_error`] reports as
/// `outcome`.
pub(crate) fn ended(outcome: ToolOutcome, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Ended {
        outcome,
        message: message.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn an_unmarked_error_is_an_error() {
        let output = ToolOutput::from_error(&anyhow::anyhow!("no such file"));
        assert_eq!(output, ToolOutput::error("tool error: no such file"));
    }

    #[test]
    fn a_marked_error_keeps_its_outcome_under_added_context() {
        let error = Err::<(), _>(ended(ToolOutcome::TimedOut, "took too long"))
            .context("running the command")
            .unwrap_err();
        let output = ToolOutput::from_error(&error);
        assert_eq!(output.outcome, ToolOutcome::TimedOut);
        assert_eq!(
            output.text,
            "tool error: running the command: took too long"
        );
    }

    #[test]
    fn outcomes_are_written_in_snake_case() {
        for outcome in [
            ToolOutcome::Ok,
            ToolOutcome::Error,
            ToolOutcome::Refused,
            ToolOutcome::Cancelled,
            ToolOutcome::TimedOut,
            ToolOutcome::Unknown,
        ] {
            assert_eq!(
                serde_json::to_value(outcome).unwrap(),
                serde_json::json!(outcome.as_str())
            );
        }
    }
}
