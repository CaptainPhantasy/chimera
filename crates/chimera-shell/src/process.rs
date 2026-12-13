//! Bounded, owned subprocess execution. Dropping the future kills its process group.
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};

const OUTPUT_LIMIT: usize = 50_000;

/// Escape a filesystem path for use inside an SBPL regex literal.
#[cfg(target_os = "macos")]
fn regex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\.()+[]{}|^$*?".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(unix)]
struct ProcessGroup(i32);
#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        // Only the new child group created below is addressed, never the caller's group.
        unsafe {
            kill(-self.0, 9);
        }
    }
}

async fn drain_bounded<R: AsyncRead + Unpin>(mut reader: R) -> std::io::Result<String> {
    let mut retained = Vec::with_capacity(OUTPUT_LIMIT);
    let mut chunk = [0u8; 8192];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        total += n as u64;
        let keep = n.min(OUTPUT_LIMIT.saturating_sub(retained.len()));
        retained.extend_from_slice(&chunk[..keep]);
    }
    let mut text = String::from_utf8_lossy(&retained).into_owned();
    if total > retained.len() as u64 {
        text.push_str(&format!("\n[truncated: {total} bytes received]"));
    }
    Ok(text)
}

/// Execute inside the project with no network and no inherited secrets.
/// macOS uses the native operating-system sandbox and Linux uses Bubblewrap.
/// Other platforms fail closed.
pub async fn run_scoped_command(
    root: &Path,
    cwd: &Path,
    command: &str,
    env: &HashMap<String, String>,
    timeout_secs: u64,
) -> anyhow::Result<crate::ShellOutput> {
    run_scoped_command_with_access(root, cwd, command, env, timeout_secs, true).await
}

/// Same process ownership, with an operating-system read-only filesystem option.
pub async fn run_scoped_command_with_access(
    root: &Path,
    cwd: &Path,
    command: &str,
    env: &HashMap<String, String>,
    timeout_secs: u64,
    writable: bool,
) -> anyhow::Result<crate::ShellOutput> {
    let root = root.canonicalize()?;
    let cwd = cwd.canonicalize()?;
    anyhow::ensure!(
        cwd.starts_with(&root),
        "command directory is outside the allowed project"
    );
    anyhow::ensure!(
        (1..=600).contains(&timeout_secs),
        "command timeout must be between 1 and 600 seconds"
    );
    // Overrides cannot reintroduce credentials, startup scripts, or loader injection.
    for key in env.keys() {
        anyhow::ensure!(
            matches!(key.as_str(), "LANG" | "LC_ALL" | "TERM" | "NO_COLOR"),
            "environment override is not allowed: {key}"
        );
    }
    // Building the command may read the project tree, so it runs off the executor.
    let mut cmd = {
        let (root, cwd, command) = (root.clone(), cwd.clone(), command.to_string());
        tokio::task::spawn_blocking(move || sandboxed_command(&root, &cwd, &command, writable))
            .await??
    };
    cmd.envs(env)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    let start = Instant::now();
    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    let group = ProcessGroup(
        child
            .id()
            .ok_or_else(|| anyhow::anyhow!("child has no process identifier"))? as i32,
    );
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("missing command output pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("missing command error pipe"))?;
    let result = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        tokio::try_join!(child.wait(), drain_bounded(stdout), drain_bounded(stderr))
    })
    .await;
    let duration_ms = start.elapsed().as_millis() as u64;
    #[cfg(unix)]
    drop(group);
    match result {
        Ok(Ok((status, stdout, stderr))) => Ok(crate::ShellOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr: if status.code().is_none() {
                format!("{stderr}\nprocess stopped: {status}")
            } else {
                stderr
            },
            duration_ms,
        }),
        Ok(Err(error)) => {
            let _ = child.wait().await;
            Err(error.into())
        }
        Err(_) => {
            let _ = child.wait().await;
            Ok(crate::ShellOutput {
                exit_code: 124,
                stdout: String::new(),
                stderr: format!("command timed out after {timeout_secs}s; owned processes stopped"),
                duration_ms,
            })
        }
    }
}

/// Build the macOS `sandbox-exec` command: project-scoped files, no network,
/// protected secret paths, and narrow toolchain access.
#[cfg(target_os = "macos")]
fn sandboxed_command(
    root: &Path,
    cwd: &Path,
    command: &str,
    writable: bool,
) -> anyhow::Result<tokio::process::Command> {
    let root_text = root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("project path is not valid UTF-8"))?;
    let root_quoted = serde_json::to_string(root_text)?;
    let protected =
        r#"(regex #"(^|/)(\.env($|\.)|\.ssh(/|$)|\.aws(/|$)|\.codex(/|$)|\.supercache(/|$))")"#;
    let private_state = serde_json::to_string(&root.join(".chimera").to_string_lossy())?;
    // The rules a command runs under are not the command's to change.
    let policy_file = serde_json::to_string(&root.join(crate::POLICY_FILE).to_string_lossy())?;
    // Deny .chimera anywhere below the scoped root, not only at its top
    // level; a root that itself lives beneath .chimera/worlds is unaffected
    // because the pattern only matches .chimera components after the root.
    let private_descendants = format!(
        r#"(regex #"{}(/.*)?/\.chimera(/|$)")"#,
        regex_escape(root_text)
    );
    // Approved toolchain access: a standard rustup install lives outside
    // the project, so cargo checks need narrow read/exec access plus cache
    // writes. Registry credentials are denied explicitly; deny wins over
    // allow when both match, so the read grant below cannot leak them.
    let real_home = std::env::var("HOME").unwrap_or_default();
    let home_path = std::path::PathBuf::from(&real_home);
    let cargo_bin = home_path.join(".cargo/bin");
    let cargo_home = home_path.join(".cargo");
    let rustup_home = home_path.join(".rustup");
    let quoted =
        |p: &Path| serde_json::to_string(&p.to_string_lossy().to_string()).unwrap_or_default();
    let toolchain_ready = cargo_bin.join("cargo").is_file();
    let toolchain_read = if toolchain_ready {
        format!(
            "(allow file-read* file-map-executable (subpath {}) (subpath {}))\n(allow file-read* (subpath {}))\n(deny file-read* (literal {}) (literal {}))\n",
            quoted(&cargo_bin),
            quoted(&rustup_home),
            quoted(&cargo_home),
            quoted(&cargo_home.join("credentials")),
            quoted(&cargo_home.join("credentials.toml")),
        )
    } else {
        String::new()
    };
    let cache_writes = if toolchain_ready {
        format!(
            "(allow file-write* (subpath {}) (subpath {}))",
            quoted(&cargo_home.join("registry")),
            quoted(&cargo_home.join("git")),
        )
    } else {
        String::new()
    };
    let write_rule = if writable {
        format!("(allow file-write* (subpath {root_quoted})){cache_writes}")
    } else {
        String::new()
    };
    let profile = format!(
        r#"(version 1)
(deny default)
(import "dyld-support.sb")
(allow process*)
(allow sysctl-read)
(allow mach-lookup)
(allow file-read-metadata)
(allow file-read* file-map-executable (subpath "/private/var/db/dyld") (subpath "/private/var/db/oah") (subpath "/dev"))
(allow file-read* file-map-executable (subpath {root_quoted}) (subpath "/bin") (subpath "/sbin") (subpath "/usr/bin") (subpath "/usr/sbin") (subpath "/usr/lib") (subpath "/usr/share") (subpath "/System") (subpath "/Library/Apple") (subpath "/opt/homebrew/bin") (subpath "/opt/homebrew/Cellar") (subpath "/opt/homebrew/opt") (subpath "/opt/homebrew/lib") (literal "/dev/null") (literal "/dev/urandom") (literal "/dev/zero") (literal "/private/etc/localtime"))
{write_rule}
{toolchain_read}
(allow file-write* (literal "/dev/null"))
(deny file-read* file-write* {protected} (subpath {private_state}) {private_descendants})
(deny file-write* (regex #"(^|/)(\.git|\.agents)(/|$)"))
(deny file-write* (literal {policy_file}))
(deny file-write-unlink)
(deny network*)
"#
    );
    let path_env = if toolchain_ready {
        format!(
            "{}:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin",
            cargo_bin.to_string_lossy()
        )
    } else {
        "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin".to_string()
    };
    let mut cmd = tokio::process::Command::new("/usr/bin/sandbox-exec");
    cmd.args(["-p", &profile, "/bin/sh", "-c", command])
        .current_dir(cwd)
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", root)
        .env("TMPDIR", root);
    if toolchain_ready {
        cmd.env("CARGO_HOME", cargo_home.as_os_str())
            .env("RUSTUP_HOME", rustup_home.as_os_str());
    }
    Ok(cmd)
}

/// Build the Linux Bubblewrap command. The command sees a new root that
/// holds only the system's read-only program folders, the project, and (when
/// a Rust toolchain is installed) that toolchain. It has no network, its own
/// process tree, and none of the caller's environment.
#[cfg(target_os = "linux")]
fn sandboxed_command(
    root: &Path,
    cwd: &Path,
    command: &str,
    writable: bool,
) -> anyhow::Result<tokio::process::Command> {
    use std::ffi::OsString;
    let bwrap = linux::bubblewrap()?;
    let (denied_file, denied_dir) = linux::denied_placeholders()?;
    let mut args: Vec<OsString> = linux::base_arguments();
    let mut push =
        |items: &[&std::ffi::OsStr]| args.extend(items.iter().map(|item| item.to_os_string()));
    // A private scratch folder only when the command may write at all. It is
    // mounted before the project so a project kept under /tmp stays visible.
    if writable {
        push(&["--tmpfs".as_ref(), "/tmp".as_ref()]);
    }
    push(&[
        if writable { "--bind" } else { "--ro-bind" }.as_ref(),
        root.as_os_str(),
        root.as_os_str(),
    ]);
    // Same protected names as the macOS profile: secrets and CHIMERA's own
    // records are replaced by unreadable placeholders, and Git and agent
    // settings cannot be written.
    for guarded in linux::guarded_paths(root)? {
        match guarded.guard {
            linux::Guard::Hidden => push(&[
                "--ro-bind".as_ref(),
                if guarded.is_dir {
                    denied_dir.as_os_str()
                } else {
                    denied_file.as_os_str()
                },
                guarded.path.as_os_str(),
            ]),
            linux::Guard::ReadOnly if writable => push(&[
                "--ro-bind".as_ref(),
                guarded.path.as_os_str(),
                guarded.path.as_os_str(),
            ]),
            linux::Guard::ReadOnly => {}
        }
    }
    // A linked Git worktree keeps its metadata in the main checkout's `.git`.
    // It is shown read-only so Git works, without the rest of that checkout.
    for metadata in linux::worktree_git_dirs(root) {
        push(&[
            "--ro-bind".as_ref(),
            metadata.as_os_str(),
            metadata.as_os_str(),
        ]);
    }
    // The rules a command runs under are not the command's to change.
    let policy_file = root.join(crate::POLICY_FILE);
    if writable && std::fs::symlink_metadata(&policy_file).is_ok_and(|entry| entry.is_file()) {
        push(&[
            "--ro-bind".as_ref(),
            policy_file.as_os_str(),
            policy_file.as_os_str(),
        ]);
    }
    // Approved toolchain access, as on macOS: a standard rustup install lives
    // outside the project, so cargo needs it read-only plus its download
    // caches. Registry credentials are replaced by the unreadable placeholder.
    let home_path = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let cargo_home = home_path.join(".cargo");
    let rustup_home = home_path.join(".rustup");
    let cargo_bin = cargo_home.join("bin");
    let toolchain_ready = home_path.is_absolute() && cargo_bin.join("cargo").is_file();
    if toolchain_ready {
        push(&[
            "--ro-bind".as_ref(),
            cargo_home.as_os_str(),
            cargo_home.as_os_str(),
        ]);
        if rustup_home.is_dir() {
            push(&[
                "--ro-bind".as_ref(),
                rustup_home.as_os_str(),
                rustup_home.as_os_str(),
            ]);
        }
        for name in ["credentials", "credentials.toml"] {
            let secret = cargo_home.join(name);
            if secret.is_file() {
                push(&[
                    "--ro-bind".as_ref(),
                    denied_file.as_os_str(),
                    secret.as_os_str(),
                ]);
            }
        }
        if writable {
            for cache in ["registry", "git"] {
                let cache = cargo_home.join(cache);
                if cache.is_dir() {
                    push(&["--bind".as_ref(), cache.as_os_str(), cache.as_os_str()]);
                }
            }
        }
    }
    // Everything not bound above is an empty read-only root.
    push(&["--remount-ro".as_ref(), "/".as_ref()]);
    push(&["--chdir".as_ref(), cwd.as_os_str()]);
    push(&[
        "--".as_ref(),
        "/bin/sh".as_ref(),
        "-c".as_ref(),
        command.as_ref(),
    ]);
    let path_env = if toolchain_ready {
        format!("{}:{}", cargo_bin.to_string_lossy(), linux::SYSTEM_PATH)
    } else {
        linux::SYSTEM_PATH.to_string()
    };
    let mut cmd = tokio::process::Command::new(bwrap);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", root)
        .env("TMPDIR", if writable { Path::new("/tmp") } else { root });
    if toolchain_ready {
        cmd.env("CARGO_HOME", cargo_home.as_os_str())
            .env("RUSTUP_HOME", rustup_home.as_os_str());
    }
    Ok(cmd)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    pub(super) const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
    /// Fixed locations only: a `bwrap` found through `PATH` could be planted.
    const BUBBLEWRAP_PATHS: [&str; 3] = ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"];
    /// A larger tree is refused: every entry must be checked for protected names.
    const SCAN_LIMIT: usize = 1_000_000;
    /// Keeps the Bubblewrap argument list far below the system limit.
    const GUARD_LIMIT: usize = 4_096;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Guard {
        /// Unreadable and unwritable: secrets and CHIMERA's private records.
        Hidden,
        /// Readable, never writable: Git and agent settings.
        ReadOnly,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Guarded {
        pub path: PathBuf,
        pub guard: Guard,
        pub is_dir: bool,
    }

    /// The protection a file or folder name carries anywhere inside the project.
    pub(super) fn guard_for(name: &OsStr) -> Option<Guard> {
        let name = name.to_str()?;
        match name {
            ".env" | ".ssh" | ".aws" | ".codex" | ".supercache" | ".chimera" => Some(Guard::Hidden),
            ".git" | ".agents" => Some(Guard::ReadOnly),
            _ if name.starts_with(".env.") => Some(Guard::Hidden),
            _ => None,
        }
    }

    /// Every protected entry below `root`, parents before their children.
    /// Links are never followed, so nothing outside the project is examined.
    pub(super) fn guarded_paths(root: &Path) -> anyhow::Result<Vec<Guarded>> {
        let mut found = Vec::new();
        let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut pending = vec![root.to_path_buf()];
        let mut seen = 0usize;
        while let Some(dir) = pending.pop() {
            // A folder this user cannot list is equally closed to the command.
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries {
                let entry = entry?;
                seen += 1;
                anyhow::ensure!(
                    seen <= SCAN_LIMIT,
                    "the project has more than {SCAN_LIMIT} files, too many to check for protected files; no command was started"
                );
                let kind = entry.file_type()?;
                if kind.is_symlink() {
                    // A protected name that links elsewhere in the project
                    // would leave its target open. Links that lead outside
                    // the project, or nowhere, reach nothing in the sandbox.
                    if guard_for(&entry.file_name()).is_some() {
                        let path = entry.path();
                        if std::fs::canonicalize(&path).is_ok_and(|target| target.starts_with(&canonical_root)) {
                            anyhow::bail!(
                                "{} is a protected name but is a link to another place in the project, which the sandbox cannot protect; no command was started. Replace the link with the file or folder itself.",
                                path.display()
                            );
                        }
                    }
                    continue;
                }
                let path = entry.path();
                match guard_for(&entry.file_name()) {
                    Some(Guard::Hidden) => found.push(Guarded {
                        path,
                        guard: Guard::Hidden,
                        is_dir: kind.is_dir(),
                    }),
                    Some(Guard::ReadOnly) => {
                        found.push(Guarded {
                            path: path.clone(),
                            guard: Guard::ReadOnly,
                            is_dir: kind.is_dir(),
                        });
                        if kind.is_dir() {
                            pending.push(path);
                        }
                    }
                    None if kind.is_dir() => pending.push(path),
                    None => {}
                }
            }
        }
        anyhow::ensure!(
            found.len() <= GUARD_LIMIT,
            "the project has more than {GUARD_LIMIT} protected files and folders; no command was started"
        );
        // A read-only folder must be mounted before a placeholder inside it.
        found.sort_by(|a, b| {
            a.path
                .components()
                .count()
                .cmp(&b.path.components().count())
                .then_with(|| a.path.cmp(&b.path))
        });
        Ok(found)
    }

    /// Namespaces and the read-only system folders shared by every command.
    /// For a linked worktree (`.git` is a file naming its Git folder), that
    /// folder and the shared Git folder it names, when they lie outside `root`.
    pub(super) fn worktree_git_dirs(root: &Path) -> Vec<PathBuf> {
        let marker = root.join(".git");
        if !std::fs::symlink_metadata(&marker).is_ok_and(|entry| entry.is_file()) {
            return Vec::new();
        }
        let Some(git_dir) = std::fs::read_to_string(&marker).ok().and_then(|text| {
            let named = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
            std::fs::canonicalize(root.join(named)).ok()
        }) else {
            return Vec::new();
        };
        let common = std::fs::read_to_string(git_dir.join("commondir"))
            .ok()
            .and_then(|text| std::fs::canonicalize(git_dir.join(text.trim())).ok());
        // The shared folder holds the worktree's own folder, so it is enough alone.
        [Some(git_dir), common]
            .into_iter()
            .flatten()
            .filter(|dir| dir.is_dir() && !dir.starts_with(root))
            .fold(Vec::new(), |mut dirs: Vec<PathBuf>, dir| {
                dirs.retain(|kept| !kept.starts_with(&dir));
                if !dirs.iter().any(|kept| dir.starts_with(kept)) {
                    dirs.push(dir);
                }
                dirs
            })
    }

    pub(super) fn base_arguments() -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "--unshare-all",
            "--cap-drop",
            "ALL",
            "--die-with-parent",
            "--new-session",
            "--ro-bind",
            "/usr",
            "/usr",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        for path in [
            "/bin",
            "/sbin",
            "/lib",
            "/lib32",
            "/lib64",
            "/libx32",
            "/etc/alternatives",
            "/etc/ld.so.cache",
            "/etc/ld.so.conf",
            "/etc/ld.so.conf.d",
            "/etc/localtime",
        ] {
            args.extend(["--ro-bind-try", path, path].iter().map(OsString::from));
        }
        args.extend(
            ["--proc", "/proc", "--dev", "/dev"]
                .iter()
                .map(OsString::from),
        );
        args
    }

    /// Bubblewrap, after one successful trial run in this process. A failed
    /// trial is reported and tried again next time, so a fixed system works
    /// without restarting.
    pub(super) fn bubblewrap() -> anyhow::Result<&'static Path> {
        static READY: OnceLock<PathBuf> = OnceLock::new();
        if let Some(path) = READY.get() {
            return Ok(path);
        }
        let path = BUBBLEWRAP_PATHS
            .iter()
            .map(Path::new)
            .find(|path| path.is_file())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "isolated shell execution needs Bubblewrap, which is not installed (install the `bubblewrap` package); no command was started"
                )
            })?;
        let mut args = base_arguments();
        args.extend(
            ["--remount-ro", "/", "--", "/bin/sh", "-c", ":"]
                .iter()
                .map(OsString::from),
        );
        let trial = std::process::Command::new(path)
            .args(args)
            .env_clear()
            .stdin(std::process::Stdio::null())
            .output()?;
        if !trial.status.success() {
            let reason = String::from_utf8_lossy(&trial.stderr);
            anyhow::bail!(
                "Bubblewrap could not start an isolated command on this system ({}); no command was started",
                reason.lines().next().unwrap_or("no reason given").trim()
            );
        }
        Ok(READY.get_or_init(|| path.to_path_buf()))
    }

    /// An empty file and an empty folder nobody may open, mounted over hidden
    /// entries. They live with the user's private settings.
    pub(super) fn denied_placeholders() -> anyhow::Result<(PathBuf, PathBuf)> {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or_else(|| anyhow::anyhow!("HOME is not set, so the isolation placeholders cannot be created; no command was started"))?;
        let folder = home.join(".chimera").join("sandbox");
        std::fs::create_dir_all(&folder)?;
        let file = folder.join("denied-file");
        let dir = folder.join("denied-folder");
        if !file.is_file() {
            std::fs::write(&file, b"")?;
        }
        if !dir.is_dir() {
            std::fs::create_dir(&dir)?;
        }
        anyhow::ensure!(
            std::fs::metadata(&file)?.len() == 0
                && std::fs::read_dir(&dir)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(true),
            "the isolation placeholders in {} are not empty; no command was started",
            folder.display()
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000))?;
        Ok((file, dir))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn protected_names_match_the_macos_profile() {
            for name in [
                ".env",
                ".env.local",
                ".env.production",
                ".ssh",
                ".aws",
                ".codex",
                ".supercache",
                ".chimera",
            ] {
                assert_eq!(guard_for(OsStr::new(name)), Some(Guard::Hidden), "{name}");
            }
            for name in [".git", ".agents"] {
                assert_eq!(guard_for(OsStr::new(name)), Some(Guard::ReadOnly), "{name}");
            }
            for name in [
                ".envrc",
                "env",
                ".environment",
                ".gitignore",
                ".github",
                "src",
                ".sshd",
            ] {
                assert_eq!(guard_for(OsStr::new(name)), None, "{name}");
            }
        }

        #[test]
        fn the_scan_finds_nested_entries_parents_first_and_ignores_links() {
            let root =
                std::env::temp_dir().join(format!("chimera-guard-scan-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join("app/config")).unwrap();
            std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
            std::fs::create_dir_all(root.join(".chimera/sessions")).unwrap();
            std::fs::write(root.join("app/config/.env.local"), "x").unwrap();
            std::fs::write(root.join(".git/.env"), "x").unwrap();
            std::fs::write(root.join("app/readme.md"), "x").unwrap();
            std::os::unix::fs::symlink("/etc", root.join("app/.ssh")).unwrap();
            let found = guarded_paths(&root).unwrap();
            let shown: Vec<(String, Guard, bool)> = found
                .iter()
                .map(|g| {
                    (
                        g.path
                            .strip_prefix(&root)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                        g.guard,
                        g.is_dir,
                    )
                })
                .collect();
            assert_eq!(
                shown,
                vec![
                    (".chimera".to_string(), Guard::Hidden, true),
                    (".git".to_string(), Guard::ReadOnly, true),
                    (".git/.env".to_string(), Guard::Hidden, false),
                    ("app/config/.env.local".to_string(), Guard::Hidden, false),
                ]
            );
            let _ = std::fs::remove_dir_all(root);
        }

        #[test]
        fn a_protected_name_linking_inside_the_project_stops_the_command() {
            let root =
                std::env::temp_dir().join(format!("chimera-guard-link-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join("secrets")).unwrap();
            std::fs::write(root.join("secrets/values"), "token").unwrap();
            std::os::unix::fs::symlink(root.join("secrets/values"), root.join(".env")).unwrap();
            let error = guarded_paths(&root).unwrap_err().to_string();
            assert!(error.contains("is a protected name but is a link"), "{error}");
            // A link that leads out of the project reaches nothing in the sandbox.
            std::fs::remove_file(root.join(".env")).unwrap();
            std::os::unix::fs::symlink("/etc/hostname", root.join(".env")).unwrap();
            assert!(guarded_paths(&root).unwrap().is_empty());
            let _ = std::fs::remove_dir_all(root);
        }

        #[test]
        fn a_linked_worktree_gets_its_git_folders_and_a_checkout_gets_none() {
            let base =
                std::env::temp_dir().join(format!("chimera-worktree-{}", uuid::Uuid::new_v4()));
            let main_git = base.join("main/.git");
            let own = main_git.join("worktrees/world");
            std::fs::create_dir_all(&own).unwrap();
            std::fs::write(own.join("commondir"), "../..\n").unwrap();
            let world = base.join("main/.chimera/worlds/world");
            std::fs::create_dir_all(&world).unwrap();
            std::fs::write(world.join(".git"), format!("gitdir: {}\n", own.display())).unwrap();
            let main_git = std::fs::canonicalize(main_git).unwrap();
            assert_eq!(worktree_git_dirs(&world), vec![main_git]);
            assert!(worktree_git_dirs(&base.join("main")).is_empty());
            let _ = std::fs::remove_dir_all(base);
        }
    }
}

/// No operating-system sandbox exists for this platform, so no command is
/// ever started.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sandboxed_command(
    _root: &Path,
    _cwd: &Path,
    _command: &str,
    _writable: bool,
) -> anyhow::Result<tokio::process::Command> {
    anyhow::bail!(
        "isolated shell execution is unavailable on this platform; no command was started"
    )
}
