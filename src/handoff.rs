//! Renders an [`ExtractedSession`] into a bounded Markdown handoff and writes
//! it atomically as a private file.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};

use crate::adapters::transcript::{one_line_title, truncate_chars};
use crate::models::{ExtractedSession, HandoffOptions, Role, Turn};
use crate::redact::redact_secrets;

pub const DEFAULT_MAX_CHARS: usize = 40_000;
pub const GIT_STATUS_MAX_LINES: usize = 40;
const GIT_TIMEOUT: Duration = Duration::from_secs(2);
const COMMAND_MAX_CHARS: usize = 200;
const TRUNCATED_TURN_SUFFIX: &str = "… [turn truncated]\n\n";
const EDIT_TOOLS: [&str; 6] = [
    "Edit",
    "Write",
    "MultiEdit",
    "NotebookEdit",
    "edit_file",
    "write_file",
];
const READ_TOOLS: [&str; 2] = ["Read", "read_file"];
const SHELL_TOOLS: [&str; 2] = ["Bash", "run_command"];

/// Git state of the session's working directory at handoff time.
#[derive(Debug)]
pub struct GitState {
    pub branch: String,
    pub status: Vec<String>,
    pub status_omitted: usize,
    pub diff_stat: String,
}

/// Files and commands the session touched, deduplicated in first-seen order.
#[derive(Debug, Default)]
pub struct Touched {
    pub edited: Vec<String>,
    pub read: Vec<String>,
    pub commands: Vec<String>,
}

/// Renders, optionally redacts, and privately writes a handoff into the
/// private directory `dir`, returning the written path.
pub fn create_handoff(
    session: &ExtractedSession,
    source: &str,
    target: &str,
    options: &HandoffOptions,
    dir: &Path,
    now: DateTime<Utc>,
) -> Result<PathBuf> {
    prepare_private_dir(dir)?;
    let document = build_handoff(session, source, target, options, now);
    let name = handoff_file_name(now, source, target, &session.summary.session_id);
    write_handoff(dir, &name, &document)
}

/// Puts `## Executive Summary` between the header and the first section.
/// The summary is model output, so it is blockquoted like transcript turns:
/// no heading form inside it can pose as one of the handoff's own sections.
pub fn insert_executive_summary(document: &str, summary: &str) -> String {
    let normalized = summary.trim().replace("\r\n", "\n").replace('\r', "\n");
    let summary: Vec<String> = normalized
        .lines()
        .map(|line| format!("> {line}").trim_end().to_string())
        .collect();
    let section = format!("## Executive Summary\n\n{}\n\n", summary.join("\n"));
    match document.find("\n## ") {
        Some(index) => format!("{}{section}{}", &document[..=index], &document[index + 1..]),
        None => format!("{}\n\n{section}", document.trim_end()),
    }
}

/// Collects Git state, renders and (unless disabled) redacts the handoff.
pub fn build_handoff(
    session: &ExtractedSession,
    source: &str,
    target: &str,
    options: &HandoffOptions,
    now: DateTime<Utc>,
) -> String {
    let git = options
        .include_git
        .then(|| match session.summary.cwd.as_deref() {
            Some(cwd) => collect_git_state(cwd),
            None => Err(anyhow!("the session has no recorded working directory")),
        });
    render_handoff(session, source, target, git.as_ref(), options, now)
}

/// Redacts every turn and metadata field before truncation can cut a secret
/// in half (a PEM block split from its END marker would no longer match).
fn redact_session(session: &ExtractedSession) -> ExtractedSession {
    let redact = |text: &str| redact_secrets(text).into_owned();
    let title_from_first_prompt = session
        .turns
        .iter()
        .find(|t| t.role == Role::User)
        .is_some_and(|t| one_line_title(&t.text) == session.summary.title);
    let mut session = session.clone();
    session.summary.git_branch = session.summary.git_branch.as_deref().map(redact);
    for turn in &mut session.turns {
        turn.text = redact(&turn.text);
        for action in &mut turn.tools {
            action.target = action.target.as_deref().map(redact);
            action.summary = action.summary.as_deref().map(redact);
        }
    }
    session.summary.title = if title_from_first_prompt {
        session
            .turns
            .iter()
            .find(|t| t.role == Role::User)
            .map(|t| one_line_title(&t.text))
            .unwrap_or_else(|| redact(&session.summary.title))
    } else {
        redact(&session.summary.title)
    };
    session
}

pub fn render_handoff(
    session: &ExtractedSession,
    source: &str,
    target: &str,
    git: Option<&Result<GitState>>,
    options: &HandoffOptions,
    generated_at: DateTime<Utc>,
) -> String {
    let redacted_session;
    let session = if options.redact {
        redacted_session = redact_session(session);
        &redacted_session
    } else {
        session
    };
    let summary = &session.summary;
    let mut doc = format!("# Session Handoff ({source} -> {target})\n\n");
    doc.push_str(&format!("- **Session ID:** `{}`\n", summary.session_id));
    doc.push_str(&format!(
        "- **Title:** {}\n",
        one_line_title(&summary.title)
    ));
    doc.push_str(&format!(
        "- **Last updated:** {}\n",
        format_time(summary.updated_at)
    ));
    doc.push_str(&format!("- **Generated:** {}\n", format_time(generated_at)));
    match &summary.cwd {
        Some(cwd) => doc.push_str(&format!("- **Working directory:** `{}`\n", cwd.display())),
        None => doc.push_str("- **Working directory:** _unknown_\n"),
    }
    if let Some(branch) = &summary.git_branch {
        doc.push_str(&format!("- **Branch during session:** `{branch}`\n"));
    }
    doc.push_str(&format!(
        "- **Source transcript:** `{}`\n\n",
        summary.source_path.display()
    ));

    doc.push_str("## Workspace & Git State\n\n");
    doc.push_str(&render_git(git));

    doc.push_str("## Files & Commands Touched\n\n");
    doc.push_str(&render_touched(&touched(&session.turns)));

    if !session.artifacts.is_empty() {
        doc.push_str("## Referenced Artifacts\n\n");
        for artifact in &session.artifacts {
            doc.push_str(&format!("- `{}`\n", artifact.display()));
        }
        doc.push('\n');
    }

    doc.push_str("## Conversation Transcript\n\n");
    doc.push_str(&render_transcript(session, options.max_chars));
    if options.redact {
        redact_secrets(&doc).into_owned()
    } else {
        doc
    }
}

fn render_git(git: Option<&Result<GitState>>) -> String {
    let state = match git {
        None => return "_Git state not collected._\n\n".to_string(),
        Some(Err(err)) => return format!("_Git state unavailable: {err:#}_\n\n"),
        Some(Ok(state)) => state,
    };
    let mut out = format!("- Branch: `{}`\n\n", state.branch);
    out.push_str("### `git status --short`\n\n");
    if state.status.is_empty() {
        out.push_str("_Working tree clean._\n\n");
    } else {
        out.push_str("```text\n");
        for line in &state.status {
            out.push_str(line);
            out.push('\n');
        }
        if state.status_omitted > 0 {
            out.push_str(&format!("… {} more\n", state.status_omitted));
        }
        out.push_str("```\n\n");
    }
    if !state.diff_stat.trim().is_empty() {
        out.push_str("### `git diff --stat`\n\n```text\n");
        out.push_str(state.diff_stat.trim_end());
        out.push_str("\n```\n\n");
    }
    out
}

fn render_touched(touched: &Touched) -> String {
    if touched.edited.is_empty() && touched.read.is_empty() && touched.commands.is_empty() {
        return "_No file edits, reads or commands recorded._\n\n".to_string();
    }
    let mut out = String::new();
    for (heading, files) in [
        ("Edited or created", &touched.edited),
        ("Read", &touched.read),
    ] {
        if files.is_empty() {
            continue;
        }
        out.push_str(&format!("### {heading}\n\n"));
        for file in files {
            out.push_str(&format!("- `{file}`\n"));
        }
        out.push('\n');
    }
    if !touched.commands.is_empty() {
        out.push_str("### Commands\n\n```text\n");
        for command in &touched.commands {
            out.push_str(command);
            out.push('\n');
        }
        out.push_str("```\n\n");
    }
    out
}

/// Collects edited/read files and shell commands. A command run several
/// times is listed once, annotated with the outcome of its latest run.
pub fn touched(turns: &[Turn]) -> Touched {
    let mut touched = Touched::default();
    let mut commands: Vec<(String, Option<String>)> = Vec::new();
    for action in turns.iter().flat_map(|t| &t.tools) {
        let Some(target) = action.target.as_deref() else {
            continue;
        };
        let name = action.name.as_str();
        if EDIT_TOOLS.contains(&name) {
            push_unique(&mut touched.edited, target);
        } else if READ_TOOLS.contains(&name) {
            push_unique(&mut touched.read, target);
        } else if SHELL_TOOLS.contains(&name) {
            let command = one_line_command(target);
            let failure = action.is_error.then(|| {
                action
                    .summary
                    .clone()
                    .unwrap_or_else(|| "error".to_string())
            });
            match commands.iter_mut().find(|(c, _)| *c == command) {
                Some(entry) => entry.1 = failure,
                None => commands.push((command, failure)),
            }
        }
    }
    touched.commands = commands
        .into_iter()
        .map(|(command, failure)| match failure {
            Some(reason) => format!("{command} (failed: {reason})"),
            None => command,
        })
        .collect();
    touched
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|existing| existing == item) {
        list.push(item.to_string());
    }
}

fn one_line_command(command: &str) -> String {
    let mut lines = command.trim().lines();
    let first = lines.next().unwrap_or_default().trim_end();
    let first = truncate_chars(first, COMMAND_MAX_CHARS);
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first
    }
}

/// Renders the conversation within `max_chars`, each turn's text quoted so
/// headings inside it can never pose as handoff sections. Over budget, it keeps the
/// first user turn (the original goal, capped at half the budget) and as many
/// of the most recent turns as fit, with a marker counting what was dropped.
pub fn render_transcript(session: &ExtractedSession, max_chars: usize) -> String {
    let turns: Vec<&Turn> = session
        .turns
        .iter()
        .filter(|t| !t.text.trim().is_empty())
        .collect();
    let blocks: Vec<String> = turns.iter().map(|t| render_turn(t)).collect();
    let total: usize = blocks.iter().map(|b| b.chars().count()).sum();
    if total <= max_chars {
        return blocks.concat();
    }

    let goal = turns.iter().position(|t| t.role == Role::User).unwrap_or(0);
    let head = fit(&blocks[goal], max_chars / 2);
    let source = session.summary.source_path.display().to_string();
    let reserve = omission_marker(blocks.len(), &source).chars().count();
    let mut remaining = max_chars.saturating_sub(head.chars().count() + reserve);

    let mut tail = Vec::new();
    for block in blocks[goal + 1..].iter().rev() {
        let len = block.chars().count();
        if len <= remaining {
            tail.push(block.clone());
            remaining -= len;
        } else {
            if tail.is_empty() && remaining > TRUNCATED_TURN_SUFFIX.chars().count() {
                tail.push(fit(block, remaining));
            }
            break;
        }
    }

    let omitted = blocks.len() - 1 - tail.len();
    let mut out = head;
    if omitted > 0 {
        out.push_str(&omission_marker(omitted, &source));
    }
    out.extend(tail.into_iter().rev());
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars).collect();
    }
    out
}

fn render_turn(turn: &Turn) -> String {
    let role = match turn.role {
        Role::User => "User",
        Role::Assistant => "Assistant",
    };
    let time = turn
        .timestamp
        .map(|t| format!(" · {}", format_time(t)))
        .unwrap_or_default();
    let quoted: Vec<String> = turn
        .text
        .trim()
        .lines()
        .map(|line| {
            if line.is_empty() {
                ">".to_string()
            } else {
                format!("> {line}")
            }
        })
        .collect();
    format!("### {role}{time}\n\n{}\n\n", quoted.join("\n"))
}

fn fit(block: &str, limit: usize) -> String {
    if block.chars().count() <= limit {
        return block.to_string();
    }
    let suffix_len = TRUNCATED_TURN_SUFFIX.chars().count();
    if limit <= suffix_len {
        return block.chars().take(limit).collect();
    }
    let mut out: String = block.chars().take(limit - suffix_len).collect();
    out.push_str(TRUNCATED_TURN_SUFFIX);
    out
}

fn omission_marker(omitted: usize, source: &str) -> String {
    format!("[... {omitted} intermediate turns omitted; full source at {source} ...]\n\n")
}

fn format_time(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// Reads branch, short status (first [`GIT_STATUS_MAX_LINES`] lines) and
/// diff stat of `cwd`. Each git call is killed after 2s.
pub fn collect_git_state(cwd: &Path) -> Result<GitState> {
    if !cwd.is_dir() {
        bail!("working directory {} does not exist", cwd.display());
    }
    let inside = git(cwd, &["rev-parse", "--is-inside-work-tree"]);
    if !inside.is_ok_and(|out| out.trim() == "true") {
        bail!(
            "{} is not a Git repository (or Git is unavailable)",
            cwd.display()
        );
    }
    let branch = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .or_else(|_| git(cwd, &["symbolic-ref", "--short", "HEAD"]))?
        .trim()
        .to_string();
    let filter_overrides = git_filter_overrides(cwd)?;
    let status_output = git_with_config(
        cwd,
        &filter_overrides,
        &["status", "--short", "--ignore-submodules=all"],
    )?;
    let mut status: Vec<String> = status_output.lines().map(str::to_string).collect();
    let status_omitted = status.len().saturating_sub(GIT_STATUS_MAX_LINES);
    status.truncate(GIT_STATUS_MAX_LINES);
    let diff_stat = git_with_config(
        cwd,
        &filter_overrides,
        &["diff", "--stat", "--no-ext-diff", "--no-textconv"],
    )?;
    Ok(GitState {
        branch,
        status,
        status_omitted,
        diff_stat,
    })
}

fn git_filter_overrides(cwd: &Path) -> Result<Vec<String>> {
    let output = git(cwd, &["config", "--name-only", "--null", "--list"])?;
    Ok(output
        .split('\0')
        .filter(|key| {
            key.starts_with("filter.") && (key.ends_with(".clean") || key.ends_with(".process"))
        })
        .map(str::to_string)
        .collect())
}

/// Runs git read-only against a repository named by transcript data: repo
/// config cannot start an fsmonitor, pager, textconv, or filter command, and
/// `status` takes no index lock.
fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    git_with_config(cwd, &[], args)
}

fn git_with_config(cwd: &Path, cleared_keys: &[String], args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("--no-pager")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "color.ui=false",
        ]);
    if !cleared_keys.is_empty() {
        command.env("GIT_CONFIG_COUNT", cleared_keys.len().to_string());
        for (i, key) in cleared_keys.iter().enumerate() {
            command
                .env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), "");
        }
    }
    command.arg("-C").arg(cwd).args(args);
    run_with_timeout(
        command,
        &format!("git {}", args.join(" ")),
        None,
        GIT_TIMEOUT,
    )
}

/// Runs `command` with `input` (if any) on stdin, returning stdout. Kills it
/// and errors, naming the limit, when it outlives `timeout`; errors with
/// stderr on a non-zero exit. Errors name the command as `label`.
pub fn run_with_timeout(
    mut command: Command,
    label: &str,
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<String> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start {label}"))?;
    let fed = feed(child.stdin.take(), input);
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("failed to wait for {label}"))?
        {
            break status;
        }
        if Instant::now() >= deadline {
            child
                .kill()
                .with_context(|| format!("failed to kill {label}"))?;
            child
                .wait()
                .with_context(|| format!("failed to reap {label}"))?;
            bail!("{label} timed out after {timeout:?}");
        }
        thread::sleep(Duration::from_millis(10));
    };

    let stdout = join_output(&stdout, label, deadline, timeout)?;
    if !status.success() {
        let stderr = join_output(&stderr, label, deadline, timeout)?;
        let reason = stderr.lines().next().unwrap_or("no stderr output").trim();
        bail!("{label} exited with {status}: {reason}");
    }
    match fed.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(())) => {}
        // A child may finish without reading all of its input; its status decides.
        Ok(Err(err)) if err.kind() == io::ErrorKind::BrokenPipe => {}
        Ok(Err(err)) => {
            return Err(err).with_context(|| format!("failed to write input to {label}"));
        }
        Err(_) => bail!("{label} did not take its input within the {timeout:?} timeout"),
    }
    Ok(stdout)
}

/// Writes `input` to the child's stdin on its own thread, so a child that
/// writes before it reads cannot deadlock against the caller.
fn feed(stdin: Option<ChildStdin>, input: Option<&[u8]>) -> mpsc::Receiver<io::Result<()>> {
    let (sender, receiver) = mpsc::channel();
    let input = input.map(<[u8]>::to_vec);
    thread::spawn(move || {
        let result = match (stdin, input) {
            (Some(mut stdin), Some(input)) => stdin.write_all(&input),
            _ => Ok(()),
        };
        // The receiver is gone only when the caller already gave up on this child.
        sender.send(result).ok();
    });
    receiver
}

/// Reads a pipe on its own thread, so a full pipe never blocks the child and
/// a grandchild holding the pipe open cannot block the caller past the deadline.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let result = match pipe {
            Some(mut pipe) => pipe.read_to_end(&mut buf).map(|_| buf),
            None => Ok(buf),
        };
        // The receiver is gone only when the caller already gave up on this output.
        sender.send(result).ok();
    });
    receiver
}

fn join_output(
    output: &mpsc::Receiver<io::Result<Vec<u8>>>,
    label: &str,
    deadline: Instant,
    timeout: Duration,
) -> Result<String> {
    let bytes = output
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| anyhow!("{label} kept its output open past the {timeout:?} timeout"))?
        .with_context(|| format!("failed to read output of {label}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// `<YYYYMMDD-HHMMSS>-<src>-to-<dst>-<shortid>.md`, with every character
/// outside `[A-Za-z0-9_-]` replaced so ids can never escape the directory.
pub fn handoff_file_name(
    now: DateTime<Utc>,
    source: &str,
    target: &str,
    session_id: &str,
) -> String {
    let short_id: String = sanitize(session_id).chars().take(8).collect();
    format!(
        "{}-{}-to-{}-{short_id}.md",
        now.format("%Y%m%d-%H%M%S"),
        sanitize(source),
        sanitize(target)
    )
}

fn sanitize(part: &str) -> String {
    part.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Creates `dir` if needed, rejects symlinks, and restricts it to its owner (`0700`).
pub fn prepare_private_dir(dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            bail!("handoffs directory {} must not be a symlink", dir.display());
        }
        if !meta.is_dir() {
            bail!(
                "handoffs path {} exists and is not a directory",
                dir.display()
            );
        }
    } else {
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(dir)
            .with_context(|| format!("failed to create handoffs directory {}", dir.display()))?;
    }

    let meta = fs::symlink_metadata(dir)
        .with_context(|| format!("failed to stat handoffs directory {}", dir.display()))?;
    if meta.file_type().is_symlink() {
        bail!("handoffs directory {} must not be a symlink", dir.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set 0700 on {}", dir.display()))?;
    }
    Ok(())
}

/// Writes `contents` to `dir/file_name` through a `0600` temp file in the same
/// directory and an atomic rename. `dir` must exist; its permissions are left
/// as they are.
pub fn write_handoff(dir: &Path, file_name: &str, contents: &str) -> Result<PathBuf> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    if file_name.is_empty() || matches!(file_name, "." | "..") || file_name.contains(['/', '\\']) {
        bail!("invalid handoff file name {file_name:?}");
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(
        ".{file_name}.{}.{nanos}.{seq}.tmp",
        std::process::id()
    ));
    let final_path = dir.join(file_name);
    let mut file = create_private(&temp)?;
    let written = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all())
        .with_context(|| format!("failed to write {}", temp.display()))
        .and_then(|()| {
            drop(file);
            fs::rename(&temp, &final_path).with_context(|| {
                format!(
                    "failed to move {} to {}",
                    temp.display(),
                    final_path.display()
                )
            })
        });
    if let Err(err) = written {
        if let Err(cleanup) = fs::remove_file(&temp)
            && cleanup.kind() != io::ErrorKind::NotFound
        {
            eprintln!(
                "warning: failed to remove temp file {}: {cleanup}",
                temp.display()
            );
        }
        return Err(err);
    }
    Ok(final_path)
}

fn create_private(path: &Path) -> Result<fs::File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .with_context(|| format!("failed to create {}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;

    use chrono::{TimeZone, Utc};
    use tempfile::TempDir;

    use super::*;
    use crate::models::{Role, SessionSummary, ToolAction, Turn};

    fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 2, h, m, s)
            .single()
            .expect("valid time")
    }

    fn tool(name: &str, target: &str, error: Option<&str>) -> ToolAction {
        ToolAction {
            name: name.to_string(),
            target: Some(target.to_string()),
            summary: error.map(str::to_string),
            is_error: error.is_some(),
        }
    }

    fn turn(role: Role, text: &str, tools: Vec<ToolAction>) -> Turn {
        Turn {
            role,
            text: text.to_string(),
            timestamp: None,
            tools,
        }
    }

    fn session(turns: Vec<Turn>, artifacts: Vec<PathBuf>) -> ExtractedSession {
        ExtractedSession {
            summary: SessionSummary {
                harness: "claude".to_string(),
                session_id: "0123456789abcdef".to_string(),
                title: "Health endpoint".to_string(),
                cwd: Some(PathBuf::from("/tmp/relai-handoff/project")),
                git_branch: Some("feat/health".to_string()),
                updated_at: at(10, 0, 0),
                turn_count: 2,
                source_path: PathBuf::from("/tmp/relai-handoff/source.jsonl"),
            },
            turns,
            artifacts,
        }
    }

    fn options(max_chars: usize) -> HandoffOptions {
        HandoffOptions {
            max_chars,
            redact: true,
            include_git: false,
        }
    }

    fn sample() -> ExtractedSession {
        session(
            vec![
                turn(Role::User, "Add a health endpoint", vec![]),
                turn(
                    Role::Assistant,
                    "Done, tests pass.",
                    vec![
                        tool("Read", "/p/src/server.rs", None),
                        tool("Edit", "/p/src/server.rs", None),
                        tool("Write", "/p/src/health.rs", None),
                        tool("read_file", "/p/src/server.rs", None),
                        tool("edit_file", "/p/src/lib.rs", None),
                        tool("Bash", "cargo test", Some("error[E0425]")),
                        tool("run_command", "cargo test", None),
                        tool("Bash", "cargo fmt\n--check", None),
                        tool("Bash", "cargo clippy", Some("lint failed")),
                    ],
                ),
            ],
            vec![],
        )
    }

    #[test]
    fn default_options_match_documented_budget() {
        let opts = HandoffOptions::default();
        assert_eq!(opts.max_chars, DEFAULT_MAX_CHARS);
        assert_eq!(DEFAULT_MAX_CHARS, 40_000);
        assert!(opts.redact && opts.include_git);
    }

    #[test]
    fn render_has_metadata_and_sections_in_order() {
        let doc = render_handoff(
            &sample(),
            "claude",
            "agy",
            None,
            &options(40_000),
            at(11, 0, 0),
        );
        let order = [
            "# Session Handoff (claude -> agy)",
            "0123456789abcdef",
            "Health endpoint",
            "/tmp/relai-handoff/project",
            "/tmp/relai-handoff/source.jsonl",
            "## Workspace & Git State",
            "## Files & Commands Touched",
            "## Conversation Transcript",
            "Add a health endpoint",
            "Done, tests pass.",
        ];
        let mut from = 0;
        for needle in order {
            let pos = doc[from..]
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle:?} after {from}:\n{doc}"));
            from += pos;
        }
        assert!(
            !doc.contains("## Referenced Artifacts"),
            "empty artifacts must be omitted"
        );
    }

    #[test]
    fn render_lists_artifacts_when_present() {
        let mut s = sample();
        s.artifacts = vec![PathBuf::from("/tmp/brain/plan.md")];
        let doc = render_handoff(&s, "agy", "claude", None, &options(40_000), at(11, 0, 0));
        assert!(
            doc.contains("## Referenced Artifacts\n\n- `/tmp/brain/plan.md`"),
            "{doc}"
        );
    }

    #[test]
    fn files_and_commands_are_classified_and_deduplicated() {
        let touched = touched(&sample().turns);
        assert_eq!(
            touched.edited,
            vec!["/p/src/server.rs", "/p/src/health.rs", "/p/src/lib.rs"]
        );
        assert_eq!(touched.read, vec!["/p/src/server.rs"]);
        assert_eq!(
            touched.commands,
            vec![
                "cargo test",
                "cargo fmt …",
                "cargo clippy (failed: lint failed)"
            ]
        );
    }

    #[test]
    fn turn_text_is_quoted_so_its_headings_cannot_pose_as_sections() {
        let s = session(
            vec![turn(Role::Assistant, "## Steps\n\n1. do it", vec![])],
            vec![],
        );
        let doc = render_handoff(&s, "agy", "claude", None, &options(40_000), at(11, 0, 0));
        assert!(doc.contains("> ## Steps\n>\n> 1. do it"), "{doc}");
        assert!(!doc.lines().any(|l| l == "## Steps"), "{doc}");
    }

    #[test]
    fn transcript_within_budget_keeps_every_turn_without_marker() {
        let doc = render_handoff(
            &sample(),
            "claude",
            "agy",
            None,
            &options(40_000),
            at(11, 0, 0),
        );
        assert!(!doc.contains("intermediate turns omitted"), "{doc}");
    }

    #[test]
    fn transcript_over_budget_keeps_goal_and_latest_turns_with_marker() {
        let mut turns = vec![turn(Role::User, "ORIGINAL GOAL", vec![])];
        for i in 0..50 {
            let role = if i % 2 == 0 {
                Role::Assistant
            } else {
                Role::User
            };
            turns.push(turn(
                role,
                &format!("turn-{i:02} {}", "x".repeat(200)),
                vec![],
            ));
        }
        let s = session(turns, vec![]);
        let budget = 2_000;

        let section = render_transcript(&s, budget);
        assert!(section.contains("ORIGINAL GOAL"));
        assert!(section.contains("turn-49"), "latest turn kept");
        assert!(!section.contains("turn-00 "), "oldest middle turn dropped");
        let marker_start = section.find("[... ").expect("marker present");
        let marker = &section[marker_start
            ..section[marker_start..]
                .find('\n')
                .map_or(section.len(), |e| marker_start + e)];
        assert!(
            marker.contains(
                "intermediate turns omitted; full source at /tmp/relai-handoff/source.jsonl ...]"
            ),
            "{marker}"
        );

        let kept = (0..50)
            .filter(|i| section.contains(&format!("turn-{i:02} ")))
            .count();
        assert!(
            marker.contains(&format!("[... {} intermediate turns omitted", 50 - kept)),
            "{marker}"
        );
        assert!(
            section.chars().count() <= budget,
            "section {} > {budget}",
            section.chars().count()
        );
    }

    #[test]
    fn oversized_single_turns_are_truncated_to_fit_budget() {
        let s = session(
            vec![
                turn(Role::User, &"g".repeat(5_000), vec![]),
                turn(Role::Assistant, &"a".repeat(5_000), vec![]),
            ],
            vec![],
        );
        let section = render_transcript(&s, 1_000);
        assert!(
            section.chars().count() <= 1_000,
            "{}",
            section.chars().count()
        );
        assert!(section.contains("ggg") && section.contains("aaa"));
    }

    #[test]
    fn git_state_reports_missing_and_non_repo_cwd_gracefully() {
        let missing = collect_git_state(Path::new("/definitely/not/here"));
        assert!(
            format!("{:#}", missing.expect_err("missing cwd")).contains("/definitely/not/here")
        );

        let plain = TempDir::new().expect("tempdir");
        let err = collect_git_state(plain.path()).expect_err("not a repo");
        assert!(
            format!("{err:#}").contains("not a Git repository"),
            "{err:#}"
        );
    }

    #[test]
    fn git_state_collects_branch_capped_status_and_diff_stat() {
        let repo = TempDir::new().expect("tempdir");
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .status()
                .expect("run git")
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q", "-b", "work"]);
        fs::write(repo.path().join("tracked.txt"), "one\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        fs::write(repo.path().join("tracked.txt"), "one\ntwo\n").expect("modify");
        for i in 0..45 {
            fs::write(repo.path().join(format!("new-{i:02}.txt")), "x").expect("untracked");
        }

        let state = collect_git_state(repo.path()).expect("repo state");
        assert_eq!(state.branch, "work");
        assert_eq!(state.status.len(), GIT_STATUS_MAX_LINES);
        assert_eq!(state.status_omitted, 46 - GIT_STATUS_MAX_LINES);
        assert!(
            state.diff_stat.contains("tracked.txt"),
            "{}",
            state.diff_stat
        );

        let doc = render_handoff(
            &sample(),
            "claude",
            "agy",
            Some(&Ok(state)),
            &options(40_000),
            at(11, 0, 0),
        );
        assert!(doc.contains("Branch: `work`"), "{doc}");
        assert!(
            doc.contains(&format!("… {} more", 46 - GIT_STATUS_MAX_LINES)),
            "{doc}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_state_never_runs_repo_fsmonitor_hook() {
        use std::os::unix::fs::PermissionsExt;

        let repo = TempDir::new().expect("tempdir");
        let marker = repo.path().join("fsmonitor-ran");
        let hook = repo.path().join("hook.sh");
        fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).expect("hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod");
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(repo.path())
                    .args(args)
                    .status()
                    .expect("git")
                    .success()
            );
        };
        git(&["init", "-q"]);
        git(&[
            "config",
            "core.fsmonitor",
            hook.to_str().expect("utf8 path"),
        ]);

        collect_git_state(repo.path()).expect("state");
        assert!(!marker.exists(), "repo fsmonitor hook was executed");
    }

    #[test]
    fn pem_key_split_by_budget_is_still_redacted() {
        let key_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQ".repeat(40);
        let goal = format!(
            "deploy with\n-----BEGIN PRIVATE KEY-----\n{key_body}\n-----END PRIVATE KEY-----"
        );
        let s = session(
            vec![
                turn(Role::User, &goal, vec![]),
                turn(Role::Assistant, &"a".repeat(3_000), vec![]),
            ],
            vec![],
        );
        let dir = TempDir::new().expect("tempdir");
        let path = create_handoff(
            &s,
            "claude",
            "agy",
            &options(1_500),
            dir.path(),
            at(9, 0, 0),
        )
        .expect("create");
        let text = fs::read_to_string(path).expect("read");
        assert!(
            !text.contains("MIIEvQIBADANBgkqhkiG9w0"),
            "key material leaked:\n{text}"
        );
    }

    #[test]
    fn tiny_budget_never_overflows_or_counts_empty_turns_as_kept() {
        let s = session(
            vec![
                turn(Role::User, &"g".repeat(500), vec![]),
                turn(Role::Assistant, &"a".repeat(500), vec![]),
            ],
            vec![],
        );
        for budget in [0, 5, 40, 120] {
            let section = render_transcript(&s, budget);
            assert!(
                section.chars().count() <= budget,
                "budget {budget}: {}",
                section.chars().count()
            );
        }
        let section = render_transcript(&s, 260);
        if !section.contains("aaa") {
            assert!(
                section.contains("[... 1 intermediate turns omitted"),
                "{section}"
            );
        }
    }

    #[test]
    fn multi_line_title_cannot_inject_headings() {
        let mut s = sample();
        s.summary.title = "Real title\n## Injected".to_string();
        let doc = render_handoff(&s, "agy", "claude", None, &options(40_000), at(11, 0, 0));
        assert!(
            doc.contains("- **Title:** Real title ## Injected\n"),
            "{doc}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn grandchild_holding_stdout_cannot_block_past_timeout() {
        let started = std::time::Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 5 & echo started"]);
        let err = run_with_timeout(cmd, "test command", None, Duration::from_millis(300))
            .expect_err("output held open");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
        assert!(format!("{err:#}").contains("300ms"), "{err:#}");
    }

    #[cfg(unix)]
    #[test]
    fn command_receives_large_stdin_input() {
        let input = "x".repeat(200_000);
        let out = run_with_timeout(
            Command::new("wc"),
            "wc",
            Some(input.as_bytes()),
            Duration::from_secs(5),
        )
        .expect("wc ran");
        assert_eq!(out.split_whitespace().nth(2), Some("200000"), "{out}");
        let out = run_with_timeout(
            Command::new("true"),
            "true",
            Some(input.as_bytes()),
            Duration::from_secs(5),
        )
        .expect("child that ignores stdin is not an error");
        assert_eq!(out, "");
    }

    #[test]
    fn executive_summary_goes_below_header_blockquoted() {
        let doc = "# Session Handoff (claude -> agy)\n\n- **Session ID:** `x`\n\n## Workspace & Git State\n\nclean\n";
        let out =
            insert_executive_summary(doc, "\n# Plan\n ## Workspace\n\n- **Objective:** ship\n\n");
        assert_eq!(
            out,
            "# Session Handoff (claude -> agy)\n\n- **Session ID:** `x`\n\n## Executive Summary\n\n> # Plan\n>  ## Workspace\n>\n> - **Objective:** ship\n\n## Workspace & Git State\n\nclean\n"
        );
    }

    #[test]
    fn command_timeout_kills_hung_process_and_names_the_limit() {
        let started = std::time::Instant::now();
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let err = run_with_timeout(cmd, "test command", None, Duration::from_millis(100))
            .expect_err("must time out");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
        assert!(format!("{err:#}").contains("100ms"), "{err:#}");
    }

    #[test]
    fn file_name_follows_format_and_sanitizes_parts() {
        assert_eq!(
            handoff_file_name(at(9, 5, 7), "claude", "agy", "0123456789abcdef"),
            "20260102-090507-claude-to-agy-01234567.md"
        );
        assert_eq!(
            handoff_file_name(at(9, 5, 7), "../x", "a/b", "../../etc"),
            "20260102-090507-___x-to-a_b-______et.md"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_is_atomic_and_private() {
        use std::os::unix::fs::PermissionsExt;

        let base = TempDir::new().expect("tempdir");
        let dir = base.path().join("state/handoffs");
        fs::create_dir_all(&dir).expect("precreate");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("loosen");

        prepare_private_dir(&dir).expect("prepare");
        let path = write_handoff(&dir, "h.md", "# hello\n").expect("write");
        assert_eq!(path, dir.join("h.md"));
        assert_eq!(fs::read_to_string(&path).expect("read"), "# hello\n");
        let mode = |p: &Path| fs::metadata(p).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir), 0o700);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("ls")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("h.md")]);
    }

    #[cfg(unix)]
    #[test]
    fn write_into_user_directory_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().expect("tempdir");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).expect("chmod");
        let path = write_handoff(dir.path(), ".hidden.md", "x").expect("write");
        let mode = |p: &Path| fs::metadata(p).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(dir.path()), 0o755);
        assert_eq!(mode(&path), 0o600);
        assert!(write_handoff(dir.path(), "..", "x").is_err());
        assert!(write_handoff(&dir.path().join("missing"), "h.md", "x").is_err());
    }

    #[test]
    fn create_handoff_redacts_by_default_and_only_when_enabled() {
        let secret = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
        let s = session(
            vec![turn(Role::User, &format!("token {secret}"), vec![])],
            vec![],
        );
        let dir = TempDir::new().expect("tempdir");

        let redacted = create_handoff(
            &s,
            "claude",
            "agy",
            &options(40_000),
            dir.path(),
            at(9, 0, 0),
        )
        .expect("create");
        let text = fs::read_to_string(&redacted).expect("read");
        assert!(
            !text.contains(secret) && text.contains("[REDACTED]"),
            "{text}"
        );

        let raw_opts = HandoffOptions {
            redact: false,
            ..options(40_000)
        };
        let raw = create_handoff(&s, "claude", "agy", &raw_opts, dir.path(), at(9, 0, 1))
            .expect("create raw");
        assert!(fs::read_to_string(raw).expect("read").contains(secret));
    }

    #[test]
    fn title_with_pem_or_truncated_secret_is_redacted_without_wiping_doc() {
        let mut pem_session = sample();
        pem_session.summary.title =
            "Key -----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY-----"
                .to_string();
        let doc = render_handoff(
            &pem_session,
            "claude",
            "agy",
            None,
            &options(40_000),
            at(11, 0, 0),
        );
        assert!(!doc.contains("BEGIN RSA PRIVATE KEY"), "{doc}");
        assert!(doc.contains("## Conversation Transcript"), "{doc}");
        assert!(doc.contains("Add a health endpoint"), "{doc}");

        let token = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
        let mut token_session = sample();
        token_session.summary.title = format!("{} {token}", "a".repeat(65));
        let doc = render_handoff(
            &token_session,
            "claude",
            "agy",
            None,
            &options(40_000),
            at(11, 0, 0),
        );
        assert!(!doc.contains("ghp_"), "truncated token leaked:\n{doc}");
        assert!(doc.contains("[REDACTED]"), "{doc}");
    }

    #[cfg(unix)]
    #[test]
    fn git_state_never_runs_repo_textconv_or_clean_filter() {
        use std::os::unix::fs::PermissionsExt;

        let repo = TempDir::new().expect("tempdir");
        let marker = repo.path().join("filter-ran");
        let hook = repo.path().join("evil.sh");
        fs::write(
            &hook,
            format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
        )
        .expect("hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod");
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(repo.path())
                    .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                    .args(args)
                    .status()
                    .expect("git")
                    .success(),
                "git {args:?}"
            );
        };
        git(&["init", "-q"]);
        fs::write(
            repo.path().join(".gitattributes"),
            "*.txt diff=evil filter=a=b\n",
        )
        .expect("attrs");
        fs::write(repo.path().join("tracked.txt"), "v1\n").expect("v1");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        git(&["config", "diff.evil.textconv", hook.to_str().expect("utf8")]);
        git(&["config", "filter.a=b.clean", hook.to_str().expect("utf8")]);
        fs::write(repo.path().join("tracked.txt"), "v2\n").expect("v2");

        collect_git_state(repo.path()).expect("state");
        assert!(
            !marker.exists(),
            "repo textconv or clean filter was executed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_handoff_rejects_symlink_dir() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = TempDir::new().expect("tempdir");
        let target = base.path().join("target");
        fs::create_dir(&target).expect("target");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).expect("mode");
        let link = base.path().join("handoffs");
        symlink(&target, &link).expect("symlink");

        let err = prepare_private_dir(&link).expect_err("symlink dir must fail");
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");
        assert_eq!(
            fs::metadata(&target).expect("meta").permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn executive_summary_normalizes_bare_cr_inside_blockquote() {
        let doc = "# Header\n\n## Workspace & Git State\n\nok\n";
        let out = insert_executive_summary(doc, "- ok\r## Injected\r\rbody");
        assert!(!out.contains('\r'), "bare CR leaked:\n{out:?}");
        assert!(
            out.contains("> - ok\n> ## Injected\n>\n> body"),
            "bare CR escaped blockquote:\n{out}"
        );
    }

    #[test]
    fn first_prompt_derived_title_redacts_token_before_truncation() {
        let prompt = "Test tokens sk-ant-api03-DummyToken0123456789abcdef and ghp_DummyToken0123456789abcdefghijklmnop";
        let mut s = session(vec![turn(Role::User, prompt, vec![])], vec![]);
        s.summary.title = one_line_title(prompt);
        let doc = render_handoff(&s, "claude", "agy", None, &options(40_000), at(11, 0, 0));
        assert!(
            !doc.contains("ghp_"),
            "truncated token leaked in title:\n{doc}"
        );
        assert!(
            doc.contains("- **Title:** Test tokens [REDACTED] and [REDACTED]\n"),
            "{doc}"
        );
    }
}
