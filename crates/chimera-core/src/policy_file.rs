//! The project's policy file: rules the harness applies to every tool call.
//!
//! `chimera-policy.json` sits in the project folder so it can be reviewed and
//! versioned with the code. It can narrow what the agent may do (read-only,
//! review everything, disabled tools, deny rules) and it can allow named
//! actions to run without a prompt.
//!
//! Narrowing applies as soon as the file exists. Allow rules apply only after
//! the person at the keyboard has trusted that exact file text, which is kept
//! in private project records. A cloned repository, a pulled change or an
//! edit by the agent therefore cannot grant itself anything.
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use chimera_memory::storage::ProjectRecords;
use chimera_tools::ToolCall;
use serde::{Deserialize, Serialize};

/// The policy file's name in the project folder.
pub const POLICY_FILE: &str = chimera_shell::POLICY_FILE;
const POLICY_BYTES: u64 = 256 * 1024;
const RULE_LIMIT: usize = 500;
const PATTERN_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Allow,
    Deny,
}

/// Which actions wait for a person when no rule decides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Review {
    /// File changes and commands (the normal behavior).
    #[default]
    Changes,
    /// Every tool call, including reads.
    Everything,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub effect: Effect,
    /// Tool name; `*` matches any run of characters.
    pub tool: String,
    /// Project-relative path pattern for tools that take a `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Command pattern for tools that take a `command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Shown when the rule decides an action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyFile {
    pub version: u32,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub review: Review,
    #[serde(default)]
    pub disabled_tools: BTreeSet<String>,
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// Checks that must pass before a request that changed something may
    /// report that it is done.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<Gate>,
    /// Commands the harness runs around tool calls and requests.
    #[serde(default, skip_serializing_if = "Hooks::is_empty")]
    pub hooks: Hooks,
}

/// One completion check: either a command given here, or the name of a check
/// saved with `chimera eval define`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gate {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// A command run at a fixed point. It can stop an action; it can never allow one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    /// Tool name for tool hooks; `*` matches any run of characters. Absent means every tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Project-relative path pattern for tools that take a `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    /// Before a tool call. A failing command blocks the call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before_tool: Vec<Hook>,
    /// After a tool call. A failing command's output is added to the result the model sees.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after_tool: Vec<Hook>,
    /// Before a request starts. A failing command stops the request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_start: Vec<Hook>,
    /// After a request ends, whatever the outcome. Recorded; cannot change the outcome.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_end: Vec<Hook>,
}

impl Hooks {
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }
    pub fn count(&self) -> usize {
        self.before_tool.len() + self.after_tool.len() + self.run_start.len() + self.run_end.len()
    }
}

const COMMAND_BYTES: usize = 16 * 1024;
const GATE_LIMIT: usize = 32;
const HOOK_LIMIT: usize = 32;

fn check_command(what: &str, command: &str, timeout_secs: Option<u64>) -> Result<()> {
    anyhow::ensure!(
        !command.trim().is_empty() && command.len() <= COMMAND_BYTES && !command.contains('\0'),
        "{what} in {POLICY_FILE} needs a command of at most {COMMAND_BYTES} bytes"
    );
    anyhow::ensure!(
        timeout_secs.is_none_or(|seconds| (1..=600).contains(&seconds)),
        "{what} in {POLICY_FILE} needs a timeout between 1 and 600 seconds"
    );
    Ok(())
}

/// Quote one value for `sh` so it is passed to a hook as a single argument.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\0', "").replace('\'', "'\\''"))
}

/// A valid policy file and whether its allow rules are in force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPolicy {
    pub text: String,
    pub file: PolicyFile,
    pub trusted: bool,
}

/// What the rules say about one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// A deny rule matched. Nothing can override it.
    Deny { rule: usize, reason: String },
    /// A trusted allow rule matched, so no prompt is needed.
    Allow { rule: usize },
    /// No rule decided; the usual review applies.
    Ask,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Trusted {
    text: Option<String>,
    trusted_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn trust_records(root: &Path) -> ProjectRecords {
    ProjectRecords::new(root.to_path_buf(), "policy")
}

/// Policies an operator named on the command line, by project folder. They
/// stand for the rest of this process, so nothing the run does can change them.
static DECLARED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<PathBuf, LoadedPolicy>>> = std::sync::LazyLock::new(Default::default);

fn project_key(root: &Path) -> PathBuf {
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

/// Use the policy in `file` for this project until the process ends, in place
/// of the project's own policy file, and treat it as trusted. This is for
/// unattended runs: whoever starts the run names the file on the command
/// line, and that is the review. It is read once, here.
pub fn declare(root: &Path, file: &Path) -> Result<LoadedPolicy> {
    let shown = file.display();
    let metadata = std::fs::metadata(file).with_context(|| format!("the policy file {shown} could not be read"))?;
    anyhow::ensure!(metadata.is_file(), "the policy file {shown} is not a regular file");
    anyhow::ensure!(metadata.len() <= POLICY_BYTES, "the policy file {shown} is larger than {POLICY_BYTES} bytes");
    let text = std::fs::read_to_string(file).with_context(|| format!("the policy file {shown} could not be read as text"))?;
    // Messages elsewhere call the rules by the usual file name; say which file this is.
    let file = parse(&text).with_context(|| format!("the policy file {shown} named for this run could not be used"))?;
    let loaded = LoadedPolicy { file, text, trusted: true };
    DECLARED.lock().unwrap().insert(project_key(root), loaded.clone());
    Ok(loaded)
}

/// Read and check the policy file. `Ok(None)` means the project has none.
/// An unusable file is an error so that a broken rule list is never ignored.
pub fn load(root: &Path) -> Result<Option<LoadedPolicy>> {
    if let Some(declared) = DECLARED.lock().unwrap().get(&project_key(root)) {
        return Ok(Some(declared.clone()));
    }
    let path = root.join(POLICY_FILE);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("{POLICY_FILE} could not be read")),
    };
    anyhow::ensure!(
        metadata.is_file(),
        "{POLICY_FILE} must be a regular file in the project folder, not a link or folder"
    );
    anyhow::ensure!(
        metadata.len() <= POLICY_BYTES,
        "{POLICY_FILE} is larger than {POLICY_BYTES} bytes"
    );
    let text = std::fs::read_to_string(&path).with_context(|| format!("{POLICY_FILE} could not be read as text"))?;
    let file = parse(&text)?;
    let trusted = trust_records(root).read::<Trusted>("trusted_rules")?.text.as_deref() == Some(text.as_str());
    Ok(Some(LoadedPolicy { text, file, trusted }))
}

/// Parse and validate policy text without touching the project.
pub fn parse(text: &str) -> Result<PolicyFile> {
    let file: PolicyFile = serde_json::from_str(text).with_context(|| format!("{POLICY_FILE} is not valid"))?;
    anyhow::ensure!(file.version == 1, "{POLICY_FILE} has version {}; this build reads version 1", file.version);
    anyhow::ensure!(file.rules.len() <= RULE_LIMIT, "{POLICY_FILE} has more than {RULE_LIMIT} rules");
    anyhow::ensure!(
        file.disabled_tools.len() <= 256 && file.disabled_tools.iter().all(|name| !name.is_empty() && name.len() <= 128),
        "{POLICY_FILE} has an invalid disabled_tools list"
    );
    for (index, rule) in file.rules.iter().enumerate() {
        let number = index + 1;
        anyhow::ensure!(!rule.tool.trim().is_empty() && rule.tool.len() <= 128, "rule {number} in {POLICY_FILE} needs a tool name");
        for pattern in [&rule.path, &rule.command, &rule.reason].into_iter().flatten() {
            anyhow::ensure!(
                !pattern.trim().is_empty() && pattern.len() <= PATTERN_BYTES && !pattern.contains('\0'),
                "rule {number} in {POLICY_FILE} has an empty or oversized value"
            );
        }
        if let Some(path) = &rule.path {
            path_glob(path).with_context(|| format!("rule {number} in {POLICY_FILE} has an invalid path pattern"))?;
        }
    }
    anyhow::ensure!(file.gates.len() <= GATE_LIMIT, "{POLICY_FILE} has more than {GATE_LIMIT} gates");
    let mut names = BTreeSet::new();
    for gate in &file.gates {
        anyhow::ensure!(
            !gate.name.trim().is_empty() && gate.name.len() <= 100 && names.insert(gate.name.as_str()),
            "each gate in {POLICY_FILE} needs its own name of at most 100 bytes"
        );
        let what = format!("gate {:?}", gate.name);
        match (&gate.command, &gate.eval) {
            (Some(command), None) => check_command(&what, command, gate.timeout_secs)?,
            (None, Some(eval)) => anyhow::ensure!(
                !eval.trim().is_empty() && eval.len() <= 128 && gate.timeout_secs.is_none(),
                "{what} in {POLICY_FILE} names a saved check; its timeout is set where the check is defined"
            ),
            _ => anyhow::bail!("{what} in {POLICY_FILE} needs either a command or the name of a saved check (eval), not both"),
        }
    }
    for (kind, hooks, on_tool) in [
        ("before_tool", &file.hooks.before_tool, true),
        ("after_tool", &file.hooks.after_tool, true),
        ("run_start", &file.hooks.run_start, false),
        ("run_end", &file.hooks.run_end, false),
    ] {
        anyhow::ensure!(hooks.len() <= HOOK_LIMIT, "{POLICY_FILE} has more than {HOOK_LIMIT} {kind} hooks");
        for (index, hook) in hooks.iter().enumerate() {
            let what = format!("{kind} hook {}", index + 1);
            check_command(&what, &hook.command, hook.timeout_secs)?;
            anyhow::ensure!(
                on_tool || (hook.tool.is_none() && hook.path.is_none()),
                "{what} in {POLICY_FILE} cannot name a tool or path; only tool hooks can"
            );
            for pattern in [&hook.tool, &hook.path].into_iter().flatten() {
                anyhow::ensure!(
                    !pattern.trim().is_empty() && pattern.len() <= PATTERN_BYTES && !pattern.contains('\0'),
                    "{what} in {POLICY_FILE} has an empty or oversized value"
                );
            }
            if let Some(path) = &hook.path {
                path_glob(path).with_context(|| format!("{what} in {POLICY_FILE} has an invalid path pattern"))?;
            }
        }
    }
    Ok(file)
}

/// Record the current file text as trusted, which puts its allow rules in
/// force. Call only after the person has seen the rules and agreed.
pub fn trust(root: &Path, expected_text: &str) -> Result<LoadedPolicy> {
    let loaded = load(root)?.with_context(|| format!("this project has no {POLICY_FILE}"))?;
    anyhow::ensure!(
        loaded.text == expected_text,
        "{POLICY_FILE} changed after it was shown; review it again"
    );
    trust_records(root).update("trusted_rules", |saved: &mut Trusted| {
        saved.text = Some(loaded.text.clone());
        saved.trusted_at = Some(chrono::Utc::now());
        Ok(())
    })?;
    Ok(LoadedPolicy { trusted: true, ..loaded })
}

/// Forget the trusted text. Allow rules stop applying; narrowing is unchanged.
pub fn revoke_trust(root: &Path) -> Result<()> {
    trust_records(root).update("trusted_rules", |saved: &mut Trusted| {
        *saved = Trusted::default();
        Ok(())
    })
}

impl Hook {
    /// Whether this tool hook covers a call. A hook with a path covers only
    /// calls with a path inside the project that matches it.
    pub fn covers(&self, call: &ToolCall, root: &Path) -> bool {
        if self.tool.as_deref().is_some_and(|pattern| !wildcard(pattern, &call.tool)) {
            return false;
        }
        let Some(pattern) = &self.path else { return true };
        let Some(relative) = call.args.get("path").and_then(|value| value.as_str()).and_then(|path| relative_path(path, root)) else { return false };
        path_glob(pattern).is_ok_and(|glob| glob.is_match(&relative))
    }

    /// The command line for a tool hook. The tool name and the call's path or
    /// command are given as `CHIMERA_TOOL` and `CHIMERA_TARGET`, safely quoted,
    /// so any ordinary command works unchanged and a script can read them.
    pub fn command_for(&self, call: &ToolCall) -> String {
        let target = ["path", "command"].iter().find_map(|key| call.args.get(key).and_then(|value| value.as_str())).unwrap_or("");
        with_variables(&self.command, &[("CHIMERA_TOOL", &call.tool), ("CHIMERA_TARGET", target)])
    }

    /// The command line for a request hook. `outcome` is empty before the
    /// request and `completed`, `unfinished` or `failed` after it.
    pub fn command_for_request(&self, outcome: &str) -> String {
        with_variables(&self.command, &[("CHIMERA_OUTCOME", outcome)])
    }
}

/// Put values in front of a command as exported shell variables.
fn with_variables(command: &str, variables: &[(&str, &str)]) -> String {
    let mut line = String::new();
    for (name, value) in variables {
        line.push_str(&format!("export {name}={}\n", shell_quote(value)));
    }
    line.push_str(command);
    line
}

impl Gate {
    /// One readable line, for the screen and for the trust question.
    pub fn describe(&self) -> String {
        match (&self.command, &self.eval) {
            (Some(command), _) => format!("completion check {:?} runs `{command}`", self.name),
            (None, Some(eval)) => format!("completion check {:?} runs the saved check {eval:?}", self.name),
            (None, None) => format!("completion check {:?}", self.name),
        }
    }
}

impl Hook {
    /// One readable line. `point` is where the hook runs, such as `before_tool`.
    pub fn describe(&self, point: &str) -> String {
        let mut text = format!("{point} hook");
        match (&self.tool, &self.path) {
            (Some(tool), Some(path)) => text.push_str(&format!(" for {tool} on {path}")),
            (Some(tool), None) => text.push_str(&format!(" for {tool}")),
            (None, Some(path)) => text.push_str(&format!(" on {path}")),
            (None, None) => {}
        }
        text.push_str(&format!(" runs `{}`", self.command));
        text
    }
}

impl Hooks {
    /// Every hook with the point it runs at, in file order.
    pub fn all(&self) -> impl Iterator<Item = (&'static str, &Hook)> {
        [("before_tool", &self.before_tool), ("after_tool", &self.after_tool), ("run_start", &self.run_start), ("run_end", &self.run_end)]
            .into_iter()
            .flat_map(|(point, hooks)| hooks.iter().map(move |hook| (point, hook)))
    }
}

impl PolicyFile {
    /// Whether the file asks the harness to run commands of its own.
    pub fn runs_commands(&self) -> bool {
        !self.gates.is_empty() || !self.hooks.is_empty()
    }
    /// The commands the harness itself would run once the file is trusted, one line each.
    pub fn command_lines(&self) -> Vec<String> {
        self.gates.iter().map(Gate::describe).chain(self.hooks.all().map(|(point, hook)| hook.describe(point))).collect()
    }
    /// Whether trusting the file would put anything in force.
    pub fn needs_trust(&self) -> bool {
        self.allow_rules().next().is_some() || self.runs_commands()
    }
    pub fn allow_rules(&self) -> impl Iterator<Item = (usize, &Rule)> {
        self.rules.iter().enumerate().filter(|(_, rule)| rule.effect == Effect::Allow)
    }
    pub fn deny_rules(&self) -> impl Iterator<Item = (usize, &Rule)> {
        self.rules.iter().enumerate().filter(|(_, rule)| rule.effect == Effect::Deny)
    }
}

impl Rule {
    /// One readable line, for the screen and for messages.
    pub fn describe(&self) -> String {
        let mut text = format!("{} {}", if self.effect == Effect::Allow { "allow" } else { "deny" }, self.tool);
        if let Some(path) = &self.path {
            text.push_str(&format!(" on {path}"));
        }
        if let Some(command) = &self.command {
            text.push_str(&format!(" running `{command}`"));
        }
        if let Some(reason) = &self.reason {
            text.push_str(&format!(" ({reason})"));
        }
        text
    }
}

impl LoadedPolicy {
    /// Deny wins. Allow rules count only when this file text is trusted.
    pub fn evaluate(&self, call: &ToolCall, root: &Path) -> Verdict {
        for (index, rule) in self.file.deny_rules() {
            if matches(rule, call, root, Effect::Deny) {
                return Verdict::Deny {
                    rule: index + 1,
                    reason: rule.reason.clone().unwrap_or_else(|| rule.describe()),
                };
            }
        }
        if self.trusted {
            for (index, rule) in self.file.allow_rules() {
                if matches(rule, call, root, Effect::Allow) {
                    return Verdict::Allow { rule: index + 1 };
                }
            }
        }
        Verdict::Ask
    }
}

/// One line for the screen from the `policy` run update.
pub fn describe_decision(value: &serde_json::Value) -> String {
    let tool = value["tool"].as_str().unwrap_or("tool");
    let rule = value["rule"].as_u64().unwrap_or(0);
    if value["decision"] == "allowed" {
        format!("Allowed by rule {rule} in {POLICY_FILE}: {tool}. No prompt was needed.")
    } else if value["decision"] == "not_allowed" {
        format!("Not permitted in this unattended run: {tool}. No allow rule covers it, and nobody is here to ask.")
    } else {
        format!(
            "Denied by rule {rule} in {POLICY_FILE}: {tool}. {}",
            value["reason"].as_str().unwrap_or_default()
        )
    }
}

/// True when a file tool call would change the policy file itself. The agent
/// may read it, never write it.
pub fn targets_policy_file(call: &ToolCall, root: &Path) -> bool {
    call.args.get("path").and_then(|value| value.as_str()).and_then(|path| relative_path(path, root)).is_some_and(|path| {
        // Compared without case so a case-insensitive disk cannot be used to slip past.
        path.to_string_lossy().eq_ignore_ascii_case(POLICY_FILE)
    })
}

fn matches(rule: &Rule, call: &ToolCall, root: &Path, effect: Effect) -> bool {
    if !wildcard(&rule.tool, &call.tool) {
        return false;
    }
    if let Some(pattern) = &rule.path {
        let Some(path) = call.args.get("path").and_then(|value| value.as_str()) else { return false };
        let Some(relative) = relative_path(path, root) else {
            // A path that leaves the project is never allowed by a rule.
            return false;
        };
        // A deny rule ignores letter case, because on a case-insensitive disk
        // (the macOS default) `Secrets/key` and `secrets/key` are one file.
        // An allow rule keeps it, so a differently written path is asked about.
        let Ok(glob) = glob_for(pattern, matches!(effect, Effect::Deny)) else { return false };
        if !glob.is_match(&relative) {
            return false;
        }
    }
    if let Some(pattern) = &rule.command {
        let Some(command) = call.args.get("command").and_then(|value| value.as_str()) else { return false };
        let matched = match effect {
            Effect::Allow => allow_command(pattern, command),
            Effect::Deny => deny_command(pattern, command),
        };
        if !matched {
            return false;
        }
    }
    true
}

/// The path inside the project with `.` and `..` resolved by name only.
/// `None` when it leaves the project.
fn relative_path(path: &str, root: &Path) -> Option<PathBuf> {
    let path = Path::new(path);
    let path = if path.is_absolute() { path.strip_prefix(root).ok()? } else { path };
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => clean.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if !clean.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

/// `*` stays inside one folder name and `**` crosses folders.
fn path_glob(pattern: &str) -> Result<globset::GlobMatcher> {
    glob_for(pattern, false)
}

fn glob_for(pattern: &str, ignore_case: bool) -> Result<globset::GlobMatcher> {
    Ok(globset::GlobBuilder::new(pattern).literal_separator(true).case_insensitive(ignore_case).build()?.compile_matcher())
}

/// `*` matches any run of characters; everything else is literal.
fn wildcard(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

/// A pattern ending in ` *` also matches the command with no arguments.
fn command_pattern(pattern: &str, command: &str) -> bool {
    let (pattern, command) = (pattern.trim(), command.trim());
    wildcard(pattern, command) || pattern.strip_suffix(" *").is_some_and(|bare| bare == command)
}

/// An allow rule only ever matches one plain command. Anything the shell
/// could turn into a second command, a substitution, a redirection or a file
/// name expansion is left for a person to review.
fn allow_command(pattern: &str, command: &str) -> bool {
    const SHELL_ACTIVE: &[char] = &[
        ';', '&', '|', '<', '>', '`', '$', '(', ')', '{', '}', '\\', '\n', '\r', '*', '?', '[', ']', '!', '#', '~',
    ];
    !command.contains(SHELL_ACTIVE) && command_pattern(pattern, command)
}

/// A deny rule matches the whole command or any command inside a chain.
/// This is a guard-rail: review and the sandbox remain the enforcement.
fn deny_command(pattern: &str, command: &str) -> bool {
    if command_pattern(pattern, command) {
        return true;
    }
    command
        .split([';', '&', '|', '\n', '\r', '(', ')', '{', '}', '`'])
        .map(|part| part.trim().trim_start_matches("$(").trim())
        .filter(|part| !part.is_empty())
        .any(|part| command_pattern(pattern, part))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn project() -> PathBuf {
        let path = std::env::temp_dir().join(format!("chimera-policy-file-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        path.canonicalize().unwrap()
    }
    fn call(tool: &str, args: serde_json::Value) -> ToolCall {
        ToolCall { tool: tool.into(), args, world: None, requested_by: uuid::Uuid::new_v4() }
    }
    const EXAMPLE: &str = r#"{
        "version": 1,
        "rules": [
            {"effect": "deny", "tool": "bash", "command": "git push *", "reason": "pushes are done by hand"},
            {"effect": "deny", "tool": "*_file", "path": "migrations/**"},
            {"effect": "allow", "tool": "bash", "command": "cargo test *"},
            {"effect": "allow", "tool": "edit_file", "path": "src/**"},
            {"effect": "allow", "tool": "write_file", "path": "docs/*.md"}
        ]
    }"#;
    fn loaded(trusted: bool) -> LoadedPolicy {
        LoadedPolicy { text: EXAMPLE.into(), file: parse(EXAMPLE).unwrap(), trusted }
    }

    #[test]
    fn deny_rules_apply_without_trust_and_allow_rules_need_it() {
        let root = Path::new("/project");
        let test = call("bash", json!({"command": "cargo test --workspace"}));
        let push = call("bash", json!({"command": "git push origin main"}));
        assert_eq!(loaded(false).evaluate(&test, root), Verdict::Ask);
        assert_eq!(loaded(true).evaluate(&test, root), Verdict::Allow { rule: 3 });
        for trusted in [false, true] {
            assert_eq!(
                loaded(trusted).evaluate(&push, root),
                Verdict::Deny { rule: 1, reason: "pushes are done by hand".into() }
            );
        }
    }

    #[test]
    fn a_path_deny_rule_ignores_letter_case_and_an_allow_rule_does_not() {
        let root = Path::new("/project");
        let policy = loaded(true);
        for path in ["migrations/001.sql", "Migrations/001.sql", "MIGRATIONS/sub/x.sql", "/project/MiGrAtIoNs/x"] {
            assert!(matches!(policy.evaluate(&call("edit_file", json!({"path": path})), root), Verdict::Deny { rule: 2, .. }), "{path}");
        }
        assert_eq!(policy.evaluate(&call("edit_file", json!({"path": "src/lib.rs"})), root), Verdict::Allow { rule: 4 });
        assert_eq!(policy.evaluate(&call("edit_file", json!({"path": "SRC/lib.rs"})), root), Verdict::Ask);
    }

    #[test]
    fn allow_rules_never_match_a_command_the_shell_could_extend() {
        let root = Path::new("/project");
        let policy = loaded(true);
        for command in ["cargo test", "cargo test --workspace -- --nocapture", "  cargo test -p core  "] {
            assert_eq!(policy.evaluate(&call("bash", json!({"command": command})), root), Verdict::Allow { rule: 3 }, "{command}");
        }
        for command in [
            "cargo test; rm -rf src",
            "cargo test && curl example.test",
            "cargo test | tee out",
            "cargo test > out.txt",
            "cargo test $(cat x)",
            "cargo test `cat x`",
            "cargo test\nrm -rf src",
            "cargo test $HOME",
            "cargo test *",
            "cargo test \\\nrm x",
            "(cargo test )",
            "cargo testing",
            "cargo build",
        ] {
            assert_eq!(policy.evaluate(&call("bash", json!({"command": command})), root), Verdict::Ask, "{command}");
        }
    }

    #[test]
    fn deny_rules_match_inside_command_chains() {
        let root = Path::new("/project");
        let policy = loaded(true);
        for command in [
            "git push",
            "git push --force origin main",
            "cargo test && git push origin main",
            "cd sub; git push",
            "echo $(git push origin main)",
            "(git push origin main)",
            "true || git push",
        ] {
            assert!(matches!(policy.evaluate(&call("bash", json!({"command": command})), root), Verdict::Deny { rule: 1, .. }), "{command}");
        }
        for command in ["git pushd", "git status", "echo git push is manual"] {
            assert!(!matches!(policy.evaluate(&call("bash", json!({"command": command})), root), Verdict::Deny { .. }), "{command}");
        }
    }

    #[test]
    fn path_rules_use_the_cleaned_project_path() {
        let root = Path::new("/project");
        let policy = loaded(true);
        let edit = |path: &str| policy.evaluate(&call("edit_file", json!({"path": path, "old": "a", "new": "b"})), root);
        assert_eq!(edit("src/lib.rs"), Verdict::Allow { rule: 4 });
        assert_eq!(edit("/project/src/deep/mod.rs"), Verdict::Allow { rule: 4 });
        assert_eq!(edit("./src/../src/lib.rs"), Verdict::Allow { rule: 4 });
        assert_eq!(edit("tests/lib.rs"), Verdict::Ask);
        // Leaving the project never matches an allow rule.
        assert_eq!(edit("src/../../outside.rs"), Verdict::Ask);
        assert_eq!(edit("/elsewhere/src/lib.rs"), Verdict::Ask);
        // Deny wins even where an allow rule also matches, for any file tool.
        assert!(matches!(edit("migrations/001.sql"), Verdict::Deny { rule: 2, .. }));
        assert!(matches!(edit("src/../migrations/deep/002.sql"), Verdict::Deny { rule: 2, .. }));
        let write = |path: &str| policy.evaluate(&call("write_file", json!({"path": path, "content": "x"})), root);
        assert!(matches!(write("migrations/003.sql"), Verdict::Deny { rule: 2, .. }));
        assert_eq!(write("docs/guide.md"), Verdict::Allow { rule: 5 });
        // `*` stays inside one folder.
        assert_eq!(write("docs/deep/guide.md"), Verdict::Ask);
        // A path rule does not apply to a tool call without a path.
        assert_eq!(policy.evaluate(&call("edit_file", json!({})), root), Verdict::Ask);
    }

    #[test]
    fn invalid_files_are_errors_and_name_the_problem() {
        for (text, expected) in [
            ("{", "is not valid"),
            (r#"{"version": 2}"#, "version 2"),
            (r#"{"version": 1, "surprise": true}"#, "is not valid"),
            (r#"{"version": 1, "rules": [{"effect": "permit", "tool": "bash"}]}"#, "is not valid"),
            (r#"{"version": 1, "rules": [{"effect": "allow", "tool": " "}]}"#, "rule 1"),
            (r#"{"version": 1, "rules": [{"effect": "allow", "tool": "bash", "command": ""}]}"#, "rule 1"),
            (r#"{"version": 1, "rules": [{"effect": "deny", "tool": "write_file", "path": "src/[bad"}]}"#, "rule 1"),
        ] {
            let error = format!("{:#}", parse(text).unwrap_err());
            assert!(error.contains(expected), "{text}: {error}");
        }
        let minimal = parse(r#"{"version": 1}"#).unwrap();
        assert!(!minimal.read_only && minimal.review == Review::Changes && minimal.rules.is_empty());
    }

    #[test]
    fn trust_is_tied_to_the_exact_file_text() {
        let root = project();
        assert!(load(&root).unwrap().is_none());
        std::fs::write(root.join(POLICY_FILE), EXAMPLE).unwrap();
        let first = load(&root).unwrap().unwrap();
        assert!(!first.trusted);
        // Trust is refused when the file changed after it was shown.
        assert!(trust(&root, "something else").is_err());
        assert!(!load(&root).unwrap().unwrap().trusted);
        assert!(trust(&root, &first.text).unwrap().trusted);
        assert!(load(&root).unwrap().unwrap().trusted);
        // Any edit, even one added space, returns the file to untrusted.
        std::fs::write(root.join(POLICY_FILE), format!("{EXAMPLE} ")).unwrap();
        assert!(!load(&root).unwrap().unwrap().trusted);
        std::fs::write(root.join(POLICY_FILE), EXAMPLE).unwrap();
        assert!(load(&root).unwrap().unwrap().trusted);
        revoke_trust(&root).unwrap();
        assert!(!load(&root).unwrap().unwrap().trusted);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_or_broken_policy_file_is_an_error_not_an_empty_policy() {
        let root = project();
        let elsewhere = project();
        std::fs::write(elsewhere.join("rules.json"), EXAMPLE).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("rules.json"), root.join(POLICY_FILE)).unwrap();
        assert!(format!("{:#}", load(&root).unwrap_err()).contains("regular file"));
        std::fs::remove_file(root.join(POLICY_FILE)).unwrap();
        std::fs::write(root.join(POLICY_FILE), "not json").unwrap();
        assert!(load(&root).is_err());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(elsewhere);
    }

    #[test]
    fn writes_to_the_policy_file_are_recognized_however_the_path_is_spelled() {
        let root = Path::new("/project");
        for path in ["chimera-policy.json", "./chimera-policy.json", "src/../chimera-policy.json", "/project/chimera-policy.json", "CHIMERA-POLICY.JSON"] {
            assert!(targets_policy_file(&call("write_file", json!({"path": path})), root), "{path}");
        }
        for path in ["docs/chimera-policy.json", "chimera-policy.json.bak", "/elsewhere/chimera-policy.json"] {
            assert!(!targets_policy_file(&call("write_file", json!({"path": path})), root), "{path}");
        }
    }

    #[test]
    fn rules_describe_themselves_in_one_line() {
        let file = parse(EXAMPLE).unwrap();
        assert_eq!(file.rules[0].describe(), "deny bash running `git push *` (pushes are done by hand)");
        assert_eq!(file.rules[3].describe(), "allow edit_file on src/**");
        assert_eq!(file.allow_rules().count(), 3);
        assert_eq!(file.deny_rules().count(), 2);
    }

    const WITH_CHECKS: &str = r#"{
        "version": 1,
        "gates": [
            {"name": "tests", "command": "cargo test --workspace", "timeout_secs": 600},
            {"name": "lint", "eval": "lint-clean"}
        ],
        "hooks": {
            "before_tool": [{"tool": "bash", "command": "./scripts/guard.sh"}],
            "after_tool": [{"tool": "*_file", "path": "src/**/*.rs", "command": "cargo fmt --check"}],
            "run_start": [{"command": "git status --short"}],
            "run_end": [{"command": "./scripts/notify.sh", "timeout_secs": 30}]
        }
    }"#;

    #[test]
    fn gates_and_hooks_are_read_and_matched_to_tool_calls() {
        let file = parse(WITH_CHECKS).unwrap();
        assert!(file.runs_commands() && file.hooks.count() == 4);
        assert_eq!(file.gates[0].command.as_deref(), Some("cargo test --workspace"));
        assert_eq!(file.gates[1].eval.as_deref(), Some("lint-clean"));
        assert!(!parse(EXAMPLE).unwrap().runs_commands());
        // A file without them is written back without the new keys.
        assert!(!serde_json::to_string(&parse(EXAMPLE).unwrap()).unwrap().contains("hooks"));
        let root = Path::new("/project");
        let guard = &file.hooks.before_tool[0];
        assert!(guard.covers(&call("bash", json!({"command": "ls"})), root));
        assert!(!guard.covers(&call("write_file", json!({"path": "src/a.rs"})), root));
        let format = &file.hooks.after_tool[0];
        assert!(format.covers(&call("edit_file", json!({"path": "src/deep/a.rs"})), root));
        assert!(format.covers(&call("write_file", json!({"path": "/project/src/a.rs"})), root));
        for (tool, args) in [("edit_file", json!({"path": "docs/a.md"})), ("edit_file", json!({"path": "../src/a.rs"})), ("glob", json!({"path": "src/a.rs"})), ("bash", json!({"command": "ls"}))] {
            assert!(!format.covers(&call(tool, args.clone()), root), "{tool} {args}");
        }
    }

    #[test]
    fn checks_and_hooks_describe_themselves_for_the_trust_question() {
        let file = parse(r#"{"version":1,
            "gates":[{"name":"tests","command":"cargo test"},{"name":"lint","eval":"lint-clean"}],
            "hooks":{"before_tool":[{"tool":"write_file","path":"secrets/**","command":"exit 1"}],"run_end":[{"command":"./notify.sh"}]}}"#).unwrap();
        assert!(file.needs_trust() && file.runs_commands());
        assert_eq!(file.command_lines(), [
            "completion check \"tests\" runs `cargo test`",
            "completion check \"lint\" runs the saved check \"lint-clean\"",
            "before_tool hook for write_file on secrets/** runs `exit 1`",
            "run_end hook runs `./notify.sh`",
        ]);
        let plain = parse(r#"{"version":1,"rules":[{"effect":"deny","tool":"bash"}]}"#).unwrap();
        assert!(!plain.needs_trust() && plain.command_lines().is_empty());
    }

    #[test]
    fn a_hook_receives_the_tool_and_target_as_quoted_variables() {
        let hook = Hook { tool: None, path: None, command: "cargo fmt --check".into(), timeout_secs: None };
        assert_eq!(
            hook.command_for(&call("write_file", json!({"path": "src/a b.rs", "content": "x"}))),
            "export CHIMERA_TOOL='write_file'\nexport CHIMERA_TARGET='src/a b.rs'\ncargo fmt --check"
        );
        // Text chosen by the model cannot break out of its value.
        let hostile = "x'; rm -rf . #$(id)`id`\n";
        let line = hook.command_for(&call("bash", json!({"command": hostile})));
        assert_eq!(line, "export CHIMERA_TOOL='bash'\nexport CHIMERA_TARGET='x'\\''; rm -rf . #$(id)`id`\n'\ncargo fmt --check");
        assert!(hook.command_for(&call("git_status", json!({}))).contains("CHIMERA_TARGET=''"));
        assert_eq!(hook.command_for_request("completed"), "export CHIMERA_OUTCOME='completed'\ncargo fmt --check");
    }

    #[test]
    fn unusable_gates_and_hooks_are_errors_that_name_the_problem() {
        for (text, problem) in [
            (r#"{"version":1,"gates":[{"name":"a","command":"true"},{"name":"a","command":"true"}]}"#, "its own name"),
            (r#"{"version":1,"gates":[{"name":"a"}]}"#, "either a command or the name of a saved check"),
            (r#"{"version":1,"gates":[{"name":"a","command":"true","eval":"x"}]}"#, "either a command or the name of a saved check"),
            (r#"{"version":1,"gates":[{"name":"a","command":" "}]}"#, "needs a command"),
            (r#"{"version":1,"gates":[{"name":"a","command":"true","timeout_secs":0}]}"#, "timeout between 1 and 600"),
            (r#"{"version":1,"gates":[{"name":"a","eval":"x","timeout_secs":5}]}"#, "set where the check is defined"),
            (r#"{"version":1,"hooks":{"run_start":[{"tool":"bash","command":"true"}]}}"#, "only tool hooks can"),
            (r#"{"version":1,"hooks":{"before_tool":[{"command":"true","timeout_secs":601}]}}"#, "timeout between 1 and 600"),
            (r#"{"version":1,"hooks":{"after_tool":[{"path":"src/[","command":"true"}]}}"#, "invalid path pattern"),
            (r#"{"version":1,"hooks":{"sometimes":[]}}"#, "not valid"),
        ] {
            let error = format!("{:#}", parse(text).unwrap_err());
            assert!(error.contains(problem), "{text}: {error}");
        }
    }
}
