//! Model choices with explicit persistence scope and honest service metadata.
use crate::dialog::{Choice, Dialog, Field};
use anyhow::{Context, Result};
use chimera_config::{connections, Config, ProviderConfig};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ModelScope {
    #[default]
    Chat,
    Project,
    Default,
}
impl ModelScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Chat => "this chat",
            Self::Project => "this project",
            Self::Default => "your default",
        }
    }
}
#[derive(Default)]
pub struct Models {
    provider: Option<ProviderConfig>,
    models: Vec<String>,
    known: Vec<String>,
    current_model: Option<String>,
    job: Option<tokio::task::JoinHandle<Result<Vec<String>>>>,
    project_root: Option<PathBuf>,
    scope: ModelScope,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectChoice {
    provider: String,
    model: String,
    temperature: f32,
    max_tokens: u32,
}
impl Models {
    pub fn set_project_root(&mut self, root: impl Into<PathBuf>) {
        self.project_root = Some(root.into());
    }
    pub fn last_scope(&self) -> ModelScope {
        self.scope
    }
    pub fn known_models(&self) -> Vec<String> {
        self.known.clone()
    }
    /// Apply only a choice explicitly saved for this project. Credentials stay in the global store.
    pub fn apply_project(&self, config: &mut Config) -> Result<()> {
        let Some(root) = &self.project_root else {
            return Ok(());
        };
        Self::apply_project_at(root, config)
    }
    fn project_path(root: &Path) -> Result<PathBuf> {
        let directory = root.join(".chimera");
        match std::fs::symlink_metadata(&directory) {
            Ok(meta) => anyhow::ensure!(meta.is_dir() && !meta.file_type().is_symlink(), "Project settings folder must be a real directory, not a link. Restore the project folder before saving a model choice."),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(error) => return Err(error).context("Cannot inspect the project settings folder; no model choice was changed."),
        }
        Ok(directory.join("model-choice.json"))
    }
    fn apply_project_at(root: &Path, config: &mut Config) -> Result<()> {
        let path = Self::project_path(root)?;
        if !path.try_exists()? {
            return Ok(());
        }
        let meta = std::fs::symlink_metadata(&path)?;
        anyhow::ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "Project model settings must be a regular file. Choose a model again to repair them."
        );
        let choice:ProjectChoice=serde_json::from_slice(&std::fs::read(&path)?).context("Project model settings could not be read. Choose a model again, or restore the previous settings copy.")?;
        let mut provider=Self::find(config,&choice.provider).context("This project's saved service is unavailable. Reconnect it or choose another project model.")?.clone();
        provider.model = choice.model;
        provider.temperature = choice.temperature;
        provider.max_tokens = choice.max_tokens;
        let mut changed = config.clone();
        changed.provider = provider;
        changed.validate()?;
        *config = changed;
        Ok(())
    }
    pub fn open(&mut self, config: &Config) -> Dialog {
        self.cancel();
        Dialog::choices("Choose a model","Choose a service, model and generation settings. You decide whether the change lasts for this chat, this project or your default.",Self::provider_rows(config))
    }
    fn provider_rows(config: &Config) -> Vec<Choice> {
        let mut rows = vec![Self::row(&config.provider, true)];
        for provider in config.providers.values() {
            if provider.name != config.provider.name
                && (provider.is_local().unwrap_or(false) || !provider.api_key.is_empty())
            {
                rows.push(Self::row(provider, false));
            }
        }
        rows
    }
    fn row(provider: &ProviderConfig, current: bool) -> Choice {
        Choice::new(
            if current {
                format!("{} — current", provider.name)
            } else {
                provider.name.clone()
            },
            if provider.base_url.is_empty() {
                "No address saved".into()
            } else {
                provider.base_url.clone()
            },
            format!("models:provider:{}", provider.name),
        )
    }
    #[cfg(test)]
    fn model_rows(models: &[String]) -> Vec<Choice> {
        Self::described_model_rows(models, "")
    }
    fn described_model_rows(models: &[String], current: &str) -> Vec<Choice> {
        models.iter().enumerate().map(|(index,name)|Choice::new(if name==current{format!("{name} — current")}else{name.clone()},"Context limit: unknown; capabilities: unknown. Select to review generation settings.",format!("models:select:{index}"))).collect()
    }
    fn model_dialog(&self, note: &str) -> Dialog {
        let current = self.current_model.as_deref().unwrap_or("");
        let mut rows = Self::described_model_rows(&self.models, current);
        rows.insert(
            0,
            Choice::new(
                "Enter a model ID manually",
                "Use a known ID even when this service cannot list models.",
                "models:manual",
            ),
        );
        Dialog::choices("Choose a model", note, rows)
    }
    fn find<'a>(config: &'a Config, name: &str) -> Option<&'a ProviderConfig> {
        if config.provider.name == name {
            Some(&config.provider)
        } else {
            config.providers.get(name)
        }
    }
    fn start(&mut self, provider: ProviderConfig, dialog: &mut Option<Dialog>, note: &str) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
        self.provider = Some(provider.clone());
        self.models.clear();
        self.job = Some(tokio::spawn(
            async move { connections::models(&provider).await },
        ));
        *dialog = Some(Dialog::busy("Choose a model", note));
    }
    pub fn cancel(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
        self.provider = None;
        self.models.clear();
    }
    fn generation_form(provider: &ProviderConfig) -> Dialog {
        Dialog::form("Model settings","Model ID is supplied by your service. Temperature controls variation (0–2); output limit is the maximum reply size. Enter continues to where this choice is saved.",vec![Field::new("Model ID",&provider.model,false),Field::new("Temperature (0 to 2)",&provider.temperature.to_string(),false),Field::new("Maximum output tokens",&provider.max_tokens.to_string(),false)],"models:settings")
    }
    fn set_generation(&mut self, values: &[String], config: &Config) -> Result<()> {
        anyhow::ensure!(
            values.len() == 3,
            "The model form is incomplete. Fill the model ID, temperature and output limit."
        );
        let mut provider = self.provider.clone().context("Choose a service first.")?;
        provider.model = values[0].trim().into();
        anyhow::ensure!(
            !provider.model.is_empty()
                && provider.model.len() <= 512
                && !provider.model.chars().any(char::is_control),
            "Enter a model ID as one line, at most 512 bytes."
        );
        provider.temperature = values[1].trim().parse().context(
            "Temperature must be a number from 0 to 2. Your fields are kept; correct it and retry.",
        )?;
        provider.max_tokens=values[2].trim().parse().context("Maximum output tokens must be a positive whole number. Your fields are kept; correct it and retry.")?;
        let mut changed = config.clone();
        changed.provider = provider.clone();
        changed.validate()?;
        self.provider = Some(provider);
        Ok(())
    }
    fn apply_scope_at(
        &mut self,
        scope: ModelScope,
        config: &Config,
        default_path: Option<&Path>,
    ) -> Result<Config> {
        let provider = self.provider.clone().context("Choose a model first.")?;
        let mut changed = config.clone();
        changed.provider = provider.clone();
        changed.validate()?;
        match scope {
            ModelScope::Chat => {}
            ModelScope::Project => {
                let root=self.project_root.as_ref().context("The project folder is unknown. Choose 'This chat' or reopen from your project.")?;
                let choice = ProjectChoice {
                    provider: provider.name.clone(),
                    model: provider.model.clone(),
                    temperature: provider.temperature,
                    max_tokens: provider.max_tokens,
                };
                connections::save_private(
                    &Self::project_path(root)?,
                    &serde_json::to_vec_pretty(&choice)?,
                )?;
            }
            ModelScope::Default => {
                let path=default_path.context("Cannot locate your settings file. Set CHIMERA_CONFIG and retry, or use 'This chat'.")?;
                changed = connections::save_provider(path, &provider)?;
            }
        }
        self.scope = scope;
        if !self.known.contains(&provider.model) {
            self.known.push(provider.model.clone());
            self.known.sort();
        }
        Ok(changed)
    }
    /// Compatibility entry for action-only dialogs.
    #[cfg(test)]
    #[cfg(test)]
    pub async fn action(
        &mut self,
        action: &str,
        config: &Config,
        dialog: &mut Option<Dialog>,
    ) -> Result<Option<Config>> {
        self.action_values(action, &[], config, dialog).await
    }
    pub async fn action_values(
        &mut self,
        action: &str,
        values: &[String],
        config: &Config,
        dialog: &mut Option<Dialog>,
    ) -> Result<Option<Config>> {
        if let Some(name) = action.strip_prefix("models:provider:") {
            let provider = Self::find(config, name)
                .context("That service is no longer available.")?
                .clone();
            self.current_model =
                (provider.name == config.provider.name).then(|| config.provider.model.clone());
            self.start(provider,dialog,"Fetching model choices without a chat request. If discovery fails, you can still enter a model ID manually.");
        } else if action == "models:retry" {
            let provider = self.provider.clone().context("Choose a service first.")?;
            self.start(
                provider,
                dialog,
                "Fetching model choices again. No chat request is sent.",
            );
        } else if action == "models:manual" {
            let mut provider = self.provider.clone().context("Choose a service first.")?;
            provider.model.clear();
            self.provider = Some(provider.clone());
            *dialog = Some(Self::generation_form(&provider));
        } else if let Some(index) = action.strip_prefix("models:select:") {
            let mut provider = self.provider.clone().context("Choose a service first.")?;
            provider.model = self
                .models
                .get(
                    index
                        .parse::<usize>()
                        .context("Choose a model from this list.")?,
                )
                .context("Choose a model from this list.")?
                .clone();
            self.provider = Some(provider.clone());
            *dialog = Some(Self::generation_form(&provider));
        } else if action == "models:settings" {
            self.set_generation(values, config)?;
            *dialog=Some(Dialog::choices("Where should this model choice apply?","Nothing is saved yet. Choose a scope; existing requests keep their original model.",vec![Choice::new("This chat","Use now, or for the next turn if work is running. Other chats keep their settings.","models:scope:chat"),Choice::new("This project","Remember for this project on future launches. Other projects keep their settings.","models:scope:project"),Choice::new("Default for new chats","Save as your global default. Existing project choices and explicit process overrides can still take precedence on launch.","models:scope:default"),Choice::new("Back to model settings","Review the model and generation settings without losing them.","models:edit")]));
        } else if action == "models:edit" {
            *dialog = Some(Self::generation_form(
                self.provider.as_ref().context("Choose a model first.")?,
            ));
        } else if let Some(scope) = action.strip_prefix("models:scope:") {
            let scope = match scope {
                "chat" => ModelScope::Chat,
                "project" => ModelScope::Project,
                "default" => ModelScope::Default,
                _ => anyhow::bail!("Choose where this model applies."),
            };
            let path = chimera_config::config_file_path();
            let changed = self.apply_scope_at(scope, config, path.as_deref())?;
            self.cancel();
            *dialog = None;
            return Ok(Some(changed));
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
                "The model lookup stopped. Enter a model ID manually or retry."
            ))
        });
        match result {
            Ok(models) => {
                self.known = models.clone();
                self.models = models;
                *dialog=Some(self.model_dialog("Choose a model, then review its generation settings and where the change applies."));
            }
            Err(error) => {
                let mut d =
                    self.model_dialog(&format!("{error} You can enter a model ID manually now."));
                if let crate::dialog::Body::Choices { rows, .. } = &mut d.body {
                    rows.push(Choice::new(
                        "Try discovery again",
                        "Fetch model choices without sending a chat request.",
                        "models:retry",
                    ));
                }
                *dialog = Some(d);
            }
        }
    }
}
impl Drop for Models {
    fn drop(&mut self) {
        self.cancel();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialog::{Body, Outcome};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn config() -> Config {
        let mut config = Config {
            provider: ProviderConfig {
                name: "Local".into(),
                base_url: "http://127.0.0.1:12434/v1".into(),
                model: "first".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        config
            .providers
            .insert("Local".into(), config.provider.clone());
        for (name, key) in [("Hosted", "stored-key"), ("Keyless", "")] {
            config.providers.insert(
                name.into(),
                ProviderConfig {
                    name: name.into(),
                    base_url: "https://api.example.com/v1".into(),
                    api_key: key.into(),
                    ..Default::default()
                },
            );
        }
        config
    }

    fn rows(dialog: &Dialog) -> Vec<(String, String)> {
        match &dialog.body {
            Body::Choices { rows, .. } => rows
                .iter()
                .map(|row| (row.label.clone(), row.action.clone()))
                .collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn chooser_marks_the_current_service_and_hides_keyless_ones() {
        let dialog = Models::default().open(&config());
        let rows = rows(&dialog);
        assert_eq!(
            rows.first(),
            Some(&(
                "Local — current".to_string(),
                "models:provider:Local".to_string()
            ))
        );
        assert!(rows.iter().any(|(_, a)| a == "models:provider:Hosted"));
        assert!(!rows.iter().any(|(_, a)| a == "models:provider:Keyless"));
        // The chooser is searchable by label or address.
        let mut dialog = dialog;
        dialog.paste("hosted");
        assert!(matches!(
            dialog.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Action(action, _) if action == "models:provider:Hosted"
        ));
    }

    #[test]
    fn model_choices_select_by_position_and_search() {
        let mut dialog = Dialog::choices(
            "Choose a model",
            "",
            Models::model_rows(&["alpha".into(), "beta".into()]),
        );
        dialog.paste("beta");
        assert!(matches!(
            dialog.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Outcome::Action(action, _) if action == "models:select:1"
        ));
    }

    #[tokio::test]
    async fn an_unknown_service_reports_an_error_without_changing_the_overlay() {
        let mut models = Models::default();
        let mut dialog = Some(Dialog::busy("Choose a model", "starting"));
        let error = models
            .action("models:provider:Missing", &config(), &mut dialog)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no longer available"));
        assert!(matches!(models.models.as_slice(), []));
        assert!(dialog.is_some());
    }

    #[tokio::test]
    async fn selecting_a_model_before_listing_anything_is_refused() {
        let mut models = Models::default();
        let mut dialog = Some(Dialog::busy("Choose a model", "starting"));
        let error = models
            .action("models:select:0", &config(), &mut dialog)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Choose a service first"));
        assert!(dialog.is_some());
    }

    #[tokio::test]
    async fn cancelling_clears_a_finished_list_request() {
        let mut models = Models::default();
        models.models = vec!["alpha".into()];
        models.cancel();
        assert!(models.models.is_empty());
        let mut dialog = None;
        models.poll(&mut dialog).await;
        assert!(dialog.is_none());
    }
    fn test_root() -> std::path::PathBuf {
        std::env::current_dir()
            .unwrap()
            .join("evidence/2026-11-14-human-workflows/provider-tests")
            .join(uuid::Uuid::new_v4().to_string())
    }
    // WHAT: choose each persistence scope for a model.
    // WHY: a temporary experiment must not silently change other projects. PASS: chat leaves files intact, project survives reload without keys, default changes only when chosen.
    #[test]
    fn ux_r18_model_scope_is_explicit_and_persistent() {
        let root = test_root();
        let path = root.join("global.json");
        let config = config();
        connections::save_private(&path, &serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut state = Models::default();
        state.set_project_root(&root);
        let mut provider = config.provider.clone();
        provider.model = "second".into();
        state.provider = Some(provider);
        let chat = state
            .apply_scope_at(ModelScope::Chat, &config, Some(&path))
            .unwrap();
        assert_eq!(chat.provider.model, "second");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        state
            .apply_scope_at(ModelScope::Project, &config, Some(&path))
            .unwrap();
        let project_bytes = std::fs::read(root.join(".chimera/model-choice.json")).unwrap();
        assert!(!String::from_utf8_lossy(&project_bytes).contains("api_key"));
        let mut resumed = config.clone();
        state.apply_project(&mut resumed).unwrap();
        assert_eq!(resumed.provider.model, "second");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        state
            .apply_scope_at(ModelScope::Default, &config, Some(&path))
            .unwrap();
        assert_eq!(Config::from_file(&path).unwrap().provider.model, "second");
    }
    // WHAT: edit temperature/output limit before applying a model choice.
    // WHY: generation controls belong beside model choice. PASS: chosen values reach returned runtime config and invalid values retain the previous settings.
    #[tokio::test]
    async fn ux_r22_generation_settings_apply_to_the_choice() {
        let config = config();
        let mut state = Models::default();
        state.provider = Some(config.provider.clone());
        let mut dialog = None;
        state
            .action_values(
                "models:settings",
                &["new-model".into(), "0.7".into(), "2048".into()],
                &config,
                &mut dialog,
            )
            .await
            .unwrap();
        assert!(
            matches!(&dialog.as_ref().unwrap().body,Body::Choices{rows,..} if rows.iter().any(|r|r.action=="models:scope:chat"))
        );
        let chosen = state
            .action_values("models:scope:chat", &[], &config, &mut dialog)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(chosen.provider.model, "new-model");
        assert_eq!(chosen.provider.temperature, 0.7);
        assert_eq!(chosen.provider.max_tokens, 2048);
        state.provider = Some(chosen.provider.clone());
        assert!(state
            .set_generation(&["new-model".into(), "5".into(), "0".into()], &config)
            .is_err());
        assert_eq!(state.provider.as_ref().unwrap().max_tokens, 2048);
    }
    // WHAT: inspect the current model among offered choices.
    // WHY: users must recognize what is active without fabricated service capabilities. PASS: current marker and explicit unknown metadata are visible in the chooser.
    #[test]
    fn ux_r23_model_rows_identify_current_and_unknown_capabilities() {
        let rows = Models::described_model_rows(&["first".into(), "second".into()], "second");
        assert_eq!(rows[1].label, "second — current");
        assert!(
            rows[0].detail.contains("Context limit: unknown")
                && rows[0].detail.contains("capabilities: unknown")
        );
        assert!(!rows[0].label.contains("current"));
        let provider = ProviderConfig {
            model: "second".into(),
            ..Default::default()
        };
        let mut state = Models::default();
        state.provider = Some(provider);
        state.current_model = Some("second".into());
        state.models = vec!["first".into(), "second".into()];
        let dialog = state.model_dialog("Choose a model; its capabilities are not guessed.");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 35)).unwrap();
        terminal
            .draw(|frame| dialog.render(frame, &crate::theme::Styles::dark()))
            .unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("second — current") && screen.contains("capabilities: unknown"));
    }
}
