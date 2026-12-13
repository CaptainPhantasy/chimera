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
/// macOS uses the native operating-system sandbox. Other platforms fail closed.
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
    let mut cmd = sandboxed_command(&root, &cwd, command, writable)?;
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

/// No operating-system sandbox is wired for this platform yet, so no command
/// is ever started. Linux isolation is tracked in docs/COMPETITIVE_GAPS.md (item 9).
#[cfg(not(target_os = "macos"))]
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
