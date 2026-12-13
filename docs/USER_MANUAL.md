# CHIMERA user manual

Reviewed 14 October 2026. Updated 13 December 2026.

[README](../README.md) · [Quick start](QUICKSTART.md) · [Commands sheet](COMMANDS.md)

CHIMERA brings a language model into your project terminal. You supply the model connection and the request. CHIMERA supplies the tools, saved conversations, and action review. This manual describes the build after 0.1.0-beta, on macOS and Linux.

## Contents

- [Install and open](#install-and-open)
- [Model settings](#model-settings)
- [Working in chat](#working-in-chat)
- [Approvals and permissions](#approvals-and-permissions)
- [Save, resume, and recover](#save-resume-and-recover)
- [Tools, teams, and command environments](#tools-teams-and-command-environments)
- [Memory, workflows, and checks](#memory-workflows-and-checks)
- [Background work](#background-work)
- [Optional connections](#optional-connections)
- [When something goes wrong](#when-something-goes-wrong)
- [Private data and maintenance](#private-data-and-maintenance)

## Install and open

Use an existing installation with `chimera --version`. To build from source, install Rust and Cargo first. The current build uses Rust 1.98. From the repository:

```sh
cargo build --locked --release -p chimera-cli
./target/release/chimera --version
./target/release/chimera --help
```

The executable is `target/release/chimera`. Use its full path if you have not installed it. In this manual, `chimera` stands for that path or your installed command.

Run it from the project you want to work on:

```sh
cd /path/to/your/project
chimera init
chimera tui
```

Replace the example project path. Settings normally live in `~/.chimera/config.json`. `init` creates a missing settings file and preserves an existing one. It does not install or start a model service.

An interactive screen can remain open while you fix missing settings. `/connect` (also `/setup` or F2) opens guided provider setup; `/reload` reads saved settings again. Ordinary `run` and `plan` commands require valid model settings before starting work.

### Linux

Install Bubblewrap before you use CHIMERA on Linux, for example `sudo apt install bubblewrap` on Debian and Ubuntu. CHIMERA runs every shell command inside it. If Bubblewrap is missing, or the system will not let it create a sandbox, no command is started and the message says which of the two happened. Some systems block the unprivileged user namespaces Bubblewrap needs; the project's own Linux tests run on Ubuntu with `kernel.apparmor_restrict_unprivileged_userns` set to `0`.

A sandboxed command on Linux sees only the system's program folders (read-only), your project, and an installed Rust toolchain. It has no network, cannot see other processes, and gets none of your environment. In PLAN mode and read-only command environments the project is mounted read-only and nothing is writable.

The same names are protected as on macOS. `.env`, `.env.*`, `.ssh`, `.aws`, `.codex`, `.supercache` and `.chimera` are replaced by unreadable placeholders at any depth, and `.git` and `.agents` cannot be written. Three things differ from macOS:

- Protection covers the files and folders that exist when the command starts. A command can create a new file with a protected name, for example a new `.env`; on macOS that is refused.
- An approved command can delete or rename ordinary project files. On macOS the sandbox refuses deletion.
- A project with more than one million files is refused, because every entry is checked for protected names before each command.

A protected name that is a link to somewhere else inside the project, for example `.env` linking to `config/values`, stops every command with a message, because the sandbox cannot protect the file it leads to. Remove or replace the link. A link that leads outside the project is covered by the placeholder as usual. In a linked Git worktree the main repository's Git folders are mounted read-only, so `git status` and `git diff` work.

Two empty placeholders are kept in `~/.chimera/sandbox/`. Release archives are built for macOS only, so build from source on Linux.

### Installing a local release package

If you have a CHIMERA package containing `release.json`, `SHA256SUMS`, and `install.py`, use its bundled installer. From the unpacked package folder:

```sh
python3 install.py install --package . --prefix "$HOME/.local"
python3 install.py status --prefix "$HOME/.local"
```

Put `$HOME/.local/bin` on your shell's command search path if needed. Use `update` in place of `install` for an existing managed installation. The installer verifies the package and preserves replaced files. See the package's `PACKAGE.md` for its machine type and details. Do not point this command at the source repository as though it were a packaged release.

## Model settings

CHIMERA uses a service that accepts OpenAI-compatible chat requests. That means the service understands the request format CHIMERA sends; the service can run locally or be hosted elsewhere. The provider chooser supplies addresses for common services, asks for a masked key, checks the service, and lists its models. Choosing a model saves the connection and returns to chat. Saved providers remain available in the chooser. Escape cancels; F2 preserves an unsent draft. The check reads the model list without sending a chat request.

For advanced manual settings, a provider name in the file remains a display label. The file format below is still supported.

This example is for a service on your own computer:

```json
{
  "provider": {
    "name": "local",
    "base_url": "http://127.0.0.1:1234/v1",
    "model": "YOUR_LOADED_MODEL",
    "api_key": "",
    "temperature": 0.0,
    "max_tokens": 8192,
    "request_timeout_secs": 120,
    "idle_timeout_secs": 30,
    "max_response_bytes": 8388608,
    "context_windows": { "YOUR_LOADED_MODEL": 32768 }
  },
  "agent": {
    "max_iterations": 40,
    "project_instructions": true,
    "compaction": "auto"
  }
}
```

Use the service's actual address and model name. CHIMERA adds `/chat/completions` to the base address. The example does not start a server. Hosted services also need an access key; use private settings or `CHIMERA_API_KEY`. Never enter keys into chat.

| Setting | Meaning |
| --- | --- |
| `name` | Provider label shown in the app. |
| `base_url` | Service base address, usually ending in `/v1`. |
| `model` | Exact model name recognized by that service. |
| `api_key` | Access key, when required. |
| `temperature` | Sampling setting passed to the model. |
| `max_tokens` | Requested output limit; tokens are pieces of text counted by the model. |
| `request_timeout_secs` | Total time allowed for one model request. |
| `idle_timeout_secs` | Allowed wait between response pieces. |
| `max_response_bytes` | Maximum response size CHIMERA accepts. |
| `context_windows` | Optional. Context size in tokens for a model, by its exact name. Only needed when the model's service does not report one. See [Context limit and compaction](#context-limit-and-compaction). |
| `agent.max_iterations` | Maximum model/tool steps for a request. |
| `agent.project_instructions` | Send the project's `AGENTS.md` and `CHIMERA.md` with each request. On unless set to `false`. |
| `agent.compaction` | How a long conversation is kept inside the model's limit: `auto`, `trim` or `off`. |

Settings are JSON: use double quotes and no trailing commas. Unknown fields and invalid explicit settings produce errors rather than silently switching services.

### Which settings win?

CHIMERA reads its defaults, overlays the selected file, then overlays `CHIMERA_*` environment values. `OPENAI_API_KEY` is a fallback when neither an explicit CHIMERA key nor a file key is set. This fallback also applies when using local providers.

| Environment variable | Overrides |
| --- | --- |
| `CHIMERA_CONFIG` | Selected settings-file path. |
| `CHIMERA_PROVIDER` | Provider name. |
| `CHIMERA_BASE_URL` | Service address. |
| `CHIMERA_MODEL` | Model name. |
| `CHIMERA_API_KEY` | Access key. |
| `CHIMERA_TEMPERATURE` | Temperature. |
| `CHIMERA_MAX_TOKENS` | Output limit. |
| `CHIMERA_REQUEST_TIMEOUT_SECS` | Total request timeout. |
| `CHIMERA_IDLE_TIMEOUT_SECS` | Response idle timeout. |
| `CHIMERA_MAX_RESPONSE_BYTES` | Response size limit. |
| `CHIMERA_MAX_ITERATIONS` | Work step limit. |
| `CHIMERA_CONTEXT_WINDOW` | Context size in tokens for the model in use. |
| `CHIMERA_COMPACTION` | `auto`, `trim` or `off`. |
| `CHIMERA_STOP_ON_TOOL_FAILURE` | `true` ends a request at the first failed tool call. |

To choose a separate file for one launch:

```sh
CHIMERA_CONFIG=/absolute/path/to/config.json chimera tui
```

After editing the file, finish or cancel active work and use `/reload`. Changes to environment values require restarting the app. `/model NAME` changes the current chat's choice; `/models` lists a saved service's models and saves the one you choose as a lasting default. When `CHIMERA_MODEL` or another environment value is set, it keeps winning in that session and the screen says so. Reloading returns to the configured settings.

### Project instructions

Put your project's working guidance for coding agents in an `AGENTS.md` file in the project folder: how to build and test, conventions to follow, folders to leave alone. CHIMERA sends it to the model with every request, so an edit applies to your next request without a restart. A `CHIMERA.md` file in the same folder is sent after it, for anything specific to CHIMERA.

When a request loads a file, chat and the ordinary terminal say so once, for example “Project instructions loaded: AGENTS.md (1.2 KiB).” Each saved run records which files it loaded and their sizes, not their text.

- Only the two files in the project folder are read. Files in subfolders and your home folder are not.
- Together they may use 32 KiB. A longer file is cut there and the message says so.
- A file that links outside the project, or is not a regular file, is not read; the message names it and the reason.
- The text is guidance for the model. It cannot approve an action or change your permission settings; those are enforced separately.
- The text goes to your model service with the request, like the rest of the conversation. Keep secrets out of it.

Set `agent.project_instructions` to `false` in the settings file to turn this off.

### Check a connection

```sh
chimera doctor
chimera run "Reply with a short greeting. Do not use tools."
```

The first checks settings, saved sessions, and tool registration. The second sends a real request. A greeting alone does not prove that your model supports tool calls. Follow it with a small read-only project request before a larger job. Hosted requests use your account and may cost money.

## Working in chat

Launch `chimera tui`, `chimera tui "request"`, or `chimera run --interactive "request"`. Type normally and press Enter to send. Follow-up messages keep the saved conversation context.

![Built-in tools listed in an actual CHIMERA session](images/chimera-tools.png)

Start with a small request: “Read the project and explain how its tests run.” Use `/plan` when you want reading and advice without file changes or shell commands, and `/run` when you want action under the current permissions. The mode you pick stays selected for follow-ups and shows in the status bar; add text after either command to send a request at once.

A useful work cycle is: ask for an explanation, agree on one change, review the exact proposed action, then inspect the files and check results. A model saying “done” is not independent proof of its claim.

F1 opens help; Escape closes it. Type `/` to see command suggestions and press Tab to complete one. Shift+Enter or Alt+Enter adds a new line when supported by your terminal. PageUp, PageDown, Shift+Up, Shift+Down and the mouse wheel scroll. Tab expands the latest tool result and Shift+Tab folds them all. Up and Down recall earlier input, which survives restarts. `/theme` or Ctrl+L switches the display and remembers your choice. The [commands sheet](COMMANDS.md#inside-chat) lists every command and key.

Use `/cancel` or Ctrl+C to stop a request without leaving. `/quit`, `/exit`, or Ctrl+Q stops work and exits chat. `/clear` clears the displayed messages, not saved history or context. `/new` starts a fresh conversation with fresh context; the current one stays saved and `/sessions` reopens it.

Usage totals appear only when the service supplies them. The app does not estimate cost. An empty or unfinished answer, failed tool, or exhausted work limit must be treated as unfinished work.

### Long prompts and follow-ups

`/editor` or Ctrl+G opens the draft in your editor: the `editor` value in your settings file, otherwise `$VISUAL`, then `$EDITOR`. When you save and close, the text returns to the input. Nothing is sent until you press Enter.

Text you send while a request is running is queued and runs afterwards in the mode it was sent in. `/queue` lists queued requests; Enter moves one back to the input for editing. Cancelling pauses the queue without discarding it, and `/queue resume` continues it.

### Finding earlier output

`/search TEXT` or Ctrl+F finds literal text in the current and archived screen output. `/load-older` loads earlier saved messages of the conversation, and `/latest` returns to the live view. `/tools-view` lets you pick any tool result on the page to inspect.

### Context limit and compaction

Every model can read only so much text at once: its context window. A long request used to stop with an error when the conversation got too big. Now CHIMERA keeps the conversation inside the limit itself and tells you each time it does.

**Where the limit comes from.** It comes from the model you are using, in this order:

1. What you set: `/context N` for this chat, or `provider.context_windows` in settings for a model by name, or `CHIMERA_CONTEXT_WINDOW` for the model in use.
2. What the model's service reports. At the start of a request CHIMERA asks the service for its model list and uses the size given for your exact model. OpenRouter, Groq, Together, Mistral, vLLM, llama.cpp and LM Studio's own API report one. OpenAI's and Ollama's OpenAI-compatible lists do not.
3. What the service says when it refuses. If a request is refused as too long, CHIMERA reads the limit from the refusal, compacts, and sends the request once more.
4. If none of these gives a number, only CHIMERA's own storage limit applies: 4 MiB of conversation or 4,096 messages.

CHIMERA never guesses a limit from a model's name. The size of the reply (`max_tokens`) and a small margin are kept free. Sizes are estimated from the length of the text and corrected by the service's own token counts when it sends them, so the figure in the status bar is an estimate.

**What compaction does.** When the conversation is near the limit, CHIMERA works in two stages:

1. **Shorten.** Old tool output, then old large tool inputs, are replaced by a one-line note saying how big they were. This needs no model and always gives the same result for the same conversation. The full text of every tool call and result stays in the session record.
2. **Summarize.** If that is not enough, the oldest part of the conversation is replaced by a summary that the model writes in a separate request with no tools. Your most recent request in that part is kept word for word. Before the summary replaces anything, CHIMERA saves a restore point holding the full conversation; `/rewind` or `chimera rollback` returns to it.

The newest messages are left alone unless they are over the limit by themselves. A single tool result that is too big for the context is shortened when it arrives, keeping its start and end; the session record keeps all of it.

Each step appears in chat and in the ordinary terminal, for example `Context compacted: shortened 12 old tool results (310 KB to 96 KB).`, and is written to the session record as a `compaction` entry with the sizes before and after, the reason, the limit in use and, for a summary, the summary text and the restore point.

**Settings.** `agent.compaction` (or `CHIMERA_COMPACTION`) chooses how far CHIMERA may go:

| Value | Meaning |
| --- | --- |
| `auto` | Shorten, then summarize if needed. The default. |
| `trim` | Shorten only. No model-written summary; the request stops if shortening is not enough. Choose this when every run must be repeatable from its record. |
| `off` | Never change the conversation. A request stops with an error at the limit. |

A summary is written by the model, so two runs can produce different summaries. That is why it is logged in full and why `trim` exists.

**What can still stop a long request.** If the summary request fails, the request stops with that error and the conversation is unchanged. If the newest message alone is larger than the model's limit, the service will refuse it. A session's record is limited to 32 MiB; it holds every tool result once, so a session with a very large amount of tool output eventually reaches that limit and needs `/new`.

`/context` shows the limit in use, where it came from, and the approximate size of the next request. `/context unknown` clears the size you set for this chat.

## Approvals and permissions

At the starting level, ordinary execution reviews each file change and shell command; [the level you choose](#how-much-runs-without-asking) can let them run without asking. In chat, a waiting action opens a review panel that shows the exact change as a before-and-after patch, or the exact command. Refusing is selected by default; Tab selects a decision and Enter confirms it. Escape leaves the action waiting, `/approve` reopens the panel, and `/deny` rejects the action. Lines that look like credentials are masked in the preview only. In the ordinary terminal, read the tool name, file, command, and arguments, then type `yes` or `no` at the review prompt. Approval applies once to those exact arguments and expires after five minutes.

`/diff` shows the project's staged, unstaged and untracked changes at any time. It is read-only and leaves protected files out.

To review saved pending actions from another terminal in the same project:

```sh
chimera approve list
chimera approve action ACTION_ID
chimera deny ACTION_ID
```

Replace `ACTION_ID` with a pending identifier. `approve next` opens review of the oldest pending action. Blanket `approve plan` is unavailable.

`policy set read-only` saves a project restriction on changes and commands. `policy set supervised` returns to normal review. `--profile read-only` restricts one invocation. Selecting supervised mode does not cancel an existing saved read-only restriction.

### How much runs without asking

Pick the level that fits the work. Set it with `chimera autonomy set LEVEL`, with `/auto LEVEL` in chat, or in `/permissions`. It is saved for the project.

| Level | What happens |
| --- | --- |
| `none` | All tools are stopped. Requests answer with words only. |
| `low` | Every tool call asks, including reads. |
| `medium` | File changes and commands ask. Reads run on their own. This is the starting level. |
| `edits` | File changes in the project run without asking. Commands still ask. |
| `high` | File changes and shell commands run without asking. |

At `edits` and `high` these protections stay in force:

- File tools cannot leave the project or touch protected files, and each editing turn still leaves a snapshot for `/rewind`.
- Every command still runs in the operating-system sandbox: no network, no access outside the project, none of your environment.
- Deny rules in the policy file always win, and the agent cannot change that file.
- A read-only project, PLAN mode and disabled tools still refuse.
- Anything that reaches outside the project still asks every time: external tool servers, browser and device sessions, notifications, and command environments.
- Each action that ran without asking is recorded in the saved conversation.

On Linux an approved or automatic command can delete project files; see [Linux](#linux). Use `medium`, or a deny rule such as `rm *`, if that matters for your project. `leash all` returns to `low`. A disabled tool remains disabled until explicitly enabled.

In chat, `/permissions` shows the autonomy level, the project read-only setting, disabled tools, pending approvals and the policy file's rules in one panel, and changes the saved settings through the same saved policy. Narrowing access applies at once. Allowing more asks you to confirm first.

Files read before an edit are checked for intervening changes. Original file contents are preserved for recovery. Tools have project and private-data boundaries; an approval does not grant unrestricted access to the machine or network.

### The policy file

Keep rules for the agent in a `chimera-policy.json` file in your project folder, next to your code. Deny rules stop an action before anyone is asked. Allow rules let a named action run without a prompt.

```json
{
  "version": 1,
  "rules": [
    {"effect": "deny", "tool": "bash", "command": "git push *", "reason": "pushes are done by hand"},
    {"effect": "deny", "tool": "*_file", "path": "migrations/**"},
    {"effect": "allow", "tool": "bash", "command": "cargo test *"},
    {"effect": "allow", "tool": "edit_file", "path": "src/**"}
  ]
}
```

Each rule names a `tool` and may add a `path` or a `command`. `reason` is shown when the rule decides. A rule with neither applies to every call of that tool. `*` in a tool name or command matches any run of characters. Paths are relative to the project: `*` stays inside one folder and `**` crosses folders. A command pattern that ends in a space and `*`, such as `cargo test *`, also matches the command with no arguments.

How rules are applied:

- **Deny wins.** A deny rule applies as soon as the file exists, and nothing overrides it. It is checked again just before the action runs, so a rule added while an approval was waiting still applies.
- **Path patterns in deny rules ignore letter case**, so `secrets/**` also covers `Secrets/key`. Allow rules match case exactly.
- **Allow rules need your trust.** They do nothing until you review them and trust that exact version of the file: run `chimera policy trust` in a terminal, or choose the policy file row in `/permissions`. The same trust covers [completion checks](#completion-checks) and [hooks](#hooks), and the review lists every command CHIMERA would run. Any later change to the file, even one character, withdraws the trust until you review it again. A cloned or pulled project therefore cannot grant itself anything.
- **Everything else is reviewed as before.**
- **An allow rule matches one plain command only.** A command that contains `;`, `&`, `|`, `<`, `>`, `$`, backticks, brackets, wildcards or a line break is always reviewed, so `cargo test; rm -rf src` is not covered by `cargo test *`.
- **An allow rule trusts the program with any arguments you allow.** Allowed commands still run inside the sandbox, with no network.
- **Deny rules for commands are a guard-rail.** They match the whole command and each part of a chain such as `a && b`, but a command can be written in ways a pattern does not catch. Review and the sandbox remain the enforcement.
- **The agent cannot change the file.** The file tools refuse to write it, and the sandbox makes it read-only for commands.
- **A file that cannot be read as rules stops requests** with a message, so a typing mistake never silently removes your deny rules. Terminal commands that stop or narrow the agent, such as `chimera autonomy set none` and `chimera deny`, still work while the file is broken.

The file can also tighten the saved settings. `"read_only": true` denies changes and commands, `"review": "everything"` asks before every tool call, and `"disabled_tools": ["bash"]` turns tools off. These only narrow, so they apply without trust.

### Completion checks

A completion check is a command that must pass before a request that changed something may report that it is done. List them under `gates` in the policy file:

```json
{
  "version": 1,
  "gates": [
    {"name": "tests", "command": "cargo test --workspace", "timeout_secs": 600},
    {"name": "lint", "eval": "lint-clean"}
  ]
}
```

A gate has a `name` and either a `command` or `eval`, the name of a check saved with `chimera eval define`. `timeout_secs` is optional (1 to 600; 300 if left out).

What happens:

- When the model says it is finished, CHIMERA runs every check itself, inside the same sandbox as other commands. The model cannot skip them or answer for them.
- If a check fails, the model is shown the check's name, command, exit code and the end of its output, and is told to fix the cause. It gets three tries.
- If the checks still fail, or cannot be run, the request ends as **unfinished**, not completed. Your work is saved, and `chimera run` exits with an error.
- A request that changed nothing (no file change and no command ran) is not checked.
- Each run of the checks is recorded in the saved conversation and listed by `chimera eval list` with other check results.
- Checks run only when you have trusted the file, like allow rules. If the file lists checks and is not trusted, a request that changes something ends unfinished and says so; run `chimera policy trust`.

Checks run in the sandbox, so they have no network. A test suite that downloads things needs its dependencies already in place.

### Hooks

A hook is a command CHIMERA runs at a fixed point. A hook can stop something; it can never allow something.

```json
{
  "version": 1,
  "hooks": {
    "before_tool": [{"tool": "write_file", "path": "migrations/**", "command": "./scripts/check-migration.sh"}],
    "after_tool":  [{"tool": "*_file", "path": "src/**", "command": "cargo fmt --check"}],
    "run_start":   [{"command": "git diff --quiet"}],
    "run_end":     [{"command": "./scripts/notify.sh"}]
  }
}
```

| Hook | When it runs | If the command fails |
| --- | --- | --- |
| `before_tool` | Before a matching tool call, before you are asked about it. | The call is blocked. The model is shown the command's output as the reason. |
| `after_tool` | After a matching tool call. | The action stays done. The command's output is added to the result the model sees. |
| `run_start` | Before a request, before the model is asked anything. | The request does not start. |
| `run_end` | After a request ends as completed, unfinished or failed. Not after you cancel. | Recorded only. It cannot change the outcome. |

Tool hooks may name a `tool` (`*` matches any run of characters) and a `path` pattern; with neither, the hook covers every tool call. `timeout_secs` is optional (1 to 600; 60 if left out). A command that fails means a non-zero exit code or a timeout.

Hook commands receive these shell variables:

| Variable | Set for | Value |
| --- | --- | --- |
| `CHIMERA_TOOL` | Tool hooks | The tool name, such as `write_file`. |
| `CHIMERA_TARGET` | Tool hooks | The call's path, or its command for the shell tool. Empty otherwise. |
| `CHIMERA_OUTCOME` | `run_end` | `completed`, `unfinished` or `failed`. |

Hooks run only when you have trusted the file. Until then:

- A tool call covered by a `before_tool` hook is refused, with a message naming `chimera policy trust`. A guard is never skipped silently.
- Other hooks do not run, and the request says so once.

Hooks run through the sandboxed shell tool. Where that tool is unavailable (PLAN mode, a read-only project, or the shell tool disabled), a tool call covered by a `before_tool` hook is refused, because its guard cannot run; other hooks do not run and the request says so once. Cancelling a request also stops a running `run_start` or `run_end` hook. Every hook that runs is recorded in the saved conversation with its exit code and output. Hooks that pass are not announced on screen; failures are.

### When a tool call fails

A failed tool call does not end the request. The model is shown the failure and can correct it, for example by reading a file again after an edit did not apply. Other calls the model asked for in the same step are not run until it has seen the failure. Five failed calls in a row end the request.

Three things still end a request at once: you answer **no** to an approval, a tool result is too large to keep, or the conversation is full. To end a request at the first failed tool call, as earlier versions did, set `"stop_on_tool_failure": true` under `agent` in the settings file, or `CHIMERA_STOP_ON_TOOL_FAILURE=true`.

### Inspecting the policy

`chimera policy show` prints the settings, rules, completion checks and hooks, and whether they are in force. `chimera policy check TOOL --path PATH` or `--command "COMMAND"` says what the rules decide for one action without running it. `chimera policy untrust` withdraws the allow rules, completion checks and hooks. Chat and the ordinary terminal say when a rule allowed or denied an action, and the saved conversation records it.

Scripts can use `--format json`. Without interactive review, an action is normally denied. `CHIMERA_WAIT_APPROVAL=1` lets an ordinary run wait for an exact decision from another terminal in the same project. A program reading structured output must still inspect the final result and process exit status.

### Unattended runs

For CI and other runs nobody is watching, declare what the run may do in a policy file and name it:

```sh
chimera --format json run --unattended --policy ci/policy.json "Fix the failing tests"
```

- `--unattended` never asks. An action that would need your approval is refused at once, and the model is told, so it can finish without it or say that it is needed. Each refusal is recorded.
- `--policy FILE` uses that file instead of the project's `chimera-policy.json`, for this run only. Its allow rules, [completion checks](#completion-checks) and [hooks](#hooks) are in force without `chimera policy trust`: naming the file when you start the run is the review. It is read once, when the run starts, so nothing the run does can change it. The project's own file and its trust record are not used or changed.
- `--policy` is accepted only together with `--unattended`.
- `--unattended` cannot be combined with `--mcp-config`, because starting an external tool program needs your review. The run is refused before anything starts.
- Deny rules, read-only, disabled tools and the sandbox apply as always. The [autonomy level](#how-much-runs-without-asking) saved for the project still applies, so at `edits` or `high` some actions run without an allow rule.
- Messages about a rule call the rules `chimera-policy.json`; in a run with `--policy` they mean the file you named.

Exit status:

| Status | Meaning |
| --- | --- |
| 0 | Done. Completion checks, if any, passed. |
| 1 | Error: the model service failed, the policy file is not valid, a run_start hook failed, or similar. |
| 2 | Unfinished: the completion checks still failed after three tries, or the work limit was reached. The work is saved. |

With `--format json` the first line names the policy (`policy_declared`), each tool call, rule decision, check and hook is a line of its own, and the last line has `success`, `unfinished` and the full result.

A ready-made GitHub Actions workflow and policy are in [`examples/github-actions`](../examples/github-actions/README.md).

## Save, resume, and recover

Run these from the original project folder:

```sh
chimera session list
chimera session resume SESSION_ID
chimera session fork SESSION_ID
chimera replay SESSION_ID
chimera session export SESSION_ID
```

In chat, `/sessions` lists this project's conversations with the most recently used first. Enter resumes one in place and keeps your unsent draft. Delete archives a conversation after you confirm; archived conversations stay private and can be restored from the same list.

`resume` opens the saved chat. `fork` creates another saved conversation from it; use the returned identifier to resume the new copy. `replay` displays the saved conversation without rerunning tools. It may contain private text. `export` produces diagnostic data without conversation bodies, tool arguments, or file paths; inspect it before sharing.

### Checkpoints and file restoration

In chat, every turn that edits files leaves an automatic snapshot of the files it edited. `/rewind` lists the snapshots newest first, previews exactly what a restore would change, and restores after you confirm. The current versions are kept in a private archive first, and the conversation returns to the point right after that turn. Restoring is refused in PLAN mode. A snapshot covers only the files that turn edited, so it is not a project backup. If a snapshot cannot be saved, the turn still finishes and the failure is written to the diagnostic log only; check `/rewind` before relying on one.

The `checkpoint` commands capture files you name yourself:

```sh
chimera checkpoint create --session SESSION_ID --file src/example.rs --file notes.txt
chimera checkpoint list
chimera rollback CHECKPOINT_ID
```

Replace the file names with the paths you want to capture. A checkpoint saves conversation state and **only the files named with `--file`**. With no file arguments, it is not a project backup. Omitting `--session` selects the newest session.

Restoring captured files requires review in an interactive terminal. CHIMERA checks for intervening edits and preserves the replaced versions and restoration history. Unlisted files remain outside the restoration.

If a saved session record is damaged, `chimera session recover SESSION_ID` restores its previous saved record and preserves the damaged copy. This is different from rolling back project files.

## Tools, teams, and command environments

`tool list` and `tool inspect NAME` show the built-in tools. They include reading, writing, and editing files; matching file names and text; running commands; and reading Git status. `tool disable bash` blocks the shell tool. `tool enable bash` re-enables it with normal review still required.

`tool healthcheck NAME` checks registration. Generic `tool test` currently supports `glob`, `grep`, and `git_status`; other tools need a real permitted call with explicit arguments.

### Specialist teams

```sh
chimera swarm "Read the project and investigate the reported problem."
chimera pack ship-hotfix --objective "Fix the reported issue and check the result."
chimera creature list
chimera creature inspect CREATURE_ID
```

Teams run separate saved specialist sessions with scopes and results. `creature spawn NAME --objective "request" --count 1` starts a named specialist type. Use the returned identifiers for inspect, stop, leash, and promote. A role name such as tester does not prove tests ran. Inspect the actual result. Custom packs use `pack NAME --definition team.json`; their definition and permissions must be valid before work starts.

### Command environments

A world is a saved environment for commands. Available kinds are `local_shell`, `worktree_read_only`, and `worktree_read_write`. A worktree is another working copy of a Git project. Virtual machines and containers are not implemented world types in this version.

```sh
chimera world spawn local_shell
chimera world exec WORLD_ID "pwd"
chimera run "Read the project and explain it." --world WORLD_ID
chimera world close WORLD_ID
```

Use `world list` and `world inspect WORLD_ID` to inspect them. Commands require approval. Pausing or closing a world stops its owned commands. Closing preserves working copies with edits. Worlds attach to ordinary terminal runs, not interactive chat, and cannot be combined with external tool programs through `--mcp-config`.

## Memory, workflows, and checks

Project memory stores reference facts:

```sh
chimera memory remember test-command "Run cargo test --workspace."
chimera memory list
chimera memory show MEMORY_ID
```

New and resumed requests read a limited selection of those facts. Saved text cannot grant permission. `memory forget MEMORY_ID` archives a fact; `memory compact` combines exact duplicates.

In chat, `/memory` browses, searches, edits and archives the same facts, and keeps the earlier text in history. `/remember` opens a form so you can review a fact before it is saved; `/remember TEXT` fills the form in for you. Nothing is written until you choose Save.

A skill saves a completed objective to run again:

```sh
chimera skill capture project-review SESSION_ID --description "Review the project"
chimera skill inspect project-review
chimera skill run project-review
```

The new run uses current permissions. Capturing a workflow does not authorize its later changes.

In chat, `/skills` lists saved procedures and can capture the open conversation as a new one after you name it. `/skills NAME` sends the procedure's objective as a normal request with the usual approvals. Earlier tool calls are not replayed.

An evaluation is a named check with an explicit command and target file:

```sh
chimera eval define tests --file Cargo.toml --command "cargo test --workspace"
chimera eval run tests
```

Use the actual file and check command for your project. Running the check needs approval. `eval list` shows saved checks. `eval compare CHECKPOINT_A CHECKPOINT_B` compares saved checkpoint information. Missing and failed checks are not passing results.

`trace live` follows saved event types until Ctrl+C. `trace show SESSION_ID` displays the saved conversation. `trace export SESSION_ID` gives the same kind of reduced diagnostic export as session export.

## Background work

```sh
chimera schedule hourly "Read the project and report changed source files."
chimera watch "Review changed source files." --pattern "src/**"
chimera up
chimera jobs list
chimera daemon status
```

Scheduling saves the job; `up` starts the project's background service. `down` stops it. `daemon start` and `daemon stop` are aliases; `daemon serve` runs the service in the foreground for diagnosis.

Supported frequencies are `hourly`, `daily`, `every:SECONDS`, `once:DATE_WITH_TIME_ZONE`, and `cron:FIVE_NUMERIC_UTC_FIELDS`. The last form is a five-part time schedule interpreted in UTC. Quote a schedule containing spaces. A watch job reacts to its matching project files.

Inspect work with `jobs inspect JOB_ID`. Pause, resume, or cancel it with the corresponding `jobs` command. Background changes still need exact approval. Use `approve list` and `approve action ACTION_ID` in the same project. Failed jobs pause. After a crash, uncertain work is marked interrupted and paused, preventing automatic repetition of possible side effects. Inspect its saved result before resuming.

In chat, `/jobs` lists the project's saved jobs, shows a job's details, and creates, pauses, resumes or stops one. A stopped job never runs again, so stopping asks you to confirm. The panel says when the background service is not running; start it with `chimera up`.

The service uses a private local control socket, not a public network port. Merely creating a schedule does not prove it has run or delivered a notification.

## Optional connections

### Browser use

Browser actions need Node.js, Chrome, and Puppeteer, the program that controls Chrome. For example, save this as `actions.json`:

```json
[
  {"action": "wait_for", "selector": "h1", "timeout_ms": 10000},
  {"action": "read_text", "selector": "h1"},
  {"action": "screenshot"}
]
```

Then review and run:

```sh
chimera browser open https://example.com --allow-origin https://example.com --actions actions.json --output-dir evidence
```

Repeat `--allow-origin` for each required website origin, meaning its scheme, host, and optional port. Without allowed origins, page requests stay offline. Chrome itself still needs reviewed network access; this page-request rule is not full machine-level network isolation. Each run saves a report and screenshot in its own output subfolder and closes its owned Chrome process.

### External tool programs

The `mcp` commands connect other tool programs through MCP, a shared format for exposing tools and resources. `servers.json` is an array of server definitions. For an installed program using standard input and output:

```json
[
  {
    "name": "my-tools",
    "transport": {"type": "stdio"},
    "command": "/absolute/path/to/server-program",
    "args": [],
    "env": {}
  }
]
```

The program path is a placeholder. Use an actual installed server and its required arguments. Starting the program needs explicit review. List its tools with `chimera mcp --config servers.json tools my-tools`. Attach it to an ordinary request with `chimera run "request" --mcp-config servers.json`. Each later tool call has its own approval. Failed connections require fresh startup review; uncertain calls are not automatically repeated. Server descriptions cannot grant permission.

In chat, `/mcp` shows the saved connections, offers a form that adds one checked entry, starts a server after you confirm, and attaches its tools to the conversation. Chat reads the file named by `CHIMERA_MCP_CONFIG`, or `~/.floyd-code/mcp.json` when that is not set. Only programs that use standard input and output are supported; servers reached over HTTP are rejected.

### Android

`phone boot PROFILE --app app.apk --package APP_PACKAGE --network` requires Android development tools and an existing emulator profile. The application file must be inside the project. The command reviews starting the emulator, installing and opening the application, saving a screenshot, and stopping the owned emulator. Network-disabled operation is unavailable and is rejected. This documentation's macOS terminal checks do not verify an Android device.

### Notifications

Create a local inbox with `notify destination local --terminal`, or select a webhook using `notify destination NAME --url HTTPS_URL`. A webhook is an address that accepts messages from another program. `notify send NAME "Subject" "Body"` shows the message for review before sending once.

Inspect destinations with `notify destinations`; disable one with `notify disable NAME`. Inspect messages with `notify list`, `notify inspect MESSAGE_ID`, or `notify inbox`. `notify acknowledge MESSAGE_ID` records your explicit acknowledgement. A successful service response means it accepted the message, not that a person read it.

`notify approval ACTION_ID --destination NAME` sends an existing action for review. The receiver still needs an authenticated terminal for this project to run `approve action ACTION_ID` or `deny ACTION_ID`. A webhook response cannot approve work.

## When something goes wrong

| Symptom | What to check |
| --- | --- |
| `chimera` is not found | Use the executable's full path, or add its installation folder to your shell's command search path. |
| “Model setup needed” | Use `/connect`, choose the service, and correct its address or key. |
| Settings cannot be parsed | Check JSON syntax, recognized fields, and the file selected by `CHIMERA_CONFIG`. |
| Changes to settings seem ignored | Environment values override the file. Restart after changing environment values. |
| Connection refused | Start the configured model service and check the address and port. |
| Authentication error | Check the service and key in private settings; never paste the key into chat. |
| Model not found | Copy the exact available model name from your service. |
| Request timeout | Inspect the service and its model load. Adjust the configured time limits if appropriate. |
| Tool or file change denied | Inspect saved policy, disabled tools, and the exact pending action. Approval is specific and expires. |
| Work limit reached | Progress is saved. Resume with a smaller request or intentionally adjust `max_iterations`. |
| "The completion checks still fail" | The request is unfinished and saved. Read the check output in the message, fix the cause or ask again. See [Completion checks](#completion-checks). |
| "…the file is not trusted" | Review and trust the policy file with `chimera policy trust` or `/permissions`. |
| "Blocked by before_tool hook" | A hook in the policy file refused the action. Its output is in the message. |
| Saved session missing | Run `session list` in the original project folder. |
| Saved record damaged | Use `session recover SESSION_ID`; preserve the damaged record. |
| Background job paused | Inspect its saved result and pending approvals before `jobs resume JOB_ID`. |
| New-line keys do not work | Try Alt+Enter; some terminals send Shift+Enter as ordinary Enter. |
| Unexpected slash command | Use `/help`; terminal commands and chat commands are different. |

For a report, include the version, exact command, visible error, and reviewed session export. Include what actually failed rather than only the model's description of it.

## Private data and maintenance

Project records live under `.chimera/`: conversations, approvals, recovery copies, jobs, and artifacts. Settings normally live under `~/.chimera/`. Keep both private and backed up. Ignore `.chimera/` and secret environment files in every project where you use CHIMERA. Replay and trace display can expose private text.

To update a managed package, use its bundled installer with `update`. Its `uninstall` action moves managed program files to quarantine and preserves project data and settings. Check `python3 install.py --help` in that package for options. Removing the executable is not a way to erase conversations.

For development checks and local packaging, see [CONTRIBUTING.md](../CONTRIBUTING.md), `scripts/check-beta.py`, and `scripts/package-release.py`. These checks have their own limits; they do not certify every outside service.

The [image capture record](images/capture-record.json) identifies the executable and checksums for this manual's real-app screenshots. They show tool listing, help, and setup in an isolated demonstration project, without model requests or private conversations.
