//! chimera-tui::sessions — In-chat conversation chooser.
//!
//! Lists every saved conversation newest-first with title, date and preview,
//! and resumes the chosen one in place; the unsent draft stays in the input.

use crate::dialog::{Choice, Dialog, Field};
use anyhow::{Context, Result};
use chimera_core::runtime::SavedSession;
use chimera_session::{FileSessionStore, SessionEvent, SessionMeta, SessionState, SessionStore};
use std::path::PathBuf;

const PREVIEW_CHARS: usize = 80;

/// One listed conversation: title, created date and a one-line preview.
struct Conversation {
    id: uuid::Uuid,
    created_at: chrono::DateTime<chrono::Utc>,
    last_activity: chrono::DateTime<chrono::Utc>,
    search_text: String,
    archived: bool,
    label: String,
    preview: String,
}

impl Conversation {
    fn new(id: uuid::Uuid, meta: &SessionMeta) -> Self {
        let first_line = meta.objective.lines().next().unwrap_or_default();
        let mut chars = first_line.chars();
        let mut preview: String = chars.by_ref().take(PREVIEW_CHARS).collect();
        if chars.next().is_some() {
            preview.push('…');
        }
        Self {
            id,
            created_at: meta.created_at,
            last_activity: meta.created_at,
            search_text: meta.objective.clone(),
            archived: false,
            label: meta.label.clone(),
            preview,
        }
    }

    fn from_state(state: &SessionState, root: &std::path::Path, archived: bool) -> Self {
        let mut conversation = Self::new(state.id, &state.meta);
        conversation.archived = archived;
        // Order by activity recorded in the conversation itself. A file's
        // modification time only means "when this record was last written", so
        // it must not outrank the real creation/activity time of a stored
        // conversation: copying, restoring or seeding a record resets it.
        let had_activity = state
            .events
            .iter()
            .any(|event| !matches!(event, SessionEvent::Created { .. }));
        let parent = root.join(".chimera").join("sessions");
        let path = if archived {
            parent.join("archived")
        } else {
            parent
        }
        .join(format!("{}.json", state.id));
        if had_activity {
            if let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified()) {
                conversation.last_activity = conversation.last_activity.max(modified.into());
            }
        }
        for event in &state.events {
            if let SessionEvent::Custom { payload, .. } = event {
                if let Some(at) = payload
                    .get("at")
                    .and_then(|v| v.as_str())
                    .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                {
                    conversation.last_activity = conversation
                        .last_activity
                        .max(at.with_timezone(&chrono::Utc));
                }
            }
        }
        conversation
    }

    fn date_text(&self) -> String {
        self.created_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    }

    fn choice(&self) -> Choice {
        Choice::new(
            self.label.clone(),
            format!(
                "{} · used {} · {}",
                self.date_text(),
                self.last_activity
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M"),
                self.preview
            ),
            format!(
                "sessions:{}:{}",
                if self.archived { "restore" } else { "open" },
                self.id
            ),
        )
        .with_search_text(self.search_text.clone())
    }
}

enum OperationResult {
    Opened(SavedSession),
    Archived,
    Renamed,
    Quarantined(uuid::Uuid, PathBuf),
}

/// A conversation listing request that runs while the chat screen keeps drawing.
#[derive(Default)]
pub struct Sessions {
    root: Option<PathBuf>,
    archived: bool,
    query: String,
    managing: bool,
    removed_session: Option<uuid::Uuid>,
    feedback: Option<String>,
    labels: std::collections::HashMap<uuid::Uuid, String>,
    job: Option<tokio::task::JoinHandle<Result<Vec<Conversation>>>>,
    resume_job: Option<tokio::task::JoinHandle<Result<OperationResult>>>,
    owned_view: Option<(uuid::Uuid, bool)>,
}

impl Sessions {
    /// Notify the runner after removing loaded work so its next request starts a fresh conversation.
    pub fn take_removed_session(&mut self) -> Option<uuid::Uuid> {
        self.removed_session.take()
    }

    /// Start listing saved conversations and show a waiting panel.
    pub fn open(&mut self, root: PathBuf) -> Dialog {
        self.archived = false;
        self.managing = false;
        self.feedback = None;
        self.begin(root, "Loading saved conversations from this project.")
    }

    /// Start the existing new-conversation flow without blocking terminal input.
    pub fn create(&mut self, root: PathBuf) -> Dialog {
        self.cancel();
        self.root = Some(root.clone());
        self.resume_job = Some(tokio::spawn(async move {
            SavedSession::create(root, "Interactive conversation")
                .await
                .map(OperationResult::Opened)
        }));
        self.own(Dialog::busy(
            "Creating conversation",
            "Preparing private conversation storage. Escape returns to chat.",
        ))
    }

    fn own(&mut self, dialog: Dialog) -> Dialog {
        self.owned_view = Some((
            dialog.identity(),
            matches!(dialog.body, crate::dialog::Body::Busy),
        ));
        dialog
    }

    fn owns(&self, dialog: &Option<Dialog>) -> bool {
        match (self.owned_view.as_ref(), dialog.as_ref()) {
            (Some((identity, busy)), Some(dialog)) if dialog.identity() == *identity => {
                if *busy {
                    matches!(dialog.body, crate::dialog::Body::Busy)
                } else {
                    matches!(dialog.body, crate::dialog::Body::Choices { .. })
                }
            }
            _ => false,
        }
    }

    fn begin(&mut self, root: PathBuf, note: &str) -> Dialog {
        let archived = self.archived;
        self.cancel();
        self.root = Some(root.clone());
        self.query.clear();
        self.job = Some(tokio::spawn(async move {
            Self::list_matching(root, archived, "").await
        }));
        self.own(Dialog::busy("Switch conversation", note))
    }

    /// Every stored conversation, newest first. One unreadable record is
    /// skipped so a single damaged file cannot hide the rest of the list.
    async fn list_matching(
        root: PathBuf,
        archived: bool,
        query: &str,
    ) -> Result<Vec<Conversation>> {
        let store = FileSessionStore::new(root.clone());
        let ids = if archived {
            store.archived_session_ids().await?
        } else {
            store.list().await?
        };
        let query = query.to_lowercase();
        let mut conversations = Vec::new();
        for id in ids {
            tokio::task::yield_now().await;
            let result = if archived {
                store.load_archived(id).await
            } else {
                store.load(id).await
            };
            if let Ok(state) = result {
                let mut conversation = Conversation::from_state(&state, &root, archived);
                let metadata = format!(
                    "{} {} {}",
                    conversation.label,
                    conversation.preview,
                    conversation.date_text()
                )
                .to_lowercase();
                let content_matches = query.is_empty()
                    || metadata.contains(&query)
                    || conversation.search_text.to_lowercase().contains(&query)
                    || state.events.iter().any(|event| match event {
                        SessionEvent::Custom { key, payload } if key == "messages" => {
                            payload.as_array().is_some_and(|messages| {
                                messages.iter().any(|message| {
                                    message.get("role").and_then(|r| r.as_str()) != Some("system")
                                        && message
                                            .get("content")
                                            .and_then(|v| v.as_str())
                                            .is_some_and(|text| {
                                                text.to_lowercase().contains(&query)
                                            })
                                })
                            })
                        }
                        _ => false,
                    });
                if content_matches {
                    // The result is already full-text filtered. Retain only the
                    // current query, never all private bodies across all sessions.
                    conversation.search_text = query.clone();
                    conversations.push(conversation);
                }
            }
        }
        conversations.sort_by_key(|a| std::cmp::Reverse((a.last_activity, a.id)));
        Ok(conversations)
    }

    fn rows(conversations: &[Conversation]) -> Vec<Choice> {
        conversations
            .iter()
            .map(|c| {
                if c.archived {
                    c.choice()
                } else {
                    c.choice()
                        .with_alt_action(format!("sessions:delete:{}", c.id))
                }
            })
            .collect()
    }

    /// Abandon a running listing request. Safe when nothing is running.
    pub fn cancel(&mut self) {
        if let Some(job) = self.resume_job.take() {
            job.abort();
        }
        if let Some(job) = self.job.take() {
            job.abort();
        }
        self.root = None;
        self.owned_view = None;
    }

    /// Start a confirmed choice without blocking input; poll delivers resumed work.
    #[cfg(test)]
    pub async fn action(
        &mut self,
        action: &str,
        dialog: &mut Option<Dialog>,
    ) -> Result<Option<SavedSession>> {
        self.action_values(action, &[], dialog).await
    }

    /// Process form values from the same chooser path used by keyboard and mouse actions.
    pub async fn action_values(
        &mut self,
        action: &str,
        values: &[String],
        dialog: &mut Option<Dialog>,
    ) -> Result<Option<SavedSession>> {
        if action == "sessions:manage" {
            let root = self.root.clone().context("Open /sessions first.")?;
            self.managing = true;
            *dialog = Some(self.begin(root, "Choose a conversation to rename or remove."));
        } else if let Some(id) = action.strip_prefix("sessions:manage:") {
            let id = uuid::Uuid::parse_str(id)
                .context("Choose this conversation from the list again.")?;
            self.owned_view = None;
            let title = self
                .labels
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "Conversation actions".into());
            let mut choices = vec![
                Choice::new(
                    "Return to conversations",
                    "Keep this conversation unchanged",
                    "sessions:retry",
                ),
                Choice::new(
                    "Rename conversation",
                    "Give this work a name you can find later",
                    format!("sessions:rename:{id}"),
                ),
            ];
            if self.archived {
                choices.push(Choice::new(
                    "Restore and open",
                    "Return it to the active list",
                    format!("sessions:restore:{id}"),
                ));
            } else {
                choices.push(Choice::new(
                    "Open conversation",
                    "Your unsent draft is kept",
                    format!("sessions:open:{id}"),
                ));
                choices.push(Choice::new(
                    "Archive conversation",
                    "Hide it; restore from Archived conversations",
                    format!("sessions:delete:{id}"),
                ));
            }
            choices.push(Choice::new(
                "Remove from this project",
                "Move messages and recovery data to a private project quarantine",
                format!("sessions:quarantine:{id}"),
            ));
            *dialog = Some(Dialog::choices(
                &title,
                "Choose what to do. Removal asks you to confirm; nothing is erased.",
                choices,
            ));
        } else if let Some(id) = action.strip_prefix("sessions:rename-save:") {
            let id = uuid::Uuid::parse_str(id)
                .context("Choose this conversation from the list again.")?;
            let label = values
                .first()
                .context("Enter a conversation name.")?
                .trim()
                .to_string();
            if label.is_empty()
                || label.chars().count() > 120
                || label.chars().any(char::is_control)
            {
                if let Some(dialog) = dialog.as_mut() {
                    dialog.note = "The name was not saved. Enter 1–120 characters without line breaks, then press Enter. Escape keeps the old name.".into();
                }
                return Ok(None);
            }
            let root = self.root.clone().context("Open /sessions first.")?;
            let archived = self.archived;
            self.cancel();
            self.root = Some(root.clone());
            self.resume_job = Some(tokio::spawn(async move {
                FileSessionStore::new(root).rename(id, &label, archived).await
                    .context("The conversation name could not be saved. Reopen conversations and try again; messages are unchanged.")?;
                Ok(OperationResult::Renamed)
            }));
            *dialog = Some(self.own(Dialog::busy(
                "Renaming conversation",
                "Saving the new name; messages and the original objective are kept.",
            )));
        } else if let Some(id) = action.strip_prefix("sessions:rename:") {
            let id = uuid::Uuid::parse_str(id)
                .context("Choose this conversation from the list again.")?;
            self.owned_view = None;
            *dialog = Some(Dialog::form(
                "Rename conversation",
                "Choose a name of 1–120 characters. Enter saves it; Escape keeps the old name.",
                vec![Field::new(
                    "Conversation name",
                    self.labels.get(&id).map(String::as_str).unwrap_or_default(),
                    false,
                )],
                &format!("sessions:rename-save:{id}"),
            ));
        } else if let Some(id) = action.strip_prefix("sessions:quarantine-confirm:") {
            let id = uuid::Uuid::parse_str(id)
                .context("Choose this conversation from the list again.")?;
            let root = self.root.clone().context("Open /sessions first.")?;
            self.cancel();
            self.root = Some(root.clone());
            self.resume_job = Some(tokio::spawn(async move {
                FileSessionStore::new(root).quarantine(id).await
                    .context("Could not finish removing this conversation. Its records remain preserved; reopen conversations or inspect the recovery location in the error.")
                    .map(|path| OperationResult::Quarantined(id, path))
            }));
            *dialog = Some(self.own(Dialog::busy("Removing conversation from lists", "Moving its messages, checkpoints and recovery records to project quarantine. No working files are changed.")));
        } else if let Some(id) = action.strip_prefix("sessions:quarantine:") {
            let id = uuid::Uuid::parse_str(id)
                .context("Choose this conversation from the list again.")?;
            self.owned_view = None;
            *dialog = Some(Dialog::choices("Remove conversation from this project?", "This removes it from active and archived lists. All messages, checkpoints and recovery records move to a private, dated .quarantine folder in this project. Nothing is erased; working files are untouched. You will see the recovery path.", vec![
                Choice::new("Keep conversation", "Return without changing anything", "sessions:retry"),
                Choice::new("Move to project quarantine", "Preserve all records outside the app lists", format!("sessions:quarantine-confirm:{id}")),
            ]));
        } else if action == "sessions:archives" || action == "sessions:active" {
            let root = self.root.clone().context("Open /sessions first.")?;
            self.archived = action == "sessions:archives";
            *dialog = Some(self.begin(root, "Loading conversations."));
        } else if let Some((id, restore)) = action
            .strip_prefix("sessions:restore:")
            .map(|id| (id, true))
            .or_else(|| action.strip_prefix("sessions:open:").map(|id| (id, false)))
        {
            let id = uuid::Uuid::parse_str(id).context(
                "That conversation could not be identified. Choose it from the list again.",
            )?;
            let root = self.root.clone().context("Open /sessions first.")?;
            self.cancel();
            self.root = Some(root.clone());
            self.resume_job = Some(tokio::spawn(async move {
                let store = FileSessionStore::new(root.clone());
                if restore {
                    store.restore_archived(id).await?;
                }
                SavedSession::resume(root, id).await.context(if restore {
                    "The record was recovered to the active list, but could not be opened. Reopen /sessions; the recovered record is preserved."
                } else {
                    "Could not open that conversation. It may be damaged or from another project."
                }).map(OperationResult::Opened)
            }));
            *dialog = Some(self.own(Dialog::busy(
                "Opening conversation",
                "Loading private saved messages. Escape returns to chat. If recovery has started, the preserved record may finish returning to the active list.",
            )));
        } else if action == "sessions:retry" {
            let root = self
                .root
                .clone()
                .context("The conversation list is not open. Use /sessions.")?;
            *dialog = Some(self.begin(root, "Loading saved conversations again."));
        } else if let Some(id) = action.strip_prefix("sessions:delete-confirm:") {
            let id = uuid::Uuid::parse_str(id).context(
                "That conversation could not be identified. Choose it from the list again.",
            )?;
            let root = self
                .root
                .clone()
                .context("The conversation list is not open. Use /sessions.")?;
            self.cancel();
            self.root = Some(root.clone());
            self.archived = false;
            self.resume_job = Some(tokio::spawn(async move {
                FileSessionStore::new(root)
                    .archive(id)
                    .await
                    .context("Could not archive that conversation")?;
                Ok(OperationResult::Archived)
            }));
            *dialog = Some(self.own(Dialog::busy(
                "Archiving conversation",
                "Preserving this conversation in the private archive. Escape returns to chat; archiving already started may finish safely.",
            )));
        } else if let Some(id) = action.strip_prefix("sessions:delete:") {
            if let Some(job) = self.job.take() {
                job.abort();
            }
            self.owned_view = None;
            let id = uuid::Uuid::parse_str(id).context(
                "That conversation could not be identified. Choose it from the list again.",
            )?;
            *dialog = Some(Dialog::choices(
                "Archive conversation",
                "Remove this conversation from the active list. Its messages remain private and recoverable under Archived conversations. Enter keeps it by default.",
                vec![
                    Choice::new("Keep it", "Return to the list without changing anything", "sessions:retry"),
                    Choice::new(
                        "Archive conversation",
                        "Hide it now; restore it later from Archived conversations",
                        format!("sessions:delete-confirm:{id}"),
                    ),
                ],
            ));
        }
        Ok(None)
    }

    /// Deliver a finished resume, or update the overlay after a background listing.
    pub async fn poll(&mut self, dialog: &mut Option<Dialog>) -> Option<SavedSession> {
        if (self.resume_job.is_some() || self.job.is_some()) && !self.owns(dialog) {
            self.cancel();
            return None;
        }
        if let Some(job) = self.resume_job.as_ref() {
            if !job.is_finished() {
                return None;
            }
            let result = self
                .resume_job
                .take()?
                .await
                .context("Conversation storage operation stopped")
                .and_then(|result| result);
            match result {
                Ok(OperationResult::Opened(resumed)) => {
                    self.cancel();
                    *dialog = None;
                    return Some(resumed);
                }
                Ok(OperationResult::Renamed) => {
                    self.feedback =
                        Some("Conversation renamed. Its messages are unchanged.".into());
                    let root = self.root.clone()?;
                    *dialog = Some(self.begin(
                        root,
                        "Conversation renamed. Search the new name to find it.",
                    ));
                    return None;
                }
                Ok(OperationResult::Quarantined(id, path)) => {
                    self.removed_session = Some(id);
                    self.owned_view = None;
                    *dialog = Some(Dialog::text("Conversation removed from app lists", "All records are preserved. Return to conversations, or use the recovery instructions below.",
                        format!("Recovery folder:\n{}\n\nThe manifest.json file lists every preserved path and how to restore it while CHIMERA is closed. No messages, checkpoints or working files were erased.", path.display()),
                        vec![Choice::new("Return to conversations", "Continue with your remaining work", "sessions:retry")]));
                    return None;
                }
                Ok(OperationResult::Archived) => {
                    self.feedback = Some(
                        "Conversation archived. You can restore it from Archived conversations."
                            .into(),
                    );
                    let root = self.root.clone()?;
                    *dialog = Some(self.begin(
                        root,
                        "Conversation archived. Restore it from Archived conversations.",
                    ));
                    return None;
                }
                Err(error) => {
                    let next = Dialog::choices(
                        "Conversation storage unavailable",
                        &format!("{error:#}"),
                        vec![Choice::new(
                            "Return to conversations",
                            "The saved record remains preserved",
                            "sessions:retry",
                        )],
                    );
                    *dialog = Some(self.own(next));
                    return None;
                }
            }
        }
        let title = if self.managing {
            "Manage conversations"
        } else if self.archived {
            "Archived conversations"
        } else {
            "Switch conversation"
        };
        let edited_query =
            dialog
                .as_ref()
                .filter(|d| d.title == title)
                .and_then(|d| match &d.body {
                    crate::dialog::Body::Choices { search, .. } => Some(search.clone()),
                    _ => None,
                });
        if let Some(query) = edited_query.filter(|query| *query != self.query) {
            if let Some(root) = self.root.clone() {
                if let Some(job) = self.job.take() {
                    job.abort();
                }
                self.query = query.clone();
                let archived = self.archived;
                self.job = Some(tokio::spawn(async move {
                    Self::list_matching(root, archived, &query).await
                }));
                if let Some(dialog) = dialog.as_mut() {
                    dialog.note = "Searching saved conversation text… You can keep typing.".into();
                }
            }
        }
        if !self.job.as_ref().is_some_and(|job| job.is_finished()) {
            return None;
        }
        let job = self.job.take()?;
        let result = job
            .await
            .context("The conversation list stopped loading. Try again.")
            .and_then(|result| result);
        match result {
            Ok(conversations) => {
                self.labels = conversations
                    .iter()
                    .map(|c| (c.id, c.label.clone()))
                    .collect();
                let note = if conversations.is_empty() {
                    if self.archived {
                        "No archived conversations. Escape returns to chat."
                    } else {
                        "No active conversations. Send a request, or open Archived conversations to restore one."
                    }
                } else if self.managing {
                    "Choose a conversation, then rename it or remove it from this project. Escape returns to chat."
                } else if self.archived {
                    "Search all saved conversation text. Enter restores and opens it without replacing another conversation."
                } else {
                    "Recently used first. Search all conversation text. Enter opens it; your draft is kept. Delete archives the selected conversation."
                };
                let mut rows = if self.managing {
                    conversations
                        .iter()
                        .map(|c| {
                            // Carry the matched query, as `Conversation::choice`
                            // does for the session list: a conversation found
                            // only through a later message has a query that
                            // appears in neither its label nor its preview, so
                            // without this `Dialog::matching` would filter the
                            // row out and the reader could not select it.
                            Choice::new(
                                c.label.clone(),
                                c.preview.clone(),
                                format!("sessions:manage:{}", c.id),
                            )
                            .with_search_text(c.search_text.clone())
                        })
                        .collect()
                } else {
                    Self::rows(&conversations)
                };
                if !self.managing {
                    rows.push(Choice::new(
                        "Manage conversations",
                        "Rename or remove a conversation; removal preserves a recovery copy",
                        "sessions:manage",
                    ));
                }
                if self.archived {
                    rows.push(Choice::new(
                        "Active conversations",
                        "Return to your current conversation list",
                        "sessions:active",
                    ));
                } else {
                    rows.push(Choice::new(
                        "Archived conversations",
                        "Restore conversations removed from the active list",
                        "sessions:archives",
                    ));
                }
                let note = self
                    .feedback
                    .take()
                    .map(|feedback| format!("{feedback} {note}"))
                    .unwrap_or_else(|| note.to_string());
                let mut next = Dialog::choices(title, &note, rows);
                next.paste(&self.query);
                *dialog = Some(self.own(next));
            }
            Err(error) => {
                let next = Dialog::choices(
                    "Switch conversation",
                    &error.to_string(),
                    vec![Choice::new(
                        "Try again",
                        "Reload the saved conversation list.",
                        "sessions:retry",
                    )],
                );
                *dialog = Some(self.own(next));
            }
        }
        None
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialog::{Body, Outcome};
    use chrono::TimeZone;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_root() -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "chimera-sessions-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    async fn seed(
        root: &std::path::Path,
        label: &str,
        created: chrono::DateTime<chrono::Utc>,
    ) -> uuid::Uuid {
        let store = FileSessionStore::new(root.to_path_buf());
        let id = store
            .create(SessionMeta {
                label: label.into(),
                objective: format!("{label} objective"),
                created_at: created,
            })
            .await
            .unwrap();
        // The chooser orders by last activity, which includes the saved file's
        // modification time. Pin it to the creation time so row order never
        // depends on how quickly two fixtures were written.
        let saved = root
            .join(".chimera")
            .join("sessions")
            .join(format!("{id}.json"));
        std::fs::File::options()
            .write(true)
            .open(saved)
            .unwrap()
            .set_modified(created.into())
            .unwrap();
        id
    }

    fn rows(dialog: &Dialog) -> Vec<(String, String, String)> {
        match &dialog.body {
            Body::Choices { rows, .. } => rows
                .iter()
                .filter(|row| {
                    row.action.starts_with("sessions:open:")
                        || row.action.starts_with("sessions:restore:")
                })
                .map(|row| (row.label.clone(), row.detail.clone(), row.action.clone()))
                .collect(),
            _ => Vec::new(),
        }
    }

    async fn wait_for_choices(sessions: &mut Sessions, dialog: &mut Option<Dialog>) {
        for _ in 0..500 {
            let _ = sessions.poll(dialog).await;
            if sessions.job.is_none()
                && sessions.resume_job.is_none()
                && matches!(dialog.as_ref().map(|d| &d.body), Some(Body::Choices { .. }))
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the conversation listing never finished");
    }

    async fn wait_for_resume(sessions: &mut Sessions, dialog: &mut Option<Dialog>) -> SavedSession {
        for _ in 0..500 {
            if let Some(resumed) = sessions.poll(dialog).await {
                return resumed;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!(
            "the conversation never resumed: {:?}",
            dialog.as_ref().map(|d| &d.note)
        );
    }

    fn ux_fixture() -> PathBuf {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.quarantine/2026-11-14-human-workflows/fixtures")
            .join(format!("sessions-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("external project fixture must be writable");
        // Storage reports canonical paths; compare like with like.
        root.canonicalize()
            .expect("external project fixture must resolve")
    }

    async fn choose_action(sessions: &mut Sessions, dialog: &mut Option<Dialog>, wanted: &str) {
        let current = dialog.as_mut().expect("the chooser must be visible");
        if let Body::Choices {
            rows,
            selected,
            search,
        } = &mut current.body
        {
            search.clear();
            *selected = rows
                .iter()
                .position(|row| row.action == wanted)
                .expect("the requested action must be discoverable in the chooser");
        } else {
            panic!("expected a visible choice list");
        }
        let (action, values) = match current.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        {
            Outcome::Action(action, values) => (action, values),
            _ => panic!("Enter must activate the selected choice"),
        };
        sessions
            .action_values(&action, &values, dialog)
            .await
            .unwrap();
    }

    /// WHAT: rename a saved conversation through Manage conversations and the name form.
    /// WHY: users need meaningful names without changing messages or conversation identity.
    /// PASS/FAIL: reopening the chooser shows the exact new name, and original messages remain.
    #[tokio::test]
    async fn ux_r28_rename_is_discoverable_and_preserves_conversation() {
        let root = ux_fixture();
        let id = seed(&root, "Interactive conversation", chrono::Utc::now()).await;
        let store = FileSessionStore::new(root.clone());
        store.append_event(id, SessionEvent::Custom { key: "messages".into(),
            payload: serde_json::json!([{"role":"user","content":"Keep the engineering decision"}]) }).await.unwrap();
        let before = store.load(id).await.unwrap();
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root));
        wait_for_choices(&mut sessions, &mut dialog).await;
        choose_action(&mut sessions, &mut dialog, "sessions:manage").await;
        wait_for_choices(&mut sessions, &mut dialog).await;
        choose_action(&mut sessions, &mut dialog, &format!("sessions:manage:{id}")).await;
        choose_action(&mut sessions, &mut dialog, &format!("sessions:rename:{id}")).await;
        let form = dialog.as_mut().unwrap();
        if let Body::Form { fields, .. } = &mut form.body {
            fields[0].input.buffer = "Compiler recovery — café".into();
            fields[0].input.cursor = fields[0].input.buffer.len();
        } else {
            panic!("Rename must open an editable name form");
        }
        let (action, values) = match form.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            Outcome::Action(action, values) => (action, values),
            _ => panic!("Enter must save the displayed name"),
        };
        sessions
            .action_values(&action, &values, &mut dialog)
            .await
            .unwrap();
        wait_for_choices(&mut sessions, &mut dialog).await;
        let state = store.load(id).await.unwrap();
        assert!(
            dialog
                .as_ref()
                .unwrap()
                .note
                .starts_with("Conversation renamed"),
            "FAIL: the list did not confirm the name was saved"
        );
        assert!(
            matches!(&dialog.as_ref().unwrap().body, Body::Choices { rows, .. }
            if rows.iter().any(|row| row.label == "Compiler recovery — café")),
            "FAIL: saved name did not appear when the conversation list reopened"
        );
        assert_eq!(state.id, id);
        assert_eq!(state.meta.objective, before.meta.objective);
        assert_eq!(
            serde_json::to_value(&state.events[..before.events.len()]).unwrap(),
            serde_json::to_value(&before.events).unwrap(),
            "FAIL: renaming changed existing conversation history"
        );
    }

    /// WHAT: explicitly remove archived work through Manage conversations, keeping all recovery data.
    /// WHY: users need to remove private work from app lists without losing data or affecting other work.
    /// PASS/FAIL: Keep is the default; explicit removal hides the work and preserves exact session,
    /// checkpoint and restore bytes in the displayed recovery folder, while unrelated work is unchanged.
    #[tokio::test]
    async fn ux_r21_confirmed_removal_preserves_complete_recovery() {
        let root = ux_fixture();
        let id = seed(&root, "Remove this work", chrono::Utc::now()).await;
        let other = seed(&root, "Keep unrelated work", chrono::Utc::now()).await;
        let store = FileSessionStore::new(root.clone());
        let cp = store.snapshot(id).await.unwrap();
        store.restore_checkpoint(id, cp, &[]).await.unwrap();
        store.archive(id).await.unwrap();
        let base = root.join(".chimera/sessions");
        let mut preserved = Vec::new();
        fn collect(
            path: &std::path::Path,
            base: &std::path::Path,
            files: &mut Vec<(PathBuf, Vec<u8>)>,
        ) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(&path, base, files);
                } else {
                    files.push((
                        path.strip_prefix(base).unwrap().to_path_buf(),
                        std::fs::read(path).unwrap(),
                    ));
                }
            }
        }
        // Archive deliberately leaves previous active-record recovery copies behind too.
        for entry in std::fs::read_dir(&base).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == format!("{id}.json.previous"))
            {
                preserved.push((
                    path.strip_prefix(&base).unwrap().to_path_buf(),
                    std::fs::read(path).unwrap(),
                ));
            }
        }
        collect(&base.join("archived"), &base, &mut preserved);
        collect(&base.join("checkpoints"), &base, &mut preserved);
        collect(&base.join("restores"), &base, &mut preserved);
        let other_path = base.join(format!("{other}.json"));
        let unrelated = std::fs::read(&other_path).unwrap();
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root.clone()));
        wait_for_choices(&mut sessions, &mut dialog).await;
        choose_action(&mut sessions, &mut dialog, "sessions:archives").await;
        wait_for_choices(&mut sessions, &mut dialog).await;
        choose_action(&mut sessions, &mut dialog, "sessions:manage").await;
        wait_for_choices(&mut sessions, &mut dialog).await;
        choose_action(&mut sessions, &mut dialog, &format!("sessions:manage:{id}")).await;
        choose_action(
            &mut sessions,
            &mut dialog,
            &format!("sessions:quarantine:{id}"),
        )
        .await;
        assert!(dialog.as_ref().unwrap().note.contains("Nothing is erased"));
        let keep = dialog
            .as_mut()
            .unwrap()
            .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(keep, Outcome::Action(ref action, _) if action == "sessions:retry"),
            "FAIL: removal was selected by default"
        );
        assert!(
            store.load_archived(id).await.is_ok(),
            "FAIL: merely opening confirmation changed the conversation"
        );
        choose_action(
            &mut sessions,
            &mut dialog,
            &format!("sessions:quarantine-confirm:{id}"),
        )
        .await;
        for _ in 0..500 {
            sessions.poll(&mut dialog).await;
            if sessions.resume_job.is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            dialog.as_ref().unwrap().title,
            "Conversation removed from app lists"
        );
        let recovery = std::fs::read_dir(root.join(".quarantine"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.join("manifest.json").is_file())
            .expect("a recoverable manifest must exist");
        assert!(
            matches!(&dialog.as_ref().unwrap().body, Body::Text { text, .. } if text.contains(&recovery.display().to_string())),
            "FAIL: the success screen hid the recovery path"
        );
        for (relative, bytes) in preserved {
            assert_eq!(
                std::fs::read(recovery.join(&relative)).unwrap(),
                bytes,
                "FAIL: changed preserved bytes at {}",
                relative.display()
            );
            assert!(
                !base.join(relative).exists(),
                "FAIL: removed private work remained in app storage"
            );
        }
        assert!(!store.list().await.unwrap().contains(&id));
        assert!(!store.archived_session_ids().await.unwrap().contains(&id));
        assert_eq!(
            std::fs::read(other_path).unwrap(),
            unrelated,
            "FAIL: unrelated conversation changed"
        );
    }

    #[test]
    fn preview_truncates_to_one_line() {
        let long = SessionMeta {
            label: "Title".into(),
            objective: "x".repeat(200) + "\nsecond line",
            created_at: chrono::Utc::now(),
        };
        let conversation = Conversation::new(uuid::Uuid::new_v4(), &long);
        assert_eq!(conversation.preview.chars().count(), PREVIEW_CHARS + 1);
        assert!(conversation.preview.ends_with('…'));
        let multiline = SessionMeta {
            label: "Title".into(),
            objective: "first line\nsecond line".into(),
            created_at: chrono::Utc::now(),
        };
        let conversation = Conversation::new(uuid::Uuid::new_v4(), &multiline);
        assert_eq!(conversation.preview, "first line");
    }

    #[tokio::test]
    async fn rows_are_newest_first_with_title_date_and_preview() {
        let root = temp_root();
        let older = seed(
            &root,
            "Older conversation",
            chrono::Utc.with_ymd_and_hms(2026, 3, 10, 8, 30, 0).unwrap(),
        )
        .await;
        let newer = seed(
            &root,
            "Newer conversation",
            chrono::Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap(),
        )
        .await;
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root.clone()));
        assert!(matches!(dialog.as_ref().map(|d| &d.body), Some(Body::Busy)));
        wait_for_choices(&mut sessions, &mut dialog).await;
        let rows = rows(dialog.as_ref().unwrap());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "Newer conversation");
        assert_eq!(rows[1].0, "Older conversation");
        assert_eq!(rows[0].2, format!("sessions:open:{newer}"));
        assert_eq!(rows[1].2, format!("sessions:open:{older}"));
        // The detail shows a readable date and the objective preview; the
        // year-month prefix is stable under any timezone shift.
        assert!(rows[0].1.starts_with("2026-06"));
        assert!(rows[0].1.contains("Newer conversation objective"));
        assert!(rows[1].1.starts_with("2026-03"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn typing_filters_and_enter_targets_the_chosen_conversation() {
        let root = temp_root();
        let payments = seed(
            &root,
            "Payments refactor",
            chrono::Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap(),
        )
        .await;
        seed(
            &root,
            "Login outage",
            chrono::Utc.with_ymd_and_hms(2026, 3, 10, 8, 30, 0).unwrap(),
        )
        .await;
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root.clone()));
        wait_for_choices(&mut sessions, &mut dialog).await;
        let mut dialog = dialog.unwrap();
        dialog.paste("refactor");
        assert!(matches!(
            dialog.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Action(action, _) if action == format!("sessions:open:{payments}")
        ));
        // The objective preview is searchable too.
        let mut dialog = Some(sessions.open(root.clone()));
        wait_for_choices(&mut sessions, &mut dialog).await;
        let mut dialog = dialog.unwrap();
        dialog.paste("outage objective");
        assert!(matches!(
            dialog.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Action(action, _) if action.starts_with("sessions:open:") && action != format!("sessions:open:{payments}")
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_garbage_or_unknown_id_reports_an_error_and_keeps_the_overlay() {
        let root = temp_root();
        seed(&root, "Only conversation", chrono::Utc::now()).await;
        let mut sessions = Sessions::default();
        sessions.root = Some(root.clone());
        let mut dialog = Some(Dialog::choices("Switch conversation", "", Vec::new()));
        let error = match sessions
            .action("sessions:open:not-a-uuid", &mut dialog)
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("a garbage id must be refused"),
        };
        assert!(error.to_string().contains("could not be identified"));
        assert!(dialog.is_some());
        let unknown = uuid::Uuid::new_v4();
        sessions
            .action(&format!("sessions:open:{unknown}"), &mut dialog)
            .await
            .unwrap();
        for _ in 0..500 {
            let _ = sessions.poll(&mut dialog).await;
            if sessions.resume_job.is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(dialog
            .as_ref()
            .unwrap()
            .note
            .contains("Could not open that conversation"));
        assert!(dialog.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cancelling_clears_an_in_flight_listing_job() {
        let root = temp_root();
        seed(&root, "Only conversation", chrono::Utc::now()).await;
        let mut sessions = Sessions::default();
        let _busy = sessions.open(root.clone());
        assert!(sessions.job.is_some());
        sessions.cancel();
        assert!(sessions.job.is_none());
        assert!(sessions.root.is_none());
        let mut dialog = None;
        let _ = sessions.poll(&mut dialog).await;
        assert!(dialog.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn delete_key_archives_a_conversation_after_confirmation() {
        let root = temp_root();
        let doomed = seed(
            &root,
            "Doomed conversation",
            chrono::Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap(),
        )
        .await;
        let keeper = seed(
            &root,
            "Keeper conversation",
            chrono::Utc.with_ymd_and_hms(2026, 3, 10, 8, 30, 0).unwrap(),
        )
        .await;
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root.clone()));
        wait_for_choices(&mut sessions, &mut dialog).await;
        let mut list = dialog.take().unwrap();
        // Delete on the newest row raises a safe archive confirmation.
        let confirmed = match list.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)) {
            Outcome::Action(action, _) => action,
            other => panic!("Delete must raise the archive action, got {other:?}"),
        };
        assert_eq!(confirmed, format!("sessions:delete:{doomed}"));
        sessions.action(&confirmed, &mut dialog).await.unwrap();
        let confirm = dialog.as_ref().unwrap();
        assert_eq!(confirm.title, "Archive conversation");
        // Keep is the default; explicitly select Archive before confirming.
        let mut confirm = dialog.take().unwrap();
        confirm.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let performed = match confirm.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            Outcome::Action(action, _) => action,
            other => panic!("Enter must confirm the delete, got {other:?}"),
        };
        sessions.action(&performed, &mut dialog).await.unwrap();
        wait_for_choices(&mut sessions, &mut dialog).await;
        let remaining = rows(dialog.as_ref().unwrap());
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].2, format!("sessions:open:{keeper}"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn an_empty_store_shows_a_helpful_empty_state() {
        let root = temp_root();
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root.clone()));
        wait_for_choices(&mut sessions, &mut dialog).await;
        let dialog = dialog.unwrap();
        assert!(dialog.note.contains("No active conversations"));
        assert!(rows(&dialog).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// WHAT: in Manage conversations, a search that matches only a later
    /// message still shows the conversation it found.
    /// WHY: `list_matching` kept the conversation because of the match, but
    /// the manage rows dropped `search_text`, so `Dialog::matching` filtered
    /// the query out of the label/preview and the row vanished before the
    /// reader could rename or remove it.
    /// PASS: after typing the body-only query, Enter targets `sessions:manage:<id>`.
    #[tokio::test]
    async fn manage_keeps_conversations_found_only_in_later_messages() {
        let root = temp_root();
        let id = seed(&root, "Routine title", chrono::Utc::now()).await;
        let store = FileSessionStore::new(root.clone());
        store
            .append_event(
                id,
                SessionEvent::Custom {
                    key: "messages".into(),
                    payload: serde_json::json!([
                        {"role": "user", "content": "first turn"},
                        {"role": "assistant", "content": "the zephyr workaround worked"}
                    ]),
                },
            )
            .await
            .unwrap();
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root.clone()));
        wait_for_choices(&mut sessions, &mut dialog).await;
        choose_action(&mut sessions, &mut dialog, "sessions:manage").await;
        wait_for_choices(&mut sessions, &mut dialog).await;
        // Drive the real search path: a query typed into the chooser.
        let current = dialog.as_mut().unwrap();
        if let Body::Choices { search, .. } = &mut current.body {
            search.push_str("zephyr workaround");
        } else {
            panic!("expected the manage chooser");
        }
        wait_for_choices(&mut sessions, &mut dialog).await;
        let current = dialog.as_mut().unwrap();
        if let Body::Choices { rows, .. } = &current.body {
            assert!(
                rows.iter()
                    .any(|row| row.action == format!("sessions:manage:{id}")),
                "FAIL: the manage list dropped the conversation the search found"
            );
        } else {
            panic!("expected the manage chooser after searching");
        }
        assert!(matches!(
            current.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Action(ref action, _) if *action == format!("sessions:manage:{id}")
        ));
        let _ = std::fs::remove_dir_all(&root);
    }
    /// WHAT: an older conversation used most recently is first in the chooser.
    /// WHY: the developer can return to active work without hunting by creation date.
    #[tokio::test]
    async fn ux_12_recent_work_is_the_first_conversation() {
        let root = temp_root();
        let old = seed(
            &root,
            "Older active work",
            chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        )
        .await;
        seed(
            &root,
            "Newer idle work",
            chrono::Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap(),
        )
        .await;
        FileSessionStore::new(root.clone())
            .append_event(
                old,
                SessionEvent::Custom {
                    key: "run_resumed".into(),
                    payload: serde_json::json!({"at":"2099-01-01T00:00:00Z"}),
                },
            )
            .await
            .unwrap();
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root));
        wait_for_choices(&mut sessions, &mut dialog).await;
        assert!(
            matches!(dialog.as_mut().unwrap().key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Action(action, _) if action == format!("sessions:open:{old}")),
            "PASS only when Enter on the initial row opens the most recently used work"
        );
    }

    /// WHAT: a phrase from a later answer finds the correct saved conversation.
    /// WHY: developers remember discussed errors, not necessarily opening titles.
    #[tokio::test]
    async fn ux_13_search_finds_text_beyond_the_opening_preview() {
        let root = temp_root();
        let id = seed(&root, "Unrelated opening title", chrono::Utc::now()).await;
        FileSessionStore::new(root.clone()).append_event(id, SessionEvent::Custom {
            key: "messages".into(), payload: serde_json::json!([
                {"role":"user","content":"Investigate a build"},
                {"role":"assistant","content":"The later failure was missing symbol frobnicate_42"}
            ]),
        }).await.unwrap();
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root));
        wait_for_choices(&mut sessions, &mut dialog).await;
        dialog.as_mut().unwrap().paste("frobnicate_42");
        wait_for_choices(&mut sessions, &mut dialog).await;
        let dialog = dialog.as_mut().unwrap();
        assert!(
            matches!(dialog.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Action(action, _) if action == format!("sessions:open:{id}")),
            "PASS only when the later-answer search selects its actual conversation"
        );
    }

    /// WHAT: deletion confirmation defaults to Keep and explicit archiving can be undone.
    /// WHY: a routine chooser action must not irreversibly erase engineering history.
    #[tokio::test]
    async fn ux_14_keep_is_default_and_archived_conversation_is_recoverable() {
        let root = temp_root();
        let id = seed(&root, "Work to preserve", chrono::Utc::now()).await;
        FileSessionStore::new(root.clone()).append_event(id, SessionEvent::Custom {
            key: "messages".into(), payload: serde_json::json!([{"role":"user","content":"Original engineering decision"}]),
        }).await.unwrap();
        let record = root.join(".chimera/sessions").join(format!("{id}.json"));
        let bytes = std::fs::read(&record).unwrap();
        let mut sessions = Sessions::default();
        let mut dialog = Some(sessions.open(root.clone()));
        wait_for_choices(&mut sessions, &mut dialog).await;
        sessions
            .action(&format!("sessions:delete:{id}"), &mut dialog)
            .await
            .unwrap();
        let keep = match dialog
            .as_mut()
            .unwrap()
            .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        {
            Outcome::Action(action, _) => action,
            _ => panic!("Keep must be selected initially"),
        };
        assert_eq!(keep, "sessions:retry", "Enter must keep the conversation");
        sessions.action(&keep, &mut dialog).await.unwrap();
        assert_eq!(std::fs::read(&record).unwrap(), bytes);
        sessions
            .action(&format!("sessions:delete:{id}"), &mut dialog)
            .await
            .unwrap();
        let confirm = dialog.as_mut().unwrap();
        confirm.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let archive = match confirm.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            Outcome::Action(action, _) => action,
            _ => panic!("Archive must be explicitly selected"),
        };
        sessions.action(&archive, &mut dialog).await.unwrap();
        wait_for_choices(&mut sessions, &mut dialog).await;
        assert_eq!(
            std::fs::read(
                root.join(".chimera/sessions/archived")
                    .join(format!("{id}.json"))
            )
            .unwrap(),
            bytes
        );
        sessions
            .action("sessions:archives", &mut dialog)
            .await
            .unwrap();
        wait_for_choices(&mut sessions, &mut dialog).await;
        let restore = match dialog
            .as_mut()
            .unwrap()
            .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        {
            Outcome::Action(action, _) => action,
            _ => panic!("Archived work must be selectable"),
        };
        sessions.action(&restore, &mut dialog).await.unwrap();
        let restored = wait_for_resume(&mut sessions, &mut dialog).await;
        assert_eq!(
            restored.messages[0].content.as_deref(),
            Some("Original engineering decision"),
            "PASS only when the exact saved conversation opens again after archive/restore"
        );
    }

    /// WHAT: typing the ordinary letter d filters conversations instead of deleting.
    /// WHY: search input must never double as an unexpected destructive shortcut.
    #[test]
    fn ux_15_typing_debug_searches_without_triggering_archive() {
        let id = uuid::Uuid::new_v4();
        let mut dialog = Dialog::choices(
            "Switch conversation",
            "",
            vec![Choice::new(
                "Debug build",
                "Compiler investigation",
                format!("sessions:open:{id}"),
            )
            .with_alt_action(format!("sessions:delete:{id}"))],
        );
        for character in "debug".chars() {
            assert!(matches!(
                dialog.key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)),
                Outcome::Stay
            ));
        }
        assert!(
            matches!(dialog.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Action(action, _) if action == format!("sessions:open:{id}")),
            "PASS only when ordinary search text opens the matching conversation"
        );
    }
    /// WHAT: archiving and opening archived work leave Escape responsive during storage waits,
    /// and a later restore still opens the exact preserved conversation.
    /// WHY: disk contention must never trap the engineer inside a frozen chooser.
    #[tokio::test(flavor = "current_thread")]
    async fn reviewfix_10_restore_wait_keeps_escape_responsive_and_can_resume() {
        let root = temp_root();
        let id = seed(&root, "Restore without freezing", chrono::Utc::now()).await;
        let store = FileSessionStore::new(root.clone());
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join(".chimera/sessions/.lock"))
            .unwrap();
        lock.lock().unwrap();
        let mut sessions = Sessions::default();
        sessions.root = Some(root.clone());
        let mut dialog = None;
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            sessions.action(&format!("sessions:delete-confirm:{id}"), &mut dialog),
        )
        .await
        .expect("FAIL: archiving blocked keyboard handling behind storage")
        .unwrap();
        tokio::task::yield_now().await;
        assert!(sessions.poll(&mut dialog).await.is_none());
        assert!(
            matches!(
                dialog
                    .as_mut()
                    .unwrap()
                    .key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                Outcome::Close
            ),
            "PASS only when archive leaves Escape responsive while storage is locked"
        );
        drop(lock);
        wait_for_choices(&mut sessions, &mut dialog).await;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join(".chimera/sessions/.lock"))
            .unwrap();
        lock.lock().unwrap();
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            sessions.action(&format!("sessions:restore:{id}"), &mut dialog),
        )
        .await
        .expect("FAIL: choosing restore blocked keyboard handling behind storage")
        .unwrap();
        tokio::task::yield_now().await;
        assert!(sessions.poll(&mut dialog).await.is_none());
        assert!(matches!(dialog.as_ref().map(|d| &d.body), Some(Body::Busy)));
        assert!(
            matches!(
                dialog
                    .as_mut()
                    .unwrap()
                    .key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                Outcome::Close
            ),
            "PASS only when Escape is handled while the storage lock is still held"
        );
        dialog = Some(Dialog::choices(
            "Unrelated settings",
            "Leave this modal alone",
            Vec::new(),
        ));
        assert!(sessions.poll(&mut dialog).await.is_none());
        assert!(sessions.resume_job.is_none());
        assert_eq!(
            dialog.as_ref().unwrap().title,
            "Unrelated settings",
            "cancelled completion must not replace another modal"
        );
        drop(lock);
        // A blocking restore may already have started before Escape. Both outcomes
        // preserve the same record: wait for its active name or start it again.
        if !root
            .join(".chimera/sessions")
            .join(format!("{id}.json"))
            .exists()
        {
            let _ = store.restore_archived(id).await;
        }
        sessions.root = Some(root.clone());
        sessions
            .action(&format!("sessions:open:{id}"), &mut dialog)
            .await
            .unwrap();
        let resumed = wait_for_resume(&mut sessions, &mut dialog).await;
        assert_eq!(
            resumed.id, id,
            "PASS only when the preserved work opens after the wait and cancellation"
        );
        // A completed result must not win a race with Ctrl+C before poll delivery.
        let mut tui = crate::runner::Tui::new(
            "ORIGINAL_CONVERSATION".into(),
            "local".into(),
            "local".into(),
        );
        let original = tui.status.session_id.clone();
        tui.input.set_buffer("UNSENT_DRAFT");
        tui.dialog = Some(sessions.open(root.clone()));
        wait_for_choices(&mut sessions, &mut tui.dialog).await;
        sessions
            .action(&format!("sessions:open:{id}"), &mut tui.dialog)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !sessions
                .resume_job
                .as_ref()
                .is_some_and(|job| job.is_finished())
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture session must finish before cancellation is tested");
        tui.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(
            tui.dialog.is_none(),
            "Ctrl+C must invalidate the owning view synchronously"
        );
        assert!(sessions.poll(&mut tui.dialog).await.is_none() && tui.status.session_id == original
            && tui.objective == "ORIGINAL_CONVERSATION" && tui.input.buffer == "UNSENT_DRAFT",
            "PASS only when Ctrl+C rejects an already-completed session result before it can replace context or draft");
        std::fs::remove_dir_all(root).unwrap();
    }
}
