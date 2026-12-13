//! chimera-core::agent — The real LLM-driven agent loop.
//!
//! Composes an [`LlmProvider`] with a [`ToolRouter`] to run a ReAct-style
//! loop: prompt the model, execute any tool calls it emits, feed results
//! back, repeat until the model produces a final text answer with no tool
//! calls.


use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use chimera_llm::{
    CompletionRequest, CompletionResponse, FunctionDefinition, LlmProvider, Message,
    StreamDelta, ToolCall, ToolDefinition,
};
use chimera_tools::{ToolCall as RouterToolCall, ToolRouter};

use crate::compaction::{self, CompactionMode};
use crate::CreatureId;

const MAX_CONVERSATION_BYTES: usize = 4 * 1024 * 1024;
const MAX_MODEL_BYTES: usize = 1024 * 1024;
const MAX_TOOL_RESULT_BYTES: usize = 1024 * 1024;
const MAX_MODEL_TOOL_CALLS: usize = 128;
/// This many failed tool calls in a row end the request.
const MAX_CONSECUTIVE_TOOL_FAILURES: usize = 5;
/// The model gets this many chances to make the project's completion checks pass.
pub const MAX_GATE_ATTEMPTS: usize = 3;

/// A tool error that ends the request instead of being handed back to the
/// model: the person said no, so the model must not try another way round.
#[derive(Debug)]
pub struct StopRequest(pub String);
impl std::fmt::Display for StopRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for StopRequest {}

/// What the project's completion checks said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// The request may report that it is done.
    Passed,
    /// A check failed. The text is shown to the model so it can fix the cause.
    Failed { feedback: String },
}

/// Checks the harness runs when the model says the work is done. The model
/// cannot skip them: its answer is not final until they pass.
#[async_trait::async_trait]
pub trait CompletionGate: Send + Sync {
    /// `attempt` starts at 1. An error means the checks could not be run at
    /// all; the request then ends unfinished without another attempt.
    async fn check(&self, attempt: usize) -> anyhow::Result<GateOutcome>;
}

/// Count encoded bytes without allocating a second copy of oversized data.
fn check_encoded_size<T: Serialize + ?Sized>(value: &T, limit: usize) -> anyhow::Result<()> {
    struct Counter { size: usize, limit: usize }
    impl std::io::Write for Counter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if data.len() > self.limit.saturating_sub(self.size) {
                return Err(std::io::Error::other("encoded data exceeds its byte limit"));
            }
            self.size += data.len(); Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    serde_json::to_writer(Counter {size:0,limit}, value)?;
    Ok(())
}

fn append_bounded_message(messages: &mut Vec<Message>, message: Message) -> bool {
    if messages.len() >= 4096 { return false; }
    messages.push(message);
    if check_encoded_size(messages, MAX_CONVERSATION_BYTES).is_err() {
        messages.pop();
        false
    } else { true }
}

// ---------------------------------------------------------------------------
// Loop configuration
// ---------------------------------------------------------------------------

/// Configuration for an agent loop run.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Maximum tool-call rounds before forcing a stop.
    pub max_iterations: usize,
    /// System prompt prepended to every conversation.
    pub system_prompt: String,
    /// Sampling temperature.
    pub temperature: Option<f32>,
    /// Max tokens per completion.
    pub max_tokens: Option<u32>,
    /// Add the project's `AGENTS.md` and `CHIMERA.md` to the system prompt.
    pub project_instructions: bool,
    /// The model's context window in tokens, when the user set one. Otherwise
    /// the model service is asked, and failing that it is learned from the
    /// service's own "too long" error.
    pub context_window: Option<u64>,
    /// How the harness keeps a long conversation within the limit.
    pub compaction: CompactionMode,
    /// End the request at the first failed tool call. When false (the
    /// default) the model is shown the failure and may correct it.
    pub stop_on_tool_failure: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_iterations: 40,
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            temperature: Some(0.0),
            max_tokens: Some(8192),
            project_instructions: true,
            context_window: None,
            compaction: CompactionMode::default(),
            stop_on_tool_failure: false,
        }
    }
}

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are CHIMERA, an autonomous coding agent operating in a real repository. \
You solve objectives by decomposing them, inspecting the codebase with your tools, \
making surgical edits, and verifying your work. \
Always prefer reading before writing. Make the smallest change that satisfies the objective. \
When you have completed the objective, respond with a concise final summary and no tool calls.";

// ---------------------------------------------------------------------------
// Loop step log
// ---------------------------------------------------------------------------

/// A recorded step in the agent loop.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentStep {
    /// The model produced a text response (possibly with tool calls).
    Model {
        content: Option<String>,
        tool_calls: Vec<RecordedToolCall>,
        finish_reason: Option<String>,
    },
    /// A tool was executed.
    Tool {
        call: RecordedToolCall,
        ok: bool,
        output: serde_json::Value,
    },
    /// The loop terminated.
    Done {
        reason: DoneReason,
        iterations: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoneReason {
    /// Model produced a final answer with no tool calls.
    FinalAnswer,
    /// Hit the iteration cap.
    MaxIterations,
    /// Encountered an unrecoverable error.
    Error,
    /// The model said it was done, but the project's completion checks did
    /// not pass. The work is saved and unfinished.
    GateFailed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

impl RecordedToolCall {
    fn from_llm(tc: &ToolCall) -> Self {
        let args = if tc.function.arguments.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_str(&tc.function.arguments).unwrap_or(serde_json::Value::Null)
        };
        Self {
            id: tc.id.clone(),
            name: tc.function.name.clone(),
            arguments: args,
        }
    }
}

// ---------------------------------------------------------------------------
// Loop result
// ---------------------------------------------------------------------------

/// The result of running the agent loop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunResult {
    /// Final assistant text (the last non-tool message), if any.
    pub final_answer: Option<String>,
    /// Full step log.
    pub steps: Vec<AgentStep>,
    /// Why the loop stopped.
    pub done_reason: DoneReason,
    /// Number of model rounds executed.
    pub iterations: usize,
    /// Token usage accumulated across all rounds.
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
    /// True only when every attempted request reported token counts.
    #[serde(default)]
    pub usage_available: bool,
    /// Conversation including the new user input once, suitable for persistence and follow-ups.
    #[serde(default)]
    pub messages: Vec<Message>,
    /// A concrete failure or incomplete reason; absent only on a completed answer.
    #[serde(default)]
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

/// Run the agent loop.
///
/// - `provider`: the LLM backend.
/// - `tools`: the tool router for executing tool calls.
/// - `objective`: the user's goal.
/// - `creature_id`: which creature is running (for tool-call attribution).
/// - `config`: loop tuning.
/// - `stream_callback`: optional closure invoked for each streaming delta
///   (e.g. to print tokens to the terminal). Pass `&mut |_, _| {}` to ignore.
///
/// The loop builds a conversation: [system, user(objective), ...]. Each round
/// it calls the provider. If the model emits tool calls, it executes them via
/// the router and appends tool-result messages. If the model emits only text,
/// the loop ends with [`DoneReason::FinalAnswer`].
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_loop<F>(
    provider: &dyn LlmProvider,
    tools: &dyn ToolRouter,
    model: &str,
    objective: &str,
    creature_id: CreatureId,
    config: &AgentConfig,
    available_tools: &[ToolDefinition],
    stream_callback: &mut F,
) -> anyhow::Result<AgentRunResult>
where
    F: FnMut(String, serde_json::Value) + Send,
{
    run_agent_loop_with_history(provider, tools, model, objective, AgentLoopContext { creature_id, config, available_tools, gate: None }, &[], stream_callback).await
}

/// Per-run identity, limits, and available tool definitions.
pub struct AgentLoopContext<'a> {
    pub creature_id: CreatureId,
    pub config: &'a AgentConfig,
    pub available_tools: &'a [ToolDefinition],
    /// The project's completion checks, when it has any.
    pub gate: Option<&'a dyn CompletionGate>,
}

/// Resume a conversation and append `objective` exactly once. The current system
/// prompt replaces prior system prompts. Dropping the future cancels current work.
/// The `messages` callback provides complete snapshots after input/model/tool events.
pub async fn run_agent_loop_with_history<F>(
    provider: &dyn LlmProvider,
    tools: &dyn ToolRouter,
    model: &str,
    objective: &str,
    context: AgentLoopContext<'_>,
    prior_messages: &[Message],
    stream_callback: &mut F,
) -> anyhow::Result<AgentRunResult>
where
    F: FnMut(String, serde_json::Value) + Send,
{
    let AgentLoopContext { creature_id, config, available_tools, gate } = context;
    anyhow::ensure!(!objective.trim().is_empty(), "objective must not be empty");
    anyhow::ensure!(config.max_iterations <= 1000, "max_iterations must be at most 1000");
    anyhow::ensure!(config.max_tokens != Some(0), "max_tokens must be positive when specified");
    anyhow::ensure!(config.temperature.is_none_or(|t| t.is_finite() && (0.0..=2.0).contains(&t)), "temperature must be finite and between 0 and 2");
    anyhow::ensure!(available_tools.len() <= 128, "tool catalog exceeds the 128-tool limit");
    check_encoded_size(available_tools, 256 * 1024).map_err(|_| anyhow::anyhow!("tool definitions exceed the 256 KiB limit"))?;
    anyhow::ensure!(prior_messages.len() <= 4096, "conversation exceeds the 4096-message limit");
    check_encoded_size(prior_messages, MAX_CONVERSATION_BYTES)?;
    anyhow::ensure!(objective.len().saturating_add(config.system_prompt.len()) <= MAX_CONVERSATION_BYTES, "new input and system context exceed the 4 MiB conversation limit");
    let mut messages = vec![Message::system(&config.system_prompt)];
    messages.extend(prior_messages.iter().filter(|m| m.role != chimera_llm::Role::System).cloned());
    messages.push(Message::user(objective));
    anyhow::ensure!(messages.len() <= 4096, "conversation exceeds the 4096-message limit");
    check_encoded_size(&messages, MAX_CONVERSATION_BYTES).map_err(|_| anyhow::anyhow!("conversation exceeds the 4 MiB limit"))?;
    stream_callback("messages".into(), serde_json::to_value(&messages)?);
    // The limit comes from the model in use: the user's setting first, then
    // what the model service reports. It is never guessed from a model name.
    anyhow::ensure!(config.context_window != Some(0), "context_window must be positive when specified");
    let mut limits = compaction::Limits {
        mode: config.compaction, window_tokens: config.context_window,
        window_source: if config.context_window.is_some() { "setting" } else { "unknown" },
        max_reply_tokens: config.max_tokens, bytes_per_token: compaction::DEFAULT_BYTES_PER_TOKEN,
        overhead_bytes: serde_json::to_vec(available_tools).map(|bytes| bytes.len()).unwrap_or(0), cap_bytes: None,
    };
    if limits.window_tokens.is_none() && limits.mode != CompactionMode::Off {
        if let Some(reported) = provider.context_window(model).await {
            limits.window_tokens = Some(reported);
            limits.window_source = "service";
        }
    }
    stream_callback("context".into(), limits.describe());
    let mut overflow_retried = false;
    let mut consecutive_failures = 0usize;
    let mut gate_attempts = 0usize;
    let mut steps = Vec::new();
    let mut spent = Spent { prompt: 0, completion: 0, available: true };
    let mut final_answer = None;
    let mut error = None;
    let mut iteration = 0usize;

    let done_reason = 'run: loop {
        if iteration >= config.max_iterations {
            error = Some(format!("iteration limit reached after {iteration} model requests"));
            break DoneReason::MaxIterations;
        }
        // Keep the conversation inside the model's limit. Every step is reported;
        // nothing is discarded silently.
        if limits.mode != CompactionMode::Off && compaction::over(&messages, &limits.budget(), 0) {
            if let Err(problem) = compact_now(provider, model, &mut messages, &limits, "the conversation was near the context limit", stream_callback, &mut spent).await {
                error = Some(format!("{problem:#}; nothing was summarized"));
                break DoneReason::Error;
            }
        }
        if messages.len() > 4096 || check_encoded_size(&messages, MAX_CONVERSATION_BYTES).is_err() {
            error = Some("conversation exceeds the 4096-message or 4 MiB limit; start a new session or shorten the retained history".into());
            break DoneReason::Error;
        }
        iteration += 1;
        stream_callback("iteration".into(), serde_json::json!({"n": iteration}));
        let req = CompletionRequest {
            model: model.to_string(), messages: messages.clone(), tools: available_tools.to_vec(),
            tool_choice: None, temperature: config.temperature, max_tokens: config.max_tokens,
            top_p: None, stop: vec![], extra: Default::default(),
        };
        let request_bytes = compaction::encoded_bytes(&req.messages).saturating_add(limits.overhead_bytes);
        let mut round_prompt_tokens = None;
        debug!(iteration, model, "requesting completion");
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let mut finish_reason = None;
        let mut stream_error = None;
        let mut saw_done = false;
        let mut round_usage_available = false;
        let mut model_bytes = 0usize;
        let stop_stream = tokio::sync::Notify::new();
        let mut on_delta = |delta| {
            if stream_error.is_some() { return; }
            if saw_done {
                stream_error = Some("provider emitted data after completion".to_string());
                stop_stream.notify_one();
                return;
            }
            match delta {
                StreamDelta::Text(text) => {
                    if text.len() > MAX_MODEL_BYTES.saturating_sub(model_bytes) {
                        stream_error = Some("model output exceeds the 1 MiB limit; partial text was retained and no tool from this response was run".into());
                        stop_stream.notify_one(); return;
                    }
                    model_bytes += text.len();
                    content.push_str(&text);
                    stream_callback("text".into(), serde_json::Value::String(text));
                }
                StreamDelta::ToolCall(call) => {
                    let bytes = call.id.len().saturating_add(call.kind.len()).saturating_add(call.function.name.len()).saturating_add(call.function.arguments.len());
                    if tool_calls.len() >= MAX_MODEL_TOOL_CALLS || bytes > MAX_MODEL_BYTES.saturating_sub(model_bytes) {
                        stream_error = Some("model tool calls exceed the 128-call or 1 MiB limit; no tool from this response was run".into());
                        stop_stream.notify_one(); return;
                    }
                    model_bytes += bytes;
                    tool_calls.push(call);
                }
                StreamDelta::Done { finish_reason: reason, usage } => {
                    saw_done = true;
                    finish_reason = reason;
                    if let Some(usage) = usage {
                        if config.max_tokens.is_some_and(|limit| usage.completion_tokens > u64::from(limit)) {
                            stream_error = Some("provider exceeded the requested completion token limit; no tool from this response was run".into());
                            stop_stream.notify_one();
                        }
                        round_usage_available = true;
                        round_prompt_tokens = Some(usage.prompt_tokens);
                        match (spent.prompt.checked_add(usage.prompt_tokens), spent.completion.checked_add(usage.completion_tokens)) {
                            (Some(prompt), Some(completion)) => { spent.prompt = prompt; spent.completion = completion; }
                            _ => { stream_error = Some("provider token counts overflowed".into()); round_usage_available = false; }
                        }
                    }
                }
                StreamDelta::Error(problem) => { stream_error = Some(problem.to_string()); stop_stream.notify_one(); },
            }
        };
        let streamed = {
            let stream = provider.stream_live(&req, &mut on_delta);
            tokio::pin!(stream);
            tokio::select! {
                biased;
                _ = stop_stream.notified() => Ok(()),
                result = &mut stream => result,
            }
        };
        spent.available &= round_usage_available;
        stream_callback("tokens".into(), serde_json::json!({"prompt": spent.prompt, "completion": spent.completion, "available": spent.available}));
        if let Err(problem) = streamed { stream_error = Some(problem.to_string()); }
        if !saw_done && stream_error.is_none() { stream_error = Some("provider stream ended without completion".into()); }
        let response = CompletionResponse {
            content: if content.is_empty() { None } else { Some(content) },
            tool_calls, finish_reason, usage: None,
        };
        if stream_error.is_none() {
            if let Err(problem) = chimera_llm::validate_response(&response) {
                stream_error = Some(problem.to_string());
            }
        }
        if stream_error.is_none() {
            overflow_retried = false;
            // Learn this model's real bytes-per-token from what the service counted.
            if let Some(measured) = round_prompt_tokens.and_then(|tokens| compaction::measured_bytes_per_token(request_bytes, tokens)) {
                limits.bytes_per_token = measured;
            }
        }
        // The service refused the request as too long: learn its limit, compact, and ask once more.
        if let (Some(problem), true, false) = (&stream_error, response.content.is_none() && limits.mode != CompactionMode::Off, overflow_retried) {
            if let Some(stated) = compaction::context_overflow(problem) {
                overflow_retried = true;
                if let Some(tokens) = stated.filter(|tokens| limits.window_tokens.is_none_or(|known| *tokens < known) && limits.window_source != "setting") {
                    limits.window_tokens = Some(tokens);
                    limits.window_source = "error";
                }
                // Whatever the estimate said, this many bytes did not fit.
                limits.cap_bytes = Some(request_bytes.saturating_sub(limits.overhead_bytes) / 10 * 7);
                stream_callback("context".into(), limits.describe());
                match compact_now(provider, model, &mut messages, &limits, "the model service refused the request as too long", stream_callback, &mut spent).await {
                    Ok(true) => continue 'run,
                    Ok(false) => {}
                    Err(failed) => {
                        error = Some(format!("{problem}; {failed:#}"));
                        break DoneReason::Error;
                    }
                }
            }
        }
        if let Some(problem) = stream_error {
            // Preserve text already displayed, but never run partial or invalid tool calls.
            if let Some(text) = response.content {
                append_bounded_message(&mut messages, Message::assistant(&text));
                steps.push(AgentStep::Model { content: Some(text), tool_calls: vec![], finish_reason: response.finish_reason });
                stream_callback("messages".into(), serde_json::to_value(&messages)?);
            }
            warn!(error = %problem, "provider request failed");
            error = Some(problem);
            break DoneReason::Error;
        }
        let recorded: Vec<RecordedToolCall> = response.tool_calls.iter().map(RecordedToolCall::from_llm).collect();
        steps.push(AgentStep::Model { content: response.content.clone(), tool_calls: recorded.clone(), finish_reason: response.finish_reason.clone() });
        let reply = Message::assistant_with_tools(response.content.clone(), response.tool_calls.clone());
        let mut appended = append_bounded_message(&mut messages, reply.clone());
        if !appended && matches!(compact_now(provider, model, &mut messages, &limits, "the model's reply did not fit", stream_callback, &mut spent).await, Ok(true)) {
            appended = append_bounded_message(&mut messages, reply);
        }
        if !appended {
            error = Some("model response exceeds the remaining 4096-message or 4 MiB conversation limit; response remains in the run steps and no tool from it was executed".into());
            break DoneReason::Error;
        }
        stream_callback("messages".into(), serde_json::to_value(&messages)?);
        stream_callback("text_done".into(), serde_json::Value::Null);
        if response.tool_calls.is_empty() {
            // The model says it is done. That is not final until the project's checks pass.
            if let Some(gate) = gate {
                gate_attempts += 1;
                match gate.check(gate_attempts).await {
                    Ok(GateOutcome::Passed) => {}
                    Ok(GateOutcome::Failed { feedback }) => {
                        if gate_attempts >= MAX_GATE_ATTEMPTS {
                            final_answer = response.content;
                            error = Some(format!("the completion checks still fail after {gate_attempts} attempts, so this request is unfinished.\n{feedback}"));
                            break DoneReason::GateFailed;
                        }
                        let note = format!("[CHIMERA completion check] The work is not finished: a required check failed.\n{feedback}\nFix the cause, then finish again. Do not weaken, skip or delete the check.");
                        if !append_bounded_message(&mut messages, Message::user(note)) {
                            final_answer = response.content;
                            error = Some(format!("a completion check failed and its output did not fit in the conversation, so this request is unfinished.\n{feedback}"));
                            break DoneReason::GateFailed;
                        }
                        stream_callback("messages".into(), serde_json::to_value(&messages)?);
                        continue 'run;
                    }
                    Err(problem) => {
                        final_answer = response.content;
                        error = Some(format!("the completion checks could not be run, so this request is unfinished: {problem:#}"));
                        break DoneReason::GateFailed;
                    }
                }
            }
            final_answer = response.content;
            break DoneReason::FinalAnswer;
        }
        let mut failed_in_batch: Option<String> = None;
        for (call, recorded_call) in response.tool_calls.iter().zip(recorded.iter()) {
            if messages.len() >= 4096 {
                error = Some("conversation reached its 4096-message limit; remaining tool calls were not executed".into());
                break 'run DoneReason::Error;
            }
            // validate_response has already checked every call before any side effects.
            let args: serde_json::Value = serde_json::from_str(&call.function.arguments)?;
            stream_callback("tool_call".into(), serde_json::json!({"id": call.id, "name": call.function.name, "arguments": args}));
            let started = std::time::Instant::now();
            let mut stop_request = false;
            let mut result = if let Some(earlier) = &failed_in_batch {
                // The model planned this call expecting the earlier one to work. Every
                // call still gets an answer, but nothing more runs until the model has seen the failure.
                chimera_tools::ToolResult { ok: false, evidence: vec![],
                    output: serde_json::json!({"error": format!("not run: the earlier {earlier} call in the same response failed. Look at that result first, then ask again if this is still needed.")}) }
            } else {
                info!(tool = %call.function.name, "executing tool");
                let request = RouterToolCall { tool: call.function.name.clone(), args, world: None, requested_by: creature_id };
                match tools.call(request).await {
                    Ok(result) => result,
                    Err(problem) => {
                        stop_request = problem.downcast_ref::<StopRequest>().is_some();
                        chimera_tools::ToolResult { ok: false,
                            output: serde_json::json!({"error": problem.to_string()}), evidence: vec![] }
                    }
                }
            };
            if check_encoded_size(&result.output, MAX_TOOL_RESULT_BYTES).is_err() {
                // The harness could not keep what the tool returned, so nothing after it can be trusted to build on it.
                stop_request = true;
                result = chimera_tools::ToolResult { ok:false, output:serde_json::json!({"error":"tool output exceeds the 1 MiB result limit; its action may have occurred; inspect saved state before any retry"}), evidence:vec![] };
            }
            let mut text = serde_json::to_string(&result.output)?;
            // One result may take at most two fifths of the context; the run record keeps all of it.
            if limits.mode != CompactionMode::Off {
                if let Some(shorter) = compaction::shorten_result(&text, limits.budget().limit_bytes / 5 * 2) {
                    stream_callback("compaction".into(), serde_json::to_value(compaction::shortened_report(text.len(), shorter.len(), &limits))?);
                    text = shorter;
                }
            }
            let mut appended = append_bounded_message(&mut messages, Message::tool_result(&call.id, &text));
            if !appended && matches!(compact_now(provider, model, &mut messages, &limits, "a tool result did not fit", stream_callback, &mut spent).await, Ok(true)) {
                appended = append_bounded_message(&mut messages, Message::tool_result(&call.id, &text));
            }
            if !appended {
                stop_request = true;
                result = chimera_tools::ToolResult { ok:false, output:serde_json::json!({"error":"tool result exceeds the remaining conversation limit; its action may have occurred; inspect current state before any retry"}), evidence:vec![] };
                append_bounded_message(&mut messages, Message::tool_result(&call.id, serde_json::to_string(&result.output)?));
            }
            steps.push(AgentStep::Tool { call: recorded_call.clone(), ok: result.ok, output: result.output.clone() });
            stream_callback("tool_result".into(), serde_json::json!({
                "id": call.id, "name": call.function.name, "output": result.output,
                "ok": result.ok, "duration_ms": started.elapsed().as_millis() as u64,
            }));
            stream_callback("messages".into(), serde_json::to_value(&messages)?);
            if result.ok {
                consecutive_failures = 0;
                continue;
            }
            if failed_in_batch.is_some() {
                continue;
            }
            consecutive_failures += 1;
            if config.stop_on_tool_failure || stop_request {
                error = Some(format!("tool {} failed: {}", call.function.name, result.output));
                break 'run DoneReason::Error;
            }
            if consecutive_failures >= MAX_CONSECUTIVE_TOOL_FAILURES {
                error = Some(format!("{consecutive_failures} tool calls in a row failed, so the request was stopped. The last was {}: {}", call.function.name, result.output));
                break 'run DoneReason::Error;
            }
            // The failure is in the conversation; the model sees it on the next request.
            failed_in_batch = Some(call.function.name.clone());
        }
    };
    steps.push(AgentStep::Done { reason: done_reason.clone(), iterations: iteration });
    if let Some(problem) = &error { stream_callback("error".into(), serde_json::Value::String(problem.clone())); }
    Ok(AgentRunResult { final_answer, steps, done_reason, iterations: iteration,
        total_prompt_tokens: spent.prompt, total_completion_tokens: spent.completion, usage_available: spent.available && iteration > 0, messages, error })
}

/// Tokens used by the run so far, and whether every request reported them.
struct Spent { prompt: u64, completion: u64, available: bool }

/// Compact the conversation and report each step. The reports go out before
/// the new conversation does, so the caller can still save the old one when a
/// step calls for it. Returns whether anything changed.
async fn compact_now<F>(
    provider: &dyn LlmProvider, model: &str, messages: &mut Vec<Message>,
    limits: &compaction::Limits, reason: &str, stream_callback: &mut F, spent: &mut Spent,
) -> anyhow::Result<bool>
where
    F: FnMut(String, serde_json::Value) + Send,
{
    let (reports, failed) = compaction::make_room(provider, model, messages, limits, reason).await;
    // A summary is a model request of its own, so its tokens count toward the run.
    for report in reports.iter().filter(|report| report.stage == "summary") {
        match &report.usage {
            Some(usage) => match (spent.prompt.checked_add(usage.prompt), spent.completion.checked_add(usage.completion)) {
                (Some(prompt), Some(completion)) => { spent.prompt = prompt; spent.completion = completion; }
                _ => spent.available = false,
            },
            None => spent.available = false,
        }
    }
    // Steps taken before a failure changed the conversation, so they are reported too.
    for report in &reports {
        info!(stage = %report.stage, before = report.before_bytes, after = report.after_bytes, "context compacted");
        stream_callback("compaction".into(), serde_json::to_value(report)?);
    }
    if !reports.is_empty() {
        stream_callback("messages".into(), serde_json::to_value(&*messages)?);
    }
    match failed {
        Some(error) => Err(error),
        None => Ok(!reports.is_empty()),
    }
}

// ---------------------------------------------------------------------------
// Helpers: convert ToolRouter descriptors to LLM tool definitions
// ---------------------------------------------------------------------------

/// Fetch the tool router's catalog and convert to LLM tool definitions.
pub async fn build_tool_definitions(
    tools: &dyn ToolRouter,
) -> anyhow::Result<Vec<ToolDefinition>> {
    let descriptors = tools.list().await?;
    anyhow::ensure!(descriptors.len() <= 128, "tool catalog exceeds the 128-tool limit");
    let mut definitions = Vec::with_capacity(descriptors.len());
    for descriptor in descriptors {
        let parameters = tools.input_schema(&descriptor.name).await?
            .unwrap_or_else(|| schema_for_tool(&descriptor.name));
        definitions.push(ToolDefinition {
            kind: "function".into(),
            function: FunctionDefinition {
                name: descriptor.name,
                description: descriptor.description,
                parameters,
            },
        });
    }
    check_encoded_size(&definitions, 256 * 1024).map_err(|_| anyhow::anyhow!("tool definitions exceed the 256 KiB limit"))?;
    Ok(definitions)
}

/// Minimal JSON schemas for built-in tools. Unknown tools get a permissive
/// schema that accepts any object.
fn schema_for_tool(name: &str) -> serde_json::Value {
    match name {
        "read_file" => serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string", "description": "absolute or repo-relative file path"}},
            "required": ["path"]
        }),
        "write_file" => serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string"}
            },
            "required": ["path", "content"]
        }),
        "edit_file" => serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "old_text": {"type": "string"},
                "new_text": {"type": "string"}
            },
            "required": ["path", "old_text", "new_text"]
        }),
        "bash" => serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "shell command to execute"},
                "cwd": {"type": "string"},
                "timeout_secs": {"type": "integer"}
            },
            "required": ["command"]
        }),
        "glob" => serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string"},
                "path": {"type": "string"}
            },
            "required": ["pattern"]
        }),
        "grep" => serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Rust regex"},
                "path": {"type": "string"},
                "max_results": {"type": "integer"}
            },
            "required": ["pattern"]
        }),
        "git_status" => serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string"}}
        }),
        _ => serde_json::json!({"type": "object", "additionalProperties": true}),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;
    use async_trait::async_trait;
    use chimera_llm::{LlmError, Usage};
    use chimera_tools::{ToolCategory, ToolDescriptor, ToolEvidence, ToolResult};

    /// A fake provider that emits a scripted sequence of responses.
    struct ScriptedProvider {
        responses: tokio::sync::Mutex<Vec<CompletionResponse>>,
    }

    impl ScriptedProvider {
        fn new(responses: Vec<CompletionResponse>) -> Self {
            Self {
                responses: tokio::sync::Mutex::new(responses),
            }
        }
    }

    #[async_trait]
    impl LlmProvider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }
        async fn complete(
            &self,
            _req: &CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            let mut guard = self.responses.lock().await;
            guard.pop().ok_or(LlmError::StreamEnd)
        }
        async fn stream(
            &self,
            _req: &CompletionRequest,
        ) -> Result<Vec<StreamDelta>, LlmError> {
            let mut guard = self.responses.lock().await;
            let resp = guard.pop().ok_or(LlmError::StreamEnd)?;
            let mut deltas = Vec::new();
            if let Some(t) = resp.content {
                deltas.push(StreamDelta::Text(t));
            }
            for tc in resp.tool_calls.clone() {
                deltas.push(StreamDelta::ToolCall(tc));
            }
            deltas.push(StreamDelta::Done {
                finish_reason: resp.finish_reason.clone(),
                usage: resp.usage.clone(),
            });
            Ok(deltas)
        }
    }

    /// A fake tool router that records calls and returns canned results.
    struct FakeRouter {
        calls: tokio::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ToolRouter for FakeRouter {
        async fn call(&self, req: RouterToolCall) -> anyhow::Result<ToolResult> {
            self.calls.lock().await.push(req.tool.clone());
            Ok(ToolResult {
                ok: true,
                output: serde_json::json!({"echo": req.args}),
                evidence: vec![ToolEvidence {
                    kind: "transcript".to_string(),
                    uri: "mem://test".to_string(),
                }],
            })
        }
        async fn list(&self) -> anyhow::Result<Vec<ToolDescriptor>> {
            Ok(vec![ToolDescriptor {
                name: "bash".to_string(),
                description: "run a command".to_string(),
                read_only: false,
                category: ToolCategory::LocalExecution,
            }])
        }
        async fn healthcheck(&self, _tool: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn loop_terminates_on_final_answer() {
        let provider = ScriptedProvider::new(vec![CompletionResponse {
            content: Some("done".to_string()),
            tool_calls: vec![],
            finish_reason: Some("stop".to_string()),
            usage: Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
            }),
        }]);
        let router = FakeRouter {
            calls: tokio::sync::Mutex::new(vec![]),
        };
        let mut cb = |_, _| {};
        let cfg = AgentConfig::default();
        let result = run_agent_loop(
            &provider,
            &router,
            "test-model",
            "do nothing",
            Uuid::new_v4(),
            &cfg,
            &[],
            &mut cb,
        )
        .await
        .unwrap();

        assert!(matches!(result.done_reason, DoneReason::FinalAnswer));
        assert_eq!(result.final_answer.as_deref(), Some("done"));
        assert_eq!(result.total_prompt_tokens, 10);
        assert_eq!(result.total_completion_tokens, 5);
        assert!(result.usage_available);
    }

    #[tokio::test]
    async fn loop_executes_tool_calls_then_finishes() {
        // Scripted responses are popped in reverse, so push in reverse order:
        // first the tool-call round, then the final answer.
        let tool_call = ToolCall {
            id: "call_1".to_string(),
            kind: "function".to_string(),
            function: chimera_llm::FunctionCall {
                name: "bash".to_string(),
                arguments: r#"{"command":"echo hi"}"#.to_string(),
            },
        };
        let provider = ScriptedProvider::new(vec![
            CompletionResponse {
                content: Some("finished".to_string()),
                tool_calls: vec![],
                finish_reason: Some("stop".to_string()),
                usage: None,
            },
            CompletionResponse {
                content: None,
                tool_calls: vec![tool_call],
                finish_reason: Some("tool_calls".to_string()),
                usage: None,
            },
        ]);
        let router = FakeRouter {
            calls: tokio::sync::Mutex::new(vec![]),
        };
        let mut cb = |_, _| {};
        let cfg = AgentConfig::default();
        let result = run_agent_loop(
            &provider,
            &router,
            "test-model",
            "run echo",
            Uuid::new_v4(),
            &cfg,
            &[],
            &mut cb,
        )
        .await
        .unwrap();

        assert!(matches!(result.done_reason, DoneReason::FinalAnswer));
        assert_eq!(result.iterations, 2);
        assert!(!result.usage_available);
        // Should have: Model(tool), Tool, Model(final), Done
        assert!(result.steps.iter().any(|s| matches!(s, AgentStep::Tool { .. })));
    }

    #[tokio::test]
    async fn loop_stops_on_max_iterations() {
        // Provider always returns a tool call -> never terminates naturally.
        let _tool_call = ToolCall {
            id: "call_1".to_string(),
            kind: "function".to_string(),
            function: chimera_llm::FunctionCall {
                name: "bash".to_string(),
                arguments: r#"{"command":"loop"}"#.to_string(),
            },
        };
        let provider = ScriptedProvider::new(vec![]); // stream returns StreamEnd -> Error
        let router = FakeRouter {
            calls: tokio::sync::Mutex::new(vec![]),
        };
        let mut cb = |_, _| {};
        let cfg = AgentConfig {
            max_iterations: 2,
            ..Default::default()
        };
        let result = run_agent_loop(
            &provider,
            &router,
            "test-model",
            "loop",
            Uuid::new_v4(),
            &cfg,
            &[],
            &mut cb,
        )
        .await
        .unwrap();

        // Provider has no responses -> first round errors out -> DoneReason::Error
        assert!(matches!(
            result.done_reason,
            DoneReason::Error | DoneReason::MaxIterations
        ));
    }

    #[test]
    fn schema_for_known_tools_has_required_fields() {
        let s = schema_for_tool("bash");
        assert!(s.get("properties").is_some());
        let reqs = s.get("required").unwrap().as_array().unwrap();
        assert!(reqs.iter().any(|r| r.as_str() == Some("command")));
    }

    #[test]
    fn schema_for_unknown_tool_is_permissive() {
        let s = schema_for_tool("custom_tool");
        assert_eq!(
            s.get("additionalProperties").and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[tokio::test]
    async fn build_tool_definitions_converts_descriptors() {
        let router = FakeRouter {
            calls: tokio::sync::Mutex::new(vec![]),
        };
        let defs = build_tool_definitions(&router).await.unwrap();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].function.name, "bash");
    }

    // Silence unused warnings for the scripted tool_call in the max_iters test.
    #[allow(dead_code)]
    fn _suppress() {
        let _ = ToolCall {
            id: String::new(),
            kind: String::new(),
            function: chimera_llm::FunctionCall {
                name: String::new(),
                arguments: String::new(),
            },
        };
    }

    #[tokio::test]
    async fn zero_and_one_iteration_limits_count_actual_requests() {
        let call = ToolCall { id: "one".into(), kind: "function".into(), function: chimera_llm::FunctionCall {
            name: "bash".into(), arguments: "{\"command\":\"echo ok\"}".into(),
        }};
        for max_iterations in [0, 1] {
            let provider = ScriptedProvider::new(vec![CompletionResponse { content: None, tool_calls: vec![call.clone()],
                finish_reason: Some("tool_calls".into()), usage: None }]);
            let router = FakeRouter { calls: tokio::sync::Mutex::new(vec![]) };
            let cfg = AgentConfig { max_iterations, ..Default::default() };
            let result = run_agent_loop(&provider, &router, "test", "run", Uuid::new_v4(), &cfg, &[], &mut |_, _| {}).await.unwrap();
            assert!(matches!(result.done_reason, DoneReason::MaxIterations));
            assert_eq!(result.iterations, max_iterations);
            assert_eq!(provider.responses.lock().await.len(), 1 - max_iterations);
            assert_eq!(router.calls.lock().await.len(), max_iterations);
            assert!(result.error.is_some());
        }
    }

    #[tokio::test]
    async fn empty_truncated_and_malformed_tools_are_errors_without_side_effects() {
        let invalid_call = ToolCall { id: "one".into(), kind: "function".into(), function: chimera_llm::FunctionCall {
            name: "bash".into(), arguments: "{\"command\":".into(),
        }};
        for response in [
            CompletionResponse { content: None, tool_calls: vec![], finish_reason: Some("stop".into()), usage: None },
            CompletionResponse { content: Some("partial".into()), tool_calls: vec![], finish_reason: Some("length".into()), usage: None },
            CompletionResponse { content: None, tool_calls: vec![invalid_call], finish_reason: Some("tool_calls".into()), usage: None },
        ] {
            let provider = ScriptedProvider::new(vec![response]);
            let router = FakeRouter { calls: tokio::sync::Mutex::new(vec![]) };
            let result = run_agent_loop(&provider, &router, "test", "run", Uuid::new_v4(), &AgentConfig::default(), &[], &mut |_, _| {}).await.unwrap();
            assert!(matches!(result.done_reason, DoneReason::Error));
            assert!(result.error.as_deref().is_some_and(|error| !error.is_empty()));
            assert!(result.final_answer.is_none());
            assert!(router.calls.lock().await.is_empty());
        }
    }

    #[tokio::test]
    async fn history_is_preserved_and_messages_callback_tracks_new_input_once() {
        let provider = ScriptedProvider::new(vec![CompletionResponse { content: Some("new answer".into()), tool_calls: vec![],
            finish_reason: Some("stop".into()), usage: None }]);
        let router = FakeRouter { calls: tokio::sync::Mutex::new(vec![]) };
        let history = vec![Message::system("old system"), Message::user("old question"), Message::assistant("old answer")];
        let mut snapshots = Vec::new();
        let result = run_agent_loop_with_history(&provider, &router, "test", "new question", AgentLoopContext { creature_id: Uuid::new_v4(), config: &AgentConfig::default(), available_tools: &[], gate: None }, &history, &mut |kind, value| {
                if kind == "messages" { snapshots.push(value); }
            }).await.unwrap();
        assert_eq!(result.messages.len(), 5);
        assert_eq!(result.messages.iter().filter(|m| m.content.as_deref() == Some("new question")).count(), 1);
        assert_eq!(result.messages[1].content.as_deref(), Some("old question"));
        assert_eq!(result.messages[0].content.as_deref(), Some(DEFAULT_SYSTEM_PROMPT));
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots.last().unwrap(), &serde_json::to_value(&result.messages).unwrap());
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn dropping_agent_future_cancels_provider_work() {
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        struct PendingProvider { entered: tokio::sync::Notify, dropped: Arc<AtomicBool> }
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard { fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); } }
        #[async_trait]
        impl LlmProvider for PendingProvider {
            fn name(&self) -> &str { "pending" }
            async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, LlmError> { unreachable!() }
            async fn stream_live(&self, _: &CompletionRequest, _: &mut (dyn FnMut(StreamDelta) + Send)) -> Result<(), LlmError> {
                let _guard = Guard(self.dropped.clone());
                self.entered.notify_one();
                std::future::pending().await
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let provider = PendingProvider { entered: tokio::sync::Notify::new(), dropped: dropped.clone() };
        let router = FakeRouter { calls: tokio::sync::Mutex::new(vec![]) };
        let cfg = AgentConfig::default();
        let mut cb = |_, _| {};
        let mut future = Box::pin(run_agent_loop(&provider, &router, "test", "run", Uuid::new_v4(), &cfg, &[], &mut cb));
        tokio::select! { _ = &mut future => panic!("request unexpectedly finished"), _ = provider.entered.notified() => {} }
        drop(future);
        assert!(dropped.load(Ordering::SeqCst));
        assert!(router.calls.lock().await.is_empty());
    }


    /// Fails the first `failures` calls the way a refused write does, then succeeds.
    struct FailsFirst { failures: usize, calls: tokio::sync::Mutex<usize> }
    #[async_trait]
    impl ToolRouter for FailsFirst {
        async fn call(&self, _: RouterToolCall) -> anyhow::Result<ToolResult> {
            let mut calls = self.calls.lock().await;
            *calls += 1;
            Ok(if *calls <= self.failures {
                ToolResult { ok: false, output: serde_json::json!({"error":"permission denied"}), evidence: vec![] }
            } else {
                ToolResult { ok: true, output: serde_json::json!({"written": true}), evidence: vec![] }
            })
        }
        async fn list(&self) -> anyhow::Result<Vec<ToolDescriptor>> { Ok(vec![]) }
        async fn healthcheck(&self, _: &str) -> anyhow::Result<bool> { Ok(true) }
    }

    fn tool_call(id: &str) -> ToolCall {
        ToolCall { id: id.into(), kind: "function".into(), function: chimera_llm::FunctionCall { name: "write_file".into(), arguments: "{}".into() } }
    }

    #[tokio::test]
    async fn a_failed_tool_is_shown_to_the_model_which_may_correct_it() {
        // The first write fails; the model sees why, writes again, then answers.
        let router = FailsFirst { failures: 1, calls: tokio::sync::Mutex::new(0) };
        let provider = ScriptedProvider::new(vec![
            CompletionResponse { content: Some("done".into()), tool_calls: vec![], finish_reason: Some("stop".into()), usage: None },
            CompletionResponse { content: None, tool_calls: vec![tool_call("two")], finish_reason: Some("tool_calls".into()), usage: None },
            CompletionResponse { content: None, tool_calls: vec![tool_call("one"), tool_call("same-batch")], finish_reason: Some("tool_calls".into()), usage: None },
        ]);
        let result = run_agent_loop(&provider, &router, "test", "run", Uuid::new_v4(), &AgentConfig::default(), &[], &mut |_, _| {}).await.unwrap();
        assert!(matches!(result.done_reason, DoneReason::FinalAnswer));
        assert_eq!(result.final_answer.as_deref(), Some("done"));
        assert!(result.error.is_none());
        // The call planned alongside the failed one was answered but not run.
        assert_eq!(*router.calls.lock().await, 2);
        let results: Vec<_> = result.messages.iter().filter(|message| message.role == chimera_llm::Role::Tool).map(|message| message.content.clone().unwrap_or_default()).collect();
        assert_eq!(results.len(), 3);
        assert!(results[0].contains("permission denied"));
        assert!(results[1].contains("not run: the earlier write_file call"));
        assert!(results[2].contains("written"));
    }

    #[tokio::test]
    async fn repeated_tool_failures_and_the_strict_setting_still_end_the_request() {
        // Five failures in a row end the request rather than looping until the work limit.
        let router = FailsFirst { failures: usize::MAX, calls: tokio::sync::Mutex::new(0) };
        let provider = ScriptedProvider::new((0..8).map(|n| CompletionResponse { content: None, tool_calls: vec![tool_call(&n.to_string())], finish_reason: Some("tool_calls".into()), usage: None }).collect());
        let result = run_agent_loop(&provider, &router, "test", "run", Uuid::new_v4(), &AgentConfig::default(), &[], &mut |_, _| {}).await.unwrap();
        assert!(matches!(result.done_reason, DoneReason::Error));
        assert!(result.error.as_deref().unwrap().contains("5 tool calls in a row failed"));
        assert_eq!(*router.calls.lock().await, MAX_CONSECUTIVE_TOOL_FAILURES);

        // With stop_on_tool_failure the first failure ends it, before another model request.
        let router = FailsFirst { failures: 1, calls: tokio::sync::Mutex::new(0) };
        let provider = ScriptedProvider::new(vec![
            CompletionResponse { content: Some("done".into()), tool_calls: vec![], finish_reason: Some("stop".into()), usage: None },
            CompletionResponse { content: None, tool_calls: vec![tool_call("one")], finish_reason: Some("tool_calls".into()), usage: None },
        ]);
        let strict = AgentConfig { stop_on_tool_failure: true, ..Default::default() };
        let result = run_agent_loop(&provider, &router, "test", "run", Uuid::new_v4(), &strict, &[], &mut |_, _| {}).await.unwrap();
        assert!(matches!(result.done_reason, DoneReason::Error));
        assert!(result.error.as_deref().unwrap().contains("permission denied"));
        assert_eq!(result.messages.last().unwrap().role, chimera_llm::Role::Tool);
        assert_eq!(provider.responses.lock().await.len(), 1);
        assert_eq!(result.iterations, 1);
    }

    #[tokio::test]
    async fn a_refusal_by_the_person_ends_the_request_without_asking_the_model_again() {
        struct Refused;
        #[async_trait]
        impl ToolRouter for Refused {
            async fn call(&self, _: RouterToolCall) -> anyhow::Result<ToolResult> { Err(StopRequest("action denied or approval expired: write_file".into()).into()) }
            async fn list(&self) -> anyhow::Result<Vec<ToolDescriptor>> { Ok(vec![]) }
            async fn healthcheck(&self, _: &str) -> anyhow::Result<bool> { Ok(true) }
        }
        let provider = ScriptedProvider::new(vec![
            CompletionResponse { content: Some("done".into()), tool_calls: vec![], finish_reason: Some("stop".into()), usage: None },
            CompletionResponse { content: None, tool_calls: vec![tool_call("one")], finish_reason: Some("tool_calls".into()), usage: None },
        ]);
        let result = run_agent_loop(&provider, &Refused, "test", "run", Uuid::new_v4(), &AgentConfig::default(), &[], &mut |_, _| {}).await.unwrap();
        assert!(matches!(result.done_reason, DoneReason::Error));
        assert!(result.error.as_deref().unwrap().contains("action denied"));
        assert_eq!(provider.responses.lock().await.len(), 1);
    }

    /// A check that fails a set number of times, then passes.
    struct ScriptedGate { failures: usize, asked: tokio::sync::Mutex<usize>, broken: bool }
    #[async_trait]
    impl CompletionGate for ScriptedGate {
        async fn check(&self, attempt: usize) -> anyhow::Result<GateOutcome> {
            let mut asked = self.asked.lock().await;
            *asked += 1;
            assert_eq!(attempt, *asked);
            anyhow::ensure!(!self.broken, "the check command is missing");
            Ok(if *asked <= self.failures { GateOutcome::Failed { feedback: format!("test_adds failed on attempt {attempt}") } } else { GateOutcome::Passed })
        }
    }

    async fn run_gated(gate: &ScriptedGate, answers: usize) -> (AgentRunResult, usize) {
        let provider = ScriptedProvider::new((0..answers).map(|n| CompletionResponse { content: Some(format!("done {}", answers - n)), tool_calls: vec![], finish_reason: Some("stop".into()), usage: None }).collect());
        let router = FakeRouter { calls: tokio::sync::Mutex::new(vec![]) };
        let result = run_agent_loop_with_history(&provider, &router, "test", "fix it", AgentLoopContext { creature_id: Uuid::new_v4(), config: &AgentConfig::default(), available_tools: &[], gate: Some(gate) }, &[], &mut |_, _| {}).await.unwrap();
        let left = provider.responses.lock().await.len();
        (result, answers - left)
    }

    #[tokio::test]
    async fn an_answer_is_not_final_until_the_completion_checks_pass() {
        // The first "done" is refused with the check's output; the second is accepted.
        let gate = ScriptedGate { failures: 1, asked: tokio::sync::Mutex::new(0), broken: false };
        let (result, requests) = run_gated(&gate, 4).await;
        assert!(matches!(result.done_reason, DoneReason::FinalAnswer));
        assert_eq!(requests, 2);
        assert_eq!(result.final_answer.as_deref(), Some("done 2"));
        let note = result.messages.iter().find(|message| message.content.as_deref().is_some_and(|text| text.contains("[CHIMERA completion check]"))).unwrap();
        let text = note.content.as_deref().unwrap();
        assert_eq!(note.role, chimera_llm::Role::User);
        assert!(text.contains("test_adds failed on attempt 1"));
        assert!(text.contains("Do not weaken, skip or delete the check"));
    }

    #[tokio::test]
    async fn checks_that_keep_failing_or_cannot_run_leave_the_request_unfinished() {
        let gate = ScriptedGate { failures: usize::MAX, asked: tokio::sync::Mutex::new(0), broken: false };
        let (result, requests) = run_gated(&gate, 6).await;
        assert!(matches!(result.done_reason, DoneReason::GateFailed));
        assert_eq!(requests, MAX_GATE_ATTEMPTS);
        assert_eq!(*gate.asked.lock().await, MAX_GATE_ATTEMPTS);
        let error = result.error.unwrap();
        assert!(error.contains("still fail after 3 attempts") && error.contains("test_adds failed on attempt 3"), "{error}");
        // The model's claim is kept as text, but the request did not succeed.
        assert_eq!(result.final_answer.as_deref(), Some("done 3"));

        let gate = ScriptedGate { failures: 0, asked: tokio::sync::Mutex::new(0), broken: true };
        let (result, requests) = run_gated(&gate, 3).await;
        assert!(matches!(result.done_reason, DoneReason::GateFailed));
        assert_eq!(requests, 1);
        assert!(result.error.unwrap().contains("could not be run, so this request is unfinished: the check command is missing"));
    }

    #[tokio::test]
    async fn oversized_live_output_cancels_stalled_provider_and_retains_valid_partial_text() {
        use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
        struct Flood {dropped:Arc<AtomicBool>}
        struct Guard(Arc<AtomicBool>);impl Drop for Guard {fn drop(&mut self){self.0.store(true,Ordering::SeqCst);}}
        #[async_trait]
        impl LlmProvider for Flood {
            fn name(&self)->&str {"controlled-flood"}
            async fn complete(&self,_:&CompletionRequest)->Result<CompletionResponse,LlmError>{unreachable!()}
            async fn stream_live(&self,_:&CompletionRequest,emit:&mut(dyn FnMut(StreamDelta)+Send))->Result<(),LlmError>{
                let _guard=Guard(self.dropped.clone());
                emit(StreamDelta::Text("é🍄 partial".into()));
                emit(StreamDelta::Text("x".repeat(MAX_MODEL_BYTES)));
                std::future::pending().await
            }
        }
        let dropped=Arc::new(AtomicBool::new(false));let provider=Flood {dropped:dropped.clone()};
        let router=FakeRouter {calls:tokio::sync::Mutex::new(vec![])};
        let result=tokio::time::timeout(std::time::Duration::from_secs(2),run_agent_loop(&provider,&router,"test","read",Uuid::new_v4(),&AgentConfig::default(),&[],&mut|_,_|{})).await.unwrap().unwrap();
        assert!(matches!(result.done_reason,DoneReason::Error));assert!(result.error.unwrap().contains("1 MiB"));
        assert!(dropped.load(Ordering::SeqCst));assert_eq!(result.messages.last().unwrap().content.as_deref(),Some("é🍄 partial"));
        assert!(router.calls.lock().await.is_empty());assert!(!result.usage_available);
    }

    #[tokio::test]
    async fn excessive_tool_calls_and_reported_token_overrun_never_execute_tools() {
        let call=ToolCall {id:"controlled".into(),kind:"function".into(),function:chimera_llm::FunctionCall{name:"bash".into(),arguments:"{}".into()}};
        let many:Vec<_>=(0..129).map(|n|{let mut call=call.clone();call.id=n.to_string();call}).collect();
        for response in [
            CompletionResponse {content:None,tool_calls:many,finish_reason:Some("tool_calls".into()),usage:None},
            CompletionResponse {content:None,tool_calls:vec![call],finish_reason:Some("tool_calls".into()),usage:Some(Usage{prompt_tokens:10,completion_tokens:3,total_tokens:13})},
        ] {
            let provider=ScriptedProvider::new(vec![response]);let router=FakeRouter {calls:tokio::sync::Mutex::new(vec![])};
            let config=AgentConfig {max_tokens:Some(2),..Default::default()};
            let result=run_agent_loop(&provider,&router,"test","run",Uuid::new_v4(),&config,&[],&mut|_,_|{}).await.unwrap();
            assert!(matches!(result.done_reason,DoneReason::Error));assert!(result.error.is_some());assert!(router.calls.lock().await.is_empty());
        }
    }

    #[tokio::test]
    async fn oversized_tool_result_stops_with_an_explicit_uncertain_action_outcome() {
        struct LargeResult;
        #[async_trait]
        impl ToolRouter for LargeResult {
            async fn call(&self,_:RouterToolCall)->anyhow::Result<ToolResult>{Ok(ToolResult {ok:true,output:serde_json::json!({"data":"x".repeat(MAX_TOOL_RESULT_BYTES)}),evidence:vec![]})}
            async fn list(&self)->anyhow::Result<Vec<ToolDescriptor>>{Ok(vec![])}
            async fn healthcheck(&self,_:&str)->anyhow::Result<bool>{Ok(true)}
        }
        let provider=ScriptedProvider::new(vec![CompletionResponse {content:None,tool_calls:vec![ToolCall{id:"large".into(),kind:"function".into(),function:chimera_llm::FunctionCall{name:"large".into(),arguments:"{}".into()}}],finish_reason:Some("tool_calls".into()),usage:None}]);
        let result=run_agent_loop(&provider,&LargeResult,"test","read",Uuid::new_v4(),&AgentConfig::default(),&[],&mut|_,_|{}).await.unwrap();
        assert!(matches!(result.done_reason,DoneReason::Error));assert!(result.error.unwrap().contains("action may have occurred"));
        assert!(serde_json::to_vec(&result.messages).unwrap().len()<4096);
    }

    #[tokio::test]
    async fn invalid_direct_config_and_large_history_fail_before_model_request() {
        let provider=ScriptedProvider::new(vec![CompletionResponse{content:Some("unused".into()),tool_calls:vec![],finish_reason:Some("stop".into()),usage:None}]);
        let router=FakeRouter {calls:tokio::sync::Mutex::new(vec![])};
        for config in [AgentConfig{max_tokens:Some(0),..Default::default()},AgentConfig{max_iterations:1001,..Default::default()},AgentConfig{temperature:Some(f32::NAN),..Default::default()}] {
            assert!(run_agent_loop(&provider,&router,"test","read",Uuid::new_v4(),&config,&[],&mut|_,_|{}).await.is_err());
        }
        let history=vec![Message::assistant("x".repeat(MAX_CONVERSATION_BYTES))];
        assert!(run_agent_loop_with_history(&provider,&router,"test","read",AgentLoopContext { creature_id: Uuid::new_v4(), config: &AgentConfig::default(), available_tools: &[], gate: None },&history,&mut|_,_|{}).await.is_err());
        assert_eq!(provider.responses.lock().await.len(),1);
    }

    #[tokio::test]
    async fn tool_batch_stops_when_history_is_full_without_executing_remaining_calls() {
        struct Results(tokio::sync::Mutex<usize>);
        #[async_trait]
        impl ToolRouter for Results {
            async fn call(&self,_:RouterToolCall)->anyhow::Result<ToolResult>{*self.0.lock().await+=1;Ok(ToolResult{ok:true,output:serde_json::json!("x".repeat(100_000)),evidence:vec![]})}
            async fn list(&self)->anyhow::Result<Vec<ToolDescriptor>>{Ok(vec![])}
            async fn healthcheck(&self,_:&str)->anyhow::Result<bool>{Ok(true)}
        }
        let calls=(0..8).map(|n|ToolCall{id:n.to_string(),kind:"function".into(),function:chimera_llm::FunctionCall{name:"result".into(),arguments:"{}".into()}}).collect();
        let provider=ScriptedProvider::new(vec![CompletionResponse{content:None,tool_calls:calls,finish_reason:Some("tool_calls".into()),usage:None}]);
        let tools=Results(tokio::sync::Mutex::new(0));
        let history=vec![Message::assistant("x".repeat(MAX_CONVERSATION_BYTES-40_000))];
        let result=run_agent_loop_with_history(&provider,&tools,"test","read",AgentLoopContext { creature_id: Uuid::new_v4(), config: &AgentConfig::default(), available_tools: &[], gate: None },&history,&mut|_,_|{}).await.unwrap();
        assert!(matches!(result.done_reason,DoneReason::Error));assert!(result.error.unwrap().contains("remaining conversation limit"));
        assert_eq!(*tools.0.lock().await,1);assert!(serde_json::to_vec(&result.messages).unwrap().len()<=MAX_CONVERSATION_BYTES);
    }

    /// Asks for one tool per request until `rounds` are done, then answers.
    /// Records every request, refuses any that is over `refuse_over` bytes the
    /// way a model service does, and writes summaries when asked for one.
    struct LongWork {
        rounds: usize,
        refuse_over: Option<usize>,
        window: Option<u64>,
        fail_summary: bool,
        requests: std::sync::Mutex<Vec<(usize, bool)>>,
        summaries: std::sync::atomic::AtomicUsize,
        /// Report token counts. Small made-up counts also teach the loop a
        /// bytes-per-token ratio, so only the token test turns this on.
        usage: bool,
    }
    impl LongWork {
        fn new(rounds: usize) -> Self { Self { rounds, refuse_over: None, window: None, fail_summary: false, usage: false, requests: Default::default(), summaries: Default::default() } }
    }
    #[async_trait]
    impl LlmProvider for LongWork {
        fn name(&self) -> &str { "long-work" }
        async fn context_window(&self, _: &str) -> Option<u64> { self.window }
        async fn complete(&self, request: &CompletionRequest) -> Result<CompletionResponse, LlmError> {
            let bytes = serde_json::to_vec(&request.messages).unwrap().len();
            if request.tools.is_empty() && request.messages[0].content.as_deref().is_some_and(|text| text.starts_with("You are writing a handover note")) {
                self.summaries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self.fail_summary { return Err(LlmError::Provider { status: 503, body: "busy".into() }); }
                return Ok(CompletionResponse { content: Some("Goal: finish the long job. Steps so far succeeded.".into()), tool_calls: vec![], finish_reason: Some("stop".into()),
                    usage: self.usage.then(|| Usage { prompt_tokens: 100, completion_tokens: 7, total_tokens: 107 }) });
            }
            let refused = self.refuse_over.is_some_and(|limit| bytes > limit);
            let mut requests = self.requests.lock().unwrap();
            requests.push((bytes, refused));
            if refused {
                return Err(LlmError::Provider { status: 400, body: r#"{"error":{"message":"This model's maximum context length is 16000 tokens. However, your messages resulted in 40000 tokens.","code":"context_length_exceeded"}}"#.into() });
            }
            let accepted = requests.iter().filter(|(_, refused)| !refused).count();
            if accepted > self.rounds {
                return Ok(CompletionResponse { content: Some("all done".into()), tool_calls: vec![], finish_reason: Some("stop".into()), usage: None });
            }
            Ok(CompletionResponse { content: None, finish_reason: Some("tool_calls".into()), usage: self.usage.then(|| Usage { prompt_tokens: 10, completion_tokens: 1, total_tokens: 11 }),
                tool_calls: vec![ToolCall { id: format!("call-{accepted}"), kind: "function".into(), function: chimera_llm::FunctionCall { name: "read_file".into(), arguments: r#"{"path":"big.txt"}"#.into() } }] })
        }
    }
    struct BigOutput(usize);
    #[async_trait]
    impl ToolRouter for BigOutput {
        async fn call(&self, _: RouterToolCall) -> anyhow::Result<ToolResult> { Ok(ToolResult { ok: true, output: serde_json::json!({"content": "x".repeat(self.0)}), evidence: vec![] }) }
        async fn list(&self) -> anyhow::Result<Vec<ToolDescriptor>> { Ok(vec![]) }
        async fn healthcheck(&self, _: &str) -> anyhow::Result<bool> { Ok(true) }
    }
    async fn long_run(provider: &LongWork, output: usize, config: AgentConfig) -> (AgentRunResult, Vec<(String, serde_json::Value)>) {
        let mut seen = Vec::new();
        let result = run_agent_loop(provider, &BigOutput(output), "m", "do the long job", Uuid::new_v4(), &config, &[], &mut |kind, value| {
            if matches!(kind.as_str(), "compaction" | "context" | "messages") { seen.push((kind, value)); }
        }).await.unwrap();
        (result, seen)
    }
    fn count(seen: &[(String, serde_json::Value)], stage: &str) -> usize {
        seen.iter().filter(|(kind, value)| kind == "compaction" && value["stage"] == stage).count()
    }

    #[tokio::test]
    async fn a_long_request_is_compacted_to_the_model_window_and_finishes() {
        // 10,000 tokens: about 28 KB for the conversation. Sixty 4 KB results would need 250 KB.
        let config = AgentConfig { max_iterations: 100, max_tokens: Some(2_000), context_window: Some(10_000), ..Default::default() };
        let limit = compaction::budget(Some(10_000), Some(2_000), 4.0).limit_bytes;
        let provider = LongWork::new(60);
        let (result, seen) = long_run(&provider, 4_000, config.clone()).await;
        assert!(matches!(result.done_reason, DoneReason::FinalAnswer), "{:?}", result.error);
        assert_eq!(result.final_answer.as_deref(), Some("all done"));
        assert_eq!(provider.requests.lock().unwrap().len(), 61);
        // No request ever went out over the limit, and every tool still ran once.
        assert!(provider.requests.lock().unwrap().iter().all(|(bytes, _)| *bytes <= limit), "limit {limit}");
        assert_eq!(result.steps.iter().filter(|step| matches!(step, AgentStep::Tool { ok: true, .. })).count(), 60);
        assert!(count(&seen, "trim") > 0);
        assert_eq!(seen[1].1["window_tokens"], 10_000);
        assert_eq!(seen[1].1["source"], "setting");
        // Each report is announced before the conversation it produced.
        let first = seen.iter().position(|(kind, _)| kind == "compaction").unwrap();
        assert_eq!(seen[first + 1].0, "messages");
        assert!(seen[first].1["after_bytes"].as_u64() < seen[first].1["before_bytes"].as_u64());
        // The request and the system prompt are never touched.
        assert_eq!(result.messages[0].content.as_deref(), Some(config.system_prompt.as_str()));
        assert!(result.messages.iter().any(|message| message.role == chimera_llm::Role::User && message.content.as_deref().is_some_and(|text| text.ends_with("do the long job"))));

        // With compaction off, the same work stops the old way instead of sending oversized requests forever.
        let off = AgentConfig { compaction: CompactionMode::Off, ..config.clone() };
        let (result, seen) = long_run(&LongWork { refuse_over: Some(limit), ..LongWork::new(60) }, 4_000, off).await;
        assert!(matches!(result.done_reason, DoneReason::Error));
        assert!(result.error.unwrap().contains("context_length_exceeded"));
        assert_eq!(count(&seen, "trim") + count(&seen, "summary"), 0);
    }

    #[tokio::test]
    async fn many_small_steps_are_summarized_and_trim_only_mode_never_asks_the_model() {
        // Results too small to trim, so only a summary can make room.
        let config = AgentConfig { max_iterations: 400, max_tokens: Some(2_000), context_window: Some(10_000), ..Default::default() };
        let provider = LongWork::new(300);
        let (result, seen) = long_run(&provider, 200, config.clone()).await;
        assert!(matches!(result.done_reason, DoneReason::FinalAnswer), "{:?}", result.error);
        assert!(count(&seen, "summary") >= 1);
        assert_eq!(provider.summaries.load(std::sync::atomic::Ordering::SeqCst), count(&seen, "summary"));
        assert!(result.messages[1].content.as_deref().unwrap().contains("Goal: finish the long job."));
        assert!(result.messages.len() < 300);
        // The summary requests are model requests too, and their tokens are counted.
        let provider = LongWork { usage: true, ..LongWork::new(300) };
        let (result, _) = long_run(&provider, 200, config.clone()).await;
        assert!(matches!(result.done_reason, DoneReason::FinalAnswer), "{:?}", result.error);
        let summaries = provider.summaries.load(std::sync::atomic::Ordering::SeqCst) as u64;
        assert!(summaries >= 1);
        assert_eq!(result.total_completion_tokens, 300 + 7 * summaries);
        assert_eq!(result.total_prompt_tokens, 300 * 10 + 100 * summaries);

        let provider = LongWork::new(300);
        let (_, seen) = long_run(&provider, 200, AgentConfig { compaction: CompactionMode::Trim, ..config }).await;
        assert_eq!(provider.summaries.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(count(&seen, "summary"), 0);
    }

    #[tokio::test]
    async fn a_failed_summary_stops_the_request_with_the_reason_and_keeps_the_conversation() {
        let config = AgentConfig { max_iterations: 400, max_tokens: Some(2_000), context_window: Some(10_000), ..Default::default() };
        let provider = LongWork { fail_summary: true, ..LongWork::new(300) };
        let (result, seen) = long_run(&provider, 200, config).await;
        assert!(matches!(result.done_reason, DoneReason::Error));
        let error = result.error.unwrap();
        assert!(error.contains("could not summarize the earlier conversation") && error.contains("nothing was summarized"), "{error}");
        assert_eq!(provider.summaries.load(std::sync::atomic::Ordering::SeqCst), 1, "one attempt, no retry loop");
        assert_eq!(count(&seen, "summary"), 0);
        // Every message is still there for the next request or a retry.
        assert!(result.messages.iter().any(|message| message.content.as_deref() == Some("do the long job")));
        assert!(result.messages.len() > 100);
    }

    #[tokio::test]
    async fn the_window_comes_from_the_service_or_is_learned_from_its_refusal() {
        // Reported by the service: used without any setting.
        let provider = LongWork { window: Some(10_000), ..LongWork::new(40) };
        let (result, seen) = long_run(&provider, 4_000, AgentConfig { max_iterations: 100, max_tokens: Some(2_000), ..Default::default() }).await;
        assert!(matches!(result.done_reason, DoneReason::FinalAnswer));
        assert_eq!(seen[1].1["source"], "service");
        assert!(count(&seen, "trim") > 0);

        // Unknown: the service refuses one request, CHIMERA learns the limit, compacts, and carries on.
        let provider = LongWork { refuse_over: Some(60_000), ..LongWork::new(40) };
        let (result, seen) = long_run(&provider, 4_000, AgentConfig { max_iterations: 100, max_tokens: Some(2_000), ..Default::default() }).await;
        assert!(matches!(result.done_reason, DoneReason::FinalAnswer), "{:?}", result.error);
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.iter().filter(|(_, refused)| *refused).count(), 1, "one refusal is enough to learn the limit");
        assert_eq!(requests.iter().filter(|(_, refused)| !refused).count(), 41);
        assert_eq!(seen[1].1["source"], "unknown");
        let learned = seen.iter().filter(|(kind, _)| kind == "context").nth(1).unwrap();
        assert_eq!(learned.1["source"], "error");
        assert_eq!(learned.1["window_tokens"], 16_000);
        assert!(seen.iter().any(|(kind, value)| kind == "compaction" && value["reason"] == "the model service refused the request as too long"));
    }

    #[tokio::test]
    async fn one_huge_tool_result_is_shortened_instead_of_ending_the_request() {
        let provider = LongWork::new(1);
        let (result, seen) = long_run(&provider, 500_000, AgentConfig { max_tokens: Some(2_000), context_window: Some(10_000), ..Default::default() }).await;
        assert!(matches!(result.done_reason, DoneReason::FinalAnswer), "{:?}", result.error);
        assert_eq!(count(&seen, "result"), 1);
        let kept = result.messages.iter().find(|message| message.role == chimera_llm::Role::Tool).unwrap().content.clone().unwrap();
        assert!(kept.len() < 13_000 && kept.contains("CHIMERA shortened this tool result"));
        // The run's own record still has all of it.
        assert!(result.steps.iter().any(|step| matches!(step, AgentStep::Tool { output, .. } if output["content"].as_str().unwrap().len() == 500_000)));
    }
}
