use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use xshell_core::TokenUsage;

use crate::jobs::ShellJobs;

/// The longest duration a limit may be configured with. Keeps deadline
/// arithmetic far from overflow; a turn that needs longer should be split.
pub const MAX_LIMIT_DURATION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Limits on the work one root turn may do, across every agent it starts.
///
/// The provider-round limit alone does not bound a turn: one response may
/// carry hundreds of tool calls, and agents that start other agents multiply
/// any per-agent limit. These limits are drawn from one shared
/// [`TurnBudget`], so they bound the root turn as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnLimits {
    /// Provider requests, including automatic continuations and the
    /// context-overflow retry.
    pub provider_requests: usize,
    /// Tool calls evaluated, whether approved, denied, or refused by the
    /// toolset or a blocked path. Denied calls count because each can cost a
    /// human decision. Calls refused by `tool_calls_per_response` are not
    /// evaluated and do not count.
    pub tool_calls: usize,
    /// Tool calls evaluated from a single response. Calls beyond this are
    /// refused without evaluation.
    pub tool_calls_per_response: usize,
    /// Elapsed time, checked before every provider request and tool call and
    /// enforced during provider requests and while a call waits for
    /// approval: the wait ends at the deadline, and an approval that arrives
    /// after it runs nothing. It is not checked while a tool
    /// runs; a running `run_shell` call is bounded by `shell_timeout` plus a
    /// fixed kill-and-drain allowance of a few seconds (background jobs
    /// included, see F17), so a turn overruns by at most about one shell
    /// timeout. A `job_output` wait ends at the deadline. Other tools carry
    /// their own bounds.
    #[serde(with = "seconds")]
    pub wall_time: Duration,
    /// How long one `run_shell` tool call may run before its process group
    /// is killed.
    #[serde(with = "seconds")]
    pub shell_timeout: Duration,
    /// Automatic continuations per agent, after a response that ended
    /// without finishing: an empty one, one that announced a next action
    /// without taking it, or one the output token limit cut off, inside a
    /// tool call or before it made a call or finished its answer. A cut-off
    /// response is dropped and continued once; a second in a row fails the
    /// turn.
    ///
    /// Continuing after a background job ends is not counted here. The
    /// turn's wall time and `provider_requests` bound it.
    pub auto_continues: usize,
    /// Bytes of tool results the turn may hand back to the model, summed
    /// over every agent in the turn. The result that crosses it is kept;
    /// the turn then stops at its next provider request or tool call.
    pub tool_output_bytes: usize,
    /// Tokens the turn's providers may report, summed over every response
    /// and every agent in the turn: input, output, and input read from or
    /// written to a prompt cache. `None` is no limit, which is the default.
    ///
    /// - The response that crosses it is kept; the turn then stops at its
    ///   next provider request or tool call.
    /// - A request is not cut short, so a turn overruns by at most one
    ///   response.
    /// - It counts what providers report. With a limit set, a response that
    ///   reports no usage stops the turn, since the limit could not be
    ///   enforced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// How many times in a row a provider request that failed for a
    /// transient reason is sent again before the turn fails: a timeout, a
    /// dropped connection, a response cut off, a rate limit or a server
    /// fault. The count starts over after a response arrives. Zero turns
    /// retries off.
    ///
    /// The waits grow from 2 seconds to 5 minutes (see
    /// [`provider_retry_delay`]). Every retry is also a provider request,
    /// and the turn's wall time still ends it.
    #[serde(default = "default_provider_retries")]
    pub provider_retries: usize,
    /// How many `delegate_task` subagents from one response may run at the
    /// same time. The `delegate_task` calls of a response that come one
    /// after another start together, up to this many at once; 1 runs them
    /// one after another. Every subagent draws from this one budget either
    /// way.
    #[serde(default = "default_max_parallel_subagents")]
    pub max_parallel_subagents: usize,
}

/// The default for [`TurnLimits::provider_retries`]: with the waits below,
/// a turn rides out an outage of about nine minutes.
pub const DEFAULT_PROVIDER_RETRIES: usize = 6;

fn default_provider_retries() -> usize {
    DEFAULT_PROVIDER_RETRIES
}

/// The default for [`TurnLimits::max_parallel_subagents`].
pub const DEFAULT_MAX_PARALLEL_SUBAGENTS: usize = 4;

fn default_max_parallel_subagents() -> usize {
    DEFAULT_MAX_PARALLEL_SUBAGENTS
}

/// The wait before retry number `retry` (from zero) of a provider request:
/// 2 s, 6 s, 18 s, 54 s, 162 s, then 5 minutes each.
pub fn provider_retry_delay(retry: usize) -> Duration {
    const FIRST: u64 = 2;
    const LONGEST: u64 = 5 * 60;
    let factor = 3_u64.saturating_pow(u32::try_from(retry).unwrap_or(u32::MAX));
    Duration::from_secs(FIRST.saturating_mul(factor).min(LONGEST))
}

/// One mebibyte, for the byte limits below.
const MIB: usize = 1024 * 1024;

impl Default for TurnLimits {
    fn default() -> Self {
        Self {
            provider_requests: 128,
            tool_calls: 256,
            tool_calls_per_response: 64,
            wall_time: Duration::from_secs(60 * 60),
            shell_timeout: Duration::from_secs(60),
            auto_continues: 2,
            tool_output_bytes: 8 * MIB,
            tokens: None,
            provider_retries: DEFAULT_PROVIDER_RETRIES,
            max_parallel_subagents: DEFAULT_MAX_PARALLEL_SUBAGENTS,
        }
    }
}

impl TurnLimits {
    /// The built-in `relaxed` profile for long engineering tasks: elapsed
    /// time is the governing limit, and the counts are high but finite, so a
    /// runaway loop still stops deterministically.
    pub fn relaxed() -> Self {
        Self {
            provider_requests: 2_000,
            tool_calls: 5_000,
            tool_calls_per_response: 128,
            wall_time: Duration::from_secs(8 * 60 * 60),
            shell_timeout: Duration::from_secs(30 * 60),
            auto_continues: 50,
            tool_output_bytes: 128 * MIB,
            tokens: None,
            // About an hour and a half of outage, for unattended runs.
            provider_retries: 24,
            max_parallel_subagents: DEFAULT_MAX_PARALLEL_SUBAGENTS,
        }
    }

    /// The built-in profile with this name, if there is one.
    pub fn builtin(name: &str) -> Option<Self> {
        match name {
            "default" => Some(Self::default()),
            "relaxed" => Some(Self::relaxed()),
            _ => None,
        }
    }

    /// Each limit lowered to `ceiling`'s where it exceeds it. Returns the
    /// result and whether anything was lowered.
    pub fn clamp_to(self, ceiling: TurnLimits) -> (Self, bool) {
        let clamped = Self {
            provider_requests: self.provider_requests.min(ceiling.provider_requests),
            tool_calls: self.tool_calls.min(ceiling.tool_calls),
            tool_calls_per_response: self
                .tool_calls_per_response
                .min(ceiling.tool_calls_per_response),
            wall_time: self.wall_time.min(ceiling.wall_time),
            shell_timeout: self.shell_timeout.min(ceiling.shell_timeout),
            auto_continues: self.auto_continues.min(ceiling.auto_continues),
            tool_output_bytes: self.tool_output_bytes.min(ceiling.tool_output_bytes),
            // No limit is the highest: a ceiling with a token limit gives
            // one to a turn that asked for none.
            tokens: match (self.tokens, ceiling.tokens) {
                (Some(tokens), Some(ceiling)) => Some(tokens.min(ceiling)),
                (tokens, ceiling) => tokens.or(ceiling),
            },
            provider_retries: self.provider_retries.min(ceiling.provider_retries),
            max_parallel_subagents: self
                .max_parallel_subagents
                .min(ceiling.max_parallel_subagents),
        };
        (clamped, clamped != self)
    }

    /// Check that every limit can be enforced: counts at least one (zero
    /// automatic continuations is allowed) and durations between one second
    /// and [`MAX_LIMIT_DURATION`].
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("provider_requests", self.provider_requests),
            ("tool_calls", self.tool_calls),
            ("tool_calls_per_response", self.tool_calls_per_response),
            ("tool_output_bytes", self.tool_output_bytes),
            ("max_parallel_subagents", self.max_parallel_subagents),
        ] {
            if value == 0 {
                bail!("{name} must be at least 1");
            }
        }
        if self.tokens == Some(0) {
            bail!("tokens must be at least 1; leave it out for no limit");
        }
        for (name, value) in [
            ("wall_time", self.wall_time),
            ("shell_timeout", self.shell_timeout),
        ] {
            if value < Duration::from_secs(1) || value > MAX_LIMIT_DURATION {
                bail!(
                    "{name} must be between 1 second and {} days",
                    MAX_LIMIT_DURATION.as_secs() / 86_400
                );
            }
        }
        Ok(())
    }

    /// One line describing the limits, for status output.
    pub fn summary(&self) -> String {
        let tokens = match self.tokens {
            Some(tokens) => format!("{tokens} tokens"),
            None => "no token limit".to_owned(),
        };
        format!(
            "{} provider requests, {} tool calls ({} per response), {} wall time, \
{} shell timeout, {} automatic continuations, {} of tool output, {tokens}, \
{} provider retries, {} subagents at once",
            self.provider_requests,
            self.tool_calls,
            self.tool_calls_per_response,
            format_span(self.wall_time),
            format_span(self.shell_timeout),
            self.auto_continues,
            format_bytes(self.tool_output_bytes),
            self.provider_retries,
            self.max_parallel_subagents,
        )
    }
}

/// A set of limits as written in configuration: any field may be left out.
/// Durations are written as a number with a unit, such as `"90s"`, `"30m"`,
/// or `"8h"`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_requests: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls_per_response: Option<usize>,
    #[serde(
        deserialize_with = "optional_duration",
        serialize_with = "optional_span",
        skip_serializing_if = "Option::is_none"
    )]
    pub wall_time: Option<Duration>,
    #[serde(
        deserialize_with = "optional_duration",
        serialize_with = "optional_span",
        skip_serializing_if = "Option::is_none"
    )]
    pub shell_timeout: Option<Duration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_continues: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_output_bytes: Option<usize>,
    /// A token limit. A profile cannot remove a limit its base has; the
    /// built-in profiles have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_retries: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_parallel_subagents: Option<usize>,
}

impl LimitSettings {
    /// `base` with the fields set here replaced, checked with
    /// [`TurnLimits::validate`].
    pub fn apply_to(&self, base: TurnLimits) -> Result<TurnLimits> {
        let limits = TurnLimits {
            provider_requests: self.provider_requests.unwrap_or(base.provider_requests),
            tool_calls: self.tool_calls.unwrap_or(base.tool_calls),
            tool_calls_per_response: self
                .tool_calls_per_response
                .unwrap_or(base.tool_calls_per_response),
            wall_time: self.wall_time.unwrap_or(base.wall_time),
            shell_timeout: self.shell_timeout.unwrap_or(base.shell_timeout),
            auto_continues: self.auto_continues.unwrap_or(base.auto_continues),
            tool_output_bytes: self.tool_output_bytes.unwrap_or(base.tool_output_bytes),
            tokens: self.tokens.or(base.tokens),
            provider_retries: self.provider_retries.unwrap_or(base.provider_retries),
            max_parallel_subagents: self
                .max_parallel_subagents
                .unwrap_or(base.max_parallel_subagents),
        };
        limits.validate()?;
        Ok(limits)
    }
}

/// Parse a duration such as `"45s"`, `"30m"`, `"8h"`, or `"1h30m"`.
pub fn parse_duration(text: &str) -> Result<Duration> {
    let text = text.trim();
    if text.is_empty() {
        bail!("a duration cannot be empty");
    }
    let mut total = Duration::ZERO;
    let mut digits = String::new();
    for character in text.chars() {
        if character.is_ascii_digit() {
            digits.push(character);
            continue;
        }
        let unit = match character {
            's' => 1,
            'm' => 60,
            'h' => 60 * 60,
            'd' => 24 * 60 * 60,
            _ => bail!(
                "{text:?} is not a duration; use a number with s, m, h, or d, such as \"30m\""
            ),
        };
        let value: u64 = digits
            .parse()
            .with_context(|| format!("{text:?} is not a duration; each unit needs a number"))?;
        digits.clear();
        total = value
            .checked_mul(unit)
            .and_then(|seconds| total.checked_add(Duration::from_secs(seconds)))
            .with_context(|| format!("{text:?} is too long"))?;
    }
    if !digits.is_empty() {
        bail!("{text:?} needs a unit after its last number: s, m, h, or d");
    }
    Ok(total)
}

fn optional_duration<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Duration>, D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_duration(&text)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

fn optional_span<S: Serializer>(
    value: &Option<Duration>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    match value {
        Some(duration) => serializer.serialize_str(&format_span(*duration)),
        None => serializer.serialize_none(),
    }
}

/// Durations travel between client and daemon as whole seconds.
mod seconds {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.as_secs())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        u64::deserialize(deserializer).map(Duration::from_secs)
    }
}

/// Which limit a turn exhausted. Carried as the turn's error so callers (and
/// a parent agent, for a child turn) can tell budget exhaustion from failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BudgetExhausted {
    #[error("agent turn exhausted its budget of {0} provider requests")]
    ProviderRequests(usize),
    #[error("agent turn exhausted its budget of {0} tool calls")]
    ToolCalls(usize),
    #[error("agent turn exhausted its {} time budget", format_duration(*.0))]
    WallTime(Duration),
    #[error("agent turn exhausted its budget of {} of tool output", format_bytes(*.0))]
    ToolOutputBytes(usize),
    #[error("agent turn exhausted its budget of {0} tokens")]
    Tokens(u64),
    /// A token limit is set and a response reported no usage.
    #[error(
        "agent turn has a budget of {0} tokens, and a model response reported no usage to \
count against it"
    )]
    TokensUnreported(u64),
}

/// The shared, consumable form of [`TurnLimits`] for one root turn. Clones
/// share counters, so a child agent given a clone draws from its parent's
/// budget rather than receiving a fresh one.
#[derive(Debug, Clone)]
pub struct TurnBudget(Arc<BudgetInner>);

#[derive(Debug)]
struct BudgetInner {
    limits: TurnLimits,
    started: Instant,
    deadline: Instant,
    provider_requests: AtomicUsize,
    tool_calls: AtomicUsize,
    tool_output_bytes: AtomicUsize,
    tokens: Mutex<TokenTally>,
    /// The turn's background jobs, shared with its subagents and killed when
    /// the last handle on this budget is dropped.
    jobs: Arc<ShellJobs>,
}

impl Drop for BudgetInner {
    fn drop(&mut self) {
        self.jobs.shut_down();
    }
}

/// Tokens the providers reported over a turn.
#[derive(Debug, Default)]
struct TokenTally {
    total: TokenUsage,
    /// The prompt of the root agent's latest response that reported usage.
    root_prompt: Option<u64>,
    /// Responses whose provider reported usage, and those whose did not.
    reported: u64,
    unreported: u64,
}

impl TurnBudget {
    pub fn new(limits: TurnLimits) -> Self {
        let now = Instant::now();
        // A wall time beyond what the clock can represent means "no practical
        // deadline"; validated limits never get near it.
        let deadline = now
            .checked_add(limits.wall_time)
            .unwrap_or_else(|| now + MAX_LIMIT_DURATION);
        Self(Arc::new(BudgetInner {
            limits,
            started: now,
            deadline,
            provider_requests: AtomicUsize::new(0),
            tool_calls: AtomicUsize::new(0),
            tool_output_bytes: AtomicUsize::new(0),
            tokens: Mutex::default(),
            jobs: ShellJobs::until(deadline.into()),
        }))
    }

    /// Count one model response's tokens, or that its provider reported
    /// none. Subagents share the turn's budget, so their tokens are counted
    /// here too.
    pub fn record_tokens(&self, usage: Option<TokenUsage>) {
        let mut tally = self
            .0
            .tokens
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match usage {
            Some(usage) => {
                tally.total = tally.total + usage;
                tally.reported += 1;
            }
            None => tally.unreported += 1,
        }
    }

    /// Note the prompt size of a response to the root agent: how much of
    /// the model's context window the conversation filled. Subagents have
    /// their own conversations, so theirs are not noted.
    pub fn record_root_prompt(&self, usage: Option<TokenUsage>) {
        if let Some(usage) = usage {
            self.0
                .tokens
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .root_prompt = Some(
                usage
                    .input
                    .saturating_add(usage.cache_read)
                    .saturating_add(usage.cache_write),
            );
        }
    }

    pub fn limits(&self) -> TurnLimits {
        self.0.limits
    }

    /// Reserve one provider request, or report the limit that prevents it.
    pub fn charge_provider_request(&self) -> Result<(), BudgetExhausted> {
        self.check_time()?;
        self.check_output()?;
        self.check_tokens()?;
        charge(
            &self.0.provider_requests,
            self.0.limits.provider_requests,
            BudgetExhausted::ProviderRequests,
        )
    }

    /// Reserve one tool call, or report the limit that prevents it.
    pub fn charge_tool_call(&self) -> Result<(), BudgetExhausted> {
        self.check_time()?;
        self.check_output()?;
        self.check_tokens()?;
        charge(
            &self.0.tool_calls,
            self.0.limits.tool_calls,
            BudgetExhausted::ToolCalls,
        )
    }

    pub fn check_time(&self) -> Result<(), BudgetExhausted> {
        if Instant::now() >= self.0.deadline {
            Err(BudgetExhausted::WallTime(self.0.limits.wall_time))
        } else {
            Ok(())
        }
    }

    /// Count `bytes` of tool result handed back to the model. Never fails:
    /// the result is already produced, and keeping it keeps the history
    /// consistent. The next charge reports the exhaustion.
    pub fn record_tool_output(&self, bytes: usize) {
        let _ = self
            .0
            .tool_output_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                Some(used.saturating_add(bytes))
            });
    }

    fn check_output(&self) -> Result<(), BudgetExhausted> {
        let limit = self.0.limits.tool_output_bytes;
        if self.0.tool_output_bytes.load(Ordering::Acquire) >= limit {
            Err(BudgetExhausted::ToolOutputBytes(limit))
        } else {
            Ok(())
        }
    }

    fn check_tokens(&self) -> Result<(), BudgetExhausted> {
        let Some(limit) = self.0.limits.tokens else {
            return Ok(());
        };
        let tally = self
            .0
            .tokens
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if tally.unreported > 0 {
            Err(BudgetExhausted::TokensUnreported(limit))
        } else if counted_tokens(&tally.total) >= limit {
            Err(BudgetExhausted::Tokens(limit))
        } else {
            Ok(())
        }
    }

    pub fn tool_output_bytes_used(&self) -> usize {
        self.0.tool_output_bytes.load(Ordering::Acquire)
    }

    /// What the turn has used so far, against each limit.
    pub fn usage(&self) -> TurnUsage {
        let limits = self.0.limits;
        let count = |used: usize, limit: usize| UsageMeasure::enforced(used as u64, limit as u64);
        TurnUsage {
            model_rounds: count(self.provider_requests_used(), limits.provider_requests),
            tool_dispatches: count(self.tool_calls_used(), limits.tool_calls),
            tool_output_bytes: count(self.tool_output_bytes_used(), limits.tool_output_bytes),
            wall_time_ms: UsageMeasure::enforced(
                duration_ms(self.0.started.elapsed()),
                duration_ms(limits.wall_time),
            ),
            tokens: self.token_measure(),
        }
    }

    fn token_measure(&self) -> TokenMeasure {
        let tally = self
            .0
            .tokens
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let limit = self.0.limits.tokens;
        if tally.reported == 0 {
            return TokenMeasure {
                limit,
                ..TokenMeasure::default()
            };
        }
        TokenMeasure {
            limit,
            input: Some(tally.total.input),
            output: Some(tally.total.output),
            cache_read: Some(tally.total.cache_read),
            cache_write: Some(tally.total.cache_write),
            cache_write_1h: Some(tally.total.cache_write_1h).filter(|tokens| *tokens > 0),
            compactions: Some(tally.total.compactions).filter(|count| *count > 0),
            unreported_responses: Some(tally.unreported).filter(|count| *count > 0),
            last_prompt: tally.root_prompt,
            assurance: if limit.is_some() {
                Assurance::Enforced
            } else {
                Assurance::Measured
            },
        }
    }

    /// Resolves when the time budget runs out.
    pub async fn expired(&self) {
        tokio::time::sleep_until(self.0.deadline.into()).await;
    }

    /// The turn's background shell jobs.
    pub fn jobs(&self) -> &Arc<ShellJobs> {
        &self.0.jobs
    }

    /// When the turn's wall time runs out.
    pub fn deadline(&self) -> Instant {
        self.0.deadline
    }

    pub fn provider_requests_used(&self) -> usize {
        self.0.provider_requests.load(Ordering::Acquire)
    }

    pub fn tool_calls_used(&self) -> usize {
        self.0.tool_calls.load(Ordering::Acquire)
    }
}

/// How much of each limit a turn used, in FutureShell's autonomy-budget
/// vocabulary: provider requests are *model rounds* and evaluated tool calls
/// are *tool dispatches*. Each measure says how far it can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnUsage {
    pub model_rounds: UsageMeasure,
    pub tool_dispatches: UsageMeasure,
    pub tool_output_bytes: UsageMeasure,
    pub wall_time_ms: UsageMeasure,
    /// Tokens the providers reported, summed over the turn and its
    /// subagents. Enforced when the limits set `tokens`, measured otherwise.
    #[serde(default)]
    pub tokens: TokenMeasure,
}

/// Tokens a turn used, as its providers reported them. With no report at
/// all, only `assurance: "unavailable"` is written, as before tokens were
/// collected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenMeasure {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h: Option<u64>,
    /// Server-side compactions over the turn, when there were any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compactions: Option<u64>,
    /// Responses whose provider reported no usage, so the counts above miss
    /// them. Absent when every response reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreported_responses: Option<u64>,
    /// The turn's token limit, when it has one. It applies to `input +
    /// output + cache_read + cache_write`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// The prompt of the root agent's last request, `input + cache_read +
    /// cache_write`: how much of the model's context window the
    /// conversation took up. Unlike the sums above it counts the history
    /// once, however many requests the turn made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prompt: Option<u64>,
    pub assurance: Assurance,
}

impl Default for TokenMeasure {
    fn default() -> Self {
        Self {
            input: None,
            output: None,
            cache_read: None,
            cache_write: None,
            cache_write_1h: None,
            compactions: None,
            unreported_responses: None,
            limit: None,
            last_prompt: None,
            assurance: Assurance::Unavailable,
        }
    }
}

/// One measure of use against its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageMeasure {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    pub assurance: Assurance,
}

impl UsageMeasure {
    fn enforced(used: u64, limit: u64) -> Self {
        Self {
            used: Some(used),
            limit: Some(limit),
            assurance: Assurance::Enforced,
        }
    }
}

/// How far a usage measure can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Assurance {
    /// Counted by the engine, which stopped the turn at the limit.
    Enforced,
    /// Reported by a provider, not enforced by the engine.
    Measured,
    /// Not known.
    Unavailable,
}

/// The tokens a limit counts: the whole prompt of each response, cached or
/// not, and its output. `cache_write_1h` is already part of `cache_write`.
fn counted_tokens(usage: &TokenUsage) -> u64 {
    usage
        .input
        .saturating_add(usage.output)
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write)
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Increment `counter` unless it has reached `limit`. A compare-exchange loop
/// rather than `fetch_add` so concurrent agents cannot overshoot the limit.
fn charge(
    counter: &AtomicUsize,
    limit: usize,
    exhausted: fn(usize) -> BudgetExhausted,
) -> Result<(), BudgetExhausted> {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            (used < limit).then_some(used + 1)
        })
        .map(|_| ())
        .map_err(|_| exhausted(limit))
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 3600 && seconds.is_multiple_of(3600) {
        format!("{}-hour", seconds / 3600)
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{}-minute", seconds / 60)
    } else if seconds > 0 {
        format!("{seconds}-second")
    } else {
        format!("{}-millisecond", duration.as_millis())
    }
}

/// A byte count for messages: `"8 MiB"`, `"512 KiB"`, `"100 bytes"`.
fn format_bytes(bytes: usize) -> String {
    const KIB: usize = 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

/// A duration as configuration writes it: `"8h"`, `"30m"`, `"90s"`.
fn format_span(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 3600 && seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(provider_requests: usize, tool_calls: usize) -> TurnLimits {
        TurnLimits {
            provider_requests,
            tool_calls,
            ..TurnLimits::default()
        }
    }

    #[test]
    fn usage_reports_each_limit_with_its_assurance() {
        let budget = TurnBudget::new(limits(4, 5));
        budget.charge_provider_request().unwrap();
        budget.charge_tool_call().unwrap();
        budget.charge_tool_call().unwrap();
        budget.record_tool_output(10);
        let usage = budget.usage();
        assert_eq!(usage.model_rounds.used, Some(1));
        assert_eq!(usage.model_rounds.limit, Some(4));
        assert_eq!(usage.tool_dispatches.used, Some(2));
        assert_eq!(usage.tool_output_bytes.used, Some(10));
        assert_eq!(usage.wall_time_ms.limit, Some(3_600_000));
        assert_eq!(usage.model_rounds.assurance, Assurance::Enforced);
        assert_eq!(usage.tokens.assurance, Assurance::Unavailable);
        assert_eq!(
            serde_json::to_value(usage.tokens).unwrap(),
            serde_json::json!({"assurance": "unavailable"})
        );
    }

    #[test]
    fn tokens_are_summed_and_measured() {
        let budget = TurnBudget::new(limits(4, 5));
        let usage = |input, output, cache_read, cache_write| TokenUsage {
            input,
            output,
            cache_read,
            cache_write,
            cache_write_1h: 0,
            compactions: 0,
        };
        budget.record_tokens(Some(usage(10, 5, 0, 100)));
        budget.record_tokens(Some(usage(3, 7, 100, 0)));
        assert_eq!(
            serde_json::to_value(budget.usage().tokens).unwrap(),
            serde_json::json!({
                "input": 13, "output": 12, "cache_read": 100, "cache_write": 100,
                "assurance": "measured",
            })
        );
        budget.record_tokens(None);
        assert_eq!(budget.usage().tokens.unreported_responses, Some(1));
        // A turn record written before tokens were collected still loads.
        let old: TurnUsage = serde_json::from_value(serde_json::json!({
            "model_rounds": {"assurance": "unavailable"},
            "tool_dispatches": {"assurance": "unavailable"},
            "tool_output_bytes": {"assurance": "unavailable"},
            "wall_time_ms": {"assurance": "unavailable"},
            "tokens": {"assurance": "unavailable"},
        }))
        .unwrap();
        assert_eq!(old.tokens, TokenMeasure::default());
    }

    #[test]
    fn charges_stop_exactly_at_the_limit() {
        let budget = TurnBudget::new(limits(2, 3));
        assert!(budget.charge_provider_request().is_ok());
        assert!(budget.charge_provider_request().is_ok());
        assert_eq!(
            budget.charge_provider_request(),
            Err(BudgetExhausted::ProviderRequests(2))
        );
        for _ in 0..3 {
            budget.charge_tool_call().unwrap();
        }
        assert_eq!(
            budget.charge_tool_call(),
            Err(BudgetExhausted::ToolCalls(3))
        );
        // A refused charge does not consume anything.
        assert_eq!(budget.provider_requests_used(), 2);
        assert_eq!(budget.tool_calls_used(), 3);
    }

    #[test]
    fn clones_share_one_budget() {
        let parent = TurnBudget::new(limits(3, 1));
        let child = parent.clone();
        parent.charge_provider_request().unwrap();
        child.charge_provider_request().unwrap();
        child.charge_tool_call().unwrap();
        assert_eq!(parent.provider_requests_used(), 2);
        assert_eq!(
            parent.charge_tool_call(),
            Err(BudgetExhausted::ToolCalls(1))
        );
    }

    #[test]
    fn concurrent_charges_never_overshoot() {
        let budget = TurnBudget::new(limits(1, 100));
        let granted: usize = std::thread::scope(|scope| {
            (0..8)
                .map(|_| {
                    let budget = budget.clone();
                    scope.spawn(move || {
                        (0..50)
                            .filter(|_| budget.charge_tool_call().is_ok())
                            .count()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .sum()
        });
        assert_eq!(granted, 100);
        assert_eq!(budget.tool_calls_used(), 100);
    }

    #[test]
    fn an_expired_budget_refuses_everything() {
        let budget = TurnBudget::new(TurnLimits {
            wall_time: Duration::ZERO,
            ..TurnLimits::default()
        });
        let expired = Err(BudgetExhausted::WallTime(Duration::ZERO));
        assert_eq!(budget.check_time(), expired);
        assert_eq!(budget.charge_provider_request(), expired);
        assert_eq!(budget.charge_tool_call(), expired);
        assert_eq!(budget.provider_requests_used(), 0);
    }

    fn token_limited(tokens: u64) -> TurnBudget {
        TurnBudget::new(TurnLimits {
            tokens: Some(tokens),
            ..TurnLimits::default()
        })
    }

    fn reported(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenUsage {
        TokenUsage {
            input,
            output,
            cache_read,
            cache_write,
            // Part of `cache_write`, so it must not be counted again.
            cache_write_1h: cache_write,
            compactions: 0,
        }
    }

    #[test]
    fn a_token_limit_stops_the_turn_once_reported_tokens_reach_it() {
        let budget = token_limited(100);
        assert_eq!(budget.charge_provider_request(), Ok(()));
        // Every kind of token counts: 10 + 20 + 30 + 39 = 99.
        budget.record_tokens(Some(reported(10, 20, 30, 39)));
        assert_eq!(budget.charge_provider_request(), Ok(()));
        assert_eq!(budget.charge_tool_call(), Ok(()));
        budget.record_tokens(Some(reported(0, 1, 0, 0)));
        assert_eq!(
            budget.charge_provider_request(),
            Err(BudgetExhausted::Tokens(100))
        );
        assert_eq!(budget.charge_tool_call(), Err(BudgetExhausted::Tokens(100)));
        assert_eq!(
            serde_json::to_value(budget.usage().tokens).unwrap(),
            serde_json::json!({
                "input": 10, "output": 21, "cache_read": 30, "cache_write": 39,
                "cache_write_1h": 39, "limit": 100, "assurance": "enforced",
            })
        );
    }

    #[test]
    fn a_token_limit_refuses_to_continue_past_a_response_with_no_usage() {
        let budget = token_limited(100);
        budget.record_tokens(None);
        assert_eq!(
            budget.charge_provider_request(),
            Err(BudgetExhausted::TokensUnreported(100))
        );
        // With no limit, an unreported response changes nothing.
        let unlimited = TurnBudget::new(TurnLimits::default());
        unlimited.record_tokens(None);
        unlimited.record_tokens(Some(reported(u64::MAX, u64::MAX, 0, 0)));
        assert_eq!(unlimited.charge_provider_request(), Ok(()));
        // Before any response the limit is shown, with nothing measured.
        assert_eq!(
            serde_json::to_value(token_limited(7).usage().tokens).unwrap(),
            serde_json::json!({"limit": 7, "assurance": "unavailable"})
        );
    }

    #[test]
    fn a_token_limit_is_optional_validated_and_clamped() {
        // The built-in profiles have none, and it is left out on the wire.
        let json = serde_json::to_value(TurnLimits::default()).unwrap();
        assert!(json.get("tokens").is_none(), "{json}");
        let back: TurnLimits = serde_json::from_value(json).unwrap();
        assert_eq!(back.tokens, None);

        let settings: LimitSettings = serde_json::from_str(r#"{"tokens": 5000000}"#).unwrap();
        let limits = settings.apply_to(TurnLimits::default()).unwrap();
        assert_eq!(limits.tokens, Some(5_000_000));
        assert!(limits.summary().contains(", 5000000 tokens, "));
        assert!(
            TurnLimits::default()
                .summary()
                .contains(", no token limit, ")
        );
        let zero: LimitSettings = serde_json::from_str(r#"{"tokens": 0}"#).unwrap();
        assert!(zero.apply_to(TurnLimits::default()).is_err());

        let with = |tokens| TurnLimits {
            tokens,
            ..TurnLimits::default()
        };
        for (asked, ceiling, expected, lowered) in [
            (None, None, None, false),
            (Some(10), None, Some(10), false),
            (Some(10), Some(20), Some(10), false),
            (Some(30), Some(20), Some(20), true),
            // A ceiling with a limit gives one to a turn that asked for none.
            (None, Some(20), Some(20), true),
        ] {
            let (clamped, was_lowered) = with(asked).clamp_to(with(ceiling));
            assert_eq!(
                (clamped.tokens, was_lowered),
                (expected, lowered),
                "{asked:?} under {ceiling:?}"
            );
        }
    }

    #[test]
    fn provider_retries_have_a_default_a_schedule_and_a_ceiling() {
        let seconds: Vec<_> = (0..8)
            .map(|retry| provider_retry_delay(retry).as_secs())
            .collect();
        assert_eq!(seconds, [2, 6, 18, 54, 162, 300, 300, 300]);
        assert_eq!(provider_retry_delay(usize::MAX).as_secs(), 300);

        assert_eq!(TurnLimits::default().provider_retries, 6);
        assert!(
            TurnLimits::default()
                .summary()
                .contains(", 6 provider retries")
        );
        // Limits written before the field existed get the default.
        let mut json = serde_json::to_value(TurnLimits::relaxed()).unwrap();
        json.as_object_mut().unwrap().remove("provider_retries");
        let old: TurnLimits = serde_json::from_value(json).unwrap();
        assert_eq!(old.provider_retries, DEFAULT_PROVIDER_RETRIES);

        // Zero is allowed: it turns retries off.
        let off: LimitSettings = serde_json::from_str(r#"{"provider_retries": 0}"#).unwrap();
        let limits = off.apply_to(TurnLimits::default()).unwrap();
        assert_eq!(limits.provider_retries, 0);
        let (clamped, lowered) = TurnLimits::relaxed().clamp_to(limits);
        assert_eq!((clamped.provider_retries, lowered), (0, true));
    }

    #[test]
    fn parallel_subagents_have_a_default_a_minimum_and_a_ceiling() {
        assert_eq!(TurnLimits::default().max_parallel_subagents, 4);
        assert!(
            TurnLimits::default()
                .summary()
                .ends_with(", 4 subagents at once")
        );
        // Limits written before the field existed get the default.
        let mut json = serde_json::to_value(TurnLimits::default()).unwrap();
        json.as_object_mut()
            .unwrap()
            .remove("max_parallel_subagents");
        let old: TurnLimits = serde_json::from_value(json).unwrap();
        assert_eq!(old.max_parallel_subagents, DEFAULT_MAX_PARALLEL_SUBAGENTS);

        // One runs them one after another; zero would run none.
        let one: LimitSettings = serde_json::from_str(r#"{"max_parallel_subagents": 1}"#).unwrap();
        let limits = one.apply_to(TurnLimits::default()).unwrap();
        assert_eq!(limits.max_parallel_subagents, 1);
        let zero: LimitSettings = serde_json::from_str(r#"{"max_parallel_subagents": 0}"#).unwrap();
        assert!(zero.apply_to(TurnLimits::default()).is_err());
        let (clamped, lowered) = TurnLimits::default().clamp_to(limits);
        assert_eq!((clamped.max_parallel_subagents, lowered), (1, true));
    }

    #[test]
    fn exhaustion_messages_name_the_limit() {
        assert_eq!(
            BudgetExhausted::WallTime(Duration::from_secs(3600)).to_string(),
            "agent turn exhausted its 1-hour time budget"
        );
        assert_eq!(
            BudgetExhausted::WallTime(Duration::from_secs(90)).to_string(),
            "agent turn exhausted its 90-second time budget"
        );
        assert_eq!(
            BudgetExhausted::ToolCalls(128).to_string(),
            "agent turn exhausted its budget of 128 tool calls"
        );
        assert_eq!(
            BudgetExhausted::Tokens(5_000_000).to_string(),
            "agent turn exhausted its budget of 5000000 tokens"
        );
    }

    #[test]
    fn durations_parse_with_units() {
        assert_eq!(parse_duration("45s").unwrap(), Duration::from_secs(45));
        assert_eq!(parse_duration("30m").unwrap(), Duration::from_secs(1800));
        assert_eq!(parse_duration("8h").unwrap(), Duration::from_secs(8 * 3600));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(
            parse_duration("2d").unwrap(),
            Duration::from_secs(2 * 86_400)
        );
        for bad in ["", "30", "m", "5x", "1h30", "99999999999999999999h"] {
            assert!(parse_duration(bad).is_err(), "{bad:?} parsed");
        }
    }

    #[test]
    fn settings_override_only_the_fields_they_set_and_are_validated() {
        let settings: LimitSettings = toml_like(r#"{"tool_calls": 900, "wall_time": "2h"}"#);
        let limits = settings.apply_to(TurnLimits::default()).unwrap();
        assert_eq!(limits.tool_calls, 900);
        assert_eq!(limits.wall_time, Duration::from_secs(7200));
        assert_eq!(
            limits.provider_requests,
            TurnLimits::default().provider_requests
        );

        let zero: LimitSettings = toml_like(r#"{"tool_calls": 0}"#);
        assert!(zero.apply_to(TurnLimits::default()).is_err());
        let too_long: LimitSettings = toml_like(r#"{"shell_timeout": "31d"}"#);
        assert!(too_long.apply_to(TurnLimits::default()).is_err());
        let no_continues: LimitSettings = toml_like(r#"{"auto_continues": 0}"#);
        assert_eq!(
            no_continues
                .apply_to(TurnLimits::default())
                .unwrap()
                .auto_continues,
            0
        );
    }

    fn toml_like(json: &str) -> LimitSettings {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn clamping_lowers_each_limit_independently() {
        let ceiling = TurnLimits {
            tool_calls: 1_000,
            wall_time: Duration::from_secs(3600),
            ..TurnLimits::relaxed()
        };
        let (clamped, lowered) = TurnLimits::relaxed().clamp_to(ceiling);
        assert!(lowered);
        assert_eq!(clamped.tool_calls, 1_000);
        assert_eq!(clamped.wall_time, Duration::from_secs(3600));
        assert_eq!(
            clamped.provider_requests,
            TurnLimits::relaxed().provider_requests
        );
        let (same, lowered) = TurnLimits::default().clamp_to(TurnLimits::relaxed());
        assert!(!lowered);
        assert_eq!(same, TurnLimits::default());
    }

    #[test]
    fn limits_travel_as_whole_seconds() {
        let json = serde_json::to_value(TurnLimits::relaxed()).unwrap();
        assert_eq!(json["wall_time"], 8 * 3600);
        assert_eq!(json["shell_timeout"], 1800);
        let back: TurnLimits = serde_json::from_value(json).unwrap();
        assert_eq!(back, TurnLimits::relaxed());
    }

    #[test]
    fn the_relaxed_profile_is_valid_and_larger_than_the_default() {
        let relaxed = TurnLimits::relaxed();
        relaxed.validate().unwrap();
        TurnLimits::default().validate().unwrap();
        assert!(!TurnLimits::default().clamp_to(relaxed).1);
        assert_eq!(TurnLimits::builtin("relaxed"), Some(relaxed));
        assert_eq!(TurnLimits::builtin("nope"), None);
    }
}
