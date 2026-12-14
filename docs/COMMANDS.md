# CHIMERA user commands sheet

Reviewed 14 October 2026. Chat commands updated 13 December 2026.

[README](../README.md) · [Quick start](QUICKSTART.md) · [User manual](USER_MANUAL.md)

For CHIMERA 0.1.0-beta.1. Run terminal commands from your project folder. `chimera` means the installed program or its full path. Replace uppercase names such as `SESSION_ID` with real values shown by the app. Quoted text is your request.

## The everyday set

| Command | What it does |
| --- | --- |
| `chimera --version` | Show the app version. |
| `chimera --help` | List command groups. Add `--help` to any group or command for its arguments. |
| `chimera init` | Create missing settings without replacing an existing file. |
| `chimera doctor` | Check local settings and records; does not contact the model. |
| `chimera status` | Show this project's conversation count and policy. |
| `chimera tui` | Open chat. |
| `chimera tui "request"` | Open chat with a starting request. |
| `chimera run "request"` | Run a request in the ordinary terminal. |
| `chimera run -i "request"` | Run a request in chat; `-i` means `--interactive`. |
| `chimera run --unattended --policy FILE "request"` | Run with nobody watching: never ask, use FILE's rules, checks and hooks for this run. Exit 0 done, 2 unfinished, 1 error. See [unattended runs](USER_MANUAL.md#unattended-runs). |
| `chimera plan "request"` | Read and plan; reject file changes and shell commands. |

## Inside chat

Type these in CHIMERA, not at your shell prompt. Type `/` to see suggestions; Tab completes the highlighted one. Commands that open a panel refuse to open while a request is running, so finish or `/cancel` it first.

### Sending work

| Command | What it does |
| --- | --- |
| `/run` | Select RUN mode. It stays selected for follow-ups; changes still need approval. |
| `/run TEXT` | Select RUN mode and send `TEXT` as a request. |
| `/plan` | Select PLAN mode: read and advise only. It stays selected for follow-ups. |
| `/plan TEXT` | Select PLAN mode and send `TEXT` as a read-only request. |
| `/queue` | Show requests queued behind the running one. Enter moves one back to the input for editing. |
| `/queue resume` | Continue queued requests after a cancel paused them. |
| `/cancel` | Stop the current request and stay in chat. Queued requests are paused, not discarded. |
| `/editor` | Write the draft in your editor. The saved text returns to the input; nothing is sent until you press Enter. |

Plain text sends a request in the selected mode. Text sent while a request is running is queued. A saved read-only policy, or a launch with `--profile read-only`, still applies to `/run`.

### Reviewing and approving

| Command | What it does |
| --- | --- |
| `/approve` | Reopen the review panel for the waiting action. The panel shows the exact change; refusing is selected by default. |
| `/deny` | Reject the waiting action. |
| `/diff` | Review staged, unstaged and untracked project changes. Read-only; protected files are left out. |
| `/permissions` | See and change autonomy, project read-only, disabled tools and pending approvals in one place, and review and trust the rules, completion checks and hooks in `chimera-policy.json`. Allowing more asks you to confirm. |
| `/auto` | Show how much runs without asking. |
| `/auto LEVEL` | Set it: `medium` asks for changes and commands, `edits` lets file changes run, `high` also lets sandboxed commands run. |
| `/rewind` | List the automatic snapshots of files edited by earlier turns, preview a restore, and restore after you confirm. |

### Conversations and history

| Command | What it does |
| --- | --- |
| `/new` | Start a fresh conversation with fresh context. The current one stays saved. |
| `/sessions` | Browse this project's saved conversations, newest activity first. Enter resumes one; Delete archives it after you confirm. Archived conversations can be restored from the same list. |
| `/search TEXT` | Find literal text in the current and archived screen output. Without `TEXT`, a search form opens. |
| `/load-older` | Load earlier saved messages of this conversation. |
| `/latest` | Leave the earlier-output view and return to the live conversation. |
| `/tools-view` | Pick any tool result on the current page to inspect. |
| `/context` | Show the context limit in use, where it came from, and the approximate size of the next request. |
| `/context N` | Set your model's context limit in tokens for this chat. Without it, CHIMERA uses the size saved for the model in settings, then what the model service reports. It is never guessed from a model name. |
| `/context unknown` | Clear the limit you set for this chat. |
| `/clear` | Clear the displayed messages; keep the saved conversation and its context. |

### Models and connections

| Command | What it does |
| --- | --- |
| `/connect` or `/setup` | Choose a provider, enter a masked key, check its connection, and save a model. |
| `/models` | List a service's available models and save your choice as the default. |
| `/model` | Show the selected model. |
| `/model NAME` | Change the model for this open chat only; it is not saved. |
| `/reload` | Reload saved settings when no request is running. |
| `/tools` | List built-in tool descriptions. |
| `/mcp` | Show, add, check and attach external tool servers for this chat. Each tool call still needs its own approval. |

### Project memory, procedures and background work

| Command | What it does |
| --- | --- |
| `/memory` | Browse, search, edit and archive the saved project facts the agent reads. |
| `/remember` or `/remember TEXT` | Save a project fact after you review and confirm it. |
| `/skills` | List saved procedures, or capture this conversation as a new one. |
| `/skills NAME` | Run a saved procedure as a normal request with the usual approvals. |
| `/jobs` | List, create, pause, resume and stop scheduled background work. Jobs run only while the background service is up. |

### Screen and exit

| Command | What it does |
| --- | --- |
| `/help` or `/?` | Open help. |
| `/theme` | Switch between light and dark. The choice is remembered. |
| `/quit` or `/exit` | Stop work and leave the screen. |

### Keys

| Key | Action |
| --- | --- |
| Enter | Send input, or complete the highlighted command suggestion. |
| Shift+Enter or Alt+Enter | Add a new line, if your terminal sends that key combination. |
| Tab | Complete a command suggestion; otherwise expand or fold the latest tool result. |
| Shift+Tab | Fold every tool result. |
| Up / Down | Move through command suggestions, or browse earlier input. Input history survives restarts. |
| Left / Right / Home / End | Move the input cursor. |
| Alt+Left / Alt+Right | Move by word. |
| Ctrl+A / Ctrl+E | Jump to the start / end of the line. |
| Ctrl+K / Ctrl+U | Delete to the end / start of the line. |
| Ctrl+W | Delete the word to the left. |
| PageUp / PageDown | Scroll the conversation. |
| Shift+Up / Shift+Down, mouse wheel | Scroll the conversation a little at a time. |
| Ctrl+F | Open search. |
| Ctrl+G | Write the draft in your editor (same as `/editor`). |
| Ctrl+Space | Clear the screen (same as `/clear`). |
| Ctrl+L | Switch theme. |
| F1 / Escape | Open / close help; Escape also closes an open panel. |
| F2 | Open provider setup while keeping your draft. |
| Ctrl+C | Stop the current request and stay in chat (same as `/cancel`). In ordinary terminal mode it cancels the run. |
| Ctrl+Q | Leave chat. |

![Help from the running CHIMERA app](images/chimera-help.png)

*Captured from an earlier 0.1.0 build. The current help lists more commands; the tables above are complete.*

## Saved work and recovery

```sh
chimera session list
chimera session resume SESSION_ID
chimera session fork SESSION_ID
chimera session recover SESSION_ID
chimera session export SESSION_ID
chimera replay SESSION_ID
chimera checkpoint create --session SESSION_ID --file src/example.rs
chimera checkpoint list
chimera rollback CHECKPOINT_ID
```

Repeat `--file` for each file to capture. Without `--session`, checkpoint creation selects the newest session. `recover` restores a previous session record and preserves the damaged one. `rollback` asks before restoring captured files. `replay` shows private conversation text; `export` omits conversation bodies, tool arguments, and file paths.

## Permissions and tools

```sh
chimera policy show
chimera policy edit
chimera policy set read-only
chimera policy set supervised
chimera policy trust
chimera policy untrust
chimera policy check bash --command "cargo test --workspace"
chimera policy check edit_file --path src/lib.rs
chimera autonomy set none
chimera autonomy set low
chimera autonomy set medium
chimera autonomy set edits
chimera autonomy set high
chimera leash all
chimera approve list
chimera approve next
chimera approve action ACTION_ID
chimera deny ACTION_ID
chimera tool list
chimera tool inspect TOOL_NAME
chimera tool healthcheck TOOL_NAME
chimera tool test git_status
chimera tool disable bash
chimera tool enable bash
```

`policy show` includes the rules, completion checks and hooks in the project's `chimera-policy.json`. `policy trust` shows that file's allow rules and every command its completion checks and hooks would run, and puts them in force after you type `yes`; it needs a terminal. `policy untrust` withdraws them. `policy check` says what the rules decide for one action without running it. See [the policy file](USER_MANUAL.md#the-policy-file). `policy edit` prints the saved-settings path and guidance; it does not open an editor. `none` stops agent tools, `low` reviews every tool action, and `medium` reviews changes and commands. `edits` lets file changes in the project run without asking, and `high` also lets sandboxed commands run; deny rules still apply. `leash all` selects review of every action. Health checks show registration, not a successful real call. Generic tool tests support `glob`, `grep`, and `git_status` only. `approve plan` is deliberately unavailable; approve exact actions instead.

## Specialists and saved command environments

```sh
chimera swarm "objective"
chimera pack ship-hotfix --objective "objective"
chimera pack TEAM_NAME --definition team.json --objective "objective"
chimera creature spawn raven --count 1 --objective "objective"
chimera creature list
chimera creature inspect CREATURE_ID
chimera creature stop CREATURE_ID
chimera creature leash CREATURE_ID
chimera creature promote CREATURE_ID
chimera leash CREATURE_ID
chimera world spawn local_shell
chimera world list
chimera world inspect WORLD_ID
chimera world exec WORLD_ID "command" --timeout 120
chimera run "objective" --world WORLD_ID
chimera world pause WORLD_ID
chimera world resume WORLD_ID
chimera world close WORLD_ID
```

Use saved identifiers for creature controls. `promote` can restore supervised operation, not unrestricted permission. Supported world types are `local_shell`, `worktree_read_only`, and `worktree_read_write` (`worktree` is an alias for the last). A worktree is a separate working copy of a Git project. Virtual-machine and container world types are unavailable. `--world` works in ordinary terminal mode, not chat.

## Memory, repeatable work, and checks

```sh
chimera memory remember KEY "fact to keep"
chimera memory list
chimera memory show MEMORY_ID
chimera memory forget MEMORY_ID
chimera memory compact
chimera skill capture NAME SESSION_ID --description "what it does"
chimera skill list
chimera skill inspect NAME
chimera skill run NAME
chimera eval define NAME --file src/example.rs --command "your check command"
chimera eval list
chimera eval run NAME
chimera eval compare CHECKPOINT_A CHECKPOINT_B
chimera trace live
chimera trace show SESSION_ID
chimera trace export SESSION_ID
```

`forget` archives a memory; `compact` combines exact duplicates. A skill saves a completed objective to run again. It does not freeze tool arguments or grant permission. Evaluation commands run real checks. `trace live` follows saved event types until Ctrl+C; `trace show` displays saved conversation text.

## Background work

```sh
chimera schedule hourly "Review changed source files."
chimera schedule daily "Review changed source files."
chimera schedule every:900 "Review changed source files."
chimera watch "Review changed source files." --pattern "src/**"
chimera up
chimera daemon status
chimera jobs list
chimera jobs inspect JOB_ID
chimera jobs pause JOB_ID
chimera jobs resume JOB_ID
chimera jobs cancel JOB_ID
chimera down
```

`daemon start` and `daemon stop` are alternatives to `up` and `down`. `daemon serve` runs in the current terminal. Schedule frequencies also accept `once:DATE_WITH_TIME_ZONE` and `cron:FIVE_NUMERIC_UTC_FIELDS`. The manual explains approvals and interrupted jobs.

## Optional browser, device, and external tools

```sh
chimera browser open https://example.com --allow-origin https://example.com --actions actions.json --output-dir evidence
chimera phone boot PROFILE --app app.apk --package APP_PACKAGE --network
chimera mcp --config servers.json tools SERVER
chimera mcp --config servers.json call SERVER TOOL --args '{"key":"value"}'
chimera mcp --config servers.json resources SERVER
chimera mcp --config servers.json read SERVER RESOURCE_URI
chimera mcp --config servers.json healthcheck SERVER
chimera run "objective" --mcp-config servers.json
```

`mcp` connects external tool programs. Starting them and calling their tools requires approval. `--mcp-config` cannot be combined with `--world` or interactive chat. Browser and Android commands need their dependencies installed. See the [manual](USER_MANUAL.md#optional-connections) before using them.

## Notifications

```sh
chimera notify destination local --terminal
chimera notify destination NAME --url HTTPS_URL
chimera notify destinations
chimera notify disable NAME
chimera notify send NAME "Subject" "Message body"
chimera notify approval ACTION_ID --destination NAME
chimera notify list
chimera notify inspect MESSAGE_ID
chimera notify inbox
chimera notify acknowledge MESSAGE_ID
```

Sending requires review. A message receipt never approves an action. The recipient must approve or deny the exact action from an authenticated terminal for this project.

## Common flags

`--format human` is the default. `--format json` gives structured output for scripts; interactive chat requires human output. `--profile read-only` restricts that invocation. `--profile supervised` still respects saved project restrictions. `-v` or `--verbose` enables extra diagnostics. `-h` and `-V` mean help and version.
