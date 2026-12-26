//! Command-line interface: argument definitions and subcommand dispatch.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Local, Utc};
use clap::{Parser, Subcommand};

use crate::adapters::{AdapterRegistry, HarnessAdapter};
use crate::handoff::{self, DEFAULT_MAX_CHARS};
use crate::models::{HandoffOptions, SessionSummary};
use crate::paths;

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
        /// Write the handoff here instead of the relai state directory
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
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
            to,
            all_dirs,
            max_chars,
            no_redact,
            output,
        } => {
            let request = ExportRequest {
                from: &from,
                session_id: session_id.as_deref(),
                to: to.as_deref(),
                all_dirs,
                options: HandoffOptions {
                    max_chars,
                    redact: !no_redact,
                    include_git: true,
                },
                output: output.as_deref(),
            };
            let path = export(&registry, &request)?;
            writeln!(out, "{}", path.display()).context("failed to write to stdout")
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

/// Cells come from transcripts; control characters (ESC, OSC, C1) could
/// rewrite the terminal, so they become spaces and whitespace is collapsed.
fn terminal_safe(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn write_table<const N: usize>(
    out: &mut impl Write,
    header: &[&str; N],
    rows: &[[String; N]],
) -> Result<()> {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| terminal_safe(cell)).collect())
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

struct ExportRequest<'a> {
    from: &'a str,
    session_id: Option<&'a str>,
    to: Option<&'a str>,
    all_dirs: bool,
    options: HandoffOptions,
    output: Option<&'a Path>,
}

fn export(registry: &AdapterRegistry, request: &ExportRequest<'_>) -> Result<PathBuf> {
    let source = registry.get(request.from)?;
    let target = match request.to {
        Some(name) => registry.get(name)?,
        None => registry.default_target_for(source.name())?,
    };
    let session_id = match request.session_id {
        Some(id) => id.to_string(),
        None => newest_session_id(source, request.all_dirs)?,
    };
    let session = source.extract_session(&session_id)?;
    let now = Utc::now();

    match request.output {
        None => handoff::create_handoff(
            &session,
            source.name(),
            target.name(),
            &request.options,
            &paths::handoffs_dir()?,
            now,
        ),
        Some(path) => {
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                current_dir()?.join(path)
            };
            let document = handoff::build_handoff(
                &session,
                source.name(),
                target.name(),
                &request.options,
                now,
            );
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| anyhow!("output path {} has no file name", path.display()))?;
            let dir = path
                .parent()
                .ok_or_else(|| anyhow!("output path {} has no parent directory", path.display()))?;
            handoff::write_handoff(dir, name, &document)
        }
    }
}

fn newest_session_id(source: &dyn HarnessAdapter, all_dirs: bool) -> Result<String> {
    let cwd = current_dir()?;
    let sessions = source
        .list_sessions(Some(&cwd), all_dirs)
        .with_context(|| format!("failed to list {} sessions", source.display_name()))?;
    match sessions.first() {
        Some(newest) => Ok(newest.session_id.clone()),
        None if all_dirs => bail!("no {} sessions found", source.display_name()),
        None => bail!(
            "no {} session found for {}; pass a session id or --all-dirs",
            source.display_name(),
            cwd.display()
        ),
    }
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
