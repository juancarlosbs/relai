//! The bundled `handoff` skill and `relai install-skill`.
//!
//! Every install is planned before anything is touched: a conflict aborts
//! the whole run unchanged, and `--force` moves the conflicting entry aside
//! to a timestamped backup instead of deleting it.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};

/// Compiled in, so a standalone binary can install the skill.
pub const HANDOFF_SKILL_MD: &str = include_str!("../skills/handoff/SKILL.md");
const SKILL_FILE: &str = "SKILL.md";

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum InstallMode {
    /// Link each harness's skill directory to the canonical copy
    Symlink,
    /// Write a separate copy into each harness's skill directory
    Copy,
}

/// `~/.agents/skills/handoff`, the copy every symlink points to.
pub fn canonical_dir(home: &Path) -> PathBuf {
    home.join(".agents").join("skills").join("handoff")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Placement {
    /// `SKILL.md` written into the directory at `path`.
    File,
    /// `path` is a symlink to this directory.
    Link(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Missing,
    UpToDate,
    /// Reached through a symlinked parent, this is the canonical directory.
    SameAsCanonical,
    /// A pristine relai install in the other mode, replaced without a backup.
    OtherMode,
    Conflict(String),
}

#[derive(Debug, Clone)]
struct Step {
    path: PathBuf,
    placement: Placement,
    state: State,
}

/// Installs the canonical copy plus one entry per directory in `targets`.
pub fn install(
    home: &Path,
    targets: &[PathBuf],
    mode: InstallMode,
    force: bool,
    dry_run: bool,
    now: DateTime<Utc>,
    out: &mut impl Write,
) -> Result<()> {
    let canonical = canonical_dir(home);
    let mut steps = vec![plan_file(&canonical, &canonical)?];
    let resolved_canonical = resolve_parent_through_ancestors(&canonical)?;
    for dir in targets {
        steps.push(
            if resolve_parent_through_ancestors(dir)? == resolved_canonical {
                Step {
                    path: dir.clone(),
                    placement: Placement::File,
                    state: State::SameAsCanonical,
                }
            } else {
                match mode {
                    InstallMode::Symlink => plan_link(dir, &canonical)?,
                    InstallMode::Copy => plan_file(dir, &canonical)?,
                }
            },
        );
    }

    let conflicts: Vec<String> = steps
        .iter()
        .filter_map(|step| match &step.state {
            State::Conflict(reason) => Some(format!("  {}: {reason}", step.path.display())),
            _ => None,
        })
        .collect();
    if !conflicts.is_empty() && !force {
        bail!(
            "refusing to overwrite existing skill files:\n{}\nrerun with --force to move them aside to a backup and install",
            conflicts.join("\n")
        );
    }

    let prefix = if dry_run { "would " } else { "" };
    for step in &steps {
        let what = match &step.placement {
            Placement::File => format!("{}", step.path.join(SKILL_FILE).display()),
            Placement::Link(to) => format!("{} -> {}", step.path.display(), to.display()),
        };
        let verb = match &step.state {
            State::UpToDate => {
                writeln!(out, "unchanged {what}").context("failed to write to stdout")?;
                continue;
            }
            State::SameAsCanonical => {
                writeln!(
                    out,
                    "unchanged {} (same directory as {})",
                    step.path.display(),
                    canonical.display()
                )
                .context("failed to write to stdout")?;
                continue;
            }
            State::Missing => "create",
            State::OtherMode | State::Conflict(_) => "replace",
        };
        if let State::Conflict(_) = step.state {
            let entry = conflicting_entry(step);
            let backup = backup_path(&entry, now)?;
            writeln!(
                out,
                "{prefix}back up {} to {}",
                entry.display(),
                backup.display()
            )
            .context("failed to write to stdout")?;
            if !dry_run {
                fs::rename(&entry, &backup)
                    .with_context(|| format!("failed to back up {}", entry.display()))?;
            }
        }
        writeln!(out, "{prefix}{verb} {what}").context("failed to write to stdout")?;
        if !dry_run {
            apply(step)?;
        }
    }
    Ok(())
}

fn plan_file(dir: &Path, canonical: &Path) -> Result<Step> {
    let state = match entry_kind(dir)? {
        EntryKind::Missing => State::Missing,
        EntryKind::Symlink(to) if to == canonical => State::OtherMode,
        EntryKind::Symlink(to) => State::Conflict(format!("is a symlink to {}", to.display())),
        EntryKind::Other => State::Conflict("is not a directory".into()),
        EntryKind::Dir => match entry_kind(&dir.join(SKILL_FILE))? {
            EntryKind::Missing => State::Missing,
            EntryKind::Symlink(to) => {
                State::Conflict(format!("{SKILL_FILE} is a symlink to {}", to.display()))
            }
            EntryKind::Dir => State::Conflict(format!("{SKILL_FILE} is a directory")),
            EntryKind::Other => match read_if_exists(&dir.join(SKILL_FILE))? {
                None => State::Missing,
                Some(text) if text == HANDOFF_SKILL_MD => State::UpToDate,
                Some(_) => State::Conflict(format!("{SKILL_FILE} differs from the bundled skill")),
            },
        },
    };
    Ok(Step {
        path: dir.to_path_buf(),
        placement: Placement::File,
        state,
    })
}

fn plan_link(link: &Path, canonical: &Path) -> Result<Step> {
    let state = match entry_kind(link)? {
        EntryKind::Missing => State::Missing,
        EntryKind::Symlink(to) if to == canonical => State::UpToDate,
        EntryKind::Symlink(to) => State::Conflict(format!("is a symlink to {}", to.display())),
        EntryKind::Other => State::Conflict("is not a directory".into()),
        EntryKind::Dir if is_pristine_copy(link)? => State::OtherMode,
        EntryKind::Dir => State::Conflict("holds files other than the bundled skill".into()),
    };
    Ok(Step {
        path: link.to_path_buf(),
        placement: Placement::Link(canonical.to_path_buf()),
        state,
    })
}

/// What `--force` moves aside: the edited `SKILL.md` inside a real directory,
/// otherwise the entry itself.
fn conflicting_entry(step: &Step) -> PathBuf {
    let in_real_dir = matches!(entry_kind(&step.path), Ok(EntryKind::Dir));
    match step.placement {
        Placement::File if in_real_dir => step.path.join(SKILL_FILE),
        _ => step.path.clone(),
    }
}

fn apply(step: &Step) -> Result<()> {
    let path = &step.path;
    if step.state == State::OtherMode {
        match step.placement {
            Placement::File => fs::remove_file(path),
            Placement::Link(_) => {
                fs::remove_file(path.join(SKILL_FILE)).and_then(|()| fs::remove_dir(path))
            }
        }
        .with_context(|| format!("failed to replace {}", path.display()))?;
    }
    match &step.placement {
        Placement::File => {
            fs::create_dir_all(path)
                .with_context(|| format!("failed to create {}", path.display()))?;
            let file = path.join(SKILL_FILE);
            let mut handle = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&file)
                .with_context(|| format!("failed to create {}", file.display()))?;
            handle
                .write_all(HANDOFF_SKILL_MD.as_bytes())
                .with_context(|| format!("failed to write {}", file.display()))
        }
        Placement::Link(to) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            symlink_dir(to, path)
                .with_context(|| format!("failed to link {} to {}", path.display(), to.display()))
        }
    }
}

#[cfg(unix)]
fn symlink_dir(to: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(to, link)
}

#[cfg(windows)]
fn symlink_dir(to: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_dir(to, link)
}

enum EntryKind {
    Missing,
    Dir,
    Symlink(PathBuf),
    Other,
}

fn entry_kind(path: &Path) -> Result<EntryKind> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(EntryKind::Missing),
        Err(err) => return Err(err).with_context(|| format!("cannot inspect {}", path.display())),
    };
    if meta.file_type().is_symlink() {
        let to = fs::read_link(path)
            .with_context(|| format!("cannot read symlink {}", path.display()))?;
        return Ok(EntryKind::Symlink(to));
    }
    Ok(if meta.is_dir() {
        EntryKind::Dir
    } else {
        EntryKind::Other
    })
}

fn read_if_exists(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// A directory holding nothing but an unmodified bundled `SKILL.md`.
fn is_pristine_copy(dir: &Path) -> Result<bool> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("cannot list {}", dir.display()))?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()
        .with_context(|| format!("cannot list {}", dir.display()))?;
    entries.sort();
    if entries != [SKILL_FILE] {
        return Ok(false);
    }
    let skill = dir.join(SKILL_FILE);
    let Ok(meta) = fs::symlink_metadata(&skill) else {
        return Ok(false);
    };
    if !meta.file_type().is_file() {
        return Ok(false);
    }
    Ok(read_if_exists(&skill)?.as_deref() == Some(HANDOFF_SKILL_MD))
}

/// `<name>.relai-backup-<UTC timestamp>`, with `-<n>` added when a backup
/// from the same second already exists, so no backup is ever overwritten.
fn backup_path(path: &Path, now: DateTime<Utc>) -> Result<PathBuf> {
    let mut base = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    base.push(format!(".relai-backup-{}", now.format("%Y%m%d-%H%M%S")));
    let mut candidate = path.with_file_name(&base);
    let mut n = 1;
    while !matches!(entry_kind(&candidate)?, EntryKind::Missing) {
        let mut name = base.clone();
        name.push(format!("-{n}"));
        candidate = path.with_file_name(name);
        n += 1;
    }
    Ok(candidate)
}

/// Resolves `path`'s parent through symlinks without following a symlink at
/// `path` itself, so symlinked parent directories (e.g. `.claude/skills` ->
/// `.agents/skills`) alias canonical while a leaf symlink (`.../handoff`) still
/// flows into mode-switch planning.
fn resolve_parent_through_ancestors(path: &Path) -> Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(resolve_through_ancestors(parent)?.join(name)),
        _ => resolve_through_ancestors(path),
    }
}

/// `path` with its nearest existing ancestor resolved through symlinks, so
/// two spellings of one directory compare equal before either exists.
fn resolve_through_ancestors(path: &Path) -> Result<PathBuf> {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        match fs::canonicalize(existing) {
            Ok(resolved) => {
                return Ok(rest.iter().rev().fold(resolved, |acc, part| acc.join(part)));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("cannot resolve {}", existing.display()));
            }
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return Ok(path.to_path_buf()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_skill_has_frontmatter_and_required_sections() {
        assert!(HANDOFF_SKILL_MD.starts_with("---\nname: handoff\ndescription: "));
        for section in [
            "## Goal",
            "## Decisions & Constraints",
            "## Files Changed / Relevant",
            "## What Was Tried / Ruled Out",
            "## Test Status",
            "## Exact Next Step",
            "relai open",
        ] {
            assert!(HANDOFF_SKILL_MD.contains(section), "missing {section}");
        }
    }

    #[test]
    fn backup_path_appends_timestamp_and_never_reuses_an_existing_backup() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let entry = dir.path().join("handoff");
        let now = DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .expect("time")
            .with_timezone(&Utc);
        let first = backup_path(&entry, now).expect("first");
        assert_eq!(
            first,
            dir.path().join("handoff.relai-backup-20260102-030405")
        );
        fs::write(&first, "earlier backup").expect("write");
        assert_eq!(
            backup_path(&entry, now).expect("second"),
            dir.path().join("handoff.relai-backup-20260102-030405-1")
        );
    }
}
