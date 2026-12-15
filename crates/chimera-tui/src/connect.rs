//! Guided, recoverable provider setup. Edited credentials never enter chat history.
use crate::dialog::{Body, Choice, Dialog, Field};
use anyhow::{Context, Result};
use chimera_config::{
    connections::{self, PRESETS},
    Config, ProviderConfig,
};

#[derive(Default)]
pub struct Connections {
    pub pending: Option<ProviderConfig>,
    draft: Option<ProviderConfig>,
    models: Vec<String>,
    job: Option<tokio::task::JoinHandle<Result<Vec<String>>>>,
    step: Step,
    settings_path: Option<std::path::PathBuf>,
}
#[derive(Default, PartialEq)]
enum Step {
    #[default]
    List,
    Form,
    Models,
    Remove,
}
impl Connections {
    pub fn open(&mut self, config: &Config) -> Dialog {
        self.cancel();
        self.list(config)
    }
    fn list(&mut self, config: &Config) -> Dialog {
        self.step = Step::List;
        let mut rows = Vec::new();
        if self.draft.is_some() {
            rows.push(Choice::new(
                "Continue unfinished connection",
                "Your edited fields are kept until this application closes.",
                "connect:resume",
            ));
        }
        let mut saved = config.providers.clone();
        if !config.provider.base_url.is_empty() {
            saved.insert(config.provider.name.clone(), config.provider.clone());
        }
        rows.extend(
            saved
                .values()
                .filter(|p| p.is_local().unwrap_or(false) || !p.api_key.is_empty())
                .map(|p| {
                    Choice::new(
                        format!("{} — saved", p.name),
                        "Enter to edit; Delete to remove with confirmation.",
                        format!("connect:saved:{}", p.name),
                    )
                    .with_search_text(&p.base_url)
                    .with_alt_action(format!("connect:remove:{}", p.name))
                }),
        );
        rows.extend(PRESETS.iter().enumerate().map(|(i, p)| {
            Choice::new(
                p.name,
                if p.address.is_empty() {
                    "Another compatible service"
                } else {
                    p.address
                },
                format!("connect:preset:{i}"),
            )
        }));
        Dialog::choices("Connections", "Choose a service to add or edit. Delete removes a saved service after confirmation. Keys stay private.", rows)
    }
    fn form(provider: &ProviderConfig, note: &str) -> Dialog {
        Dialog::form(
            "Connect a provider",
            note,
            vec![
                Field::new("Connection name", &provider.name, false),
                Field::new("Service address", &provider.base_url, false),
                Field::new(
                    "Access key (local services may leave blank)",
                    &provider.api_key,
                    true,
                ),
                Field::new("Model ID (leave blank to discover)", &provider.model, false),
            ],
            "connect:test",
        )
    }
    fn provider_from_values(&self, values: &[String]) -> Result<ProviderConfig> {
        anyhow::ensure!(
            values.len() == 4,
            "The connection form is incomplete. Return to setup and fill its four fields."
        );
        let mut provider = self.draft.clone().unwrap_or_default();
        provider.name = values[0].trim().into();
        provider.base_url = values[1].trim().into();
        provider.api_key = values[2].trim().into();
        provider.model = values[3].trim().into();
        anyhow::ensure!(
            !provider.name.is_empty() && !provider.name.chars().any(char::is_control),
            "Enter a connection name so you can find this service later."
        );
        provider.is_local().map_err(|_| anyhow::anyhow!("The address is not supported. Enter HTTPS, or HTTP for a local service; your fields are kept."))?;
        anyhow::ensure!(
            provider.model.len() <= 512 && !provider.model.chars().any(char::is_control),
            "Enter the model ID as one line, at most 512 bytes."
        );
        Ok(provider)
    }
    /// Call before handling input, so Escape can retain field edits without storing them in chat.
    pub fn remember_dialog(&mut self, dialog: &Dialog) {
        if let Body::Form { fields, action, .. } = &dialog.body {
            if action == "connect:test" && fields.len() == 4 {
                let mut provider = self.draft.clone().unwrap_or_default();
                provider.name = fields[0].input.buffer.clone();
                provider.base_url = fields[1].input.buffer.clone();
                provider.api_key = fields[2].input.buffer.clone();
                provider.model = fields[3].input.buffer.clone();
                self.draft = Some(provider);
            }
        }
    }
    /// Escape moves back one setup step. Esc on the connection list closes it.
    pub fn back(&mut self, current: &Dialog, config: &Config) -> Option<Dialog> {
        self.remember_dialog(current);
        if self.step == Step::List {
            return None;
        }
        if let Some(job) = self.job.take() {
            job.abort();
        }
        if self.step == Step::Models {
            self.step = Step::Form;
            return self.draft.as_ref().map(|p| Self::form(p, "Your fields are kept. Enter a model ID to save directly, or leave it blank to discover."));
        }
        Some(self.list(config))
    }
    pub fn cancel(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
        self.pending = None;
        self.models.clear();
        self.step = Step::List;
    }
    fn save(
        &mut self,
        provider: ProviderConfig,
        dialog: &mut Option<Dialog>,
    ) -> Result<Option<Config>> {
        let path = self
            .settings_path
            .clone()
            .or_else(chimera_config::config_file_path)
            .context("Cannot locate your settings file. Set CHIMERA_CONFIG and retry.")?;
        let saved = connections::save_provider(&path, &provider).map_err(|_| anyhow::anyhow!("Could not save this connection. Check settings-file access and retry; your edited fields and previous settings are kept."))?;
        self.cancel();
        self.draft = None;
        *dialog = None;
        Ok(Some(saved))
    }
    pub async fn action(
        &mut self,
        action: &str,
        values: &[String],
        config: &Config,
        dialog: &mut Option<Dialog>,
    ) -> Result<Option<Config>> {
        if action == "connect:resume" {
            self.step = Step::Form;
            *dialog = self.draft.as_ref().map(|p| Self::form(p,"Your unfinished fields are restored. Enter a model ID to save, or leave it blank to discover."));
        } else if let Some(index) = action.strip_prefix("connect:preset:") {
            let preset = PRESETS
                .get(index.parse::<usize>()?)
                .context("That service choice is no longer available. Reopen Connections.")?;
            let provider = ProviderConfig {
                name: preset.name.into(),
                base_url: preset.address.into(),
                model: String::new(),
                ..Default::default()
            };
            self.draft = Some(provider.clone());
            self.step = Step::Form;
            *dialog=Some(Self::form(&provider,"Enter the address, key and model ID. A blank model ID fetches choices; Esc goes back and keeps your fields."));
        } else if let Some(name) = action.strip_prefix("connect:saved:") {
            let provider = if config.provider.name == name {
                Some(&config.provider)
            } else {
                config.providers.get(name)
            }
            .context("That saved service is no longer available. Reopen Connections.")?;
            self.draft = Some(provider.clone());
            self.step = Step::Form;
            *dialog=Some(Self::form(provider,"Edit this saved connection. Enter on the model field saves; clear that field to discover models. Esc keeps edits."));
        } else if let Some(name) = action.strip_prefix("connect:remove:") {
            self.step = Step::Remove;
            *dialog=Some(Dialog::choices("Remove saved connection?", "This removes it from the chooser. Previous settings, including the key, are kept in a private recovery copy beside your settings file. No service or account is deleted.",vec![Choice::new("Keep connection","Return without changes.","connect:keep"),Choice::new(format!("Remove {name}"),"Save a private recovery copy, then remove this saved connection.",format!("connect:remove-confirm:{name}"))]));
        } else if action == "connect:keep" {
            *dialog = Some(self.list(config));
        } else if let Some(name) = action.strip_prefix("connect:remove-confirm:") {
            let path = self
                .settings_path
                .clone()
                .or_else(chimera_config::config_file_path)
                .context("Cannot locate your settings file. Set CHIMERA_CONFIG and retry.")?;
            let saved = connections::remove_provider(&path, name)?;
            self.cancel();
            *dialog = None;
            return Ok(Some(saved));
        } else if action == "connect:test" {
            let provider = self.provider_from_values(values)?;
            self.draft = Some(provider.clone());
            if !provider.model.is_empty() {
                return self.save(provider, dialog);
            }
            self.pending = Some(provider.clone());
            self.step = Step::Models;
            self.job = Some(tokio::spawn(
                async move { connections::models(&provider).await },
            ));
            *dialog=Some(Dialog::busy("Finding models","Fetching choices without a chat request. Esc returns to your saved draft; you can enter a model ID manually."));
        } else if action == "connect:manual" {
            self.step = Step::Form;
            *dialog=self.draft.as_ref().map(|p|Self::form(p,"Enter the model ID supplied by your service, then press Enter to save without discovery."));
        } else if let Some(index) = action.strip_prefix("connect:model:") {
            let mut provider = self.pending.clone().context("Choose a service first.")?;
            provider.model = self
                .models
                .get(index.parse::<usize>()?)
                .context("Choose a model from this list.")?
                .clone();
            return self.save(provider, dialog);
        }
        Ok(None)
    }
    pub async fn poll(&mut self, dialog: &mut Option<Dialog>) {
        if !self.job.as_ref().is_some_and(|job| job.is_finished()) {
            return;
        }
        let Some(job) = self.job.take() else {
            return;
        };
        let result = job.await.unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "The model lookup stopped. Enter a model ID manually, or retry discovery."
            ))
        });
        let (note, mut rows) = match result {
            Ok(models) => {
                self.models = models;
                ("Choose a model to save this connection, or enter an ID manually. Esc returns to your edited fields.".to_string(),self.models.iter().enumerate().map(|(i,name)|Choice::new(name,"Available from this service; capabilities are not reported.",format!("connect:model:{i}"))).collect::<Vec<_>>())
            }
            Err(error) => (
                format!("{error} You can enter a model ID now; your address and key are kept."),
                Vec::new(),
            ),
        };
        rows.insert(
            0,
            Choice::new(
                "Enter a model ID manually",
                "Save without fetching a model list.",
                "connect:manual",
            ),
        );
        *dialog = Some(Dialog::choices("Choose a model", &note, rows));
    }
}
impl Drop for Connections {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // WHAT: a new service with a typed model can be saved without discovery.
    // WHY: valid services may not implement a models endpoint. PASS: saved model is correct and no lookup job starts.
    #[tokio::test]
    async fn ux_r01_manual_model_saves_without_discovery() {
        let root = std::env::current_dir()
            .unwrap()
            .join("evidence/2026-11-14-human-workflows/provider-tests")
            .join(uuid::Uuid::new_v4().to_string());
        let path = root.join("config.json");
        let mut connections = Connections::default();
        connections.settings_path = Some(path.clone());
        let mut dialog = Some(connections.open(&Config::default()));
        let saved = connections
            .action(
                "connect:test",
                &[
                    "Local".into(),
                    "http://127.0.0.1:1234/v1".into(),
                    "".into(),
                    "manual-model".into(),
                ],
                &Config::default(),
                &mut dialog,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.provider.model, "manual-model");
        assert_eq!(
            Config::from_file(&path).unwrap().provider.model,
            "manual-model"
        );
        assert!(connections.job.is_none() && dialog.is_none());
        connections.cancel();
    }
    // WHAT: Escape retains an unfinished key/address/model draft and offers resume.
    // WHY: backtracking must not erase setup work. PASS: reopening the form restores exact unsaved fields.
    #[tokio::test]
    async fn ux_r20_escape_keeps_connection_draft() {
        let config = Config::default();
        let mut state = Connections::default();
        state.step = Step::Form;
        let provider = ProviderConfig {
            name: "Unfinished".into(),
            base_url: "https://example.com/v1".into(),
            api_key: "test-private-draft".into(),
            model: "pending".into(),
            ..Default::default()
        };
        let form = Connections::form(&provider, "");
        let back = state.back(&form, &config).unwrap();
        assert!(
            matches!(&back.body,Body::Choices{rows,..} if rows.iter().any(|row|row.action=="connect:resume"))
        );
        let mut dialog = Some(back);
        state
            .action("connect:resume", &[], &config, &mut dialog)
            .await
            .unwrap();
        assert!(
            matches!(&dialog.as_ref().unwrap().body,Body::Form{fields,..} if fields[0].input.buffer=="Unfinished" && fields[1].input.buffer=="https://example.com/v1" && fields[2].input.buffer=="test-private-draft" && fields[2].secret && fields[3].input.buffer=="pending")
        );
        let backend = ratatui::backend::TestBackend::new(100, 35);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                dialog
                    .as_ref()
                    .unwrap()
                    .render(f, &crate::theme::Styles::dark())
            })
            .unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(screen.contains("Unfinished") && screen.contains("Access key"));
        assert!(screen.contains("••••") && !screen.contains("test-private-draft"));
    }

    // WHAT: remove a saved provider through its confirmation action.
    // WHY: retired services should disappear without losing recoverable settings. PASS: provider removed and previous bytes retained privately.
    #[tokio::test]
    async fn ux_r29_remove_connection_keeps_private_recovery() {
        let root = std::env::current_dir()
            .unwrap()
            .join("evidence/2026-11-14-human-workflows/provider-tests")
            .join(uuid::Uuid::new_v4().to_string());
        let path = root.join("config.json");
        let first = ProviderConfig {
            name: "First".into(),
            base_url: "http://127.0.0.1:1234/v1".into(),
            model: "one".into(),
            ..Default::default()
        };
        connections::save_provider(&path, &first).unwrap();
        let second = ProviderConfig {
            name: "Second".into(),
            model: "two".into(),
            ..first.clone()
        };
        let config = connections::save_provider(&path, &second).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut state = Connections::default();
        state.settings_path = Some(path.clone());
        let mut dialog = None;
        state
            .action("connect:remove:Second", &[], &config, &mut dialog)
            .await
            .unwrap();
        assert!(Config::from_file(&path)
            .unwrap()
            .providers
            .contains_key("Second"));
        let removed = state
            .action("connect:remove-confirm:Second", &[], &config, &mut dialog)
            .await
            .unwrap()
            .unwrap();
        assert!(!removed.providers.contains_key("Second") && removed.provider.name != "Second");
        assert!(std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .any(|entry| entry
                .path()
                .extension()
                .is_some_and(|ext| ext == "previous")
                && std::fs::read(entry.path()).is_ok_and(|bytes| bytes == original)));
    }
}
