//! Commands the project's policy file asks the harness to run: hooks around
//! tool calls and requests, and the checks that decide whether a request may
//! report that it is done. The model cannot skip or answer for any of them.
//!
//! Every command runs through the same sandboxed shell tool the model uses,
//! and only when the policy file's exact text has been trusted by the person.
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use anyhow::{Context, Result};
use chimera_eval::{CheckOutput, CheckRunner, EvalRequest, EvalTarget, Evaluator, FileEvaluator, GraderSpec};
use chimera_session::{FileSessionStore, SessionEvent, SessionStore};
use chimera_tools::{ToolCall, ToolResult, ToolRouter};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::agent::{CompletionGate, GateOutcome};
use crate::policy_file::{self, Hook, LoadedPolicy, POLICY_FILE};
use crate::runtime::RunEvent;

const HOOK_TIMEOUT_SECS: u64 = 60;
const GATE_TIMEOUT_SECS: u64 = 300;
/// How much of a command's output is shown to the model or kept in an event.
const OUTPUT_TAIL_BYTES: usize = 4_000;
const FEEDBACK_BYTES: usize = 12_000;

/// The end of `text`, cut on a character boundary.
fn tail(text: &str, limit: usize) -> String {
    let text = text.trim_end();
    if text.len() <= limit {
        return text.to_string();
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("[earlier output left out]\n{}", &text[start..])
}

fn output_text(output: &CheckOutput) -> String {
    let mut text = tail(&output.stdout, OUTPUT_TAIL_BYTES);
    let errors = tail(&output.stderr, OUTPUT_TAIL_BYTES);
    if !errors.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&errors);
    }
    text
}

/// One line for the screen about a `hook` or `gate` event, when it is worth showing.
/// Hooks that pass are recorded but not announced.
pub fn describe(kind: &str, value: &Value) -> Option<String> {
    if let Some(notice) = value["notice"].as_str() {
        return Some(notice.to_string());
    }
    match kind {
        "hook" if value["passed"] == false => Some(format!(
            "Hook {} {} (`{}`) {}.",
            value["point"].as_str().unwrap_or(""),
            value["hook"],
            value["command"].as_str().unwrap_or(""),
            match (value["error"].as_str(), value["timed_out"] == true) {
                (Some(error), _) => format!("could not be run: {error}"),
                (None, true) => "timed out".into(),
                (None, false) => format!("failed with exit code {}", value["exit_code"]),
            }
        )),
        "gate" if value["passed"] == true => Some(format!(
            "Completion checks passed ({}).",
            value["checks"].as_array().map_or(0, Vec::len)
        )),
        "gate" if value["passed"] == false => {
            let names: Vec<_> = value["checks"].as_array().into_iter().flatten()
                .filter(|check| check["passed"] == false)
                .filter_map(|check| check["gate"].as_str()).collect();
            let attempt = value["attempt"].as_u64().unwrap_or(0);
            Some(format!(
                "Completion check failed: {} (attempt {attempt} of {}). {}",
                names.join(", "),
                crate::agent::MAX_GATE_ATTEMPTS,
                if attempt as usize >= crate::agent::MAX_GATE_ATTEMPTS { "The request is unfinished." } else { "The model was told to fix the cause." }
            ))
        }
        _ => None,
    }
}

fn failed(output: &CheckOutput) -> bool {
    output.exit_code != 0 || output.timed_out
}

/// Runs the policy file's commands in the sandboxed shell tool.
pub(crate) struct Commands {
    pub inner: Arc<dyn ToolRouter>,
    pub root: PathBuf,
}

impl Commands {
    /// Why commands cannot run right now, if they cannot. Plan mode and a
    /// disabled shell tool are the person's own settings and are respected.
    async fn unavailable(&self) -> Option<String> {
        if let Err(error) = crate::approval::PolicyStore::new(self.root.clone()).check("bash", false) {
            return Some(format!("{error:#}"));
        }
        match self.inner.list().await {
            Ok(tools) if tools.iter().any(|tool| tool.name == "bash") => None,
            Ok(_) => Some("the shell tool is not available in this mode".into()),
            Err(error) => Some(format!("{error:#}")),
        }
    }

    async fn run(&self, command: &str, timeout_secs: u64) -> Result<CheckOutput> {
        crate::approval::PolicyStore::new(self.root.clone()).check("bash", false)?;
        let call = self.inner.bind_call(ToolCall {
            tool: "bash".into(),
            args: json!({"command": command, "timeout_secs": timeout_secs}),
            world: None,
            requested_by: Uuid::new_v4(),
        }).await?;
        // The person trusted this exact command when they trusted the file.
        if self.inner.approval_required(&call).await? {
            self.inner.approve_once(&call).await?;
        }
        let result = self.inner.call(call).await?;
        Ok(CheckOutput {
            exit_code: result.output["exit_code"].as_i64().unwrap_or(if result.ok { 0 } else { 1 }) as i32,
            stdout: result.output["stdout"].as_str().unwrap_or("").into(),
            stderr: result.output["stderr"].as_str().or_else(|| result.output["error"].as_str()).unwrap_or("").into(),
            timed_out: result.output["timed_out"].as_bool().unwrap_or(false),
        })
    }
}

#[async_trait::async_trait]
impl CheckRunner for Commands {
    async fn run(&self, command: &str, cwd: &Path, timeout_secs: u64) -> Result<CheckOutput> {
        anyhow::ensure!(cwd.canonicalize()? == self.root.canonicalize()?, "check belongs to another project");
        Commands::run(self, command, timeout_secs).await
    }
}

/// Runs hooks and records what each one did.
pub(crate) struct HookRunner {
    pub commands: Arc<Commands>,
    pub store: Arc<FileSessionStore>,
    pub session: Uuid,
    pub events: mpsc::Sender<RunEvent>,
    /// The "hooks are not running" notice is shown once per request.
    pub noticed: AtomicBool,
}

impl HookRunner {
    async fn record(&self, payload: Value) -> Result<()> {
        self.store.append_event(self.session, SessionEvent::Custom { key: "hook".into(), payload: payload.clone() }).await?;
        let _ = self.events.send(RunEvent::Update { kind: "hook".into(), value: payload }).await;
        Ok(())
    }

    async fn notice(&self, text: String) {
        if self.noticed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Err(error) = self.record(json!({"notice": text})).await {
            tracing::error!("could not record a hook notice: {error:#}");
        }
    }

    /// Whether hooks may run. When they may not, the reason is shown once.
    async fn ready(&self, loaded: &LoadedPolicy) -> bool {
        if !loaded.trusted {
            self.notice(format!("{POLICY_FILE} lists hooks, but the file is not trusted, so they are not running. Run `chimera policy trust` to review and trust it.")).await;
            return false;
        }
        if let Some(reason) = self.commands.unavailable().await {
            self.notice(format!("Hooks in {POLICY_FILE} are not running: {reason}")).await;
            return false;
        }
        true
    }

    /// Run one hook. `Err` means it could not be run at all.
    async fn run_one(&self, point: &str, number: usize, hook: &Hook, line: String, about: Value) -> Result<CheckOutput> {
        let result = self.commands.run(&line, hook.timeout_secs.unwrap_or(HOOK_TIMEOUT_SECS)).await;
        let mut payload = json!({"point": point, "hook": number, "command": hook.command, "about": about});
        match &result {
            Ok(output) => {
                payload["exit_code"] = json!(output.exit_code);
                payload["timed_out"] = json!(output.timed_out);
                payload["passed"] = json!(!failed(output));
                payload["output"] = json!(output_text(output));
            }
            Err(error) => {
                payload["passed"] = json!(false);
                payload["error"] = json!(format!("{error:#}"));
            }
        }
        self.record(payload).await?;
        result
    }

    /// Before a tool call. A failing hook blocks the call; a hook can never allow one.
    pub async fn before_tool(&self, loaded: &LoadedPolicy, call: &ToolCall) -> Result<()> {
        let covering: Vec<_> = loaded.file.hooks.before_tool.iter().enumerate().filter(|(_, hook)| hook.covers(call, &self.commands.root)).collect();
        if covering.is_empty() {
            return Ok(());
        }
        // A guard that cannot be trusted to run must not be silently skipped.
        anyhow::ensure!(loaded.trusted,
            "a before_tool hook in {POLICY_FILE} guards this action, but the file is not trusted, so the hook cannot run. Run `chimera policy trust` to review and trust it.");
        if let Some(reason) = self.commands.unavailable().await {
            anyhow::bail!("a before_tool hook in {POLICY_FILE} guards this action, but hooks cannot run ({reason}), so the action was not taken");
        }
        for (index, hook) in covering {
            let about = json!({"tool": call.tool});
            let output = self.run_one("before_tool", index + 1, hook, hook.command_for(call), about).await
                .with_context(|| format!("before_tool hook {} in {POLICY_FILE} could not be run, so the action was not taken", index + 1))?;
            anyhow::ensure!(!failed(&output), "blocked by before_tool hook {} in {POLICY_FILE} (`{}`{}):\n{}",
                index + 1, hook.command, if output.timed_out { ", timed out".into() } else { format!(", exit {}", output.exit_code) }, output_text(&output));
        }
        Ok(())
    }

    /// After a tool call. A failing hook's output is added to what the model sees.
    pub async fn after_tool(&self, loaded: &LoadedPolicy, call: &ToolCall, result: &mut ToolResult) {
        let covering: Vec<_> = loaded.file.hooks.after_tool.iter().enumerate().filter(|(_, hook)| hook.covers(call, &self.commands.root)).collect();
        if covering.is_empty() || !self.ready(loaded).await {
            return;
        }
        let mut notes = Vec::new();
        for (index, hook) in covering {
            match self.run_one("after_tool", index + 1, hook, hook.command_for(call), json!({"tool": call.tool})).await {
                Ok(output) if failed(&output) => notes.push(json!({"hook": index + 1, "command": hook.command, "exit_code": output.exit_code, "timed_out": output.timed_out, "output": output_text(&output)})),
                Ok(_) => {}
                Err(error) => notes.push(json!({"hook": index + 1, "command": hook.command, "error": format!("{error:#}")})),
            }
        }
        if notes.is_empty() {
            return;
        }
        if !result.output.is_object() {
            result.output = json!({"output": result.output.take()});
        }
        result.output["after_tool_hooks_failed"] = json!(notes);
    }

    /// Before a request. A failing hook stops the request before the model is asked.
    pub async fn run_start(&self, loaded: &LoadedPolicy) -> Result<()> {
        if loaded.file.hooks.run_start.is_empty() || !self.ready(loaded).await {
            return Ok(());
        }
        for (index, hook) in loaded.file.hooks.run_start.iter().enumerate() {
            let output = self.run_one("run_start", index + 1, hook, hook.command_for_request(""), Value::Null).await
                .with_context(|| format!("run_start hook {} in {POLICY_FILE} could not be run", index + 1))?;
            anyhow::ensure!(!failed(&output), "run_start hook {} in {POLICY_FILE} (`{}`) failed, so the request was not started:\n{}",
                index + 1, hook.command, output_text(&output));
        }
        Ok(())
    }

    /// After a request, whatever happened. Recorded; it cannot change the outcome.
    pub async fn run_end(&self, root: &Path, outcome: &str) {
        let loaded = match policy_file::load(root) {
            Ok(Some(loaded)) if !loaded.file.hooks.run_end.is_empty() => loaded,
            _ => return,
        };
        if !self.ready(&loaded).await {
            return;
        }
        for (index, hook) in loaded.file.hooks.run_end.iter().enumerate() {
            if let Err(error) = self.run_one("run_end", index + 1, hook, hook.command_for_request(outcome), json!({"outcome": outcome})).await {
                tracing::error!("run_end hook {} could not be run: {error:#}", index + 1);
            }
        }
    }
}

/// The project's completion checks, run when the model says it is done.
pub(crate) struct ProjectGate {
    pub commands: Arc<Commands>,
    pub store: Arc<FileSessionStore>,
    pub session: Uuid,
    pub events: mpsc::Sender<RunEvent>,
    /// Set once a tool that can change something has succeeded in this request.
    pub changed: Arc<AtomicBool>,
}

impl ProjectGate {
    async fn record(&self, payload: Value) -> Result<()> {
        self.store.append_event(self.session, SessionEvent::Custom { key: "gate".into(), payload: payload.clone() }).await?;
        let _ = self.events.send(RunEvent::Update { kind: "gate".into(), value: payload }).await;
        Ok(())
    }
}

#[async_trait::async_trait]
impl CompletionGate for ProjectGate {
    async fn check(&self, attempt: usize) -> Result<GateOutcome> {
        let root = &self.commands.root;
        // Read again each time, so an edited or newly trusted file applies at once.
        let Some(loaded) = policy_file::load(root)? else { return Ok(GateOutcome::Passed) };
        if loaded.file.gates.is_empty() {
            return Ok(GateOutcome::Passed);
        }
        if !self.changed.load(Ordering::SeqCst) {
            // A request that only read things has nothing to check.
            self.record(json!({"attempt": attempt, "skipped": "nothing was changed in this request"})).await?;
            return Ok(GateOutcome::Passed);
        }
        anyhow::ensure!(loaded.trusted,
            "{POLICY_FILE} lists completion checks, but the file is not trusted, so they cannot run. Run `chimera policy trust` to review and trust it, then ask again");
        if let Some(reason) = self.commands.unavailable().await {
            anyhow::bail!("the shell tool that runs the completion checks is unavailable: {reason}");
        }
        let evaluator = FileEvaluator::new(root.clone(), self.commands.clone() as Arc<dyn CheckRunner>);
        let mut checks = Vec::new();
        let mut feedback = String::new();
        for gate in &loaded.file.gates {
            let report = match (&gate.command, &gate.eval) {
                (Some(command), _) => evaluator.grade(EvalRequest {
                    name: format!("gate: {}", gate.name),
                    target: EvalTarget::Session { session_id: self.session },
                    graders: vec![GraderSpec { name: gate.name.clone(), config: json!({"command": command, "timeout_secs": gate.timeout_secs.unwrap_or(GATE_TIMEOUT_SECS)}) }],
                }).await,
                (None, Some(name)) => evaluator.run_named(name).await,
                (None, None) => anyhow::bail!("gate {:?} has nothing to run", gate.name),
            }.with_context(|| format!("completion check {:?} could not be run", gate.name))?;
            for grade in &report.grades {
                checks.push(json!({"gate": gate.name, "check": grade.grader, "passed": grade.passed, "details": grade.details,
                    "command": grade.evidence["command"], "exit_code": grade.evidence["exit_code"]}));
                if grade.passed {
                    continue;
                }
                let mut entry = format!("Check {:?} failed: {}.\nCommand: {}\n", gate.name, grade.details, grade.evidence["command"].as_str().unwrap_or(""));
                for stream in ["stdout", "stderr", "error"] {
                    let text = tail(grade.evidence[stream].as_str().unwrap_or(""), OUTPUT_TAIL_BYTES);
                    if !text.is_empty() {
                        entry.push_str(&format!("{stream}:\n{text}\n"));
                    }
                }
                if feedback.len() + entry.len() <= FEEDBACK_BYTES {
                    feedback.push_str(&entry);
                } else {
                    feedback.push_str(&format!("Check {:?} also failed; its output was left out to save room.\n", gate.name));
                }
            }
        }
        let passed = checks.iter().all(|check| check["passed"] == true);
        self.record(json!({"attempt": attempt, "passed": passed, "checks": checks})).await?;
        Ok(if passed { GateOutcome::Passed } else { GateOutcome::Failed { feedback } })
    }
}
