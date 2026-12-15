//! chimera-tui::runner — The main event loop that drives the terminal.
//!
//! Enters raw mode, creates a ratatui terminal on stdout, polls keyboard
//! events, draws frames at the frame budget, and integrates with the agent
//! loop via a channel-based streaming model.

use crate::message::SystemKind;
use chimera_core::{
    agent::{AgentConfig, DoneReason},
    runtime::{RunEvent, SavedSession},
};
use chimera_tools::ToolRouter;
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Stdout};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, Once};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;

use crate::chat;
use crate::input::InputBar;
use crate::message::{Message, MessageLog};
use crate::status::StatusInfo;
use crate::theme::{Palette, Styles};

// ---------------------------------------------------------------------------
// Terminal setup/teardown
// ---------------------------------------------------------------------------

pub type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

thread_local! {
    // Terminal ownership stays on the thread that enabled raw mode.
    static TERMINAL_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

fn install_terminal_panic_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TERMINAL_ACTIVE.try_with(Cell::get).unwrap_or(false) {
                let _ = restore_terminal();
            }
            previous(info);
        }));
    });
}

/// Initialize the terminal for full-screen TUI rendering.
pub fn init_terminal() -> Result<TuiTerminal> {
    install_terminal_panic_hook();
    enable_raw_mode().context("failed to enable raw mode")?;
    TERMINAL_ACTIVE.with(|active| active.set(true));
    let mut stdout = io::stdout();
    let result = (|| {
        execute!(
            stdout,
            EnterAlternateScreen,
            event::EnableBracketedPaste,
            event::EnableMouseCapture
        )
        .context("failed to enter alternate screen")?;
        Terminal::new(CrosstermBackend::new(stdout)).context("failed to create terminal")
    })();
    if result.is_err() {
        let _ = restore_terminal();
    }
    result
}

/// Restore the terminal to its original state.
pub fn restore_terminal() -> Result<()> {
    TERMINAL_ACTIVE.with(|active| active.set(false));
    let raw = disable_raw_mode().context("failed to disable raw mode");
    let screen = execute!(
        io::stdout(),
        event::DisableBracketedPaste,
        event::DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    )
    .context("failed to leave alternate screen");
    raw?;
    screen?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Events the TUI processes.
pub enum TuiEvent {
    /// A keyboard event.
    Key(KeyEvent),
    /// A tick (frame budget elapsed).
    Tick,
    /// A message from the agent loop (streaming text, tool calls, etc.).
    AgentMessage(AgentUpdate),
    /// The agent loop finished.
    AgentDone,
    /// A user-submitted objective or command.
    Submit(String),
    Queued(String, bool, String),
    DialogAction(String, Vec<String>),
    DialogClosed,
}

/// Updates pushed from the agent loop into the TUI.
#[derive(Debug, Clone)]
pub enum AgentUpdate {
    /// Incremental streaming text from the model.
    TextDelta(String),
    /// The model finished a text turn.
    TextDone,
    /// A tool call started.
    ToolCallStart { name: String, arguments: String },
    /// A tool call completed.
    ToolCallResult {
        name: String,
        result: String,
        ok: bool,
        duration_ms: u64,
    },
    /// An iteration boundary.
    Iteration { n: usize },
    /// A system status message.
    System {
        text: String,
        kind: crate::message::SystemKind,
    },
    /// Token usage update.
    Tokens { prompt: u64, completion: u64 },
}

// ---------------------------------------------------------------------------
// TUI state
// ---------------------------------------------------------------------------

enum HistoryRead {
    Search {
        query: String,
        hits: Vec<(usize, Message)>,
    },
    Page(crate::history::Page, bool),
}
struct HistoryJob(tokio::task::JoinHandle<Result<HistoryRead>>, uuid::Uuid);
impl Drop for HistoryJob {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The full interactive TUI session state.
pub struct Tui {
    pub styles: Styles,
    pub log: MessageLog,
    pub input: InputBar,
    pub status: StatusInfo,
    pub objective: String,
    pub should_quit: bool,
    pub plan_mode: bool,
    pub read_only: bool,
    queued: VecDeque<(String, bool)>,
    queue_paused: bool,
    queue_session: Option<String>,
    queued_in_flight: bool,
    interrupt_pending: bool,
    dismiss_helpers_pending: bool,
    search_hits: Vec<(usize, Message)>,
    search_query: String,
    running_turn: Option<(String, bool)>,
    failed_turn: Option<(String, bool)>,
    history_view: Option<MessageLog>,
    history_page: usize,
    history_cursor: Option<usize>,
    history_end: Option<usize>,
    history_job: Option<HistoryJob>,
    history_gate: Arc<tokio::sync::Semaphore>,
    tool_views: Vec<Message>,
    pub show_help: bool,
    pub dialog: Option<crate::dialog::Dialog>,
    pub help_scroll: usize,
    /// Receiver for user-submit events.
    pub rx: mpsc::Receiver<TuiEvent>,
    /// Sender for user-submit events (cloned for input handling).
    pub tx: mpsc::Sender<TuiEvent>,
    /// Width hint for text wrapping (updated on resize).
    pub width: usize,
    /// Terminal height for computing the visible conversation rows.
    pub height: usize,
}

impl Tui {
    /// Create a new TUI session with the given objective and model info.
    pub fn new(objective: String, model: String, provider: String) -> Self {
        let (tx, rx) = mpsc::channel(16);
        Self {
            styles: Styles::dark(),
            log: MessageLog::new(100),
            input: InputBar::new(),
            status: StatusInfo {
                provider,
                model,
                mode: "RUN".into(),
                prompt_tokens: 0,
                completion_tokens: 0,
                usage_available: false,
                iteration: 0,
                max_iterations: 40,
                session_id: short_id(),
                tool_calls: 0,
                running: false,
                run_started: None,
                active_tool: None,
                project: String::new(),
                branch: String::new(),
                queued: 0,
                context_tokens: 0,
                context_window: None,
                detected_window: None,
            },
            objective: objective.clone(),
            should_quit: false,
            plan_mode: false,
            read_only: false,
            queued: VecDeque::new(),
            queue_paused: false,
            queue_session: None,
            queued_in_flight: false,
            interrupt_pending: false,
            dismiss_helpers_pending: false,
            search_hits: Vec::new(),
            search_query: String::new(),
            running_turn: None,
            failed_turn: None,
            history_view: None,
            history_page: 0,
            history_cursor: None,
            history_end: None,
            history_job: None,
            history_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            tool_views: Vec::new(),
            show_help: false,
            dialog: None,
            help_scroll: 0,
            rx,
            tx,
            width: 80,
            height: 24,
        }
    }

    /// Render a single frame.
    pub fn render(&self, f: &mut ratatui::Frame) {
        if self.show_help {
            crate::help::render_scrolled(f, &self.styles, self.help_scroll);
            return;
        }
        self.input
            .remember_render_width(chat::input_area_for_input(f.area(), &self.input));
        let mut visible_input = self.input.clone();
        visible_input.focused = self.dialog.is_none();
        chat::render(
            f,
            &self.styles,
            self.history_view.as_ref().unwrap_or(&self.log),
            &self.status,
            &visible_input,
            &self.objective,
            self.width,
        );
        if let Some(dialog) = &self.dialog {
            dialog.render(f, &self.styles);
        }
    }

    /// Handle a keyboard event.
    pub(crate) fn handle_key(&mut self, key: KeyEvent) {
        // Text and navigation may repeat; release events never perform an action.
        if key.kind == KeyEventKind::Release {
            return;
        }

        // Global keys first.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => {
                    self.queue_paused = true;
                    self.cancel_history();
                    self.dialog = None;
                    self.interrupt_pending = true;
                    self.dismiss_helpers_pending = true;
                    let _ = self.tx.try_send(TuiEvent::Submit("/cancel".into()));
                    return;
                }
                KeyCode::Char('q') => {
                    self.should_quit = true;
                    return;
                }
                KeyCode::Char('r') if self.dialog.is_none() && !self.show_help => {
                    self.history_picker("");
                    return;
                }
                KeyCode::Char('f') if self.dialog.is_none() && !self.show_help => {
                    self.search_form();
                    return;
                }
                KeyCode::Char('l') => {
                    // Toggle dark/light and remember the choice for next launch.
                    let is_dark = self.styles.palette.ember == Palette::dark().ember;
                    let theme = if is_dark { "light" } else { "dark" };
                    self.styles = if is_dark {
                        Styles::new(Palette::light())
                    } else {
                        Styles::dark()
                    };
                    if let Err(error) = chimera_config::set_theme(theme) {
                        self.log.push(Message::System {
                            text: format!("Theme applied, but it could not be saved: {error}"),
                            kind: SystemKind::Warning,
                        });
                    }
                    return;
                }
                _ => {}
            }
        }

        if let Some(dialog) = &mut self.dialog {
            match dialog.key(key) {
                crate::dialog::Outcome::Stay => {}
                crate::dialog::Outcome::Close => {
                    self.dismiss_helpers_pending = true;
                    self.cancel_history();
                    self.dialog = None;
                    let _ = self.tx.try_send(TuiEvent::DialogClosed);
                }
                crate::dialog::Outcome::Action(action, values) => {
                    let _ = self.tx.try_send(TuiEvent::DialogAction(action, values));
                }
            }
            return;
        }
        // Help overlay.
        if self.show_help {
            match key.code {
                KeyCode::Char('?') | KeyCode::Esc | KeyCode::Char('q') => {
                    self.show_help = false;
                }
                KeyCode::Up => self.help_scroll = self.help_scroll.saturating_sub(1),
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                KeyCode::Down | KeyCode::PageDown => {
                    let step = if key.code == KeyCode::Down { 1 } else { 10 };
                    let area =
                        ratatui::layout::Rect::new(0, 0, self.width as u16, self.height as u16);
                    let limit = crate::help::scroll_limit(area, &self.styles);
                    self.help_scroll = self.help_scroll.saturating_add(step).min(limit);
                }
                _ => {}
            }
            return;
        }

        if self.input.handle_edit_key(key) {
            return;
        }
        // Input bar handling.
        match key.code {
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
            {
                self.input.insert_char('\n');
            }
            KeyCode::Enter => {
                // Enter with a highlighted suggestion completes it instead of
                // submitting, so arrow-selected commands never fire by surprise.
                if self.input.suggestion_sel.is_some() && !self.input.suggestions.is_empty() {
                    self.input.accept_suggestion();
                } else {
                    let text = self.input.submit();
                    if !text.trim().is_empty() {
                        let _ = self.tx.try_send(TuiEvent::Submit(text));
                    }
                }
            }
            KeyCode::F(2) => {
                let _ = self.tx.try_send(TuiEvent::Submit("/connect".into()));
            }
            KeyCode::F(1) => {
                self.show_help = true;
                self.help_scroll = 0;
            }
            KeyCode::Tab => {
                if !self.input.suggestions.is_empty() {
                    // Tab completes the highlighted (or first) slash command.
                    self.input.accept_suggestion();
                } else if let Some(Message::ToolCall { expanded, .. }) = self
                    .log
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|m| matches!(m, Message::ToolCall { .. }))
                {
                    *expanded = !*expanded;
                }
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                let limit = self.scroll_limit();
                self.view_log_mut().scroll_up(limit);
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                let limit = self.scroll_limit();
                self.view_log_mut().scroll_offset = self.view_log_mut().scroll_offset.min(limit);
                self.view_log_mut().scroll_down();
            }
            KeyCode::BackTab => {
                // Shift+Tab folds every tool card at once.
                for message in &mut self.log.messages {
                    if let Message::ToolCall { expanded, .. } = message {
                        *expanded = false;
                    }
                }
            }
            KeyCode::Up => {
                if key.modifiers.contains(KeyModifiers::ALT) {
                    self.input.history_prev();
                } else if self.input.suggestions.is_empty() {
                    if !self.input.cursor_up() {
                        self.input.history_prev();
                    }
                } else {
                    self.input.suggestion_prev();
                }
            }
            KeyCode::Down => {
                if key.modifiers.contains(KeyModifiers::ALT) {
                    self.input.history_next();
                } else if self.input.suggestions.is_empty() {
                    if !self.input.cursor_down() {
                        self.input.history_next();
                    }
                } else {
                    self.input.suggestion_next();
                }
            }
            KeyCode::PageUp => {
                let limit = self.scroll_limit();
                for _ in 0..10 {
                    self.view_log_mut().scroll_up(limit);
                }
            }
            KeyCode::PageDown => {
                let limit = self.scroll_limit();
                self.view_log_mut().scroll_offset = self.view_log_mut().scroll_offset.min(limit);
                for _ in 0..10 {
                    self.view_log_mut().scroll_down();
                }
            }
            KeyCode::Backspace => {
                self.input.backspace();
            }
            KeyCode::Delete => {
                self.input.delete_char();
            }
            KeyCode::Left => {
                if key.modifiers.contains(KeyModifiers::ALT) {
                    self.input.cursor_word_left();
                } else {
                    self.input.cursor_left();
                }
            }
            KeyCode::Right => {
                if key.modifiers.contains(KeyModifiers::ALT) {
                    self.input.cursor_word_right();
                } else if !self.input.accept_right_suggestion() {
                    self.input.cursor_right();
                }
            }
            KeyCode::Home => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    self.input.cursor_buffer_home();
                } else {
                    self.input.cursor_home();
                }
            }
            KeyCode::End => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    self.input.cursor_buffer_end();
                } else {
                    self.input.cursor_end();
                }
            }
            KeyCode::Char(' ') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Clear screen
                self.clear_view();
            }
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Compose the draft in the external editor; the command goes
                // through the normal path so the running request is honored.
                let _ = self.tx.try_send(TuiEvent::Submit("/editor".into()));
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.insert_char(c);
            }
            _ => {}
        }
    }

    fn scroll_limit(&self) -> usize {
        let area = chat::message_area_for_input(
            ratatui::layout::Rect::new(0, 0, self.width as u16, self.height as u16),
            &self.input,
        );
        self.history_view
            .as_ref()
            .unwrap_or(&self.log)
            .to_lines(&self.styles, area.width as usize)
            .len()
            .saturating_sub(area.height as usize)
    }

    /// Apply an agent update to the message log.
    pub fn apply_agent_update(&mut self, update: AgentUpdate) {
        self.status.running = true;
        if self.status.run_started.is_none() {
            self.status.run_started = Some(std::time::Instant::now());
        }
        match update {
            AgentUpdate::TextDelta(text) => {
                self.status.active_tool = None;
                // Append to the last assistant message if streaming, else create one.
                let mut grow = 0usize;
                if let Some(Message::Assistant {
                    text: existing,
                    streaming: true,
                }) = self.log.last_mut()
                {
                    let before = existing.split('\n').count();
                    existing.push_str(&text);
                    grow = existing.split('\n').count() - before;
                } else {
                    self.log.push(Message::Assistant {
                        text,
                        streaming: true,
                    });
                }
                // A detached reader's place must survive streaming text.
                if !self.log.follow {
                    self.log.scroll_offset += grow;
                }
            }
            AgentUpdate::TextDone => {
                if let Some(Message::Assistant { streaming, .. }) = self.log.last_mut() {
                    *streaming = false;
                }
            }
            AgentUpdate::ToolCallStart { name, arguments } => {
                self.status.tool_calls += 1;
                self.status.active_tool = Some(name.clone());
                self.log.push(Message::ToolCall {
                    id: format!("tc-{}", self.status.tool_calls),
                    name,
                    arguments,
                    result: None,
                    ok: None,
                    duration_ms: None,
                    expanded: false,
                });
            }
            AgentUpdate::ToolCallResult {
                name,
                result,
                ok,
                duration_ms,
            } => {
                // Approval and decision notices can follow the tool card.
                // Match the latest unfinished call, leaving completed cards intact.
                if let Some(Message::ToolCall { name: tn, result: r, ok: o, duration_ms: d, .. }) =
                    self.log.messages.iter_mut().rev().find(|message|matches!(message,Message::ToolCall{name:tn,result:None,..} if *tn==name))
                {
                    if *tn == name {
                        *r = Some(result);
                        *o = Some(ok);
                        *d = Some(duration_ms);
                        self.status.active_tool = None;
                    }
                }
            }
            AgentUpdate::Iteration { n } => {
                self.status.iteration = n;
                self.log.push(Message::Divider {
                    label: format!("Iteration {n}"),
                });
            }
            AgentUpdate::System { text, kind } => {
                self.log.push(Message::System { text, kind });
            }
            AgentUpdate::Tokens { prompt, completion } => {
                self.status.prompt_tokens = prompt;
                self.status.completion_tokens = completion;
            }
        }
    }
}

impl Tui {
    fn view_log_mut(&mut self) -> &mut MessageLog {
        self.history_view.as_mut().unwrap_or(&mut self.log)
    }
    fn clear_view(&mut self) {
        if self.status.running {
            self.dialog = Some(crate::dialog::Dialog::text(
                "Screen retained",
                "Finish or cancel current work before clearing the screen.",
                "Pending tool results remain attached to their live cards.",
                vec![],
            ));
            return;
        }
        self.cancel_history();
        // Only remove an entry after it has been preserved successfully.
        while let Some(message) = self.log.messages.front() {
            let result = match &mut self.log.archive {
                Some(archive) => archive.append(message),
                None => Err(anyhow::anyhow!("scrollback is unavailable")),
            };
            if let Err(error) = result {
                self.log.archive_error = Some(error.to_string());
                self.dialog = Some(crate::dialog::Dialog::text(
                    "Screen retained",
                    "Could not preserve screen history. Remaining entries are still visible.",
                    error.to_string(),
                    vec![],
                ));
                return;
            }
            self.log.messages.pop_front();
        }
        self.log.scroll_offset = 0;
        self.log.follow = true;
        self.history_view = None;
        self.history_page = 0;
        self.history_cursor = None;
        self.history_end = None;
        self.notice("Screen cleared; conversation context is retained. /new starts fresh; /load-older inspects earlier output.");
    }
    fn notice(&mut self, text: &str) {
        self.log.push(Message::System {
            text: text.into(),
            kind: SystemKind::Info,
        });
    }
    fn attach_scrollback(&mut self, root: &std::path::Path) {
        match crate::history::Archive::create(root) {
            Ok(archive) => self.log.archive = Some(archive),
            Err(error) => self.log.archive_error = Some(error.to_string()),
        }
    }
    fn reset_log(&mut self, root: &std::path::Path) {
        self.cancel_history();
        self.log = MessageLog::new(100);
        self.attach_scrollback(root);
        self.history_view = None;
        self.history_page = 0;
        self.history_cursor = None;
        self.history_end = None;
    }
    fn restore_messages(&mut self, messages: &[chimera_llm::Message]) {
        for message in messages {
            match message.role {
                chimera_llm::Role::User => self.log.push(Message::User { text: message.content.clone().unwrap_or_default() }),
                chimera_llm::Role::Assistant => {
                    if let Some(text) = &message.content { if !text.is_empty() { self.log.push(Message::Assistant { text: text.clone(), streaming: false }); } }
                    for call in &message.tool_calls { self.log.push(Message::ToolCall { id: call.id.clone(), name: call.function.name.clone(), arguments: call.function.arguments.clone(), result: None, ok: None, duration_ms: None, expanded: false }); }
                }
                chimera_llm::Role::Tool => {
                    if let Some(Message::ToolCall { result, .. }) = self.log.messages.iter_mut().rev().find(|m| matches!(m, Message::ToolCall { id, .. } if Some(id) == message.tool_call_id.as_ref())) { *result = message.content.clone(); }
                }
                _ => {}
            }
        }
    }
    fn effective_read_only(&self) -> bool {
        self.read_only || self.plan_mode
    }
    fn allow_mutating_action(&mut self, action: &str) -> bool {
        if self.effective_read_only() {
            self.notice(&format!("PLAN/read-only mode does not allow {action}. Use /run in a supervised process to allow changes."));
            return false;
        }
        true
    }
    fn allow_session_action(&mut self, action: &str) -> bool {
        let switches = action.starts_with("sessions:open:")
            || action.starts_with("sessions:restore:")
            || action.starts_with("sessions:quarantine:")
            || action.starts_with("sessions:quarantine-confirm:")
            || action == "sessions:create";
        if switches && (self.has_queued_work() || self.status.running) {
            self.dialog = None;
            self.notice("Finish or move queued requests back to the composer before switching conversations. Pending requests belong to this conversation.");
            return false;
        }
        true
    }
    fn show_session(&mut self, root: &std::path::Path, resumed: &SavedSession) {
        self.reset_log(root);
        self.failed_turn = None;
        self.running_turn = None;
        self.restore_messages(&resumed.messages);
        self.objective.clear();
        self.status.prompt_tokens = 0;
        self.status.completion_tokens = 0;
        self.status.tool_calls = 0;
        self.status.iteration = 0;
        self.status.usage_available = false;
        self.status.context_tokens = estimate_context(&resumed.messages, "");
        self.status.session_id = resumed.id.to_string();
        self.notice("Conversation opened in this screen. Your unsent text is ready to send.");
    }
    fn select_mode(&mut self, command: &str) -> bool {
        if command == "/run" && self.read_only {
            self.notice("This process was launched read-only. Restart with the supervised profile to allow changes.");
            return false;
        }
        self.plan_mode = command == "/plan";
        if !self.status.running {
            self.status.mode = if self.plan_mode { "PLAN" } else { "RUN" }.into();
        }
        self.notice(if self.plan_mode {
            "PLAN stays selected for follow-ups. Use /run to allow approved changes."
        } else {
            "RUN stays selected for follow-ups. File changes still require approval."
        });
        true
    }
    fn enqueue(&mut self, text: String, plan: bool) -> bool {
        if self.queued.len() + usize::from(self.queued_in_flight) >= 8 {
            self.notice("Queue is full (8 requests). Your draft is retained; /queue lets you edit pending requests.");
            return false;
        }
        if self
            .queue_session
            .as_ref()
            .is_some_and(|id| id != &self.status.session_id)
            && self.has_queued_work()
        {
            self.notice("Pending requests belong to another conversation. Move them back to the composer before adding work here.");
            return false;
        }
        if !self.has_queued_work() {
            self.queue_session = Some(self.status.session_id.clone());
        }
        self.queued.push_back((text, plan));
        self.status.queued = self.queued.len() + usize::from(self.queued_in_flight);
        self.notice(&format!(
            "Queued request {} ({}). /queue inspects or edits pending work.",
            self.queued.len(),
            if plan { "PLAN" } else { "RUN" }
        ));
        true
    }
    fn has_queued_work(&self) -> bool {
        !self.queued.is_empty() || self.queued_in_flight
    }
    fn pop_queued_event(&mut self) -> Option<TuiEvent> {
        if self.queued_in_flight {
            return None;
        }
        let (text, plan) = self.queued.pop_front()?;
        let origin = self
            .queue_session
            .get_or_insert_with(|| self.status.session_id.clone())
            .clone();
        self.queued_in_flight = true;
        self.status.queued = self.queued.len() + 1;
        Some(TuiEvent::Queued(text, plan, origin))
    }
    fn retain_queued(&mut self, text: String, plan: bool, origin: String) {
        self.queued_in_flight = false;
        self.queue_session = Some(origin);
        self.queued.push_front((text, plan));
        self.queue_paused = true;
        self.status.queued = self.queued.len();
    }
    fn accept_queued(
        &mut self,
        text: String,
        plan: bool,
        origin: String,
    ) -> Option<(String, bool)> {
        self.queued_in_flight = false;
        if self.queue_paused || origin != self.status.session_id {
            self.retain_queued(text, plan, origin);
            self.notice("Queued work remains paused in its original conversation. Move requests back to the composer to change conversations.");
            return None;
        }
        self.status.queued = self.queued.len();
        Some((text, plan))
    }
    fn retry_request(&mut self) -> Option<(String, bool)> {
        if self.status.running {
            self.notice("A request is still running. Wait or use /cancel before retrying.");
            return None;
        }
        if let Some(request) = self.failed_turn.clone() {
            self.notice(
                "Retrying the failed request with your current model. Saved progress is retained.",
            );
            Some(request)
        } else {
            self.notice(
                "No failed request is waiting to retry. Use Ctrl+R to restore an earlier input.",
            );
            None
        }
    }
    fn latest(&mut self) {
        self.cancel_history();
        self.dialog = None;
        self.history_view = None;
        self.history_page = 0;
        self.history_cursor = None;
        self.history_end = None;
        self.log.scroll_to_bottom();
    }
    fn history_picker(&mut self, query: &str) {
        self.dialog = Some(crate::dialog::Dialog::choices(
            "Find a previous input",
            "Type to filter. Enter restores a request to your draft; nothing is sent. Esc keeps your draft.",
            self.input.search_history(query).into_iter().map(|text| {
                crate::dialog::Choice::new(text.lines().next().unwrap_or_default(), "Restore to composer", format!("history:restore:{text}")).with_search_text(text)
            }).collect(),
        ));
    }
    fn queue_item(&mut self, index: usize) {
        let Some((text, _)) = self.queued.get(index) else {
            self.queue_command("");
            return;
        };
        let mut rows = vec![
            crate::dialog::Choice::new(
                "Edit in composer",
                text.lines().next().unwrap_or_default(),
                format!("queue:edit:{index}"),
            ),
            crate::dialog::Choice::new(
                "Remove from queue",
                "Keep a recovery copy in input history; no request is sent",
                format!("queue:remove:{index}"),
            ),
        ];
        if index > 0 {
            rows.push(crate::dialog::Choice::new(
                "Move earlier",
                "Move up one place",
                format!("queue:up:{index}"),
            ));
        }
        if index + 1 < self.queued.len() {
            rows.push(crate::dialog::Choice::new(
                "Move later",
                "Move down one place",
                format!("queue:down:{index}"),
            ));
        }
        rows.push(crate::dialog::Choice::new(
            "Back to queue",
            "Keep requests unchanged",
            "queue:back",
        ));
        self.dialog = Some(crate::dialog::Dialog::choices(
            "Manage queued request",
            "Choose what happens to this waiting request.",
            rows,
        ));
    }
    fn search_results(&mut self) {
        let rows = self
            .search_hits
            .iter()
            .enumerate()
            .map(|(i, (_, message))| {
                let text = message.plain_text();
                let needle = self.search_query.to_lowercase();
                let line = text
                    .lines()
                    .find(|line| line.to_lowercase().contains(&needle))
                    .unwrap_or(&text);
                crate::dialog::Choice::new(
                    format!("Match {} · {}", i + 1, line),
                    "Enter to inspect highlighted text and navigate matches",
                    format!("transcript:hit:{i}"),
                )
            })
            .collect();
        self.dialog = Some(crate::dialog::Dialog::choices(
            "Conversation search results",
            &format!(
                "{} matches for '{}' (up to 50 archived plus live output). Enter opens a match; Esc returns to chat.",
                self.search_hits.len(),
                self.search_query
            ),
            rows,
        ));
    }
    fn search_hit(&mut self, index: usize) {
        let Some((_, message)) = self.search_hits.get(index) else {
            return;
        };
        let mut actions = vec![crate::dialog::Choice::new(
            "Jump to conversation",
            "Show this match in context",
            format!("transcript:jump:{index}"),
        )];
        if index > 0 {
            actions.push(crate::dialog::Choice::new(
                "Previous match",
                "Inspect the preceding hit",
                format!("transcript:hit:{}", index - 1),
            ));
        }
        if index + 1 < self.search_hits.len() {
            actions.push(crate::dialog::Choice::new(
                "Next match",
                "Inspect the following hit",
                format!("transcript:hit:{}", index + 1),
            ));
        }
        actions.push(crate::dialog::Choice::new(
            "All matches",
            "Return to result list",
            "transcript:results",
        ));
        self.dialog = Some(crate::dialog::Dialog::highlighted_text(
            "Search match",
            &format!(
                "Match {} of {}. Left/Right choose an action; Enter activates it.",
                index + 1,
                self.search_hits.len()
            ),
            message.plain_text(),
            &self.search_query,
            actions,
        ));
    }
    fn scroll_transcript(&mut self, up: bool, steps: usize) {
        let limit = self.scroll_limit();
        let at_oldest = self.view_log_mut().scroll_offset >= limit;
        if up
            && at_oldest
            && self.history_job.is_none()
            && self
                .log
                .archive
                .as_ref()
                .is_some_and(|a| self.history_cursor.unwrap_or(a.count) > 0)
        {
            if let Err(error) = self.load_older() {
                self.notice(&format!("Earlier output could not be loaded: {error}. Use /sessions to reopen saved work."));
            }
            return;
        }
        for _ in 0..steps {
            let log = self.view_log_mut();
            if up {
                log.scroll_up(limit);
            } else {
                log.scroll_offset = log.scroll_offset.min(limit);
                log.scroll_down();
            }
        }
        if !up
            && self.history_view.as_ref().is_some_and(|v| v.at_bottom())
            && self.history_job.is_none()
        {
            if let Some(archive) = self.log.archive.clone() {
                let end = self.history_end.unwrap_or(archive.count);
                if end < archive.count {
                    let next = (end + 100).min(archive.count);
                    self.start_history_read(
                        "Loading the next transcript page. Your draft and live work are unchanged.",
                        move || {
                            archive
                                .page_before(next, next - end)
                                .map(|page| HistoryRead::Page(page, true))
                        },
                    );
                    return;
                }
            }
            self.latest();
        }
    }
    fn queue_command(&mut self, argument: &str) {
        if argument.trim() == "resume" {
            self.queue_paused = false;
            self.notice("Queued work will continue after the current request.");
            return;
        }
        let mut rows = vec![crate::dialog::Choice::new(
            "Resume queued work",
            "Continue in order; every request retains its selected mode.",
            "queue:resume",
        )];
        rows.extend(self.queued.iter().enumerate().map(|(i, (text, plan))| {
            crate::dialog::Choice::new(
                format!("{} · {}", i + 1, if *plan { "PLAN" } else { "RUN" }),
                text.lines().next().unwrap_or_default(),
                format!("queue:item:{i}"),
            )
        }));
        self.dialog = Some(crate::dialog::Dialog::choices("Queued requests", "Enter on a request to edit, remove or reorder it. Resume continues in order. Esc keeps the queue.", rows));
    }
    fn search_form(&mut self) {
        self.dialog = Some(crate::dialog::Dialog::form(
            "Search conversation",
            "Find literal text in current and archived screen output.",
            vec![crate::dialog::Field::new("Search", "", false)],
            "transcript:search",
        ));
    }
    fn cancel_history(&mut self) {
        self.history_job = None;
    }
    fn start_history_read(
        &mut self,
        note: &str,
        read: impl FnOnce() -> Result<HistoryRead> + Send + 'static,
    ) {
        self.cancel_history();
        let gate = self.history_gate.clone();
        let dialog = crate::dialog::Dialog::busy("Conversation history", note);
        let identity = dialog.identity();
        self.history_job = Some(HistoryJob(
            tokio::spawn(async move {
                let permit = gate
                    .acquire_owned()
                    .await
                    .context("history reader stopped")?;
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    read()
                })
                .await
                .context("history reader failed")?
            }),
            identity,
        ));
        self.dialog = Some(dialog);
    }
    async fn poll_history(&mut self) {
        if self.history_job.is_none() {
            return;
        }
        if !self.dialog.as_ref().is_some_and(|dialog| {
            self.history_job
                .as_ref()
                .is_some_and(|job| job.1 == dialog.identity())
        }) {
            self.cancel_history();
            return;
        }
        if !self
            .history_job
            .as_ref()
            .is_some_and(|job| job.0.is_finished())
        {
            return;
        }
        let Some(mut job) = self.history_job.take() else {
            return;
        };
        let result = (&mut job.0)
            .await
            .context("history reader stopped")
            .and_then(|result| result);
        match result {
            Ok(HistoryRead::Search { query, hits }) => {
                self.search_query = query;
                self.search_hits = hits;
                self.search_results();
            }
            Ok(HistoryRead::Page(page, newer)) => {
                self.dialog = None;
                self.history_cursor = Some(page.before);
                self.history_end = Some(page.before + page.messages.len());
                if page.messages.is_empty() {
                    self.notice("No older screen output remains. /latest returns to live output.");
                    return;
                }
                self.history_page += 1;
                let mut view = MessageLog::new(101);
                view.push(Message::System { text: format!("Earlier transcript · page {} · Scroll for adjacent pages · /latest returns to live work", self.history_page), kind: SystemKind::Info });
                for message in page.messages {
                    view.push(message);
                }
                let height = chat::message_area_for_input(
                    ratatui::layout::Rect::new(0, 0, self.width as u16, self.height as u16),
                    &self.input,
                )
                .height as usize;
                // `scroll_offset` is the distance from the BOTTOM of the log
                // (0 = newest rows visible). An older page must open at its
                // LATEST rows, the bottom adjoining where the reader came
                // from, so offset 0; a newer page opens at its EARLIEST rows,
                // the top, so the maximum offset. The previous logic had these
                // swapped, so each page opened at its far edge and the very
                // next scroll crossed another boundary instead of reading on.
                view.scroll_offset = if newer {
                    view.to_lines(&self.styles, self.width)
                        .len()
                        .saturating_sub(height)
                } else {
                    0
                };
                view.follow = false;
                self.history_view = Some(view);
            }
            Err(error) => {
                self.dialog = Some(crate::dialog::Dialog::text(
                    "History unavailable",
                    "Conversation and draft are retained. Escape returns to chat.",
                    error.to_string(),
                    vec![],
                ));
            }
        }
    }
    fn search(&mut self, query: &str) -> Result<()> {
        if query.trim().is_empty() {
            self.search_form();
            return Ok(());
        }
        let archive = self.log.archive.clone();
        let live: Vec<_> = self.log.messages.iter().cloned().collect();
        let query = query.to_string();
        self.start_history_read(
            "Searching saved screen output. Esc cancels; chat can continue in the background.",
            move || {
                let archived_count = archive.as_ref().map_or(0, |a| a.count);
                let mut hits = match archive {
                    Some(archive) => archive.search_locations(&query, 50)?,
                    None => Vec::new(),
                };
                let needle = query.to_lowercase();
                hits.extend(
                    live.into_iter()
                        .enumerate()
                        .filter(|(_, message)| {
                            message.plain_text().to_lowercase().contains(&needle)
                        })
                        .map(|(i, m)| (archived_count + i, m)),
                );
                Ok(HistoryRead::Search { query, hits })
            },
        );
        Ok(())
    }
    fn load_older(&mut self) -> Result<()> {
        if let Some(error) = &self.log.archive_error {
            self.notice(&format!("Scrollback could not be fully preserved: {error}. Saved conversation records remain available through /sessions."));
        }
        let Some(archive) = self.log.archive.clone() else {
            self.notice("No older screen output remains. /latest returns to live output.");
            return Ok(());
        };
        let before = self.history_cursor.unwrap_or(archive.count);
        self.start_history_read("Loading earlier screen output. Esc cancels; new output will not shift this page's boundaries.", move || {
            archive.page_before(before, 100).map(|page| HistoryRead::Page(page, false))
        });
        Ok(())
    }
    fn tools_view(&mut self) {
        self.tool_views = self
            .history_view
            .as_ref()
            .unwrap_or(&self.log)
            .messages
            .iter()
            .filter(|m| matches!(m, Message::ToolCall { .. }))
            .cloned()
            .collect();
        let rows = self
            .tool_views
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                let Message::ToolCall {
                    name, arguments, ..
                } = m
                else {
                    return None;
                };
                Some(crate::dialog::Choice::new(
                    format!("{} · {name}", i + 1),
                    arguments,
                    format!("transcript:tool:{i}"),
                ))
            })
            .collect();
        self.dialog = Some(crate::dialog::Dialog::choices("Inspect tool results", "Choose any tool in this transcript page. /load-older shows earlier pages; /latest returns to live output.", rows));
    }
    fn transcript_action(&mut self, action: &str, values: &[String]) -> Result<()> {
        if action == "transcript:search" {
            self.search(values.first().map(String::as_str).unwrap_or_default())?;
        } else if action == "transcript:results" {
            self.search_results();
        } else if let Some(index) = action
            .strip_prefix("transcript:hit:")
            .and_then(|v| v.parse::<usize>().ok())
        {
            self.search_hit(index);
        } else if let Some(index) = action
            .strip_prefix("transcript:jump:")
            .and_then(|v| v.parse::<usize>().ok())
        {
            if let Some((position, matched)) = self.search_hits.get(index).cloned() {
                let archived_count = self.log.archive.as_ref().map_or(0, |a| a.count);
                let mut view = MessageLog::new(30);
                if position < archived_count {
                    if let Some(archive) = self.log.archive.clone() {
                        let end = position + 1;
                        self.start_history_read(
                            "Opening the matching transcript location. Esc keeps your draft.",
                            move || {
                                archive
                                    .page_before(end, 20)
                                    .map(|page| HistoryRead::Page(page, false))
                            },
                        );
                        return Ok(());
                    }
                } else {
                    for message in &self.log.messages {
                        view.push(message.clone());
                    }
                }
                view.push(Message::System { text: format!("Located match: {}. Scroll up for surrounding output; /latest returns to newest work.", self.search_query), kind: SystemKind::Info });
                view.push(matched);
                view.scroll_to_bottom();
                self.history_view = Some(view);
                self.dialog = None;
            }
        } else if action == "queue:back" {
            self.queue_command("");
        } else if let Some(index) = action
            .strip_prefix("queue:item:")
            .and_then(|v| v.parse().ok())
        {
            self.queue_item(index);
        } else if let Some(index) = action
            .strip_prefix("queue:remove:")
            .and_then(|v| v.parse().ok())
        {
            if let Some((text, _)) = self.queued.remove(index) {
                self.input.record(&text);
                self.status.queued = self.queued.len();
                self.notice("Request removed from the queue. Ctrl+R can recover its text; nothing was sent.");
            }
            self.queue_command("");
        } else if let Some(index) = action
            .strip_prefix("queue:up:")
            .and_then(|v| v.parse::<usize>().ok())
        {
            if index > 0 && index < self.queued.len() {
                self.queued.swap(index, index - 1);
            }
            self.queue_command("");
        } else if let Some(index) = action
            .strip_prefix("queue:down:")
            .and_then(|v| v.parse::<usize>().ok())
        {
            if index + 1 < self.queued.len() {
                self.queued.swap(index, index + 1);
            }
            self.queue_command("");
        } else if action == "queue:resume" {
            self.queue_paused = false;
            self.dialog = None;
        } else if let Some(index) = action
            .strip_prefix("queue:edit:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if !self.input.is_empty() {
                self.notice(
                    "Keep or submit your current draft before moving a queued request into it.",
                );
                self.dialog = None;
            } else if let Some((text, plan)) = self.queued.remove(index) {
                self.plan_mode = plan;
                if !self.status.running {
                    self.status.mode = if plan { "PLAN" } else { "RUN" }.into();
                }
                self.input.set_buffer(&text);
                self.status.queued = self.queued.len();
                self.dialog = None;
            }
        } else if let Some(index) = action
            .strip_prefix("transcript:tool:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if let Some(Message::ToolCall {
                name,
                arguments,
                result,
                ..
            }) = self.tool_views.get(index)
            {
                self.dialog = Some(crate::dialog::Dialog::text(&format!("Tool result: {name}"), "Complete stored arguments and result. Scroll with arrows/Page keys; End reaches the end. Esc returns to chat.", format!("Arguments:\n{arguments}\n\nResult:\n{}", result.as_deref().unwrap_or("Still running; reopen after completion.")), vec![]));
            }
        }
        Ok(())
    }
    fn open_jobs(&mut self, jobs: &mut crate::jobs::Jobs, root: &std::path::Path) {
        self.dialog = Some(jobs.open(root.to_path_buf()));
    }
}

fn command_parts(text: &str, queued_mode: Option<bool>) -> (&str, &str) {
    if queued_mode.is_some() {
        ("", text)
    } else {
        let text = text.trim();
        text.split_once(' ').unwrap_or((text, ""))
    }
}

fn new_conversation(
    root: &std::path::Path,
    tui: &mut Tui,
    sessions: &mut crate::sessions::Sessions,
) -> bool {
    if !tui.allow_session_action("sessions:create") {
        return false;
    }
    tui.dialog = Some(sessions.create(root.to_path_buf()));
    true
}

async fn poll_sessions(
    root: &std::path::Path,
    tui: &mut Tui,
    sessions: &mut crate::sessions::Sessions,
    session: &mut Option<SavedSession>,
) {
    if let Some(resumed) = sessions.poll(&mut tui.dialog).await {
        if tui.allow_session_action("sessions:open:completed") {
            tui.show_session(root, &resumed);
            *session = Some(resumed);
        }
    }
}

async fn git_branch(root: &std::path::Path) -> String {
    let mut command = tokio::process::Command::new("git");
    command
        .args([
            "-c",
            &format!("safe.directory={}", root.display()),
            "symbolic-ref",
            "--short",
            "HEAD",
        ])
        .current_dir(root)
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(1), command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().into()
        }
        _ => "detached / no Git".into(),
    }
}

fn estimate_context(messages: &[chimera_llm::Message], objective: &str) -> u64 {
    let bytes = serde_json::to_vec(messages)
        .map(|v| v.len())
        .unwrap_or_default();
    (bytes + objective.len() + chimera_core::agent::DEFAULT_SYSTEM_PROMPT.len()).div_ceil(4) as u64
}

/// Generate a short session ID string.
fn short_id() -> String {
    let id = uuid::Uuid::new_v4().to_string();
    id[..8].to_string()
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

/// Start a saved conversation with the configured model.
pub async fn run_interactive(initial_objective: Option<String>) -> Result<()> {
    run_saved_interactive(initial_objective, None, None).await
}

pub async fn run_interactive_with_config(
    initial: Option<String>,
    model: String,
    provider: String,
) -> Result<()> {
    run_screen(initial, None, None, Some((model, provider))).await
}

pub async fn run_saved_interactive(
    initial: Option<String>,
    resume: Option<uuid::Uuid>,
    profile: Option<String>,
) -> Result<()> {
    run_screen(initial, resume, profile, None).await
}

/// A failed read must never make default settings eligible to run a request.
struct ScreenSettings {
    loaded: bool,
    overrides: Option<(String, String)>,
}

impl ScreenSettings {
    fn new(overrides: Option<(String, String)>) -> Self {
        Self {
            loaded: false,
            overrides,
        }
    }

    fn load(&mut self) -> Result<chimera_config::Config> {
        self.accept(chimera_config::Config::load())
    }

    fn accept(&mut self, result: Result<chimera_config::Config>) -> Result<chimera_config::Config> {
        self.loaded = false;
        // Parsing errors may contain private file values. Keep details out of chat.
        let mut config =
            result.map_err(|_| anyhow::anyhow!("Model settings could not be read."))?;
        config.apply_process_environment().map_err(|_| anyhow::anyhow!("Process model settings could not be applied. Review CHIMERA settings and use /reload."))?;
        if let Some((model, provider)) = &self.overrides {
            config.provider.model = model.clone();
            config.provider.name = provider.clone();
        }
        config
            .validate_credentials()
            .map_err(|_| anyhow::anyhow!("Model setup needed."))?;
        self.loaded = true;
        Ok(config)
    }

    fn ready(&self, config: &chimera_config::Config) -> bool {
        self.loaded && config.validate_credentials().is_ok()
    }

    /// Revalidate a project model choice applied on top of the current config.
    /// After a FAILED initial read this is a no-op that returns the config for
    /// display only: the failed-read gate stays closed, so an environment
    /// fallback the owner never chose can never become eligible to run. The
    /// gate reopens only through `accept` on an explicit successful load.
    fn apply_project_choice(
        &mut self,
        config: chimera_config::Config,
    ) -> Result<chimera_config::Config> {
        if !self.loaded {
            return Ok(config);
        }
        self.accept(Ok(config))
    }
}

/// The config a `/model NAME` edit applies to: the connection the owner
/// already chose through `/connect` when one is pending, else the running
/// config. Building on the running config would overwrite a pending
/// connection's address and credentials with the old ones.
fn model_choice(
    config: &chimera_config::Config,
    pending: Option<&chimera_config::Config>,
    model: &str,
) -> Option<chimera_config::Config> {
    let mut changed = pending.unwrap_or(config).clone();
    changed.provider.model = model.trim().into();
    changed.validate().ok().map(|()| changed)
}

fn show_setup_needed(tui: &mut Tui) {
    tui.status.running = false;
    tui.status.mode = "SETUP".into();
    tui.log.push(Message::System {
        text: "Model setup needed. Use /connect to choose a provider and enter its key. Your request has not been sent.".into(),
        kind: SystemKind::Warning,
    });
}

fn select_next_config(
    tui: &mut Tui,
    config: &mut chimera_config::Config,
    pending: &mut Option<chimera_config::Config>,
    selected: chimera_config::Config,
    running: bool,
    scope: &str,
) {
    if running {
        let model = selected.provider.model.clone();
        *pending = Some(selected);
        tui.notice(&format!("{model} selected for {scope}. Current work keeps its model; this choice starts with the next request."));
    } else {
        *config = selected;
        tui.status.model = config.provider.model.clone();
        tui.status.provider = config.provider.name.clone();
        // The limit in use belongs to the model, so a new choice clears both
        // the chat's /context setting and whatever the service reported before.
        tui.status.context_window = None;
        tui.status.detected_window = None;
        tui.notice(&format!(
            "{} is ready for {scope}. Your draft is ready to send.",
            config.provider.model
        ));
    }
}

/// Report a saved default model, naming any override this process keeps using.
#[cfg(test)]
fn model_saved_message(config: &chimera_config::Config, provider: &str, chosen: &str) -> String {
    if config.provider.model == chosen {
        format!(
            "{chosen} is saved as your default model for {provider}. Your draft is ready to send."
        )
    } else {
        format!("{chosen} is saved as your default model for {provider}, but this session keeps using {} until CHIMERA is restarted.", config.provider.model)
    }
}

async fn run_screen(
    initial: Option<String>,
    resume: Option<uuid::Uuid>,
    profile: Option<String>,
    overrides: Option<(String, String)>,
) -> Result<()> {
    let mut settings = ScreenSettings::new(overrides);
    let mut config = settings.load().unwrap_or_default();
    anyhow::ensure!(
        matches!(
            profile.as_deref(),
            None | Some("supervised") | Some("read-only")
        ),
        "unknown policy; choose supervised or read-only"
    );
    let root = std::env::current_dir()?;
    let session = match resume {
        Some(id) => SavedSession::resume(root.clone(), id).await?,
        None => {
            SavedSession::create(
                root.clone(),
                initial.as_deref().unwrap_or("Interactive conversation"),
            )
            .await?
        }
    };
    let mut tui = Tui::new(
        initial.clone().unwrap_or_default(),
        config.provider.model.clone(),
        config.provider.name.clone(),
    );
    tui.styles = crate::theme::styles_for_theme(&config.ui.theme);
    if let Some(dir) = chimera_config::config_dir() {
        tui.input.attach_history(dir.join("history"));
    }
    tui.status.session_id = session.id.to_string();
    tui.status.max_iterations = config.agent.max_iterations;
    tui.attach_scrollback(&root);
    tui.restore_messages(&session.messages);
    if !settings.ready(&config) {
        show_setup_needed(&mut tui);
    }
    tui.plan_mode = profile.as_deref() == Some("read-only");
    tui.read_only = tui.plan_mode;
    tui.status.mode = if !settings.ready(&config) {
        "SETUP"
    } else if tui.plan_mode {
        "PLAN"
    } else {
        "RUN"
    }
    .into();
    tui.status.project = root.display().to_string();
    tui.status.branch = git_branch(&root).await;
    let mut session = Some(session);
    let mut active: Option<
        tokio::task::JoinHandle<(SavedSession, Result<chimera_core::agent::AgentRunResult>)>,
    > = None;
    let (cancel, _) = tokio::sync::watch::channel(false);
    let (events, mut updates) = chimera_core::runtime::event_channel();
    let mut pending: Option<(
        uuid::Uuid,
        tokio::sync::oneshot::Sender<bool>,
        chimera_tools::ToolCall,
    )> = None;
    let mut connections = crate::connect::Connections::default();
    let mut models = crate::models::Models::default();
    models.set_project_root(root.clone());
    if let Err(error) = models.apply_project(&mut config) {
        tui.notice(&format!(
            "Project model choice could not be loaded: {error}. Use /models to choose again."
        ));
    }
    // A project choice is only revalidated after a successful initial load;
    // after a failed read this returns the fallback untouched and leaves the
    // gate closed, so no request can run on a config the owner never chose.
    if let Ok(effective) = settings.apply_project_choice(config.clone()) {
        config = effective;
    }
    tui.status.model = config.provider.model.clone();
    tui.status.provider = config.provider.name.clone();
    let mut workspace = crate::workspace::Workspace::default();
    let mut pending_config: Option<chimera_config::Config> = None;
    let mut completion_paths = crate::workspace::known_paths(&root);
    tui.input.set_completion_context(
        vec![config.provider.model.clone()],
        completion_paths.clone(),
    );
    let mut sessions = crate::sessions::Sessions::default();
    let mut rewind = crate::rewind::Rewind::default();
    let mut permissions = crate::permissions::Permissions::default();
    let mut memory = crate::memory::Memory::default();
    let mut skills = crate::skills::Skills::default();
    let mut external = crate::external::External::default();
    let mut jobs = crate::jobs::Jobs::default();
    let mut review = crate::review::GitReview::default();
    let mut instructions_shown = String::new();
    let mut context_shown = String::new();
    let mut branch_checked = tokio::time::Instant::now();
    let restore = TerminalGuard::new();
    let mut terminal = init_terminal()?;
    if let Some(objective) = initial.filter(|s| !s.trim().is_empty()) {
        // Setup commands must not erase a request supplied on the command line.
        tui.input.record(&objective);
        tui.tx.try_send(TuiEvent::Submit(objective))?;
    }
    let result: Result<()> = async {
        loop {
            // Input intent wins over a result that completed during the frame
            // sleep. Never publish a canceled session/attachment before draining
            // the queued /cancel or DialogClosed notification.
            if std::mem::take(&mut tui.interrupt_pending) { cancel.send_replace(true); }
            if std::mem::take(&mut tui.dismiss_helpers_pending) {
                connections.cancel(); models.cancel(); sessions.cancel(); rewind.cancel();
                permissions.cancel(); memory.cancel(); skills.cancel(); external.cancel();
                jobs.cancel(); review.cancel();
            }
            connections.poll(&mut tui.dialog).await;
            let model_dialog_before = tui.dialog.as_ref().map(crate::dialog::Dialog::identity);
            models.poll(&mut tui.dialog).await;
            if model_dialog_before != tui.dialog.as_ref().map(crate::dialog::Dialog::identity) { tui.input.set_completion_context(models.known_models(), completion_paths.clone()); }
            poll_sessions(&root, &mut tui, &mut sessions, &mut session).await;
            let _ = sessions.take_removed_session(); // Active-session removal is rejected before dispatch above.

            tui.poll_history().await;
            rewind.poll(&mut tui.dialog).await;
            permissions.poll(&mut tui.dialog).await;
            memory.poll(&mut tui.dialog).await;
            skills.poll(&mut tui.dialog).await;
            external.poll(&mut tui.dialog).await;
            jobs.poll(&mut tui.dialog).await;
            review.poll(&mut tui.dialog).await;
            // A busy stream must still leave time for keys and drawing.
            for _ in 0..128 {
                let Ok(update) = updates.try_recv() else { break };
                match update {
                    RunEvent::Approval { id, call, answer } => {
                        let preview_root = root.clone();
                        let preview_call = call.clone();
                        let dialog = tokio::task::spawn_blocking(move || crate::review::approval(&preview_root, &preview_call, id)).await?;
                        tui.dialog = Some(dialog);
                        tui.log.push(Message::System { text: format!("Action waiting for review ({id}). Use the review panel; /approve reopens it and /deny rejects. Expires in five minutes."), kind: SystemKind::Warning });
                        pending = Some((id, answer, call));
                    }
                    RunEvent::Update { kind, value } => {
                        match kind.as_str() {
                            "text" => tui.apply_agent_update(AgentUpdate::TextDelta(value.as_str().unwrap_or("").into())),
                            "tool_call" => {
                                tui.apply_agent_update(AgentUpdate::TextDone);
                                tui.apply_agent_update(AgentUpdate::ToolCallStart {
                                    name: value["name"].as_str().unwrap_or("tool").into(), arguments: value["arguments"].to_string(),
                                });
                            }
                            "tool_result" => tui.apply_agent_update(AgentUpdate::ToolCallResult {
                                name: value["name"].as_str().unwrap_or("tool").into(), result: value["output"].to_string(),
                                ok: value["ok"].as_bool().unwrap_or(false), duration_ms: value["duration_ms"].as_u64().unwrap_or(0),
                            }),
                            "text_done" => tui.apply_agent_update(AgentUpdate::TextDone),
                            "tokens" => {
                                tui.status.prompt_tokens = value["prompt"].as_u64().unwrap_or(0);
                                tui.status.completion_tokens = value["completion"].as_u64().unwrap_or(0);
                                tui.status.usage_available = value["available"].as_bool().unwrap_or(false);
                            }
                            "iteration" => tui.status.iteration = value.as_u64().or_else(|| value["n"].as_u64()).unwrap_or(0) as usize,
                            // Shown when it first applies and again only when it changes.
                            "policy" => tui.notice(&chimera_core::policy_file::describe_decision(&value)),
                            "hook" | "gate" => if let Some(line) = chimera_core::gates::describe(&kind, &value) { tui.notice(&line); },
                            "compaction" => if let Some(line) = chimera_core::compaction::describe(&value) {
                                if value["stage"] != "result" { tui.status.context_tokens = value["after_bytes"].as_u64().unwrap_or(0) / 4; }
                                tui.notice(&line);
                            },
                            // The limit in use: shown once, and again only if it changes.
                            "context" => {
                                tui.status.detected_window = value["window_tokens"].as_u64();
                                if let Some(line) = chimera_core::compaction::describe_limit(&value) {
                                    if context_shown != line { tui.notice(&line); context_shown = line; }
                                }
                            },
                            "instructions" => if let Some(line) = chimera_core::instructions::describe(&value) {
                                if instructions_shown != line { tui.notice(&line); instructions_shown = line; }
                            },
                            _ => {},
                        }
                    }
                }
            }
            if active.as_ref().is_some_and(|task| task.is_finished()) && updates.is_empty() {
                let (saved, result) = active.take().context("finished agent task is missing")?.await.context("agent task stopped unexpectedly")?;
                tui.status.context_tokens = estimate_context(&saved.messages, "");
                session = Some(saved);
                pending = None;
                tui.apply_agent_update(AgentUpdate::TextDone);
                tui.status.running = false;
                tui.status.run_started = None;
                tui.status.active_tool = None;
                let (text, kind) = match result {
                    Ok(result) => {
                        tui.status.iteration = result.iterations;
                        tui.status.prompt_tokens = result.total_prompt_tokens;
                        tui.status.completion_tokens = result.total_completion_tokens;
                        tui.status.usage_available = result.usage_available;
                        match result.done_reason {
                            DoneReason::FinalAnswer => ("Answer saved.".into(), SystemKind::Success),
                            DoneReason::MaxIterations => ("Stopped at the work limit. Progress saved; the request is unfinished.".into(), SystemKind::Warning),
                            DoneReason::GateFailed => (result.error.unwrap_or_else(|| "The completion checks did not pass. Progress saved; the request is unfinished.".into()), SystemKind::Warning),
                            DoneReason::Error => (result.error.unwrap_or_else(|| "Run failed. Progress saved.".into()), SystemKind::Error),
                        }
                    }
                    Err(error) => (format!("{error:#}"), SystemKind::Error),
                };
                if kind != SystemKind::Success {
                    tui.queue_paused = true;
                    tui.failed_turn = tui.running_turn.take();
                } else { tui.failed_turn = None; tui.running_turn = None; }
                if let Some(next) = pending_config.take() { match settings.accept(Ok(next.clone())) { Ok(selected) => select_next_config(&mut tui, &mut config, &mut pending_config, selected, false, "the next request"), Err(_) => { config = next; show_setup_needed(&mut tui); } } }

                tui.status.mode = if !settings.ready(&config) { "SETUP" } else if tui.plan_mode { "PLAN" } else { "RUN" }.into();
                let text = if kind != SystemKind::Success { format!("{text}\nYour progress is saved. Use /retry to try this request again, /models to change model, or /new to start fresh.") } else { text };
                tui.log.push(Message::System { text, kind });
            }
            while let Ok(input) = tui.rx.try_recv() {
                let mut queued_mode = None;
                let text = match input {
                    TuiEvent::Queued(text, plan, origin) => {
                        let Some((text, plan)) = tui.accept_queued(text, plan, origin) else { continue; };
                        queued_mode = Some(plan);
                        text
                    },
                    TuiEvent::DialogAction(action, _) if action.starts_with("history:restore:") => {
                        if let Some(text) = action.strip_prefix("history:restore:") { tui.input.set_buffer(text); tui.dialog = None; tui.notice("Previous request restored to your draft. Edit it or press Enter to send."); }
                        continue;
                    },
                    TuiEvent::DialogAction(action, values) if action.starts_with("workspace:") => {
                        if let Some(path) = workspace.selected_open_path(&action) {
                            match crate::editor::suspend_and_open(&mut terminal, &config, &root, &path) {
                                Ok(message) => tui.notice(&message),
                                Err(error) => tui.notice(&format!("Could not open the file: {error}. Your draft is unchanged; configure EDITOR or use /open again.")),
                            }
                            tui.dialog = None;
                        } else {
                            match workspace.action(&action, &values, &root, &mut tui.dialog) {
                                Ok(Some(message)) => tui.notice(&message), Ok(None) => {},
                                Err(error) => { if let Some(dialog) = &mut tui.dialog { dialog.note = format!("{error}. Choose another file or press Esc to return to your draft."); } else { tui.notice(&error.to_string()); } },
                            }
                        }
                        continue;
                    },
                    TuiEvent::DialogAction(action, values) if action.starts_with("transcript:") || action.starts_with("queue:") => {
                        if let Err(error) = tui.transcript_action(&action, &values) { tui.notice(&format!("Could not open transcript: {error}")); } continue;
                    },
                    TuiEvent::DialogAction(action, _) if action.starts_with("approval:") => {
                        let parts: Vec<_> = action.split(':').collect();
                        if parts.len() == 3 && pending.as_ref().is_some_and(|(id, _, _)| id.to_string() == parts[2]) {
                            let (_, answer, _) = pending.take().context("pending approval disappeared")?;
                            let allowed = parts[1] == "approve";
                            let delivered = answer.send(allowed).is_ok();
                            tui.dialog = None;
                            tui.log.push(Message::System { text: if delivered { if allowed {"Approved once."} else {"Action denied."} } else {"Action expired; no approval was applied."}.into(), kind: SystemKind::Info });
                        } else { tui.dialog = None; tui.notice("That action expired. No approval was applied."); }
                        continue;
                    },
                    TuiEvent::DialogAction(action, _) if action.starts_with("review:") => {
                        review.action(&action, &mut tui.dialog).await?; continue;
                    },
                    TuiEvent::DialogClosed => {
                        tui.cancel_history();
                        connections.cancel();
                        models.cancel();
                        sessions.cancel();
                        rewind.cancel();
                        permissions.cancel();
                        memory.cancel();
                        skills.cancel();
                        external.cancel();
                        jobs.cancel();
                        review.cancel();
                        continue;
                    },
                    TuiEvent::DialogAction(action, values) if action.starts_with("models:") => {
                        match models.action_values(&action, &values, pending_config.as_ref().unwrap_or(&config), &mut tui.dialog).await {
                            Ok(Some(saved)) => {
                                let label = models.last_scope().label();
                                let chosen = saved.provider.model.clone();
                                match settings.accept(Ok(saved)) {
                                    Ok(selected) => { let effective = selected.provider.model.clone(); select_next_config(&mut tui, &mut config, &mut pending_config, selected, active.is_some(), label); if chosen != effective { tui.notice(&format!("{chosen} was saved for {label}; this process uses its explicit {effective} override.")); } },
                                    Err(_) => tui.notice("The model choice could not be used. Your current model is kept; use /connect to review the service."),
                                }
                                tui.input.set_completion_context(models.known_models(), completion_paths.clone());
                            },
                            Ok(None) => {},
                            Err(error) => if let Some(dialog) = &mut tui.dialog { dialog.note = error.to_string(); }
                        }
                        continue;
                    },
                    TuiEvent::DialogAction(action, values) if action.starts_with("sessions:") => {
                        if !tui.allow_session_action(&action) { continue; }
                        let archive_id = action.strip_prefix("sessions:delete-confirm:").or_else(|| action.strip_prefix("sessions:delete:")).or_else(|| action.strip_prefix("sessions:quarantine-confirm:")).or_else(|| action.strip_prefix("sessions:quarantine:"));
                        if archive_id.is_some_and(|id| session.as_ref().is_some_and(|current| current.id.to_string() == id)) {
                            tui.dialog = None;
                            tui.notice("This conversation is open. Use /new before archiving or removing it; its messages remain unchanged.");
                            continue;
                        }
                        match sessions.action_values(&action, &values, &mut tui.dialog).await {
                            Ok(Some(resumed)) => {
                                tui.show_session(&root, &resumed);
                                session = Some(resumed);
                            },
                            Ok(None) => {},
                            Err(error) => if let Some(dialog) = &mut tui.dialog { dialog.note = error.to_string(); }
                        }
                        continue;
                    },
                    TuiEvent::DialogAction(action, _values) if action.starts_with("rewind:") => {
                        if action.starts_with("rewind:confirm:") && !tui.allow_mutating_action("restoring working files") { continue; }
                        match rewind.action(&action, &mut tui.dialog).await {
                            Ok(Some(messages)) => {
                                match session.as_mut() {
                                    Some(current) => {
                                        current.messages = messages.clone();
                                        tui.reset_log(&root);
                                        tui.restore_messages(&messages);
                                        tui.status.context_tokens = estimate_context(&messages, "");
                                        tui.log.push(Message::System { text: "Files restored from the snapshot. The displaced versions were preserved in a private archive, and the conversation returned to the point right after that turn.".into(), kind: SystemKind::Success });
                                    }
                                    None => {
                                        tui.log.push(Message::System { text: "Files were restored from the snapshot, but no conversation is open in this screen; it will show the restored history when you reopen it.".into(), kind: SystemKind::Warning });
                                    }
                                }
                            },
                            Ok(None) => {},
                            Err(error) => if let Some(dialog) = &mut tui.dialog { dialog.note = error.to_string(); }
                        }
                        continue;
                    },
                    TuiEvent::DialogAction(action, values) if action.starts_with("memory:") => {
                        match memory.action(&action, &values, &mut tui.dialog).await {
                            Ok(Some(message)) => {
                                tui.log.push(Message::System { text: message, kind: SystemKind::Success });
                            },
                            Ok(None) => {},
                            Err(error) => if let Some(dialog) = &mut tui.dialog { dialog.note = error.to_string(); }
                        }
                        continue;
                    },
                    TuiEvent::DialogAction(action, _values) if action.starts_with("permissions:") => {
                        match permissions.action(&action, &mut tui.dialog).await {
                            Ok(Some(report)) => tui.log.push(report),
                            Ok(None) => {},
                            Err(error) => if let Some(dialog) = &mut tui.dialog { dialog.note = error.to_string(); }
                        }
                        continue;
                    },
                    TuiEvent::DialogAction(action, values) if action.starts_with("skills:") => {
                        match skills.action(&action, &values, &mut tui.dialog).await {
                            Ok(Some(objective)) => { tui.tx.try_send(TuiEvent::Submit(objective))?; },
                            Ok(None) => {},
                            Err(error) => if let Some(dialog) = &mut tui.dialog { dialog.note = error.to_string(); }
                        }
                        continue;
                    },
                    TuiEvent::DialogAction(action, values) if action.starts_with("external:") => {
                        if (action.starts_with("external:check:") || action.starts_with("external:attach-confirm:")) && !tui.allow_mutating_action("starting external programs") { continue; }
                        let read_only = tui.effective_read_only();
                        match external.action(&action, &values, &root, read_only, &mut tui.dialog).await {
                            Ok(Some(message)) => tui.log.push(Message::System { text: message, kind: SystemKind::Success }),
                            Ok(None) => {},
                            Err(error) => if let Some(dialog) = &mut tui.dialog { dialog.note = error.to_string(); }
                        }
                        continue;
                    },
                    TuiEvent::DialogAction(action, values) if action.starts_with("jobs:") => {
                        match jobs.action(&action, &values, &mut tui.dialog).await {
                            Ok(Some(report)) => tui.log.push(Message::System { text: report, kind: SystemKind::Success }),
                            Ok(None) => {},
                            Err(error) => if let Some(dialog) = &mut tui.dialog { dialog.note = error.to_string(); }
                        }
                        continue;
                    },
                    TuiEvent::DialogAction(action, values) => {
                        match connections.action(&action, &values, pending_config.as_ref().unwrap_or(&config), &mut tui.dialog).await {
                            Ok(Some(saved)) => {
                                match settings.accept(Ok(saved.clone())) {
                                    Ok(selected) => select_next_config(&mut tui, &mut config, &mut pending_config, selected, active.is_some(), "the next request"),
                                    Err(_) => { if active.is_some() { pending_config = Some(saved); tui.notice("Connection settings saved. Current work continues; the next request needs /connect."); } else { config = saved; show_setup_needed(&mut tui); } },
                                }
                                tui.input.set_completion_context(vec![config.provider.model.clone()], completion_paths.clone());
                                if let Some(name) = action.strip_prefix("connect:remove-confirm:") { tui.notice(&format!("Connection {name} was removed from saved choices. A private recovery copy keeps the previous settings; no external account was deleted. Use /connect to add another service.")); }
                            },
                            Ok(None) => {},
                            Err(error) => if let Some(dialog) = &mut tui.dialog { dialog.note = error.to_string(); }
                        }
                        continue;
                    },
                    TuiEvent::Submit(text) => text,
                    _ => continue,
                };
                let unsent = text.clone();
                let (command, argument) = command_parts(&text, queued_mode);
                let mut plan = queued_mode.unwrap_or(tui.plan_mode);
                let objective = match command {
                    "/quit" | "/exit" => { tui.should_quit = true; break; }
                    "/clear" => { tui.clear_view(); continue; }
                    "/help" | "/?" => { tui.show_help = true; tui.help_scroll = 0; continue; }
                    "/theme" => { tui.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)); continue; }
                    "/cancel" => {
                        tui.queue_paused = true;
                        tui.cancel_history();
                        let _ = cancel.send(true);
                        tui.dialog = None;
                        connections.cancel(); models.cancel(); sessions.cancel(); rewind.cancel(); permissions.cancel(); memory.cancel(); skills.cancel(); external.cancel(); jobs.cancel(); review.cancel();
                        tui.notice(if active.is_some() { "Stopping current work. Queued requests are paused; /queue resumes or edits them." } else { "No request is running. Queued requests stay paused. Use /queue or /quit." });
                        continue;
                    }
                    "/new" => {
                        if active.is_some() { tui.notice("Stop the current request before starting a new conversation."); }
                        else { new_conversation(&root, &mut tui, &mut sessions); }
                        continue;
                    }
                    "/diff" => { tui.dialog = Some(review.open(root.clone())); continue; }
                    "/search" => { if argument.is_empty() { tui.search_form(); } else { if let Err(error) = tui.search(argument) { tui.notice(&format!("Could not search: {error}")); } } continue; }
                    "/tools-view" => { tui.tools_view(); continue; }
                    "/load-older" => { if let Err(error) = tui.load_older() { tui.notice(&format!("Could not open earlier output: {error}")); } continue; }
                    "/latest" => { tui.latest(); continue; }
                    "/history" => { tui.history_picker(argument); continue; }
                    "/files" => {
                        completion_paths = crate::workspace::known_paths(&root);
                        tui.input.set_completion_context(models.known_models(), completion_paths.clone());
                        let result = if argument.trim().is_empty() { workspace.open(&root) } else { workspace.preview_path(&root, std::path::Path::new(argument.trim())) };
                        match result { Ok(dialog) => tui.dialog = Some(dialog), Err(error) => tui.notice(&format!("Could not browse project files: {error}. Your draft is unchanged.")) } continue;
                    }
                    "/copy" => { tui.dialog = Some(workspace.copy_dialog(tui.history_view.as_ref().unwrap_or(&tui.log).messages.iter())); continue; }
                    "/open" => {
                        if !argument.trim().is_empty() {
                            match crate::editor::suspend_and_open(&mut terminal, &config, &root, std::path::Path::new(argument.trim())) { Ok(message) => tui.notice(&message), Err(error) => tui.notice(&format!("Could not open file: {error}. Configure EDITOR or choose another path with /open.")) }
                        } else {
                            let paths = crate::workspace::known_paths(&root);
                            let output = tui.log.messages.iter().filter(|m| !matches!(m, Message::User { .. })).map(Message::plain_text).collect::<Vec<_>>().join("\n");
                            let mentioned: Vec<String> = paths.into_iter().filter(|path| output.contains(path)).collect();
                            match workspace.open_files(&root, &mentioned) { Ok(dialog) => tui.dialog = Some(dialog), Err(error) => tui.notice(&format!("Could not list files: {error}. Your draft is unchanged.")) }
                        }
                        continue;
                    }
                    "/retry" => {
                        if let Some((request, saved_plan)) = tui.retry_request() { plan = saved_plan; request } else { continue; }
                    }
                    "/queue" => { tui.queue_command(argument); continue; }
                    "/context" => {
                        if argument.trim() == "unknown" { tui.status.context_window = None; }
                        else if !argument.trim().is_empty() {
                            match argument.trim().parse::<u64>() { Ok(value) if value > 0 => tui.status.context_window = Some(value), _ => { tui.notice("Use /context TOKEN_LIMIT or /context unknown. The limit must come from your model's settings."); continue; } }
                        }
                        let source = match (tui.status.context_window, config.provider.context_window(), tui.status.detected_window) {
                            (Some(_), _, _) => "Limit set for this chat with /context.",
                            (None, Some(_), _) => "Limit saved for this model in settings (provider.context_windows).",
                            (None, None, Some(_)) => "Limit reported by the model service, or learned when it refused a request as too long.",
                            (None, None, None) => "Limit not known yet. CHIMERA asks the model service on the next request; if the service does not say, it learns the limit the first time a request is refused as too long.",
                        };
                        tui.dialog = Some(crate::dialog::Dialog::text("Context budget", "The limit comes from the model in use, never from a guess about its name. /context N sets it for this chat; /context unknown clears that.", format!("{}\n{source}\nNear the limit CHIMERA compacts the conversation itself (agent.compaction = {}): it shortens old tool output first, then replaces the oldest messages with a summary. Each step is shown here and logged. Shortened output stays in the session record, and the full conversation is saved before any summary, so /rewind can return to it.\nThe figure is an estimate from conversation size, corrected by the model service's own token counts when it sends them.\nUse /new for fresh context.", tui.status.context_label(), config.agent.compaction), vec![]));
                        continue;
                    }
                    "/approve" => {
                        if let Some((id, _, call)) = &pending {
                            let (id, call, preview_root) = (*id, call.clone(), root.clone());
                            tui.dialog = Some(tokio::task::spawn_blocking(move || crate::review::approval(&preview_root, &call, id)).await?);
                        } else { tui.notice("No action is waiting for approval."); }
                        continue;
                    }
                    "/deny" => {
                        if let Some((_, answer, _)) = pending.take() {
                            let _ = answer.send(false);
                            tui.dialog = None;
                            tui.notice("Action denied.");
                        } else { tui.notice("No action is waiting for approval."); }
                        continue;
                    }
                    "/setup" | "/connect" => {
                        tui.dialog = Some(connections.open(pending_config.as_ref().unwrap_or(&config)));
                        continue;
                    }
                    "/reload" => {
                        if active.is_some() {
                            tui.log.push(Message::System { text: "Cancel or finish the current request before reloading settings.".into(), kind: SystemKind::Warning });
                        } else {
                            match settings.load() {
                                Ok(loaded) => {
                                    config = loaded;
                                    if let Err(error) = models.apply_project(&mut config) { tui.notice(&format!("Project model choice could not be read: {error}. Use /models to choose again.")); }
                                    match settings.accept(Ok(config.clone())) { Ok(effective) => config = effective, Err(_) => { show_setup_needed(&mut tui); continue; } }
                                    tui.styles = crate::theme::styles_for_theme(&config.ui.theme);
                                    if tui.status.model != config.provider.model { tui.status.context_window = None; tui.status.detected_window = None; }
                                tui.status.model = config.provider.model.clone();
                                    tui.status.provider = config.provider.name.clone();
                                    tui.status.max_iterations = config.agent.max_iterations;
                                    tui.status.mode = if tui.plan_mode { "PLAN" } else { "RUN" }.into();
                                    tui.log.push(Message::System { text: "Model settings reloaded. Send your request when ready.".into(), kind: SystemKind::Success });
                                }
                                Err(_) => {
                                    tui.log.push(Message::System { text: "Could not reload model settings. Fix the settings file, then use /reload.".into(), kind: SystemKind::Warning });
                                    show_setup_needed(&mut tui);
                                }
                            }
                        }
                        continue;
                    }
                    "/model" => {
                        if argument.is_empty() { tui.log.push(Message::System { text: format!("Current model: {}. Use /models to list this service's models and save a default.", config.provider.model), kind: SystemKind::Info }); }
                        else if !settings.ready(&config) { show_setup_needed(&mut tui); }
                        else {
                            // Build on a pending connection so /model never
                            // reverts the address and credentials /connect saved.
                            if let Some(changed) = model_choice(&config, pending_config.as_ref(), argument) {
                                if active.is_some() { pending_config = Some(changed); tui.notice("Model selected for the next request. Current work keeps its existing model."); continue; }
                                config = changed;
                                if tui.status.model != config.provider.model { tui.status.context_window = None; tui.status.detected_window = None; }
                                tui.status.model = config.provider.model.clone();
                                tui.log.push(Message::System { text: format!("{} is used for this chat only. Use /models to choose and save a default.", config.provider.model), kind: SystemKind::Info });
                            } else { tui.log.push(Message::System { text: "That model setting is not valid. The previous model is unchanged.".into(), kind: SystemKind::Warning }); }
                        }
                        continue;
                    }
                    "/models" => {
                        if !settings.ready(&config) { show_setup_needed(&mut tui); }
                        else { tui.dialog = Some(models.open(pending_config.as_ref().unwrap_or(&config))); }
                        continue;
                    }
                    "/tools" => {
                        let tools = chimera_tools::DefaultToolRouter::new(Some(root.clone())).list().await?;
                        tui.log.push(Message::System { text: tools.iter().map(|t| format!("{}: {}", t.name, t.description)).collect::<Vec<_>>().join("\n"), kind: SystemKind::Info });
                        continue;
                    }
                    "/sessions" => {
                        if active.is_some() { tui.log.push(Message::System { text: "Cancel or finish the current request before switching conversations.".into(), kind: SystemKind::Warning }); }
                        else { tui.dialog = Some(sessions.open(root.clone())); }
                        continue;
                    }
                    "/rewind" => {
                        if active.is_some() {
                            tui.log.push(Message::System { text: "Cancel or finish the current request before rewinding files.".into(), kind: SystemKind::Warning });
                        } else {
                            match session.as_ref() {
                                Some(current) => tui.dialog = Some(rewind.open(root.clone(), current.id, tui.effective_read_only())),
                                None => tui.log.push(Message::System { text: "No conversation is open in this screen; use /sessions to open one first.".into(), kind: SystemKind::Warning }),
                            }
                        }
                        continue;
                    }
                    "/editor" => {
                        if active.is_some() {
                            tui.log.push(Message::System { text: "Cancel or finish the current request before editing the draft in your editor.".into(), kind: SystemKind::Warning });
                        } else {
                            match crate::editor::suspend_and_edit(&mut terminal, &config, &tui.input.buffer) {
                                Ok(outcome) => {
                                    if let Some(draft) = outcome.draft {
                                        tui.input.set_buffer(&draft);
                                    }
                                    tui.log.push(Message::System { text: outcome.message, kind: outcome.kind });
                                }
                                Err(error) => tui.log.push(Message::System { text: error.to_string(), kind: SystemKind::Warning }),
                            }
                        }
                        continue;
                    }
                    "/auto" => {
                        // Typing the level is the confirmation; the saved policy changes at once.
                        use chimera_core::approval::{PolicyStore, AUTONOMY_LEVELS};
                        let store = PolicyStore::new(root.clone());
                        let level = argument.trim().to_lowercase();
                        if level.is_empty() {
                            match store.effective() {
                                Ok(policy) => tui.notice(&format!("Autonomy is {}. /auto edits lets file changes run without asking; /auto high also lets sandboxed commands run; /auto medium asks for both. Deny rules in the policy file always apply.", policy.autonomy)),
                                Err(error) => tui.notice(&format!("Could not read permissions: {error:#}")),
                            }
                        } else if !AUTONOMY_LEVELS.contains(&level.as_str()) {
                            tui.notice("Use /auto none, low, medium, edits or high.");
                        } else {
                            match store.change(|policy| { policy.autonomy = level.clone(); Ok(()) }).and_then(|_| store.effective()) {
                                Ok(policy) if policy.autonomy == level => tui.notice(&match level.as_str() {
                                    "edits" => "Autonomy saved: edits. File changes in this project now run without asking; commands still ask.".to_string(),
                                    "high" => "Autonomy saved: high. File changes and sandboxed commands now run without asking. Deny rules still apply; /auto medium turns this off.".to_string(),
                                    other => format!("Autonomy saved: {other}."),
                                }),
                                Ok(policy) => tui.notice(&format!("Autonomy saved: {level}, but the policy file limits this project to {}.", policy.autonomy)),
                                Err(error) => tui.notice(&format!("Could not save autonomy: {error:#}")),
                            }
                        }
                        continue;
                    }
                    "/permissions" => {
                        if active.is_some() { tui.log.push(Message::System { text: "Cancel or finish the current request before changing permissions.".into(), kind: SystemKind::Warning }); }
                        else { tui.dialog = Some(permissions.open(root.clone(), plan)); }
                        continue;
                    }
                    "/memory" => {
                        if active.is_some() { tui.log.push(Message::System { text: "Cancel or finish the current request before browsing saved facts.".into(), kind: SystemKind::Warning }); }
                        else { tui.dialog = Some(memory.open(root.clone())); }
                        continue;
                    }
                    "/remember" => {
                        if active.is_some() { tui.log.push(Message::System { text: "Cancel or finish the current request before saving a fact.".into(), kind: SystemKind::Warning }); }
                        else { tui.dialog = Some(memory.remember_form(root.clone(), argument)); }
                        continue;
                    }
                    "/skills" => {
                        let requested = argument.trim();
                        if active.is_some() {
                            tui.log.push(Message::System { text: "Cancel or finish the current request before using saved procedures.".into(), kind: SystemKind::Warning });
                            continue;
                        }
                        if requested.is_empty() {
                            tui.dialog = Some(skills.open(root.clone(), session.as_ref().map(|saved| saved.id)));
                            continue;
                        }
                        match crate::skills::Skills::objective(root.clone(), requested).await {
                            Ok(objective) => objective,
                            Err(error) => {
                                tui.log.push(Message::System { text: format!("Could not run the saved procedure '{requested}': {error:#}"), kind: SystemKind::Warning });
                                continue;
                            }
                        }
                    }
                    "/mcp" => {
                        if active.is_some() { tui.log.push(Message::System { text: "Finish or cancel the current request before managing external tools.".into(), kind: SystemKind::Warning }); }
                        else { tui.dialog = Some(external.open(chimera_mcp::default_config_path())); }
                        continue;
                    }
                    "/jobs" => { tui.open_jobs(&mut jobs, &root); continue; }
                    "/run" | "/plan" => {
                        if !tui.select_mode(command) { continue; }
                        plan = tui.plan_mode;
                        argument.to_string()
                    }
                    _ if command.starts_with('/') => { tui.log.push(Message::System { text: format!("Unknown command {command}. Use /help."), kind: SystemKind::Warning }); continue; }
                    _ => text,
                };
                if objective.trim().is_empty() { continue; }
                if active.is_some() || (queued_mode.is_none() && tui.has_queued_work() && !tui.queue_paused) {
                    if !tui.enqueue(objective.clone(), plan) { tui.input.set_buffer(&unsent); }
                    continue;
                }
                if !settings.ready(&config) {
                    tui.input.set_buffer(&unsent);
                    show_setup_needed(&mut tui);
                    continue;
                }
                tui.running_turn = Some((objective.clone(), plan));
                let objective = match workspace.prepare_request_in(&root, &objective) { Ok(request) => request, Err(error) => { tui.input.set_buffer(&unsent); tui.notice(&format!("Request not sent: {error}. Use /files to inspect attachments, then try again.")); continue; } };
                tui.objective = objective.clone();
                tui.status.mode = if plan { "PLAN" } else { "RUN" }.into();
                let attachment_names = workspace.attachment_names();
                if !attachment_names.is_empty() { tui.notice(&format!("Attached files included in this request: {}. Use /files to review or detach them for later requests.", attachment_names.join(", "))); }
                tui.log.push(Message::User { text: objective.clone() });
                tui.status.running = true;
                // Clock the spinner and elapsed readout from submit, not from
                // the first agent event, so a slow provider still shows time.
                tui.status.run_started = Some(std::time::Instant::now());
                tui.status.active_tool = None;
                cancel.send_replace(false);
                let cancellation = cancel.subscribe();
                let provider = config.build_provider();
                let model = config.provider.model.clone();
                let agent_config = AgentConfig { max_iterations: config.agent.max_iterations, temperature: Some(config.provider.temperature), max_tokens: Some(config.provider.max_tokens), project_instructions: config.agent.project_instructions,
                    // This chat's /context setting first, then the size saved for this model.
                    context_window: tui.status.context_window.or(config.provider.context_window()),
                    compaction: config.agent.compaction.parse().unwrap_or_default(), stop_on_tool_failure: config.agent.stop_on_tool_failure, ..Default::default() };
                let policy = if plan { chimera_tools::ToolPolicy::read_only() } else { chimera_tools::ToolPolicy::supervised() };
                let tools: Arc<dyn chimera_tools::ToolRouter> = match external.attached() {
                    Some(attached) if !plan => attached,
                    Some(_) => {
                        tui.log.push(Message::System { text: "External tools are not used in plan mode; run without /plan to use them.".into(), kind: SystemKind::Warning });
                        Arc::new(chimera_tools::DefaultToolRouter::with_policy(Some(root.clone()), policy))
                    }
                    None => Arc::new(chimera_tools::DefaultToolRouter::with_policy(Some(root.clone()), policy)),
                };
                let events = events.clone();
                let mut saved = session.take().context("saved conversation unavailable")?;
                tui.status.context_tokens = estimate_context(&saved.messages, &objective);
                tui.history_view = None;
                tui.history_page = 0;
                tui.history_cursor = None;
                active = Some(tokio::spawn(async move {
                    let result = saved.run(&provider, tools, &model, &objective, &agent_config, chimera_core::runtime::RunChannels { events, cancellation }).await;
                    (saved, result)
                }));
            }
            if active.is_none() && !tui.queue_paused && tui.dialog.is_none() {
                if let Some(event) = tui.pop_queued_event() {
                    if let Err(error) = tui.tx.try_send(event) {
                        if let TuiEvent::Queued(text, plan, origin) = error.into_inner() {
                            tui.retain_queued(text, plan, origin);
                            tui.notice("Queued work is retained and paused because input delivery is busy.");
                        }
                    }
                }
            }
            if tui.should_quit { break; }
            if let Ok(size) = terminal.size() {
                tui.width = size.width as usize;
                tui.log.width = tui.width;
                tui.height = size.height as usize;
                if tui.show_help {
                    tui.help_scroll = tui.help_scroll.min(crate::help::scroll_limit(
                        ratatui::layout::Rect::new(0, 0, size.width, size.height), &tui.styles,
                    ));
                }
            }
            if branch_checked.elapsed() >= Duration::from_secs(5) {
                tui.status.branch = git_branch(&root).await;
                branch_checked = tokio::time::Instant::now();
            }
            terminal.draw(|frame| tui.render(frame))?;
            if event::poll(Duration::from_millis(1))? {
                match event::read()? {
                    Event::Key(key) => {
                        if key.code == KeyCode::Esc {
                            if let Some(dialog) = &tui.dialog {
                                if let Some(previous) = connections.back(dialog, &config) { tui.dialog = Some(previous); continue; }
                            }
                        }
                        tui.handle_key(key);
                        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) || (key.modifiers.contains(KeyModifiers::SHIFT) && matches!(key.code, KeyCode::Up | KeyCode::Down)) {
                            let up = matches!(key.code, KeyCode::PageUp | KeyCode::Up);
                            // The key already scrolled; this loads the adjacent older page at its boundary.
                            if tui.dialog.is_none() { tui.scroll_transcript(up, 0); }
                        }
                    },
                    Event::Paste(text) => if let Some(dialog) = &mut tui.dialog { dialog.paste(&text); } else if !tui.input.insert_text(&text) { let message = tui.input.notice.clone().unwrap_or_else(|| "Paste was not inserted; your draft is unchanged. Attach a file with /files instead.".into()); tui.notice(&message); },
                    Event::Mouse(mouse) if !tui.show_help => {
                        if let Some(dialog) = &mut tui.dialog {
                            let outcome = dialog.mouse(mouse, ratatui::layout::Rect::new(0, 0, tui.width as u16, tui.height as u16));
                            match outcome {
                                crate::dialog::Outcome::Action(action, values) => { let _ = tui.tx.try_send(TuiEvent::DialogAction(action, values)); },
                                crate::dialog::Outcome::Close => { tui.dialog = None; let _ = tui.tx.try_send(TuiEvent::DialogClosed); },
                                crate::dialog::Outcome::Stay => {},
                            }
                            continue;
                        }
                        let suggestion_area = chat::suggestions_area_for_input(ratatui::layout::Rect::new(0, 0, tui.width as u16, tui.height as u16), &tui.input);
                        if tui.input.mouse_suggestions(mouse, suggestion_area) { continue; }
                        match mouse.kind {
                            MouseEventKind::ScrollUp => {
                                tui.scroll_transcript(true, 1);
                            }
                            MouseEventKind::ScrollDown => {
                                tui.scroll_transcript(false, 1);
                            }
                            _ => {}
                        }
                    }
                    _ => {},
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }.await;
    cancel.send_replace(true);
    if let Some(task) = active {
        let _ = task.await.context("could not stop the running request")?;
    }
    tui.cancel_history();
    external.shutdown().await;
    drop(restore);
    result
}

/// Restores an active terminal when its owning scope exits, including on error.
/// Create this before `init_terminal`. It must remain on the terminal's thread.
#[derive(Default)]
pub struct TerminalGuard {
    _owner_thread: PhantomData<Rc<()>>,
}

impl TerminalGuard {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if TERMINAL_ACTIVE.try_with(Cell::get).unwrap_or(false) {
            let _ = restore_terminal();
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod developer_acceptance;
#[cfg(test)]
mod history_acceptance;
#[cfg(test)]
mod review_acceptance;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_settings_never_allow_default_or_previous_config_to_run() {
        let mut state = ScreenSettings::new(None);
        let mut local = chimera_config::Config::default();
        local.provider.base_url = "http://127.0.0.1:12434/v1".into();
        let valid = state.accept(Ok(local.clone())).unwrap();
        assert!(state.ready(&valid));
        let error = state
            .accept(Err(anyhow::anyhow!("secret-sentinel")))
            .unwrap_err();
        assert!(!error.to_string().contains("secret-sentinel"));
        assert!(!state.ready(&valid));
        // A fresh default that cannot run must be refused. Derive the case from
        // the default and invalidate one required field: whether a default
        // provider happens to look configured depends on ambient API keys, so
        // keying the assertion to that would test the environment, not the app.
        let mut unusable = chimera_config::Config::default();
        unusable.provider.max_tokens = 0;
        assert!(state.accept(Ok(unusable)).is_err());
        assert!(!state.ready(&valid));
        let recovered = state.accept(Ok(local)).unwrap();
        assert!(state.ready(&recovered));
    }

    #[test]
    fn explicit_model_and_provider_survive_settings_reload() {
        let mut state =
            ScreenSettings::new(Some(("chosen-model".into(), "chosen-provider".into())));
        let mut local = chimera_config::Config::default();
        local.provider.base_url = "http://127.0.0.1:12434/v1".into();
        for _ in 0..2 {
            let config = state.accept(Ok(local.clone())).unwrap();
            assert_eq!(config.provider.model, "chosen-model");
            assert_eq!(config.provider.name, "chosen-provider");
            assert!(state.ready(&config));
        }
    }

    #[test]
    fn help_scroll_preserves_input_and_normal_q_is_text() {
        let mut tui = Tui::new(String::new(), "test".into(), "test".into());
        tui.width = 40;
        tui.height = 15;
        tui.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        tui.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        for _ in 0..20 {
            tui.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        }
        assert!(tui.help_scroll > 0);
        tui.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!tui.show_help);
        assert!(!tui.should_quit);
        assert_eq!(tui.input.text(), "q");
        tui.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        assert_eq!(tui.help_scroll, 0);
    }

    #[test]
    fn ctrl_g_opens_the_editor_without_touching_the_draft() {
        let mut tui = Tui::new(String::new(), "test".into(), "test".into());
        for c in "long draft 世界".chars() {
            tui.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        // Ctrl+G is the editor control (help.rs); Ctrl+E remains line-end, the
        // familiar end-of-line shortcut, and must not open the editor.
        tui.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert!(tui.rx.try_recv().is_err());
        tui.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(matches!(
            tui.rx.try_recv().unwrap(),
            TuiEvent::Submit(text) if text == "/editor"
        ));
        assert_eq!(tui.input.text(), "long draft 世界");
        assert!(!tui.should_quit);
    }

    #[test]
    fn tui_initial_state() {
        let tui = Tui::new("test objective".into(), "gpt-4o".into(), "openai".into());
        assert_eq!(tui.objective, "test objective");
        assert_eq!(tui.status.model, "gpt-4o");
        assert!(!tui.should_quit);
        assert!(!tui.show_help);
    }

    #[test]
    fn short_id_is_8_chars() {
        let id = short_id();
        assert_eq!(id.len(), 8);
    }

    #[test]
    fn slash_suggestions_complete_with_tab_and_enter() {
        let mut tui = Tui::new(String::new(), "test".into(), "test".into());
        for c in "/ru".chars() {
            tui.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert!(!tui.input.suggestions.is_empty());
        tui.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(tui.input.text(), "/run ");

        tui.input.buffer.clear();
        tui.input.cursor = 0;
        // "/set" matches one command, so the result cannot drift when more
        // commands that share a shorter prefix are added.
        for c in "/set".chars() {
            tui.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        tui.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(tui.input.suggestion_sel, Some(0));
        // Down highlights the first offered match; the catalog order decides
        // which command that is, so derive it rather than pinning one name.
        let first = tui.input.suggestion_commands[0].clone();
        tui.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(tui.input.text(), first);
        assert!(
            tui.rx.try_recv().is_err(),
            "Enter with a selection must complete, not submit"
        );
        tui.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(tui.rx.try_recv().unwrap(), TuiEvent::Submit(_)));
    }

    #[test]
    fn normal_typing_paste_history_and_tool_controls() {
        let mut tui = Tui::new(
            "edit a file".into(),
            "configured-model".into(),
            "provider".into(),
        );
        for c in "why? café 🦋".chars() {
            tui.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(tui.input.text(), "why? café 🦋");
        assert!(!tui.show_help);
        tui.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(tui.input.text(), "why? café 🦋\n");
        tui.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(tui.rx.try_recv().unwrap(),TuiEvent::Submit(text) if text=="why? café 🦋\n")
        );
        tui.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(tui.input.text(), "why? café 🦋\n");
        tui.apply_agent_update(AgentUpdate::ToolCallStart {
            name: "read_file".into(),
            arguments: "{}".into(),
        });
        tui.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(
            tui.log.messages.back(),
            Some(Message::ToolCall { expanded: true, .. })
        ));
    }

    #[test]
    fn approved_tool_result_survives_intervening_status_messages() {
        let mut tui = Tui::new("edit".into(), "test".into(), "test".into());
        tui.apply_agent_update(AgentUpdate::ToolCallStart {
            name: "write_file".into(),
            arguments: "{\"path\":\"sample.txt\"}".into(),
        });
        tui.log.push(Message::System {
            text: "Review this action".into(),
            kind: SystemKind::Warning,
        });
        tui.log.push(Message::System {
            text: "Approved once".into(),
            kind: SystemKind::Info,
        });
        tui.apply_agent_update(AgentUpdate::ToolCallResult {
            name: "write_file".into(),
            result: "{\"bytes\":19,\"path\":\"sample.txt\"}".into(),
            ok: true,
            duration_ms: 7,
        });
        tui.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Some(Message::ToolCall {
            result,
            ok,
            duration_ms,
            expanded,
            ..
        }) = tui.log.messages.front()
        else {
            panic!("tool card missing")
        };
        assert_eq!(
            result.as_deref(),
            Some("{\"bytes\":19,\"path\":\"sample.txt\"}")
        );
        assert_eq!(*ok, Some(true));
        assert_eq!(*duration_ms, Some(7));
        assert!(*expanded);
    }

    #[test]
    fn shift_arrows_scroll_the_transcript_without_touching_the_draft() {
        let mut tui = Tui::new("scroll".into(), "test".into(), "test".into());
        tui.width = 40;
        tui.height = 12;
        let text = (1..=60)
            .map(|n| format!("row {n:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        tui.log.push(Message::Assistant {
            text,
            streaming: false,
        });
        for c in "draft".chars() {
            tui.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        for _ in 0..5 {
            tui.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
        }
        assert!(tui.log.scroll_offset > 0);
        assert_eq!(tui.input.text(), "draft");
        tui.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
        assert!(tui.log.scroll_offset < 5);
        while tui.log.scroll_offset > 0 {
            tui.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
        }
        assert!(tui.log.follow && tui.log.at_bottom());
    }

    #[test]
    fn streaming_grows_the_offset_while_detached() {
        let mut tui = Tui::new(String::new(), "test".into(), "test".into());
        tui.log.push(Message::Assistant {
            text: "one".into(),
            streaming: true,
        });
        tui.log.scroll_up(50);
        tui.apply_agent_update(AgentUpdate::TextDelta("\ntwo".into()));
        assert_eq!(
            tui.log.scroll_offset, 2,
            "streamed lines must not yank a detached view"
        );
        assert!(!tui.log.follow);
    }

    #[test]
    fn backtab_folds_every_tool_card() {
        let mut tui = Tui::new("fold".into(), "test".into(), "test".into());
        tui.apply_agent_update(AgentUpdate::ToolCallStart {
            name: "one".into(),
            arguments: "{}".into(),
        });
        tui.apply_agent_update(AgentUpdate::ToolCallStart {
            name: "two".into(),
            arguments: "{}".into(),
        });
        tui.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(tui
            .log
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::ToolCall { expanded, .. } => Some(*expanded),
                _ => None,
            })
            .any(|expanded| expanded));
        tui.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert!(tui.log.messages.iter().all(|m| match m {
            Message::ToolCall { expanded, .. } => !*expanded,
            _ => true,
        }));
    }

    #[test]
    fn a_long_single_message_can_scroll_to_its_beginning_and_back() {
        use ratatui::backend::TestBackend;
        let mut tui = Tui::new("long answer".into(), "test".into(), "test".into());
        let text = (1..=60)
            .map(|n| format!("row {n:03} café 世界 🦋"))
            .collect::<Vec<_>>()
            .join("\n");
        tui.log.push(Message::Assistant {
            text,
            streaming: false,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let screen = |terminal: &Terminal<TestBackend>| {
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        terminal.draw(|frame| tui.render(frame)).unwrap();
        assert!(screen(&terminal).contains("row 060"));
        for _ in 0..20 {
            tui.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        }
        terminal.draw(|frame| tui.render(frame)).unwrap();
        assert!(screen(&terminal).contains("row 001"));
        for _ in 0..20 {
            tui.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        }
        terminal.draw(|frame| tui.render(frame)).unwrap();
        assert!(screen(&terminal).contains("row 060"));
    }

    #[test]
    fn long_international_input_fits_all_supported_terminal_sizes() {
        use ratatui::backend::TestBackend;
        let mut tui = Tui::new(
            "Edit café 🦋".repeat(30),
            "test-model".into(),
            "provider".into(),
        );
        for c in "café 世界 🦋".repeat(200).chars() {
            tui.input.insert_char(c);
        }
        for (width, height) in [(80, 24), (100, 30), (160, 45)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            for styles in [Styles::dark(), Styles::new(Palette::light())] {
                tui.styles = styles;
                terminal.draw(|frame| tui.render(frame)).unwrap();
                let cursor = terminal.get_cursor_position().unwrap();
                assert!(cursor.x < width && cursor.y < height);
                tui.show_help = true;
                terminal.draw(|frame| tui.render(frame)).unwrap();
                tui.show_help = false;
            }
        }
    }

    #[test]
    fn both_themes_paint_chat_and_help_backgrounds() {
        use ratatui::backend::TestBackend;
        let mut tui = Tui::new("theme check".into(), "test".into(), "test".into());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for palette in [Palette::dark(), Palette::light()] {
            tui.styles = Styles::new(palette);
            for help in [false, true] {
                tui.show_help = help;
                terminal.draw(|frame| tui.render(frame)).unwrap();
                for position in [(79, 0), (79, 10), (2, 20)] {
                    assert_eq!(
                        terminal.backend().buffer()[position].bg,
                        palette.bg,
                        "background at {position:?}, help={help}"
                    );
                }
            }
        }
    }

    #[test]
    fn saved_model_message_names_an_override_that_still_wins() {
        let config = chimera_config::Config {
            provider: chimera_config::ProviderConfig {
                model: "pinned".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(model_saved_message(&config, "Local", "pinned")
            .contains("pinned is saved as your default model for Local"));
        let message = model_saved_message(&config, "Local", "chosen");
        assert!(message.contains("chosen is saved as your default model for Local"));
        assert!(message.contains("keeps using pinned until CHIMERA is restarted"));
    }
}

#[cfg(test)]
mod human_workflow_tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    fn screen(tui: &Tui) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| tui.render(frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }
    fn tui() -> Tui {
        Tui::new(String::new(), "original-model".into(), "service".into())
    }

    /// WHAT: choose the next model while work is running, then finish that request.
    /// WHY: users must prepare later work without changing a running request.
    /// PASS: current model stays visible while waiting; next choice becomes effective afterwards.
    #[test]
    fn ux_r10_next_model_waits_for_running_request() {
        let mut tui = tui();
        let mut config = chimera_config::Config::default();
        config.provider.model = "original-model".into();
        let mut chosen = config.clone();
        chosen.provider.model = "next-model".into();
        let mut pending = None;
        tui.status.running = true;
        select_next_config(
            &mut tui,
            &mut config,
            &mut pending,
            chosen,
            true,
            "this chat",
        );
        assert_eq!(config.provider.model, "original-model");
        assert!(screen(&tui).contains("next request"));
        tui.status.running = false;
        let ready = pending.take().unwrap();
        select_next_config(
            &mut tui,
            &mut config,
            &mut pending,
            ready,
            false,
            "this chat",
        );
        assert_eq!(config.provider.model, "next-model");
        assert!(screen(&tui).contains("next-model"));
    }

    /// WHAT: return to latest after detaching from live output and opening history.
    /// WHY: the newest answer must be visible and continue following.
    /// PASS: history closes, scroll is zero, following is true and newest text is rendered.
    #[test]
    fn ux_r11_latest_restores_live_following() {
        let mut tui = tui();
        for i in 0..50 {
            tui.log.push(Message::User {
                text: format!("old row {i}"),
            });
        }
        tui.log.follow = false;
        tui.log.scroll_offset = 30;
        tui.history_view = Some(MessageLog::new(2));
        tui.log.push(Message::Assistant {
            text: "newest answer marker".into(),
            streaming: false,
        });
        tui.latest();
        assert!(tui.history_view.is_none() && tui.log.follow && tui.log.scroll_offset == 0);
        assert!(screen(&tui).contains("newest answer marker"));
    }

    /// WHAT: recover the exact failed input through the Retry control.
    /// WHY: a transient failure must not require reconstructing a request.
    /// PASS: retry preserves text and mode, explains the next action and does not alter the draft.
    #[test]
    fn ux_r15_retry_retains_exact_failed_request_and_mode() {
        let mut tui = tui();
        tui.input.set_buffer("keep draft");
        tui.failed_turn = Some(("explain compiler error café".into(), true));
        let retry = tui.retry_request().unwrap();
        assert_eq!(retry, ("explain compiler error café".into(), true));
        assert_eq!(tui.input.buffer, "keep draft");
        assert!(screen(&tui).contains("Retrying the failed request"));
        tui.status.running = true;
        assert!(tui.retry_request().is_none());
    }

    /// WHAT: reorder and remove waiting requests using their queue controls.
    /// WHY: users must correct the plan before background work starts.
    /// PASS: chosen order changes, removal sends nothing and removed text remains recoverable.
    #[test]
    fn ux_r16_queue_controls_reorder_and_recover_removed_input() {
        let mut tui = tui();
        assert!(tui.enqueue("first".into(), false));
        assert!(tui.enqueue("second".into(), true));
        tui.queue_command("");
        tui.transcript_action("queue:item:1", &[]).unwrap();
        let visible = screen(&tui);
        assert!(visible.contains("Move earlier") && visible.contains("Remove from queue"));
        tui.transcript_action("queue:up:1", &[]).unwrap();
        assert_eq!(tui.queued[0].0, "second");
        tui.transcript_action("queue:remove:0", &[]).unwrap();
        assert_eq!(tui.queued.len(), 1);
        assert_eq!(tui.input.search_history("second"), vec!["second"]);
        assert!(tui.rx.try_recv().is_err());
    }

    /// WHAT: search conversation, inspect highlighted hits, go next and jump to context.
    /// WHY: users must locate an earlier decision rather than read a text dump.
    /// PASS: result controls render, next selects another hit and Jump displays matching context.
    #[test]
    fn ux_r24_search_hits_have_navigation_highlight_and_context() {
        let mut tui = tui();
        tui.search_query = "needle".into();
        tui.search_hits = vec![
            (
                0,
                Message::User {
                    text: "first needle".into(),
                },
            ),
            (
                1,
                Message::Assistant {
                    text: "second NEEDLE".into(),
                    streaming: false,
                },
            ),
        ];
        tui.log.push(Message::User {
            text: "first needle".into(),
        });
        tui.search_results();
        assert!(screen(&tui).contains("2 matches"));
        tui.transcript_action("transcript:hit:0", &[]).unwrap();
        let dialog = tui.dialog.as_mut().unwrap();
        dialog.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(screen(&tui).contains("Next match"));
        let outcome = tui
            .dialog
            .as_mut()
            .unwrap()
            .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        if let crate::dialog::Outcome::Action(action, values) = outcome {
            tui.transcript_action(&action, &values).unwrap();
        } else {
            panic!("PASS only when Next activates the following match");
        }
        assert!(screen(&tui).contains("second NEEDLE"));
        tui.transcript_action("transcript:jump:1", &[]).unwrap();
        assert!(tui.dialog.is_none());
        assert!(screen(&tui).contains("second NEEDLE"));
    }

    /// WHAT: scroll beyond retained live messages without a paging command.
    /// WHY: normal scrollback must reach earlier work and return to live output.
    /// PASS: upward scrolling fetches old output and downward scrolling returns to following.
    #[tokio::test]
    async fn ux_r25_scroll_fetches_adjacent_history_without_commands() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../evidence/2026-11-14-human-workflows/tmp")
            .join(format!("history-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut tui = tui();
        tui.attach_scrollback(&root);
        for i in 0..150 {
            tui.log.push(Message::User {
                text: format!("history row {i:03}"),
            });
        }
        let limit = tui.scroll_limit();
        tui.log.scroll_offset = limit;
        tui.log.follow = false;
        tui.scroll_transcript(true, 1);
        for _ in 0..200 {
            tui.poll_history().await;
            if tui.history_job.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            tui.history_view.is_some(),
            "PASS only when scroll loads old output without /load-older"
        );
        assert!(tui
            .history_view
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .any(|m| m.plain_text().contains("history row 000")));
        tui.scroll_transcript(false, 10000);
        assert!(tui.history_view.is_none() && tui.log.follow);
    }

    /// WHAT: crossing a page boundary opens the next page at the adjoining edge.
    /// WHY: the old offsets were swapped, so an older page opened at its first
    /// row and the very next upward scroll loaded the page before it, skipping
    /// the one the reader just asked for; newer pages had the mirror problem.
    /// A reader who scrolls up wants to land at the bottom of the older page
    /// (next to where they came from); scrolling down lands at the top of the
    /// newer page. `scroll_offset` is distance from the bottom, so older=0
    /// and newer=max.
    /// PASS: the older page opens at offset 0 and the next up-scroll stays in
    /// it; the newer page opens at its max offset and the next down-scroll
    /// stays in it.
    #[tokio::test]
    async fn reviewfix_p2_adjacent_pages_open_at_the_adjoining_edge() {
        let root = std::env::temp_dir().join(format!("chimera-page-edge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let mut tui = tui();
        tui.attach_scrollback(&root);
        // 250 short messages against a 100-message live window: 150 archived,
        // which is one full page (100) plus a half page, so the reader can
        // stand on a middle page and cross a boundary in either direction.
        for i in 0..250 {
            tui.log.push(Message::User {
                text: format!("history row {i:03}"),
            });
        }
        assert_eq!(tui.log.archive.as_ref().unwrap().count, 150);
        // Scroll to the top of the live log; the next upward scroll crosses
        // into the newest archived page (rows 050..149).
        let limit = tui.scroll_limit();
        tui.log.scroll_offset = limit;
        tui.log.follow = false;
        tui.scroll_transcript(true, 1);
        drain_history(&mut tui).await;
        let older = tui.history_view.as_ref().expect("older page must open");
        let older_limit = tui.scroll_limit();
        assert!(
            older
                .messages
                .iter()
                .any(|m| m.plain_text().contains("history row 149")),
            "the first older page must hold the rows adjoining the live log"
        );
        // scroll_offset is the distance from the BOTTOM, so 0 is the bottom.
        assert_eq!(
            older.scroll_offset, 0,
            "FAIL: an older page must open at its LATEST rows (the bottom, adjoining where the reader came from)"
        );
        // Landing at the bottom means the reader is NOT yet at the oldest row,
        // so the next upward scroll reads WITHIN this page instead of loading
        // the one before it. That is the symptom the finding describes.
        assert!(
            older_limit > 0,
            "the test page must be taller than the viewport"
        );
        tui.scroll_transcript(true, 1);
        assert!(
            tui.history_job.is_none(),
            "FAIL: one upward scroll from the bottom of an older page must not skip to the previous page"
        );
        assert_eq!(
            tui.history_view.as_ref().unwrap().scroll_offset,
            1,
            "the reader must move up one row inside the same page"
        );
        // Walk to the top of this page; the next upward scroll then opens the
        // oldest page (rows 000..049) at its bottom too.
        tui.scroll_transcript(true, older_limit);
        assert_eq!(
            tui.history_view.as_ref().unwrap().scroll_offset,
            older_limit
        );
        tui.scroll_transcript(true, 1);
        drain_history(&mut tui).await;
        let oldest = tui.history_view.as_ref().expect("oldest page must open");
        assert!(oldest
            .messages
            .iter()
            .any(|m| m.plain_text().contains("history row 000")));
        assert_eq!(
            oldest.scroll_offset, 0,
            "FAIL: every older page must open at its latest rows"
        );
        // Scroll down past the bottom of the oldest page: the newer page
        // (rows 050..149) opens, and it must open at its TOP so the reader
        // walks forward through it instead of skipping to its end.
        tui.scroll_transcript(false, 1);
        drain_history(&mut tui).await;
        let newer_limit = tui.scroll_limit();
        let Some(newer) = tui.history_view.as_ref() else {
            panic!("the newer page must open before returning to live output");
        };
        assert!(
            newer
                .messages
                .iter()
                .any(|m| m.plain_text().contains("history row 050")),
            "the newer page must hold the rows between the oldest page and the live log"
        );
        assert_eq!(
            newer.scroll_offset, newer_limit,
            "FAIL: a newer page must open at its EARLIEST rows (the top)"
        );
        // From the top of the newer page, one downward scroll stays in page.
        tui.scroll_transcript(false, 1);
        assert!(
            tui.history_job.is_none(),
            "one downward scroll must not leave the newer page"
        );
        assert_eq!(
            tui.history_view.as_ref().unwrap().scroll_offset,
            newer_limit - 1
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn drain_history(tui: &mut Tui) {
        for _ in 0..400 {
            tui.poll_history().await;
            if tui.history_job.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the history read never finished");
    }

    /// WHAT: direct proof for the P1 — with CHIMERA_CONFIG pointing at a
    /// missing file and OPENAI_API_KEY set, a project choice applied at
    /// startup never makes the environment fallback runnable.
    /// WHY: this is the exact scenario the finding names. `load()` fails,
    /// `unwrap_or_default()` yields a default config, and the old second
    /// `accept(Ok(..))` re-applied the environment, validated via the dummy
    /// OPENAI_API_KEY, and flipped `loaded` to true — so a request (even a
    /// command-line objective) would have been sent to the default provider.
    /// PASS: `settings.ready(&config)` is false after the project choice,
    /// which is the exact gate the Submit path consults before launching.
    /// Ignored by default because it sets process environment; run with
    /// `--ignored --test-threads=1`.
    #[test]
    #[ignore]
    fn reviewfix_p1_proof_missing_config_with_env_key_never_runs() {
        let missing = std::env::temp_dir().join(format!(
            "chimera-p1-proof-missing-{}.json",
            uuid::Uuid::new_v4()
        ));
        assert!(!missing.exists());
        // Save and restore so the process is left exactly as found.
        let had_config = std::env::var_os("CHIMERA_CONFIG");
        let had_key = std::env::var_os("OPENAI_API_KEY");
        std::env::set_var("CHIMERA_CONFIG", &missing);
        std::env::set_var("OPENAI_API_KEY", "dummy-key-for-proof");
        let restore = {
            struct Restore(Option<std::ffi::OsString>, Option<std::ffi::OsString>);
            impl Drop for Restore {
                fn drop(&mut self) {
                    match &self.0 {
                        Some(v) => std::env::set_var("CHIMERA_CONFIG", v),
                        None => std::env::remove_var("CHIMERA_CONFIG"),
                    }
                    match &self.1 {
                        Some(v) => std::env::set_var("OPENAI_API_KEY", v),
                        None => std::env::remove_var("OPENAI_API_KEY"),
                    }
                }
            }
            Restore(had_config, had_key)
        };
        // --- The real startup sequence from run_screen ---
        let mut settings = ScreenSettings::new(None);
        let load_result = settings.load();
        assert!(
            load_result.is_err(),
            "the missing config must fail the read"
        );
        let mut config = load_result.unwrap_or_default();
        assert!(!settings.loaded);
        // Precondition — the trap: once the environment is applied, the
        // fallback IS runnable. This is what the old second `accept(Ok(..))`
        // did, and it set `loaded = true` too (verified by reproduction).
        let mut trap = config.clone();
        trap.apply_process_environment().unwrap();
        assert!(
            trap.validate_credentials().is_ok(),
            "precondition: OPENAI_API_KEY must make the fallback runnable"
        );
        assert_eq!(trap.provider.base_url, "https://api.openai.com/v1");
        // The project choice, then the runner's revalidation through the gate.
        let mut after_project = config.clone();
        after_project.provider.model = "project-model".into();
        config = settings.apply_project_choice(after_project).unwrap();
        assert!(
            !settings.loaded,
            "FAIL: loaded must stay false after a failed read + project choice"
        );
        // The fallback is returned untouched: no environment was re-applied,
        // so no key was smuggled in and the Submit gate refuses the request.
        assert!(
            config.provider.api_key.is_empty(),
            "no key must be applied after a failed read"
        );
        // This is the exact expression at the Submit gate.
        assert!(
            !settings.ready(&config),
            "FAIL: the Submit gate must refuse to launch a request"
        );
        drop(restore);
    }

    /// WHAT: `/model NAME` while a request runs builds on the pending connection.
    /// WHY: `/connect` during a request stores the chosen connection in
    /// `pending_config`; `/model` then cloned the *running* config and
    /// overwrote it, silently reverting the new address and credentials.
    /// PASS: after both choices the pending config keeps the new connection
    /// and carries the requested model.
    #[test]
    fn reviewfix_p2_model_choice_keeps_the_pending_connection() {
        let mut config = chimera_config::Config::default();
        config.provider.model = "running-model".into();
        config.provider.base_url = "http://running.invalid/v1".into();
        config.provider.name = "running-service".into();
        // The owner picked a different connection through /connect.
        let mut connection = config.clone();
        connection.provider.base_url = "http://chosen.invalid/v1".into();
        connection.provider.name = "chosen-service".into();
        let pending_config = Some(connection);
        // The /model handler's edit, through the real code path.
        let changed = model_choice(&config, pending_config.as_ref(), "requested-model");
        let pending = changed
            .as_ref()
            .expect("the model choice must produce a pending config");
        assert_eq!(pending.provider.base_url, "http://chosen.invalid/v1");
        assert_eq!(pending.provider.name, "chosen-service");
        assert_eq!(pending.provider.model, "requested-model");
        // And the running request is untouched.
        assert_eq!(config.provider.model, "running-model");
        assert_eq!(config.provider.base_url, "http://running.invalid/v1");
        // With no pending connection the edit applies to the running config.
        let direct = model_choice(&config, None, "direct-model").unwrap();
        assert_eq!(direct.provider.model, "direct-model");
        assert_eq!(direct.provider.base_url, "http://running.invalid/v1");
    }

    /// WHAT: a project choice applied after a FAILED settings load never
    /// makes the environment fallback eligible to run.
    /// WHY: `settings.load().unwrap_or_default()` leaves an env-derived config
    /// in `config`; re-accepting it after `apply_project` flipped `loaded`
    /// back to true, so a request (even a command-line objective) could run
    /// against a provider the owner never chose while the screen said SETUP.
    /// PASS: `loaded` stays false and `ready` is false after the project
    /// choice is applied to the fallback.
    #[test]
    fn reviewfix_p1_failed_load_stays_failed_after_project_choice() {
        let mut settings = ScreenSettings::new(None);
        // The failing read (missing or malformed CHIMERA_CONFIG): the gate
        // must latch and stay latched.
        assert!(settings
            .accept(Err(anyhow::anyhow!("missing config")))
            .is_err());
        assert!(!settings.loaded);
        // The env fallback the runner holds in `config` after
        // `load().unwrap_or_default()`, with the project choice applied on
        // top of it. With OPENAI_API_KEY in the environment this validates.
        let mut after_project = chimera_config::Config::default();
        after_project.provider.base_url = "http://127.0.0.1:12434/v1".into();
        after_project.provider.model = "project-model".into();
        // The runner's project-choice step, through the real gate.
        let effective = settings.apply_project_choice(after_project);
        assert!(
            !settings.loaded,
            "FAIL: a failed settings load must stay failed after a project choice"
        );
        // The config is still returned for display, but it is not runnable.
        let effective = effective.expect("the choice is returned for the status bar");
        assert!(!settings.ready(&effective));
        assert_eq!(effective.provider.model, "project-model");
        // Only an explicit successful load re-arms the gate.
        let mut repaired = chimera_config::Config::default();
        repaired.provider.base_url = "http://127.0.0.1:12434/v1".into();
        let loaded = settings.accept(Ok(repaired)).unwrap();
        assert!(settings.ready(&loaded));
        // And now a project choice is honoured normally.
        let mut chosen = loaded.clone();
        chosen.provider.model = "later-choice".into();
        let effective = settings.apply_project_choice(chosen).unwrap();
        assert!(settings.ready(&effective));
        assert_eq!(effective.provider.model, "later-choice");
    }
}
