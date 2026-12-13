//! Keeping a long conversation inside the model's context window.
//!
//! The harness decides when to compact and what to keep, and reports every
//! step so it can be recorded and shown. It works in two stages:
//!
//! 1. **Trim.** Old tool results and old oversized tool arguments are
//!    replaced by short notes. This needs no model and always gives the same
//!    result for the same conversation.
//! 2. **Summarize.** If that is not enough, the oldest part of the
//!    conversation is replaced by a summary the model writes in a separate,
//!    tool-free request.
//!
//! Every step is reported, so nothing is dropped silently. Trimmed tool
//! output stays in the session record, which stores each tool call and result
//! once; the caller saves the whole conversation before a summary replaces
//! part of it.
use chimera_llm::{CompletionRequest, LlmProvider, Message, Role};
use serde::{Deserialize, Serialize};

/// How much the harness may do to keep a conversation within its limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMode {
    /// Trim, then ask the model for a summary if trimming is not enough.
    #[default]
    Auto,
    /// Trim only. No model-written summary; the request stops if trimming is not enough.
    Trim,
    /// Never change the conversation; the request stops at the limit.
    Off,
}

impl std::str::FromStr for CompactionMode {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> anyhow::Result<Self> {
        match text {
            "auto" => Ok(Self::Auto),
            "trim" => Ok(Self::Trim),
            "off" => Ok(Self::Off),
            other => anyhow::bail!("compaction must be auto, trim, or off, not {other:?}"),
        }
    }
}

/// The conversation may be stored up to this size.
pub const STORAGE_BYTES: usize = 4 * 1024 * 1024;
/// The conversation may hold this many messages.
pub const STORAGE_MESSAGES: usize = 4096;
/// Assumed until the model service reports real token counts.
pub const DEFAULT_BYTES_PER_TOKEN: f64 = 4.0;
/// The newest messages are never trimmed or summarized.
const PROTECTED_TAIL: usize = 6;
/// Tool results at or under this size are not worth trimming.
const KEEP_RESULT_BYTES: usize = 600;
/// Tool arguments at or under this size are not worth trimming.
const KEEP_ARGUMENT_BYTES: usize = 2048;
/// Each message contributes at most this much to the text given to the summarizer.
const SUMMARY_MESSAGE_BYTES: usize = 2000;
/// A summary keeps at most this many recent messages after it.
const MAX_TAIL_MESSAGES: usize = 1024;
/// Compact before the conversation reaches the message limit.
const MESSAGE_TRIGGER: usize = 3600;
/// A summary must replace at least this many messages.
const MIN_SUMMARIZED: usize = 4;
const REQUEST_MARK: &str = "\n\nThe user's most recent request before this point, word for word:\n";
const SUMMARY_MARK: &str = "[Earlier conversation, summarized by CHIMERA";

const SUMMARY_INSTRUCTIONS: &str = "You are writing a handover note for a coding agent that will continue this work without seeing the conversation below. Write only what the conversation supports; do not invent results. Cover, in this order: the user's goals and constraints; decisions made and why; files read, created or changed, with paths; commands run and their outcomes, including failures; work that is finished; work that is still open and the next step. Be specific and concise. Plain text, no preamble.";

/// When to compact and how far.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    /// Compact once the conversation would pass this many encoded bytes.
    pub limit_bytes: usize,
    /// Compact down to at most this many bytes.
    pub target_bytes: usize,
    /// The token window the limit came from, when one is known.
    pub window_tokens: Option<u64>,
}

/// The limit for a conversation. With a known context window it leaves room
/// for the reply and a small margin; without one only the storage limit applies.
pub fn budget(window_tokens: Option<u64>, max_reply_tokens: Option<u32>, bytes_per_token: f64) -> Budget {
    let storage = STORAGE_BYTES / 100 * 85;
    let limit_bytes = match window_tokens {
        Some(window) => {
            let reply = u64::from(max_reply_tokens.unwrap_or(4096)).min(window / 2);
            let usable = window.saturating_sub(reply).saturating_sub(window / 20);
            ((usable as f64 * bytes_per_token) as usize).clamp(8 * 1024, storage)
        }
        None => storage,
    };
    Budget { limit_bytes, target_bytes: limit_bytes / 100 * 60, window_tokens }
}

/// A real bytes-per-token figure from one request the service measured.
pub fn measured_bytes_per_token(request_bytes: usize, prompt_tokens: u64) -> Option<f64> {
    (prompt_tokens > 0).then(|| (request_bytes as f64 / prompt_tokens as f64).clamp(2.0, 8.0))
}

/// The encoded size of a conversation, as it is stored and roughly as it is sent.
pub fn encoded_bytes(messages: &[Message]) -> usize {
    serde_json::to_vec(messages).map(|bytes| bytes.len()).unwrap_or(usize::MAX)
}

/// The context window a provider error names, when the request was refused
/// for being too long. `Some(None)` means "too long, but no number given".
pub fn context_overflow(error: &str) -> Option<Option<u64>> {
    let lower = error.to_lowercase();
    let overflow = [
        "context_length_exceeded",
        "maximum context length",
        "context window",
        "context length",
        "prompt is too long",
        "too many tokens",
        "exceeds the model's context",
        "input is too long",
        "reduce the length of the messages",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if !overflow {
        return None;
    }
    // "maximum context length is 128000 tokens": take the first number of at
    // least four digits that follows a word about the limit.
    let stated = ["maximum context length is", "context length is", "context window of", "context window is", "limit of", "maximum of"]
        .iter()
        .find_map(|lead| {
            let after = &lower[lower.find(lead)? + lead.len()..];
            let digits: String = after.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit() || *c == ',').filter(char::is_ascii_digit).collect();
            digits.parse::<u64>().ok().filter(|tokens| (1_000..=100_000_000).contains(tokens))
        });
    Some(stated)
}

/// What one compaction step did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// `trim` or `summary`.
    pub stage: String,
    pub reason: String,
    pub before_bytes: usize,
    pub after_bytes: usize,
    pub before_messages: usize,
    pub after_messages: usize,
    /// Tool results replaced by a note.
    pub trimmed_results: usize,
    /// Tool-call arguments replaced by a note.
    pub trimmed_arguments: usize,
    /// Messages replaced by the summary.
    pub summarized_messages: usize,
    /// The summary text, when this step wrote one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub window_tokens: Option<u64>,
    pub limit_bytes: usize,
    /// Tokens the summary request used, when the service reported them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SummaryTokens>,
}

/// Token counts of one summary request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryTokens {
    pub prompt: u64,
    pub completion: u64,
}

impl Report {
    /// One line for the screen.
    pub fn describe(&self) -> String {
        let size = |bytes: usize| if bytes >= 1024 * 1024 { format!("{:.1} MB", bytes as f64 / 1_048_576.0) } else { format!("{} KB", bytes.div_ceil(1024)) };
        if self.stage == "result" {
            return format!("A tool result was shortened to fit the model's context ({} to {}). The full output is in the session record.", size(self.before_bytes), size(self.after_bytes));
        }
        let what = if self.stage == "summary" {
            format!("replaced {} earlier messages with a summary", self.summarized_messages)
        } else {
            let mut parts = Vec::new();
            if self.trimmed_results > 0 { parts.push(format!("{} old tool results", self.trimmed_results)); }
            if self.trimmed_arguments > 0 { parts.push(format!("{} old tool inputs", self.trimmed_arguments)); }
            format!("shortened {}", parts.join(" and "))
        };
        let kept = if self.stage == "summary" { "The full conversation was saved first; /rewind can return to it." } else { "Their full text stays in the session record." };
        format!("Context compacted: {what} ({} to {}). {kept}", size(self.before_bytes), size(self.after_bytes))
    }
}

/// One line for the screen from a report as it travels in an event.
pub fn describe(value: &serde_json::Value) -> Option<String> {
    serde_json::from_value::<Report>(value.clone()).ok().map(|report| report.describe())
}

/// One line saying which limit is in use and where it came from.
pub fn describe_limit(value: &serde_json::Value) -> Option<String> {
    let source = match value["source"].as_str()? {
        "setting" => "from your setting",
        "service" => "reported by the model service",
        "error" => "learned from the model service's refusal",
        _ => return None,
    };
    Some(format!("Context limit: {} tokens, {source}.", value["window_tokens"].as_u64()?))
}

fn report(stage: &str, reason: &str, before: (usize, usize), messages: &[Message], budget: &Budget) -> Report {
    Report {
        stage: stage.into(),
        reason: reason.into(),
        before_bytes: before.0,
        after_bytes: encoded_bytes(messages),
        before_messages: before.1,
        after_messages: messages.len(),
        trimmed_results: 0,
        trimmed_arguments: 0,
        summarized_messages: 0,
        summary: None,
        window_tokens: budget.window_tokens,
        limit_bytes: budget.limit_bytes,
        usage: None,
    }
}

/// Stage 1: replace old tool results, then old oversized tool arguments, with
/// short notes until the conversation fits the target. Oldest first; the
/// newest messages are left alone. Returns `None` when nothing was changed.
pub fn trim(messages: &mut [Message], budget: &Budget, reason: &str) -> Option<Report> {
    trim_keeping(messages, budget, reason, PROTECTED_TAIL)
}

fn trim_keeping(messages: &mut [Message], budget: &Budget, reason: &str, tail: usize) -> Option<Report> {
    let before = (encoded_bytes(messages), messages.len());
    let end = messages.len().saturating_sub(tail);
    let mut size = before.0;
    let (mut results, mut arguments) = (0, 0);
    for message in messages[..end].iter_mut() {
        if size <= budget.target_bytes {
            break;
        }
        if message.role != Role::Tool {
            continue;
        }
        let Some(content) = &message.content else { continue };
        if content.len() <= KEEP_RESULT_BYTES || content.starts_with("[CHIMERA trimmed") {
            continue;
        }
        let note = format!("[CHIMERA trimmed this tool result to save context: it was {} bytes. Run the tool again if you need this content.]", content.len());
        size = size.saturating_sub(content.len()).saturating_add(note.len());
        message.content = Some(note);
        results += 1;
    }
    for message in messages[..end].iter_mut() {
        if size <= budget.target_bytes {
            break;
        }
        for call in &mut message.tool_calls {
            let length = call.function.arguments.len();
            if length <= KEEP_ARGUMENT_BYTES {
                continue;
            }
            // Keep the arguments valid JSON, and keep the short fields that say what was done.
            let original: serde_json::Value = serde_json::from_str(&call.function.arguments).unwrap_or_default();
            let mut kept = serde_json::Map::new();
            for key in ["path", "command"] {
                if let Some(text) = original.get(key).and_then(|value| value.as_str()) {
                    kept.insert(key.into(), serde_json::Value::String(text.chars().take(300).collect()));
                }
            }
            kept.insert("chimera_note".into(), serde_json::Value::String(format!("the rest of this tool input ({length} bytes) was trimmed to save context")));
            let note = serde_json::Value::Object(kept).to_string();
            size = size.saturating_sub(length).saturating_add(note.len());
            call.function.arguments = note;
            arguments += 1;
        }
    }
    if results + arguments == 0 {
        return None;
    }
    let mut done = report("trim", reason, before, messages, budget);
    done.trimmed_results = results;
    done.trimmed_arguments = arguments;
    Some(done)
}

/// The index where the kept tail starts if everything before it (after the
/// system message) is summarized. The tail must not begin with a tool result,
/// keeps the protected newest messages, and should fit half the target.
fn summary_cut(messages: &[Message], budget: &Budget) -> Option<usize> {
    let newest_allowed = messages.len().saturating_sub(PROTECTED_TAIL);
    let mut tail_bytes = encoded_bytes(&messages[newest_allowed..]);
    let mut cut = None;
    for index in (2..=newest_allowed).rev() {
        if index < newest_allowed {
            tail_bytes += encoded_bytes(std::slice::from_ref(&messages[index]));
        }
        if messages[index..].first().is_some_and(|message| message.role == Role::Tool) {
            continue;
        }
        let full = tail_bytes > budget.target_bytes / 2 || messages.len() - index > MAX_TAIL_MESSAGES;
        if full && cut.is_some() {
            break;
        }
        cut = Some(index);
        if full {
            break;
        }
    }
    cut
}

/// The earlier messages as plain text for the summarizer, each cut to a fixed
/// size and the whole cut to `limit` bytes by dropping from the middle.
fn transcript(messages: &[Message], limit: usize) -> String {
    let clip = |text: &str| -> String {
        if text.len() <= SUMMARY_MESSAGE_BYTES {
            return text.to_string();
        }
        let mut head = SUMMARY_MESSAGE_BYTES * 2 / 3;
        while !text.is_char_boundary(head) { head -= 1; }
        let mut tail = text.len() - SUMMARY_MESSAGE_BYTES / 3;
        while !text.is_char_boundary(tail) { tail += 1; }
        format!("{} […{} bytes omitted…] {}", &text[..head], tail - head, &text[tail..])
    };
    let mut parts = Vec::new();
    for message in messages {
        let role = match message.role { Role::System => continue, Role::User => "USER", Role::Assistant => "ASSISTANT", Role::Tool => "TOOL RESULT" };
        let mut text = message.content.as_deref().map(clip).unwrap_or_default();
        for call in &message.tool_calls {
            text.push_str(&format!("\n[called {} with {}]", call.function.name, clip(&call.function.arguments)));
        }
        if !text.trim().is_empty() {
            parts.push(format!("{role}: {text}"));
        }
    }
    let mut total: usize = parts.iter().map(|part| part.len() + 2).sum();
    let mut omitted = 0;
    while total > limit && parts.len() > 2 {
        let middle = parts.len() / 2;
        total -= parts.remove(middle).len() + 2;
        omitted += 1;
    }
    if omitted > 0 {
        let middle = parts.len() / 2;
        parts.insert(middle, format!("[{omitted} messages from the middle are not shown here]"));
    }
    parts.join("\n\n")
}

/// Stage 2: replace the oldest part of the conversation with a summary the
/// model writes in a separate request without tools. `Ok(None)` means there
/// was nothing old enough to summarize. An error leaves the conversation unchanged.
pub async fn summarize(provider: &dyn LlmProvider, model: &str, messages: &mut Vec<Message>, budget: &Budget, reason: &str) -> anyhow::Result<Option<Report>> {
    let Some(cut) = summary_cut(messages, budget) else { return Ok(None) };
    // Too little to be worth a model request or the loss of detail.
    if cut - 1 < MIN_SUMMARIZED {
        return Ok(None);
    }
    let before = (encoded_bytes(messages), messages.len());
    let source = transcript(&messages[1..cut], (budget.limit_bytes / 2).max(4096));
    if source.trim().is_empty() {
        return Ok(None);
    }
    let request = CompletionRequest {
        model: model.to_string(),
        messages: vec![Message::system(SUMMARY_INSTRUCTIONS), Message::user(format!("Conversation so far:\n\n{source}"))],
        tools: vec![],
        tool_choice: None,
        temperature: Some(0.0),
        max_tokens: Some(1500),
        top_p: None,
        stop: vec![],
        extra: Default::default(),
    };
    let response = provider.complete(&request).await.map_err(|error| anyhow::anyhow!("the model could not summarize the earlier conversation: {error}"))?;
    let usage = response.usage.as_ref().map(|usage| SummaryTokens { prompt: usage.prompt_tokens, completion: usage.completion_tokens });
    let summary = response.content.unwrap_or_default();
    let summary = summary.trim();
    anyhow::ensure!(!summary.is_empty(), "the model returned an empty summary of the earlier conversation");
    anyhow::ensure!(summary.len() <= 64 * 1024, "the model's summary of the earlier conversation was too long to use");
    let replaced = cut - 1;
    let mut note = format!("{SUMMARY_MARK} because the context limit was near. It replaces {replaced} messages; the full conversation was saved first.]\n\n{summary}");
    // The user's own latest words are kept exactly; a summary of them is not a
    // substitute. An earlier summary in the range already carries them forward.
    let request = messages[1..cut].iter().rev().filter(|message| message.role == Role::User).find_map(|message| {
        let text = message.content.as_deref()?;
        if text.starts_with(SUMMARY_MARK) { text.split_once(REQUEST_MARK).map(|(_, request)| request) } else { Some(text) }
    });
    if let Some(text) = request {
        let room = (budget.target_bytes / 4).max(2048);
        let kept = if text.len() <= room {
            text.to_string()
        } else {
            let mut end = room;
            while !text.is_char_boundary(end) { end -= 1; }
            format!("{} […the remaining {} bytes of this request are in the saved conversation…]", &text[..end], text.len() - end)
        };
        note.push_str(REQUEST_MARK);
        note.push_str(&kept);
    }
    messages.splice(1..cut, [Message::user(note)]);
    let mut done = report("summary", reason, before, messages, budget);
    done.summarized_messages = replaced;
    done.summary = Some(summary.to_string());
    done.usage = usage;
    Ok(Some(done))
}

/// What the harness knows about the model's limit during one request.
#[derive(Debug, Clone)]
pub struct Limits {
    pub mode: CompactionMode,
    /// The model's context window in tokens, when known.
    pub window_tokens: Option<u64>,
    /// Where the window came from: `setting`, `service`, `error`, or `unknown`.
    pub window_source: &'static str,
    pub max_reply_tokens: Option<u32>,
    pub bytes_per_token: f64,
    /// Bytes sent with every request besides the conversation (tool definitions).
    pub overhead_bytes: usize,
    /// A lower byte limit learned when the service refused a request as too long.
    pub cap_bytes: Option<usize>,
}

impl Limits {
    pub fn budget(&self) -> Budget {
        let mut budget = budget(self.window_tokens, self.max_reply_tokens, self.bytes_per_token);
        if self.window_tokens.is_some() {
            budget.limit_bytes = budget.limit_bytes.saturating_sub(self.overhead_bytes).max(8 * 1024);
        }
        if let Some(cap) = self.cap_bytes {
            budget.limit_bytes = budget.limit_bytes.min(cap.max(4 * 1024));
        }
        budget.target_bytes = budget.limit_bytes / 100 * 60;
        budget
    }

    /// What the screen and the session record say about the limit in use.
    pub fn describe(&self) -> serde_json::Value {
        let budget = self.budget();
        serde_json::json!({"window_tokens": self.window_tokens, "source": self.window_source, "mode": self.mode,
            "limit_bytes": budget.limit_bytes, "bytes_per_token": (self.bytes_per_token * 100.0).round() / 100.0})
    }
}

/// Whether the conversation, plus `extra` bytes about to be added, is past the limit.
pub fn over(messages: &[Message], budget: &Budget, extra: usize) -> bool {
    messages.len() >= MESSAGE_TRIGGER || encoded_bytes(messages).saturating_add(extra) > budget.limit_bytes
}

/// Run the stages the mode allows until the conversation fits. Returns what
/// was done, in order, and the error if the summary failed. Steps taken
/// before a failure are still returned, because they did change the
/// conversation and must be reported. An empty list means nothing changed.
pub async fn make_room(provider: &dyn LlmProvider, model: &str, messages: &mut Vec<Message>, limits: &Limits, reason: &str) -> (Vec<Report>, Option<anyhow::Error>) {
    let budget = limits.budget();
    let mut done = Vec::new();
    if limits.mode == CompactionMode::Off {
        return (done, None);
    }
    done.extend(trim(messages, &budget, reason));
    // When the newest few messages alone are over the limit, a summary of the
    // older ones cannot help: shorten large items among the newest too, all
    // but the very last, before spending a model request.
    let newest = &messages[messages.len().saturating_sub(PROTECTED_TAIL).max(1)..];
    if over(messages, &budget, 0) && encoded_bytes(newest) + encoded_bytes(&messages[..1]) > budget.limit_bytes {
        done.extend(trim_keeping(messages, &budget, reason, 1));
    }
    if limits.mode == CompactionMode::Auto && over(messages, &budget, 0) {
        match summarize(provider, model, messages, &budget, reason).await {
            Ok(step) => done.extend(step),
            Err(error) => return (done, Some(error)),
        }
    }
    if over(messages, &budget, 0) {
        done.extend(trim_keeping(messages, &budget, reason, 1));
    }
    (done, None)
}

/// Shorten one tool result that is too large for the context on its own,
/// keeping its start and end. Returns `None` when it already fits.
pub fn shorten_result(text: &str, room: usize) -> Option<String> {
    let room = room.max(1024);
    if text.len() <= room {
        return None;
    }
    let mut head = room * 2 / 3;
    while !text.is_char_boundary(head) { head -= 1; }
    let mut tail = text.len() - room / 4;
    while !text.is_char_boundary(tail) { tail += 1; }
    Some(format!("{}\n[CHIMERA shortened this tool result to fit the model's context: {} of {} bytes are not shown here. Ask for a narrower range if you need the rest.]\n{}", &text[..head], tail - head, text.len(), &text[tail..]))
}

/// The record of a tool result shortened on arrival.
pub fn shortened_report(before: usize, after: usize, limits: &Limits) -> Report {
    let budget = limits.budget();
    Report { stage: "result".into(), reason: "one tool result was too large for the model's context".into(), before_bytes: before, after_bytes: after,
        before_messages: 0, after_messages: 0, trimmed_results: 1, trimmed_arguments: 0, summarized_messages: 0, summary: None,
        window_tokens: budget.window_tokens, limit_bytes: budget.limit_bytes, usage: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chimera_llm::{CompletionResponse, FunctionCall, LlmError, ToolCall};

    fn tool_turn(id: usize, result_bytes: usize, argument_bytes: usize) -> [Message; 2] {
        [
            Message::assistant_with_tools(None, vec![ToolCall { id: format!("call-{id}"), kind: "function".into(), function: FunctionCall { name: "write_file".into(), arguments: serde_json::json!({"path": format!("src/file{id}.rs"), "content": "c".repeat(argument_bytes)}).to_string() } }]),
            Message::tool_result(format!("call-{id}"), "r".repeat(result_bytes)),
        ]
    }
    fn conversation(turns: usize, result_bytes: usize, argument_bytes: usize) -> Vec<Message> {
        let mut messages = vec![Message::system("system prompt"), Message::user("first request")];
        for id in 0..turns { messages.extend(tool_turn(id, result_bytes, argument_bytes)); }
        messages
    }
    fn fixed(limit_bytes: usize) -> Budget {
        Budget { limit_bytes, target_bytes: limit_bytes / 100 * 60, window_tokens: None }
    }

    #[test]
    fn the_limit_follows_the_model_window_and_never_passes_storage() {
        // 128k window, 8k reply, 5% margin, 4 bytes a token.
        let known = budget(Some(128_000), Some(8_192), 4.0);
        assert_eq!(known.limit_bytes, (128_000 - 8_192 - 6_400) * 4);
        assert_eq!(known.target_bytes, known.limit_bytes / 100 * 60);
        // A measured ratio changes the byte limit, not the token window.
        assert_eq!(budget(Some(128_000), Some(8_192), 3.0).limit_bytes, (128_000 - 8_192 - 6_400) * 3);
        // A huge window is still bounded by what can be stored.
        assert_eq!(budget(Some(2_000_000), Some(8_192), 4.0).limit_bytes, STORAGE_BYTES / 100 * 85);
        // No window known: only the storage limit applies.
        assert_eq!(budget(None, Some(8_192), 4.0).limit_bytes, STORAGE_BYTES / 100 * 85);
        // A tiny window still leaves a workable floor, and the reply never takes more than half.
        assert_eq!(budget(Some(2_048), Some(8_192), 4.0).limit_bytes, 8 * 1024);
        assert_eq!(measured_bytes_per_token(40_000, 10_000), Some(4.0));
        assert_eq!(measured_bytes_per_token(40_000, 1_000), Some(8.0));
        assert_eq!(measured_bytes_per_token(40_000, 0), None);
    }

    #[test]
    fn provider_overflow_errors_are_recognized_and_their_stated_window_is_read() {
        let openai = r#"provider returned status 400: {"error":{"message":"This model's maximum context length is 128000 tokens. However, your messages resulted in 150112 tokens.","code":"context_length_exceeded"}}"#;
        assert_eq!(context_overflow(openai), Some(Some(128_000)));
        assert_eq!(context_overflow("provider returned status 400: prompt is too long: 215000 tokens > 200000 maximum"), Some(None));
        assert_eq!(context_overflow("request exceeds the context window of 32,768 tokens"), Some(Some(32_768)));
        assert_eq!(context_overflow("provider returned status 401: invalid api key"), None);
        assert_eq!(context_overflow("network error: connection refused"), None);
    }

    #[test]
    fn trimming_shortens_old_tool_results_first_and_leaves_the_newest_alone() {
        let mut messages = conversation(20, 10_000, 100);
        let before = encoded_bytes(&messages);
        let budget = fixed(before / 2);
        let done = trim(&mut messages, &budget, "test").unwrap();
        assert_eq!(done.stage, "trim");
        assert!(done.after_bytes <= budget.target_bytes && done.after_bytes < before);
        assert!(done.trimmed_results > 0 && done.trimmed_arguments == 0);
        assert_eq!(done.before_messages, done.after_messages);
        // Oldest first: the first result is a note, the newest results are whole.
        assert!(messages[3].content.as_deref().unwrap().starts_with("[CHIMERA trimmed this tool result"));
        assert!(messages[3].content.as_deref().unwrap().contains("10000 bytes"));
        for message in &messages[messages.len() - PROTECTED_TAIL..] {
            if message.role == Role::Tool { assert_eq!(message.content.as_deref().unwrap().len(), 10_000); }
        }
        // Every tool result still answers its call, so the conversation stays valid.
        for pair in messages[2..].chunks(2) { assert_eq!(pair[1].tool_call_id.as_deref(), Some(pair[0].tool_calls[0].id.as_str())); }
        // The same conversation always trims the same way, and a second pass has nothing left to do at this target.
        let mut again = conversation(20, 10_000, 100);
        trim(&mut again, &budget, "test");
        assert_eq!(serde_json::to_string(&again).unwrap(), serde_json::to_string(&messages).unwrap());
        assert!(trim(&mut messages, &budget, "test").is_none());
    }

    #[test]
    fn trimming_then_shortens_large_tool_inputs_and_keeps_them_valid() {
        let mut messages = conversation(12, 100, 20_000);
        let budget = fixed(encoded_bytes(&messages) / 3);
        let done = trim(&mut messages, &budget, "test").unwrap();
        assert!(done.trimmed_arguments > 0 && done.trimmed_results == 0);
        let first: serde_json::Value = serde_json::from_str(&messages[2].tool_calls[0].function.arguments).unwrap();
        assert_eq!(first["path"], "src/file0.rs");
        assert!(first["chimera_note"].as_str().unwrap().contains("trimmed to save context"));
        assert!(first.get("content").is_none());
        // A conversation with nothing large to shorten is left alone.
        let mut small = conversation(10, 50, 50);
        assert!(trim(&mut small, &fixed(100), "test").is_none());
    }

    struct Summarizer(std::sync::Mutex<Vec<CompletionRequest>>, Option<&'static str>);
    #[async_trait::async_trait]
    impl LlmProvider for Summarizer {
        fn name(&self) -> &str { "controlled-summarizer" }
        async fn complete(&self, request: &CompletionRequest) -> Result<CompletionResponse, LlmError> {
            self.0.lock().unwrap().push(request.clone());
            match self.1 {
                Some(text) => Ok(CompletionResponse { content: Some(text.into()), tool_calls: vec![], finish_reason: Some("stop".into()), usage: None }),
                None => Err(LlmError::Provider { status: 500, body: "unavailable".into() }),
            }
        }
    }

    #[tokio::test]
    async fn summarizing_replaces_the_oldest_messages_and_keeps_a_valid_recent_tail() {
        let mut messages = conversation(30, 500, 100);
        messages.push(Message::user("second request"));
        messages.extend(tool_turn(99, 500, 100));
        let original = messages.clone();
        let budget = fixed(encoded_bytes(&messages) / 4);
        let provider = Summarizer(Default::default(), Some("  Goals: build the thing. Changed src/file0.rs.  "));
        let done = summarize(&provider, "test-model", &mut messages, &budget, "test").await.unwrap().unwrap();
        assert_eq!(done.stage, "summary");
        assert_eq!(done.summary.as_deref(), Some("Goals: build the thing. Changed src/file0.rs."));
        assert!(done.after_bytes < done.before_bytes && done.summarized_messages > 10);
        assert_eq!(messages.len(), original.len() - done.summarized_messages + 1);
        // System prompt first, then the summary as a user message, then the untouched recent tail.
        assert_eq!(messages[0].content.as_deref(), Some("system prompt"));
        assert_eq!(messages[1].role, Role::User);
        assert!(messages[1].content.as_deref().unwrap().starts_with(SUMMARY_MARK));
        assert!(messages[1].content.as_deref().unwrap().contains("Changed src/file0.rs."));
        assert!(messages[1].content.as_deref().unwrap().ends_with("The user's most recent request before this point, word for word:\nfirst request"));
        assert_ne!(messages[2].role, Role::Tool, "the kept tail must not start with an orphan tool result");
        let tail = &messages[2..];
        assert_eq!(serde_json::to_string(tail).unwrap(), serde_json::to_string(&original[original.len() - tail.len()..]).unwrap());
        // A later summary takes the newest request it replaces ("second request" was still a message here)...
        let mut later = messages.clone();
        for id in 200..260 { later.extend(tool_turn(id, 500, 100)); }
        let smaller = fixed(encoded_bytes(&later) / 4);
        let again = summarize(&provider, "test-model", &mut later, &smaller, "test").await.unwrap().unwrap();
        assert!(again.summarized_messages > 10);
        assert!(later[1].content.as_deref().unwrap().ends_with("word for word:\nsecond request"));
        assert_eq!(later.iter().filter(|message| message.content.as_deref().is_some_and(|text| text.starts_with(SUMMARY_MARK))).count(), 1);
        // ...and when it replaces only an earlier summary, it carries that summary's request forward.
        for id in 300..360 { later.extend(tool_turn(id, 500, 100)); }
        let smaller = fixed(encoded_bytes(&later) / 4);
        summarize(&provider, "test-model", &mut later, &smaller, "test").await.unwrap().unwrap();
        assert!(later[1].content.as_deref().unwrap().ends_with("word for word:\nsecond request"));
        assert_eq!(later[1].content.as_deref().unwrap().matches("word for word").count(), 1);
        // The summary request has no tools and carries the old text, not the system prompt.
        let requests = provider.0.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].tools.is_empty() && requests[0].temperature == Some(0.0));
        let asked = requests[0].messages[1].content.as_deref().unwrap();
        assert!(asked.contains("USER: first request") && asked.contains("[called write_file with"));
        assert!(!asked.contains("system prompt"));
    }

    #[tokio::test]
    async fn a_failed_or_empty_summary_leaves_the_conversation_unchanged() {
        for reply in [None, Some("   ")] {
            let mut messages = conversation(30, 500, 100);
            let original = serde_json::to_string(&messages).unwrap();
            let budget = fixed(encoded_bytes(&messages) / 4);
            assert!(summarize(&Summarizer(Default::default(), reply), "test-model", &mut messages, &budget, "test").await.is_err());
            assert_eq!(serde_json::to_string(&messages).unwrap(), original);
        }
        // Too short to have anything old: nothing to do, and no request is made.
        let mut short = conversation(2, 500, 100);
        let provider = Summarizer(Default::default(), Some("unused"));
        assert!(summarize(&provider, "test-model", &mut short, &fixed(100), "test").await.unwrap().is_none());
        assert!(provider.0.lock().unwrap().is_empty());
    }

    #[test]
    fn the_text_given_to_the_summarizer_is_bounded() {
        let messages = conversation(200, 50_000, 50_000);
        let text = transcript(&messages[1..], 100_000);
        assert!(text.len() <= 100_000 + 200, "{}", text.len());
        assert!(text.contains("bytes omitted") && text.contains("messages from the middle are not shown here"));
        assert!(text.starts_with("USER: first request"));
    }

    fn limits(mode: CompactionMode, limit: usize) -> Limits {
        Limits { mode, window_tokens: None, window_source: "unknown", max_reply_tokens: Some(8192), bytes_per_token: 4.0, overhead_bytes: 0, cap_bytes: Some(limit) }
    }

    #[tokio::test]
    async fn making_room_follows_the_mode_and_uses_the_model_only_when_trimming_is_not_enough() {
        // Large old results: trimming alone is enough, so no model request is made.
        let mut messages = conversation(20, 10_000, 100);
        let provider = Summarizer(Default::default(), Some("summary"));
        let limit = encoded_bytes(&messages) / 2;
        let done = make_room(&provider, "m", &mut messages, &limits(CompactionMode::Auto, limit), "test").await.0;
        assert_eq!(done.iter().map(|step| step.stage.as_str()).collect::<Vec<_>>(), ["trim"]);
        assert!(provider.0.lock().unwrap().is_empty() && encoded_bytes(&messages) <= limit);
        // Many small messages: nothing to trim, so Auto summarizes and Trim leaves it alone.
        let small = conversation(200, 300, 100);
        let limit = encoded_bytes(&small) / 3;
        let mut auto = small.clone();
        let done = make_room(&provider, "m", &mut auto, &limits(CompactionMode::Auto, limit), "test").await.0;
        assert_eq!(done.iter().map(|step| step.stage.as_str()).collect::<Vec<_>>(), ["summary"]);
        assert!(encoded_bytes(&auto) <= limit && provider.0.lock().unwrap().len() == 1);
        let mut trim_only = small.clone();
        assert!(make_room(&provider, "m", &mut trim_only, &limits(CompactionMode::Trim, limit), "test").await.0.is_empty());
        let mut off = conversation(20, 10_000, 100);
        assert!(make_room(&provider, "m", &mut off, &limits(CompactionMode::Off, 1024), "test").await.0.is_empty());
        assert_eq!(serde_json::to_string(&off).unwrap(), serde_json::to_string(&conversation(20, 10_000, 100)).unwrap());
        // A few huge recent results: no summary can help, so the newest are shortened and no model request is made.
        let mut recent = conversation(3, 40_000, 100);
        let provider = Summarizer(Default::default(), Some("summary"));
        let done = make_room(&provider, "m", &mut recent, &limits(CompactionMode::Auto, 50_000), "test").await.0;
        assert_eq!(done.iter().map(|step| step.stage.as_str()).collect::<Vec<_>>(), ["trim"]);
        assert!(provider.0.lock().unwrap().is_empty() && encoded_bytes(&recent) <= 50_000);
        assert_eq!(recent.last().unwrap().content.as_deref().unwrap().len(), 40_000, "the newest result is kept whole");
        // A summary that fails after some shortening: the shortening is still reported, with the error.
        let mut mixed = conversation(8, 10_000, 100);
        mixed.extend(conversation(200, 300, 100).split_off(2));
        let failing = Summarizer(Default::default(), None);
        let limit = encoded_bytes(&mixed) / 8;
        let (done, error) = make_room(&failing, "m", &mut mixed, &limits(CompactionMode::Auto, limit), "test").await;
        assert_eq!(done.iter().map(|step| step.stage.as_str()).collect::<Vec<_>>(), ["trim"]);
        assert!(error.unwrap().to_string().contains("could not summarize"));
        // Too many messages is also a reason, whatever their size.
        let many = conversation(1900, 10, 10);
        assert!(over(&many, &fixed(usize::MAX), 0));
        let mut many_auto = many.clone();
        let done = make_room(&provider, "m", &mut many_auto, &limits(CompactionMode::Auto, STORAGE_BYTES), "test").await.0;
        assert_eq!(done.len(), 1);
        assert!(many_auto.len() <= MAX_TAIL_MESSAGES + 8 && !over(&many_auto, &fixed(usize::MAX), 0));
    }

    #[test]
    fn the_limit_in_use_accounts_for_tool_definitions_and_learned_caps() {
        let mut known = Limits { mode: CompactionMode::Auto, window_tokens: Some(32_000), window_source: "service", max_reply_tokens: Some(4_000), bytes_per_token: 4.0, overhead_bytes: 10_000, cap_bytes: None };
        assert_eq!(known.budget().limit_bytes, (32_000 - 4_000 - 1_600) * 4 - 10_000);
        known.cap_bytes = Some(50_000);
        assert_eq!(known.budget().limit_bytes, 50_000);
        assert_eq!(known.budget().target_bytes, 30_000);
        assert_eq!(known.describe()["source"], "service");
    }

    #[test]
    fn one_oversized_tool_result_is_shortened_with_a_visible_note() {
        assert!(shorten_result("short", 4096).is_none());
        let text = format!("START{}END", "é".repeat(50_000));
        let short = shorten_result(&text, 9_000).unwrap();
        assert!(short.len() < 9_500 && short.starts_with("START") && short.ends_with("END"));
        assert!(short.contains("CHIMERA shortened this tool result") && short.contains(&format!("of {} bytes", text.len())));
        let report = shortened_report(text.len(), short.len(), &limits(CompactionMode::Auto, 20_000));
        assert!(report.describe().starts_with("A tool result was shortened"));
    }
}
