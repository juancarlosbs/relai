//! Command-line interface: argument definitions and subcommand dispatch.

use std::env;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Local, Utc};
use clap::{Args, Parser, Subcommand};

use crate::adapters::{AdapterRegistry, HarnessAdapter};
use crate::handoff::{self, DEFAULT_MAX_CHARS};
use crate::launcher::{self, LaunchPlan};
use crate::models::{
    BootstrapMode, ExtractedSession, HandoffOptions, LauncherMode, SessionSummary,
};
use crate::paths;
use crate::picker;
use crate::skill::{self, InstallMode};
use crate::summarize;
use crate::terminal;

const SECONDS_PER_DAY: u64 = 86_400;

#[derive(Debug, Parser)]
#[command(
    name = "relai",
    version,
    about = "Fast, offline session handoff CLI for AI coding agents",
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show registered adapters and whether each harness is installed
    Adapters,
    /// List local sessions, newest first
    List {
        /// Adapter to read from, or `all`
        #[arg(long, default_value = "all")]
        from: String,
        /// Include sessions from every working directory, not only the current one
        #[arg(long)]
        all_dirs: bool,
        /// Maximum number of sessions to show
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Write a private handoff file and print its path, without launching anything
    Export {
        /// Adapter the session comes from
        #[arg(long)]
        from: String,
        /// Session id or unique prefix (default: newest session for the current directory)
        session_id: Option<String>,
        /// Choose the session interactively from every directory (fzf if installed)
        #[arg(short = 'p', long, conflicts_with = "session_id")]
        pick: bool,
        /// Harness that will read the handoff (default: the other registered adapter)
        #[arg(long)]
        to: Option<String>,
        /// Pick the newest session from any directory when no id is given
        #[arg(long)]
        all_dirs: bool,
        /// Character budget for the conversation transcript
        #[arg(long, default_value_t = DEFAULT_MAX_CHARS)]
        max_chars: usize,
        /// Keep secrets and tokens instead of masking them
        #[arg(long)]
        no_redact: bool,
        /// Ask the target harness's fast model to prepend an executive summary (sends the handoff to it)
        #[arg(long)]
        summarize: bool,
        /// Write the handoff here instead of the relai state directory
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
    },
    /// Hand a session off: write the handoff and launch the target harness in the session's directory
    From {
        /// Adapter the session comes from
        source: String,
        /// Session id or unique prefix (default: newest session for the current directory)
        session_id: Option<String>,
        /// Choose the session interactively from every directory (fzf if installed)
        #[arg(short = 'p', long, conflicts_with = "session_id")]
        pick: bool,
        /// Harness to launch (default: the other registered adapter)
        #[arg(long)]
        to: Option<String>,
        /// Pick the newest session from any directory when no id is given
        #[arg(long)]
        all_dirs: bool,
        /// Launch in the current directory instead of the session's
        #[arg(long)]
        no_cd: bool,
        /// Character budget for the conversation transcript
        #[arg(long, default_value_t = DEFAULT_MAX_CHARS)]
        max_chars: usize,
        /// Keep secrets and tokens instead of masking them
        #[arg(long)]
        no_redact: bool,
        /// Ask the target harness's fast model to prepend an executive summary (sends the handoff to it)
        #[arg(long)]
        summarize: bool,
        #[command(flatten)]
        launch: LaunchArgs,
    },
    /// Launch a harness on an existing handoff file
    Open {
        /// Handoff Markdown file to open
        handoff: PathBuf,
        /// Harness to launch
        #[arg(long)]
        to: String,
        /// Directory to launch in (default: the current directory)
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[command(flatten)]
        launch: LaunchArgs,
    },
    /// Install the bundled `handoff` skill for every (or one) harness
    InstallSkill {
        /// `all`, `agents` (only ~/.agents/skills/handoff) or one adapter name
        #[arg(long, default_value = "all")]
        targets: String,
        /// Link harness skill directories to the canonical copy, or copy into each
        #[arg(long, value_enum, default_value_t = InstallMode::Symlink)]
        mode: InstallMode,
        /// Move conflicting skill files aside to a timestamped backup and install
        #[arg(long)]
        force: bool,
        /// Print what would change without touching anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete old handoff files from the relai state directory
    Clean {
        /// Remove handoffs last modified more than this many days ago
        #[arg(long, default_value_t = 30)]
        older_than_days: u64,
        /// Print what would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Args)]
struct LaunchArgs {
    /// Let the target agent resume immediately instead of summarizing and waiting
    #[arg(long)]
    auto: bool,
    /// Extra instruction appended to the bootstrap prompt
    #[arg(long)]
    extra_prompt: Option<String>,
    /// How to start the target harness
    #[arg(long, value_enum, env = "RELAI_LAUNCHER", default_value_t = LauncherMode::Direct)]
    launcher: LauncherMode,
    /// Write the handoff and print the launch plan without launching
    #[arg(long)]
    dry_run: bool,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let registry = AdapterRegistry::with_defaults();
    let mut out = io::stdout().lock();
    match cli.command {
        Command::Adapters => adapters(&registry, &mut out),
        Command::List {
            from,
            all_dirs,
            limit,
        } => list(&registry, &from, all_dirs, limit, &mut out),
        Command::Export {
            from,
            session_id,
            pick,
            to,
            all_dirs,
            max_chars,
            no_redact,
            summarize,
            output,
        } => {
            let Some(picked) = pick_session(
                &registry,
                &from,
                session_id.as_deref(),
                pick,
                to.as_deref(),
                all_dirs,
            )?
            else {
                return Ok(());
            };
            let path = write_handoff_for(
                &picked,
                &handoff_options(max_chars, no_redact),
                summarize,
                output.as_deref(),
            )?;
            writeln!(out, "{}", path.display()).context("failed to write to stdout")
        }
        Command::From {
            source,
            session_id,
            pick,
            to,
            all_dirs,
            no_cd,
            max_chars,
            no_redact,
            summarize,
            launch,
        } => {
            let Some(picked) = pick_session(
                &registry,
                &source,
                session_id.as_deref(),
                pick,
                to.as_deref(),
                all_dirs,
            )?
            else {
                return Ok(());
            };
            // Resolved and validated before writing, so a bad directory or missing
            // launcher leaves no orphan handoff.
            let cwd = launcher::resolve_session_cwd(
                picked.session.summary.cwd.as_deref(),
                no_cd,
                &current_dir()?,
            )?;
            let _ = launcher::launch_command_from_env(picked.target, "", launch.launcher)?;
            let path = write_handoff_for(
                &picked,
                &handoff_options(max_chars, no_redact),
                summarize,
                None,
            )?;
            let path = if path.is_absolute() {
                path
            } else {
                current_dir()?.join(path)
            };
            start(picked.target, path, cwd, &launch, &mut out)
        }
        Command::Open {
            handoff,
            to,
            cwd,
            launch,
        } => {
            let target = registry.get(&to)?;
            let handoff = fs::canonicalize(&handoff)
                .with_context(|| format!("cannot open handoff file {}", handoff.display()))?;
            if !handoff.is_file() {
                bail!("handoff {} is not a file", handoff.display());
            }
            let cwd = match cwd {
                Some(dir) if dir.is_dir() => fs::canonicalize(&dir)
                    .with_context(|| format!("cannot resolve --cwd {}", dir.display()))?,
                Some(dir) => bail!("--cwd {} is not a directory", dir.display()),
                None => current_dir()?,
            };
            start(target, handoff, cwd, &launch, &mut out)
        }
        Command::InstallSkill {
            targets,
            mode,
            force,
            dry_run,
        } => {
            let home = paths::home_dir()?;
            let dirs: Vec<PathBuf> = match targets.to_ascii_lowercase().as_str() {
                "all" => registry
                    .list()
                    .iter()
                    .map(|adapter| adapter.default_skill_dir(&home))
                    .collect(),
                "agents" => Vec::new(),
                name => vec![registry.get(name)?.default_skill_dir(&home)],
            };
            skill::install(&home, &dirs, mode, force, dry_run, Utc::now(), &mut out)
        }
        Command::Clean {
            older_than_days,
            dry_run,
        } => clean(older_than_days, dry_run, &mut out),
    }
}

fn adapters(registry: &AdapterRegistry, out: &mut impl Write) -> Result<()> {
    let rows: Vec<[String; 3]> = registry
        .list()
        .into_iter()
        .map(|adapter| {
            let status = if adapter.is_available() {
                "available"
            } else {
                "not found"
            };
            [
                adapter.name().to_string(),
                adapter.display_name().to_string(),
                status.to_string(),
            ]
        })
        .collect();
    write_table(out, &["ADAPTER", "HARNESS", "STATUS"], &rows)
}

fn list(
    registry: &AdapterRegistry,
    from: &str,
    all_dirs: bool,
    limit: usize,
    out: &mut impl Write,
) -> Result<()> {
    let cwd = current_dir()?;
    let mut sessions = Vec::new();
    if from.eq_ignore_ascii_case("all") {
        let adapters = registry.list();
        let mut failures = Vec::new();
        for adapter in &adapters {
            match adapter.list_sessions(Some(&cwd), all_dirs) {
                Ok(found) => sessions.extend(found),
                Err(err) => {
                    eprintln!(
                        "warning: skipping {} sessions: {err:#}",
                        adapter.display_name()
                    );
                    failures.push(adapter.name());
                }
            }
        }
        if !adapters.is_empty() && failures.len() == adapters.len() {
            bail!(
                "every adapter failed to list sessions ({})",
                failures.join(", ")
            );
        }
    } else {
        let adapter = registry.get(from)?;
        sessions = adapter
            .list_sessions(Some(&cwd), all_dirs)
            .with_context(|| format!("failed to list {} sessions", adapter.display_name()))?;
    }

    if sessions.is_empty() {
        let scope = if all_dirs {
            "any directory".to_string()
        } else {
            format!("{} (pass --all-dirs to search everywhere)", cwd.display())
        };
        eprintln!("no sessions found for {scope}");
        return Ok(());
    }

    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
    sessions.truncate(limit);
    let rows: Vec<[String; 5]> = sessions.iter().map(session_row).collect();
    write_table(
        out,
        &["ADAPTER", "SESSION", "UPDATED", "TURNS", "TITLE"],
        &rows,
    )
}

fn session_row(session: &SessionSummary) -> [String; 5] {
    [
        session.harness.clone(),
        session.session_id.clone(),
        session
            .updated_at
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        session.turn_count.to_string(),
        session.title.clone(),
    ]
}

/// Cells pass through [`terminal::sanitize`]: they come from transcripts.
fn write_table<const N: usize>(
    out: &mut impl Write,
    header: &[&str; N],
    rows: &[[String; N]],
) -> Result<()> {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| terminal::sanitize(cell)).collect())
        .collect();
    let mut widths = header.map(|h| h.chars().count());
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let header: Vec<String> = header.iter().map(|h| h.to_string()).collect();
    for row in std::iter::once(header.as_slice()).chain(rows.iter().map(Vec::as_slice)) {
        let last = row.len() - 1;
        let line: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                if i == last {
                    cell.clone()
                } else {
                    format!("{cell:<width$}", width = widths[i])
                }
            })
            .collect();
        writeln!(out, "{}", line.join("  ")).context("failed to write to stdout")?;
    }
    Ok(())
}

fn start(
    target: &dyn HarnessAdapter,
    handoff: PathBuf,
    cwd: PathBuf,
    launch: &LaunchArgs,
    out: &mut impl Write,
) -> Result<()> {
    let mode = if launch.auto {
        BootstrapMode::Auto
    } else {
        BootstrapMode::Safe
    };
    let prompt = launcher::bootstrap_prompt(&handoff, mode, launch.extra_prompt.as_deref());
    let plan = LaunchPlan {
        command: launcher::launch_command_from_env(target, &prompt, launch.launcher)?,
        cwd,
        handoff,
    };
    if launch.dry_run {
        return write!(out, "{}", plan.describe()).context("failed to write to stdout");
    }
    out.flush().context("failed to flush stdout")?;
    eprintln!(
        "relai: launching {} in {}",
        target.display_name(),
        launcher::sanitize_terminal(&plan.cwd.display().to_string())
    );
    plan.exec()
}

struct PickedSession<'a> {
    source: &'a dyn HarnessAdapter,
    target: &'a dyn HarnessAdapter,
    session: ExtractedSession,
}

/// Resolves source and target adapters and extracts the requested session:
/// the given id, the picked one, or the newest for the current directory.
/// `None` means the user cancelled the picker.
fn pick_session<'a>(
    registry: &'a AdapterRegistry,
    from: &str,
    session_id: Option<&str>,
    pick: bool,
    to: Option<&str>,
    all_dirs: bool,
) -> Result<Option<PickedSession<'a>>> {
    let source = registry.get(from)?;
    let target = match to {
        Some(name) => registry.get(name)?,
        None => registry.default_target_for(source.name())?,
    };
    let session_id = match session_id {
        Some(id) => id.to_string(),
        None => match choose_session_id(source, all_dirs, pick)? {
            Some(id) => id,
            None => {
                eprintln!("relai: no session picked; nothing written");
                return Ok(None);
            }
        },
    };
    let session = source.extract_session(&session_id)?;
    Ok(Some(PickedSession {
        source,
        target,
        session,
    }))
}

fn handoff_options(max_chars: usize, no_redact: bool) -> HandoffOptions {
    HandoffOptions {
        max_chars,
        redact: !no_redact,
        include_git: true,
    }
}

/// Writes the handoff into the private state directory, or to `output`,
/// with an executive summary first when `summarize` is set.
fn write_handoff_for(
    picked: &PickedSession<'_>,
    options: &HandoffOptions,
    summarize: bool,
    output: Option<&Path>,
) -> Result<PathBuf> {
    let (source, target, now) = (picked.source.name(), picked.target.name(), Utc::now());
    let mut document = handoff::build_handoff(&picked.session, source, target, options, now);
    if summarize {
        document = summarize::with_executive_summary(picked.target, document, options.redact);
    }
    let Some(output) = output else {
        let dir = paths::handoffs_dir()?;
        handoff::prepare_private_dir(&dir)?;
        let name =
            handoff::handoff_file_name(now, source, target, &picked.session.summary.session_id);
        return handoff::write_handoff(&dir, &name, &document);
    };
    let path = if output.is_absolute() {
        output.to_path_buf()
    } else {
        current_dir()?.join(output)
    };
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("output path {} has no file name", path.display()))?;
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("output path {} has no parent directory", path.display()))?;
    handoff::write_handoff(dir, name, &document)
}

/// The newest session for the current directory unless `pick` is set; the
/// interactive picker over every directory when asked for, or when nothing
/// matches here and a terminal is attached. Never prompts without a terminal.
fn choose_session_id(
    source: &dyn HarnessAdapter,
    all_dirs: bool,
    pick: bool,
) -> Result<Option<String>> {
    let cwd = current_dir()?;
    let name = source.display_name();
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let list = |all_dirs: bool| {
        source
            .list_sessions(Some(&cwd), all_dirs)
            .with_context(|| format!("failed to list {name} sessions"))
    };

    if pick {
        if !interactive {
            bail!(
                "--pick needs an interactive terminal; find the id with `relai list --all-dirs` and pass it instead"
            );
        }
    } else {
        if let Some(newest) = list(all_dirs)?.first() {
            return Ok(Some(newest.session_id.clone()));
        }
        if all_dirs {
            bail!("no {name} sessions found");
        }
        if !interactive {
            bail!(
                "no {name} session found for {}; pass a session id (see `relai list --all-dirs`), --all-dirs or --pick",
                cwd.display()
            );
        }
        eprintln!(
            "relai: no {name} session for {}; pick one from any directory",
            cwd.display()
        );
    }

    let sessions = list(true)?;
    if sessions.is_empty() {
        bail!("no {name} sessions found");
    }
    Ok(picker::choose(&sessions)?.map(|session| session.session_id.clone()))
}

fn clean(older_than_days: u64, dry_run: bool, out: &mut impl Write) -> Result<()> {
    let dir = paths::handoffs_dir()?;
    let meta = match fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            eprintln!("no handoffs directory at {}", dir.display());
            return Ok(());
        }
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to stat handoffs directory {}", dir.display()));
        }
    };
    if meta.file_type().is_symlink() {
        bail!("handoffs directory {} must not be a symlink", dir.display());
    }
    if !meta.is_dir() {
        bail!(
            "handoffs path {} exists and is not a directory",
            dir.display()
        );
    }
    let entries = fs::read_dir(&dir)
        .with_context(|| format!("failed to read handoffs directory {}", dir.display()))?;
    let age = Duration::from_secs(older_than_days.saturating_mul(SECONDS_PER_DAY));
    let cutoff = SystemTime::now()
        .checked_sub(age)
        .ok_or_else(|| anyhow!("--older-than-days {older_than_days} reaches before the epoch"))?;

    let mut stale = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("failed to read entry in {}", dir.display()))?
            .path();
        if !is_handoff_file(&path) {
            continue;
        }
        let modified = fs::symlink_metadata(&path)
            .and_then(|m| m.modified())
            .with_context(|| format!("failed to read modification time of {}", path.display()))?;
        if modified < cutoff {
            stale.push(path);
        }
    }
    stale.sort();

    for path in &stale {
        if dry_run {
            writeln!(out, "would remove {}", path.display())
        } else {
            fs::remove_file(path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            writeln!(out, "removed {}", path.display())
        }
        .context("failed to write to stdout")?;
    }
    if stale.is_empty() {
        eprintln!(
            "no handoffs older than {older_than_days} days in {}",
            dir.display()
        );
    }
    Ok(())
}

/// Handoff documents and temp files left by an interrupted write.
fn is_handoff_file(path: &Path) -> bool {
    let is_file = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file());
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    is_file && (name.ends_with(".md") || (name.starts_with('.') && name.ends_with(".tmp")))
}

fn current_dir() -> Result<PathBuf> {
    env::current_dir().context("failed to read the current working directory")
}
