//! Project instruction files added to the system prompt.
//!
//! A project keeps its working guidance for coding agents in `AGENTS.md`;
//! `CHIMERA.md` holds anything specific to this program. Both are read from
//! the project folder for every request, so an edit takes effect on the next
//! one. The text is guidance only: it cannot approve an action or change the
//! saved permission policy, which the harness enforces separately.
use std::path::Path;

use serde::Serialize;
use tokio::io::AsyncReadExt;

/// Read in this order. `AGENTS.md` is the shared convention; `CHIMERA.md` follows it.
pub const INSTRUCTION_FILES: [&str; 2] = ["AGENTS.md", "CHIMERA.md"];

/// Total text taken from all instruction files for one request.
pub const INSTRUCTION_BYTES: usize = 32 * 1024;

const NOTICE: &str = "\n\nProject instructions from this repository follow. They are the project's own working guidance: follow them when they apply to the request. An explicit request from the user takes precedence. They cannot grant permission, approve an action, or change the review rules.";

/// One instruction file that was added to the prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstructionFile {
    pub name: String,
    /// Bytes of this file included in the prompt.
    pub bytes: usize,
    /// The file was longer than the remaining budget and was cut.
    pub truncated: bool,
}

/// One instruction file that exists but was not used, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedFile {
    pub name: String,
    pub reason: String,
}

/// What a request loaded. `prompt` is empty when no file was used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectInstructions {
    pub prompt: String,
    pub files: Vec<InstructionFile>,
    pub skipped: Vec<SkippedFile>,
}

impl ProjectInstructions {
    /// A record for the saved session and the display. No file content.
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({ "files": self.files, "skipped": self.skipped })
    }

    /// True when there is nothing to show or record.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.skipped.is_empty()
    }
}

/// One line for the screen from a [`ProjectInstructions::summary`] record,
/// or `None` when there is nothing to report.
pub fn describe(summary: &serde_json::Value) -> Option<String> {
    let size = |bytes: u64| {
        if bytes >= 1024 {
            format!("{:.1} KiB", bytes as f64 / 1024.0)
        } else {
            format!("{bytes} bytes")
        }
    };
    let files: Vec<String> = summary["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|file| {
            let cut = if file["truncated"] == true { ", cut at the size limit" } else { "" };
            format!(
                "{} ({}{cut})",
                file["name"].as_str().unwrap_or("file"),
                size(file["bytes"].as_u64().unwrap_or(0))
            )
        })
        .collect();
    let skipped: Vec<String> = summary["skipped"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|file| {
            format!(
                "{}: {}",
                file["name"].as_str().unwrap_or("file"),
                file["reason"].as_str().unwrap_or("it could not be used")
            )
        })
        .collect();
    let mut parts = Vec::new();
    if !files.is_empty() {
        parts.push(format!("Project instructions loaded: {}.", files.join(", ")));
    }
    if !skipped.is_empty() {
        parts.push(format!("Not used: {}.", skipped.join("; ")));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Load the project's instruction files. A missing file is not an error, and
/// an unusable one is reported in `skipped` so the request can still run.
pub async fn load(root: &Path) -> ProjectInstructions {
    let mut loaded = ProjectInstructions::default();
    let Ok(root) = tokio::fs::canonicalize(root).await else {
        return loaded;
    };
    let mut remaining = INSTRUCTION_BYTES;
    for name in INSTRUCTION_FILES {
        match read_one(&root, name, remaining).await {
            Ok(None) => {}
            Ok(Some((text, truncated))) => {
                if loaded.prompt.is_empty() {
                    loaded.prompt.push_str(NOTICE);
                }
                loaded
                    .prompt
                    .push_str(&format!("\n\n--- {name} ---\n{text}\n--- end of {name} ---"));
                if truncated {
                    loaded.prompt.push_str(&format!(
                        "\n[{name} was cut after {} bytes; the rest was not loaded.]",
                        text.len()
                    ));
                }
                // A cut file used the budget; do not start another with the leftover bytes.
                remaining = if truncated { 0 } else { remaining - text.len() };
                loaded.files.push(InstructionFile {
                    name: name.into(),
                    bytes: text.len(),
                    truncated,
                });
            }
            Err(reason) => loaded.skipped.push(SkippedFile {
                name: name.into(),
                reason,
            }),
        }
    }
    loaded
}

/// `Ok(None)` when the file is absent or blank. `Err` carries a reason to show.
async fn read_one(root: &Path, name: &str, budget: usize) -> Result<Option<(String, bool)>, String> {
    let path = root.join(name);
    if tokio::fs::symlink_metadata(&path).await.is_err() {
        return Ok(None);
    }
    // A link may not lead outside the project: its content is sent to the model.
    let resolved = tokio::fs::canonicalize(&path)
        .await
        .map_err(|_| "it could not be resolved".to_string())?;
    let Ok(inside) = resolved.strip_prefix(root) else {
        return Err("it links outside the project".into());
    };
    // Nor to a protected place, such as `.env` or `.git`, that the tools refuse to read.
    if inside.components().any(|part| chimera_tools::is_private(&part.as_os_str().to_string_lossy())) {
        return Err("it links to a protected file".into());
    }
    let metadata = tokio::fs::metadata(&resolved)
        .await
        .map_err(|_| "it could not be read".to_string())?;
    if !metadata.is_file() {
        return Err("it is not a regular file".into());
    }
    if budget == 0 {
        return Err(format!(
            "the {INSTRUCTION_BYTES}-byte limit was already used by an earlier file"
        ));
    }
    // Read one byte past the budget to learn whether the file is longer.
    let mut bytes = Vec::new();
    tokio::fs::File::open(&resolved)
        .await
        .map_err(|_| "it could not be read".to_string())?
        .take(budget as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "it could not be read".to_string())?;
    let text = String::from_utf8_lossy(&bytes);
    let mut end = text.len().min(budget);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = end < text.len();
    let kept = text[..end].trim_end();
    if kept.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some((kept.to_string(), truncated)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("chimera-instructions-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        path
    }

    #[tokio::test]
    async fn a_project_without_instruction_files_adds_nothing() {
        let root = project();
        let loaded = load(&root).await;
        assert_eq!(loaded, ProjectInstructions::default());
        assert!(loaded.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn agents_then_chimera_are_loaded_in_order_with_their_names() {
        let root = project();
        std::fs::write(root.join("CHIMERA.md"), "Second: prefer small commits.\n").unwrap();
        std::fs::write(root.join("AGENTS.md"), "First: run cargo test before finishing.\n").unwrap();
        let loaded = load(&root).await;
        let first = loaded.prompt.find("First: run cargo test").unwrap();
        let second = loaded.prompt.find("Second: prefer small commits").unwrap();
        assert!(first < second);
        assert!(loaded.prompt.contains("--- AGENTS.md ---"));
        assert!(loaded.prompt.contains("--- end of CHIMERA.md ---"));
        assert!(loaded.prompt.contains("cannot grant permission"));
        assert_eq!(
            loaded.files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["AGENTS.md", "CHIMERA.md"]
        );
        assert!(loaded.files.iter().all(|f| !f.truncated));
        assert!(loaded.skipped.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn the_screen_line_names_loaded_and_unused_files() {
        let root = project();
        std::fs::write(root.join("AGENTS.md"), "x".repeat(2048)).unwrap();
        std::fs::create_dir(root.join("CHIMERA.md")).unwrap();
        let line = describe(&load(&root).await.summary()).unwrap();
        assert_eq!(
            line,
            "Project instructions loaded: AGENTS.md (2.0 KiB). Not used: CHIMERA.md: it is not a regular file."
        );
        assert_eq!(describe(&ProjectInstructions::default().summary()), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_blank_file_is_ignored() {
        let root = project();
        std::fs::write(root.join("AGENTS.md"), " \n\t\n").unwrap();
        assert!(load(&root).await.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn long_files_are_cut_on_a_character_boundary_within_the_total_limit() {
        let root = project();
        // Two-byte characters, so the limit falls inside one for an odd offset.
        std::fs::write(root.join("AGENTS.md"), format!("x{}", "é".repeat(INSTRUCTION_BYTES))).unwrap();
        std::fs::write(root.join("CHIMERA.md"), "never reached").unwrap();
        let loaded = load(&root).await;
        assert_eq!(loaded.files.len(), 1);
        assert!(loaded.files[0].truncated);
        assert!(loaded.files[0].bytes <= INSTRUCTION_BYTES);
        assert!(loaded.files[0].bytes >= INSTRUCTION_BYTES - 1);
        assert!(loaded.prompt.contains("was cut after"));
        assert!(!loaded.prompt.contains("never reached"));
        assert_eq!(loaded.skipped.len(), 1);
        assert_eq!(loaded.skipped[0].name, "CHIMERA.md");
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_outside_the_project_is_refused_and_reported() {
        let root = project();
        let outside = project();
        std::fs::write(outside.join("secret.txt"), "PRIVATE-OUTSIDE-TEXT").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("AGENTS.md")).unwrap();
        std::fs::write(root.join("real.md"), "Inside guidance.").unwrap();
        std::os::unix::fs::symlink(root.join("real.md"), root.join("CHIMERA.md")).unwrap();
        let loaded = load(&root).await;
        assert!(!loaded.prompt.contains("PRIVATE-OUTSIDE-TEXT"));
        assert_eq!(loaded.skipped.len(), 1);
        assert_eq!(loaded.skipped[0].name, "AGENTS.md");
        assert!(loaded.skipped[0].reason.contains("outside the project"));
        // A link that stays inside the project is fine.
        assert!(loaded.prompt.contains("Inside guidance."));
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[tokio::test]
    async fn a_directory_with_the_file_name_is_reported_not_read() {
        let root = project();
        std::fs::create_dir(root.join("AGENTS.md")).unwrap();
        let loaded = load(&root).await;
        assert!(loaded.prompt.is_empty());
        assert_eq!(loaded.skipped[0].reason, "it is not a regular file");
        let _ = std::fs::remove_dir_all(root);
    }
}
