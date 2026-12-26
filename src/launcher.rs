//! Turns a handoff file into a launch of the target harness: the short
//! bootstrap prompt, the command vector, the working directory, and the final
//! process replacement.

use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};

use crate::adapters::HarnessAdapter;
use crate::integrations::omarchy;
use crate::models::{BootstrapMode, LauncherMode};
use crate::paths;

/// Everything needed to start the target harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub cwd: PathBuf,
    pub handoff: PathBuf,
    pub command: Vec<String>,
}

impl LaunchPlan {
    /// The `--dry-run` report: one `field: value` line each, with the command
    /// shell-quoted so it can be pasted into a terminal.
    pub fn describe(&self) -> String {
        let command: Vec<String> = self.command.iter().map(|arg| shell_quote(arg)).collect();
        format!(
            "cwd: {}\nhandoff: {}\ncommand: {}\n",
            sanitize_terminal(&self.cwd.display().to_string()),
            sanitize_terminal(&self.handoff.display().to_string()),
            command.join(" ")
        )
    }

    /// Replaces the current process with the target harness so it owns the
    /// terminal. Returns only if the launch fails.
    pub fn exec(&self) -> Result<()> {
        let (program, args) = self
            .command
            .split_first()
            .ok_or_else(|| anyhow!("launch command is empty"))?;
        // Resolved and absolutized before the chdir, so a relative PATH entry
        // such as `.` or `./bin` can never pick up a binary planted in the
        // session's directory.
        let resolved = paths::find_in_path(program).ok_or_else(|| {
            anyhow!("`{program}` was not found on PATH; install it or pick another --to target")
        })?;
        let current = env::current_dir().context("failed to read current working directory")?;
        let resolved = absolutize_program(resolved, &current);
        let mut command = Command::new(&resolved);
        command.args(args).current_dir(&self.cwd);
        launch(command, program, &self.cwd)
    }
}

fn absolutize_program(resolved: PathBuf, current_dir: &Path) -> PathBuf {
    if resolved.is_absolute() {
        resolved
    } else {
        current_dir.join(resolved)
    }
}

#[cfg(unix)]
fn launch(mut command: Command, program: &str, cwd: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let err = command.exec();
    Err(err).with_context(|| {
        format!(
            "failed to launch `{program}` in {} (is it installed and on PATH?)",
            cwd.display()
        )
    })
}

#[cfg(not(unix))]
fn launch(mut command: Command, program: &str, cwd: &Path) -> Result<()> {
    let status = command.status().with_context(|| {
        format!(
            "failed to launch `{program}` in {} (is it installed and on PATH?)",
            cwd.display()
        )
    })?;
    std::process::exit(status.code().unwrap_or(1));
}

/// The short prompt handed to the target harness. It names the handoff file
/// and never embeds transcript contents, which stay out of argv.
pub fn bootstrap_prompt(handoff: &Path, mode: BootstrapMode, extra: Option<&str>) -> String {
    let mut prompt = format!(
        "Read the relai handoff file at {} - it holds the session another coding agent was working on.",
        handoff.display()
    );
    prompt.push_str(match mode {
        BootstrapMode::Safe => {
            " Summarize in 3-5 lines where we left off, then wait for my confirmation before editing files or running commands."
        }
        BootstrapMode::Auto => " Resume the pending work immediately.",
    });
    if let Some(extra) = extra.map(str::trim).filter(|e| !e.is_empty()) {
        prompt.push(' ');
        prompt.push_str(extra);
    }
    prompt
}

/// Builds the argv for `target`, directly or through `omarchy-agent`.
pub fn launch_command(
    target: &dyn HarnessAdapter,
    prompt: &str,
    launcher: LauncherMode,
    path_env: Option<&OsStr>,
) -> Result<Vec<String>> {
    match launcher {
        LauncherMode::Direct => Ok(target.build_launch_command(prompt)),
        LauncherMode::Omarchy => {
            omarchy::build_omarchy_launch_command_in_path(target.name(), prompt, path_env)
                .ok_or_else(|| {
                    anyhow!(
                        "--launcher omarchy needs `omarchy-agent` on PATH; install it or use --launcher direct"
                    )
                })
        }
    }
}

/// [`launch_command`] against the process `PATH`.
pub fn launch_command_from_env(
    target: &dyn HarnessAdapter,
    prompt: &str,
    launcher: LauncherMode,
) -> Result<Vec<String>> {
    let path_env = env::var_os("PATH");
    launch_command(target, prompt, launcher, path_env.as_deref())
}

/// Picks where the target harness starts: the session's recorded directory,
/// or `current` with `--no-cd` or when no directory was recorded.
pub fn resolve_session_cwd(
    recorded: Option<&Path>,
    no_cd: bool,
    current: &Path,
) -> Result<PathBuf> {
    if no_cd {
        return Ok(current.to_path_buf());
    }
    match recorded {
        Some(dir) if dir.is_dir() => Ok(dir.to_path_buf()),
        Some(dir) => bail!(
            "the session's working directory {} no longer exists; pass --no-cd to launch in the current directory",
            sanitize_terminal(&dir.display().to_string())
        ),
        None => {
            eprintln!(
                "warning: the session has no recorded working directory; launching in {}",
                sanitize_terminal(&current.display().to_string())
            );
            Ok(current.to_path_buf())
        }
    }
}

pub(crate) fn sanitize_terminal(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c));
    if plain {
        return arg.to_string();
    }
    if arg.chars().any(char::is_control) {
        let mut out = String::from("$'");
        for c in arg.chars() {
            match c {
                '\'' => out.push_str("\\'"),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => {
                    let code = c as u32;
                    if code <= 0xff {
                        out.push_str(&format!("\\x{code:02x}"));
                    } else {
                        out.push_str(&format!("\\u{code:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        return out;
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::*;
    use crate::adapters::agy::AgyAdapter;
    use crate::adapters::claude::ClaudeAdapter;

    const HANDOFF: &str = "/state/handoffs/20260102-090000-claude-to-agy-01234567.md";

    #[test]
    fn safe_prompt_points_at_file_and_waits_for_confirmation() {
        let prompt = bootstrap_prompt(Path::new(HANDOFF), BootstrapMode::Safe, None);
        assert!(prompt.contains(HANDOFF), "{prompt}");
        assert!(prompt.contains("3-5 lines"), "{prompt}");
        assert!(prompt.contains("wait for my confirmation"), "{prompt}");
        assert!(
            prompt.chars().count() - HANDOFF.len() <= 300,
            "{} chars",
            prompt.chars().count()
        );
    }

    #[test]
    fn auto_prompt_resumes_immediately_and_appends_extra_instruction() {
        let prompt = bootstrap_prompt(
            Path::new(HANDOFF),
            BootstrapMode::Auto,
            Some("Run the tests first."),
        );
        assert!(
            prompt.contains(HANDOFF) && prompt.contains("Resume the pending work immediately"),
            "{prompt}"
        );
        assert!(!prompt.contains("wait for my confirmation"), "{prompt}");
        assert!(prompt.ends_with(" Run the tests first."), "{prompt}");
        let blank = bootstrap_prompt(Path::new(HANDOFF), BootstrapMode::Auto, Some("   "));
        assert!(blank.ends_with("immediately."), "{blank}");
    }

    #[test]
    fn direct_launcher_uses_adapter_command() {
        let cmd = launch_command(&AgyAdapter::new(), "PROMPT", LauncherMode::Direct, None)
            .expect("direct");
        assert_eq!(cmd, vec!["agy", "--prompt-interactive", "PROMPT"]);
        let cmd = launch_command(&ClaudeAdapter::new(), "PROMPT", LauncherMode::Direct, None)
            .expect("direct");
        assert_eq!(cmd, vec!["claude", "--", "PROMPT"]);
    }

    #[test]
    fn omarchy_launcher_errors_clearly_when_binary_absent() {
        let empty = TempDir::new().expect("tempdir");
        let err = launch_command(
            &AgyAdapter::new(),
            "PROMPT",
            LauncherMode::Omarchy,
            Some(empty.path().as_os_str()),
        )
        .expect_err("omarchy-agent missing");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("omarchy-agent") && msg.contains("--launcher direct"),
            "{msg}"
        );
    }

    #[test]
    fn session_cwd_resolution_honours_no_cd_missing_and_unknown_dirs() {
        let recorded = TempDir::new().expect("recorded");
        let current = Path::new("/current");
        assert_eq!(
            resolve_session_cwd(Some(recorded.path()), false, current).expect("recorded"),
            recorded.path()
        );
        assert_eq!(
            resolve_session_cwd(Some(recorded.path()), true, current).expect("no-cd"),
            PathBuf::from("/current")
        );
        assert_eq!(
            resolve_session_cwd(None, false, current).expect("unknown"),
            PathBuf::from("/current")
        );
        let err = resolve_session_cwd(Some(Path::new("/gone/away")), false, current)
            .expect_err("missing");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("/gone/away") && msg.contains("--no-cd"),
            "{msg}"
        );
    }

    #[test]
    fn dry_run_description_shell_quotes_the_command() {
        let plan = LaunchPlan {
            cwd: PathBuf::from("/work dir"),
            handoff: PathBuf::from("/h.md"),
            command: vec![
                "agy".into(),
                "--prompt-interactive".into(),
                "Read it's file".into(),
            ],
        };
        assert_eq!(
            plan.describe(),
            "cwd: /work dir\nhandoff: /h.md\ncommand: agy --prompt-interactive 'Read it'\\''s file'\n"
        );
    }

    #[test]
    fn dry_run_description_strips_or_escapes_terminal_control_sequences() {
        let plan = LaunchPlan {
            cwd: PathBuf::from("/work/\x1b[31mred"),
            handoff: PathBuf::from("/h\rspoof.md"),
            command: vec!["agy".into(), "line1\x1b[2J\rspoof".into()],
        };
        let desc = plan.describe();
        assert!(
            !desc.contains('\x1b') && !desc.contains('\r'),
            "raw control chars leaked in describe(): {desc:?}"
        );
        assert!(desc.contains("$'line1\\x1b[2J\\rspoof'"), "{desc}");
    }

    #[test]
    fn absolutize_program_anchors_relative_path_to_caller_cwd() {
        let caller = Path::new("/caller/dir");
        assert_eq!(
            absolutize_program(PathBuf::from("./bin/agy"), caller),
            PathBuf::from("/caller/dir/./bin/agy")
        );
        assert_eq!(
            absolutize_program(PathBuf::from("/usr/local/bin/agy"), caller),
            PathBuf::from("/usr/local/bin/agy")
        );
    }
}
