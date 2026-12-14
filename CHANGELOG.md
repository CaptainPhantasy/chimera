# Changelog

All notable changes to CHIMERA are recorded here. Versions follow the workspace version in `Cargo.toml`.

## [Unreleased]

## [0.1.0-beta.1] - 2026-12-14

A dependency security update of 0.1.0-beta. The "Security" entries are new in this build. The "Changed", "Added" and "Fixed" entries were already in the 0.1.0-beta archive, which was built after they were merged; they are listed here because that build's notes below did not include them.

### Security

- **Dependencies updated.** The locked versions of `rustls`, `rustls-webpki`, `webpki-roots`, `tokio`, `serde_json`, `anyhow`, `url`, `crossbeam-epoch` and the `quinn` crates in 0.1.0-beta had published advisories; all are moved to versions without them. Three notices remain and are tracked in `.github/workflows/advisories.yml`: `lru` 0.12 (two soundness advisories, pinned by `ratatui` 0.29), and `paste` and `chrono`, which are marked unmaintained.
- **CI now checks every locked dependency against the RustSec advisory database** on each change and weekly, and fails on any advisory not explicitly listed.

### Changed

- **Less asking.** Two new autonomy levels let work inside the project run without a prompt: `edits` for file changes, and `high` for file changes and sandboxed commands. Set one with `chimera autonomy set`, `/auto` in chat or `/permissions`. The starting level is still `medium`. The sandbox, deny rules, read-only, PLAN mode and rewind snapshots all still apply, and anything that reaches outside the project still asks.

- **A failed tool call no longer ends the request.** The model is shown the failure and can correct it; five failures in a row still stop it, and so does your "no" at an approval. `agent.stop_on_tool_failure: true` restores the earlier behaviour.

### Added

- **Unattended runs.** `chimera run --unattended --policy FILE` runs with nobody watching: it never asks, uses the named policy file's allow rules, completion checks and hooks for that run, and refuses anything they do not allow, telling the model. Exit status is 0 when done, 2 when unfinished and 1 on error. A GitHub Actions example is in `examples/github-actions`.
- **Completion checks.** `gates` in `chimera-policy.json` name commands, or checks saved with `chimera eval define`, that must pass before a request that changed something can report that it is done. CHIMERA runs them itself in the sandbox. A failing check is shown to the model, which gets three tries; after that the request ends as unfinished, with the check's output. See the [manual](docs/USER_MANUAL.md#completion-checks).
- **Hooks.** `hooks` in the same file run a command before or after a tool call and at the start or end of a request. A `before_tool` hook can block an action and can never allow one. Checks and hooks run only from a policy file you have trusted, and `chimera policy trust` and `/permissions` now list every command they would run. See the [manual](docs/USER_MANUAL.md#hooks).
- **Long conversations are compacted instead of stopping.** Near the model's context limit CHIMERA shortens old tool output, then, if that is not enough, replaces the oldest messages with a summary. Every step is shown and written to the session record; shortened output stays in the record, and a restore point is saved before any summary. The limit comes from the model in use: your setting (`/context N`, `provider.context_windows`), then what the model service reports, then what it says when it refuses a request as too long. `agent.compaction` can be `auto`, `trim` (no model-written summary) or `off`. See the [manual](docs/USER_MANUAL.md#context-limit-and-compaction).
- **A policy file.** `chimera-policy.json` in the project holds deny rules, allow rules and limits by tool, path and command. Deny rules always apply. Allow rules apply only after you trust that exact version of the file with `chimera policy trust` or in `/permissions`, and any edit withdraws the trust. The agent cannot change the file. `chimera policy check` says what the rules decide for an action without running it.
- **Project instruction files.** A project's `AGENTS.md`, then its `CHIMERA.md`, is sent with every request, so the model follows your build steps and conventions. The files are read fresh for each request, are limited to 32 KiB together, and cannot grant permission. Chat and the ordinary terminal say what was loaded, and `agent.project_instructions: false` turns it off.
- **Linux support.** Shell commands, command environments and the bash tool now work on Linux, inside a Bubblewrap sandbox with no network, its own process tree, none of your environment, and the same protected names as on macOS. If Bubblewrap is missing or cannot create a sandbox, no command is started. The [manual](docs/USER_MANUAL.md#linux) lists three places where the Linux sandbox is weaker than the macOS one.

### Fixed

- **Safety review fixes.** Deny-rule path patterns now ignore letter case. Deny rules are checked again after an approval wait. A `before_tool` hook that cannot run, because the shell tool is unavailable, now blocks the call instead of being skipped. A protected name that links elsewhere inside the project stops Linux commands instead of exposing the file. `AGENTS.md` links to protected files are not read. An action needing a person in a team member's settings is no longer run automatically by the autonomy level. Completion checks now run after a failed command that may have left changes. A broken policy file no longer blocks terminal commands that stop or narrow the agent, such as `chimera autonomy set none`.
- **Cancelling during start or end hooks works.** A cancelled request no longer waits for a slow `run_start` or `run_end` hook.
- **Token totals include compaction summaries** when the model service reports usage for them.
- **Linked Git worktrees work in the Linux sandbox.**
- **Long requests no longer fail with "record exceeds 32 MiB limit".** Every step of a request saved a full copy of the conversation in the session record, so a request died after a few dozen tool calls. Only the latest copy is kept now; checkpoints still keep their own. In a measured run with 32 KB tool results, a request went from 31 tool calls to 125 before reaching the next limit, the 4 MiB conversation cap.

## [0.1.0-beta] - 2026-12-13

The first tagged build. It targets macOS and is built from source with Rust 1.98. Everything below was checked against the code at this tag; the [user manual](docs/USER_MANUAL.md) and [commands sheet](docs/COMMANDS.md) describe each feature and its limits.

### Chat

- Streaming chat screen with dark and light themes, a status bar, scrollable help, and tool-call cards that expand and fold. The theme choice is remembered.
- Slash-command suggestions that complete with Tab, and input history that survives restarts.
- Persistent PLAN (read-only) and RUN modes, selected with `/plan` and `/run`.
- Follow-ups sent during a running request are queued; `/queue` lists, edits and resumes them.
- `/new` starts a fresh conversation. `/sessions` browses saved conversations, resumes one in place, and archives or restores them.
- `/search` (Ctrl+F) finds text in current and archived output; `/load-older`, `/latest` and `/tools-view` page through earlier output.
- `/editor` (Ctrl+G) composes the draft in your own editor.
- Markdown and colored diffs in tool output. Mouse-wheel and Shift+arrow scrolling keep your reading place while text streams.
- `/context` shows approximate context use against a limit you supply.

### Models

- Works with any service that accepts OpenAI-compatible chat requests, local or hosted.
- `/connect` guides provider setup with presets for OpenAI, OpenRouter, Groq, LM Studio and Ollama, checks the connection, and saves it.
- `/models` lists a service's models and saves a default; `/model NAME` changes the model for one chat.

### Review, permissions and safety

- Every file change and shell command needs approval of that exact action. Approvals expire after five minutes.
- In chat, a waiting action opens a review panel with a before-and-after patch; refusing is the default choice.
- `/diff` reviews staged, unstaged and untracked project changes without changing anything.
- Pending actions can be approved or denied from another terminal in the same project. A notification reply can never approve an action.
- Saved project policy: read-only or supervised, autonomy `none`, `low` or `medium`, and per-tool disable. `/permissions` shows and changes all of it in one panel.
- Shell commands run in the macOS sandbox with no network, no inherited secrets and project-only file access. On other systems no command is started.
- Edits are refused when the file changed after it was read.

### Saved work and recovery

- Conversations, approvals and recovery copies are saved under the project's `.chimera/` folder.
- Each turn that edits files leaves an automatic snapshot; `/rewind` previews and restores one.
- `session resume`, `fork`, `recover` and `export`; `replay`; manual `checkpoint` and `rollback`.

### Memory, procedures and checks

- Project facts the agent reads: `memory` commands, plus `/memory` and `/remember` in chat.
- Saved procedures: `skill` commands, plus `/skills` in chat.
- Named checks with `eval`, and saved traces with `trace`.

### Teams and background work

- Specialist teams with `swarm`, `pack` and `creature`, and saved command environments with `world` (local shell and Git worktrees).
- Scheduled and file-watch jobs run by a local background service: `schedule`, `watch`, `up`, `down` and `jobs`, plus `/jobs` in chat. Interrupted jobs pause instead of repeating.

### Optional connections

- External tool programs over MCP standard input and output, from the command line and from `/mcp` in chat.
- Scripted browser steps through Chrome and Puppeteer, Android emulator control, and reviewed notifications to a local inbox or a webhook.

### Built-in tools

`read_file`, `write_file`, `edit_file`, `bash`, `glob`, `grep` and `git_status`.

### Quality and packaging

- CI builds the app and runs strict Clippy and every workspace test on macOS and Linux.
- Pushing a version tag builds, tests and packages the program, then publishes a GitHub release with an Apple silicon archive, its installer and SHA-256 checksums. The archive is not signed or notarized.

### Known limits

- macOS only. There is no Linux or Windows sandbox yet, so shell commands are refused there.
- A conversation stops at 4 MiB of saved text or 4,096 messages. Nothing is summarized.
- Project instruction files such as `AGENTS.md` are not loaded.
- There are no saved allow or deny rules, no hooks, and no unattended mode with declared permissions.
- MCP servers reached over HTTP are not supported.
- Cost is not estimated; the status bar shows "cost unavailable".
- The screenshots in the documentation come from an earlier build.

[docs/COMPETITIVE_GAPS.md](docs/COMPETITIVE_GAPS.md) compares this build with other terminal coding agents and lists the planned work.

### Corrections to earlier versions of this file

Earlier versions of this changelog listed releases 0.2.0 and 0.3.0, dated June 2026. Those were development milestones. No such versions were released, and the workspace version has been 0.1.0 throughout. Two claims from those entries were wrong and are withdrawn:

- The status bar does not show an estimated cost.
- The chat screen was described as "competitive with top agentic coding tools". The gap review linked above does not support that.

### Development milestones before this tag

| When | What landed |
| --- | --- |
| March 2026 | Workspace, domain types, command-line skeleton, and the shell, sandbox, browser, mobile, memory, eval and MCP crates. |
| 17 June 2026 | The model-driven agent loop, the OpenAI-compatible provider, the seven built-in tools, saved sessions, process execution and saved traces. |
| 18 June 2026 | The chat-first terminal screen. |
| October 2026 | Startup repair and user guides; in-chat provider setup, model chooser, conversation chooser, procedures, rewind, permissions, memory, external tools, jobs and editor; readable tool output and persistent input history; the review panel, `/diff`, `/search`, `/queue`, `/new` and `/context`. |
| 3 November 2026 | Session storage and connection lifecycle repairs, and ten workspace-safety review findings. |
