//! Helpers shared by adapters that turn local JSONL transcripts into turns.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::models::{Role, ToolAction, Turn};

pub(crate) const TITLE_MAX_CHARS: usize = 80;
pub(crate) const ERROR_SUMMARY_MAX_CHARS: usize = 200;
/// Tripwire: the longest line measured across 187 MB of real Claude Code and
/// Antigravity transcripts was 1_459_541 bytes.
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;

/// Streams `path` line by line. Malformed lines (such as a trailing line cut
/// short by a crash, or invalid UTF-8) are reported on stderr and skipped.
pub(crate) fn read_jsonl_events(
    path: &Path,
    harness: &str,
    on_event: impl FnMut(&Value),
) -> Result<()> {
    read_jsonl_events_capped(path, harness, MAX_LINE_BYTES, on_event)
}

fn read_jsonl_events_capped(
    path: &Path,
    harness: &str,
    max_line_bytes: usize,
    mut on_event: impl FnMut(&Value),
) -> Result<()> {
    let file = File::open(path)
        .with_context(|| format!("failed to open {harness} transcript {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut line_number = 0;
    loop {
        line.clear();
        let budget = u64::try_from(max_line_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let read = (&mut reader)
            .take(budget)
            .read_until(b'\n', &mut line)
            .with_context(|| {
                format!(
                    "failed to read line {} of {}",
                    line_number + 1,
                    path.display()
                )
            })?;
        if read == 0 {
            return Ok(());
        }
        line_number += 1;
        if line.len() > max_line_bytes && line.last() != Some(&b'\n') {
            bail!(
                "line {line_number} of {} exceeds max_line_bytes={max_line_bytes} (longest line in real transcripts: 1459541 bytes); the transcript is likely corrupt",
                path.display()
            );
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Value>(&line) {
            Ok(event) => on_event(&event),
            Err(err) => eprintln!(
                "warning: skipping malformed line {line_number} in {}: {err}",
                path.display()
            ),
        }
    }
}

/// Picks the single candidate whose `key` equals `wanted`, or else the single
/// one it prefixes. Errors name the harness, the id and every match.
pub(crate) fn select_session(
    harness: &str,
    wanted: &str,
    candidates: Vec<PathBuf>,
    key: fn(&Path) -> &str,
    searched: &Path,
) -> Result<PathBuf> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        bail!("{harness} session id must not be empty");
    }
    let (mut exact, prefixed): (Vec<PathBuf>, Vec<PathBuf>) = candidates
        .into_iter()
        .filter(|p| key(p).starts_with(wanted))
        .partition(|p| key(p) == wanted);
    let mut matches = if exact.is_empty() {
        prefixed
    } else {
        std::mem::take(&mut exact)
    };
    matches.sort();

    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => bail!(
            "no {harness} session matches '{wanted}' under {}",
            searched.display()
        ),
        _ => bail!(
            "{harness} session id '{wanted}' is ambiguous; matches: {}",
            matches
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Conversation turns built incrementally. Consecutive assistant output is
/// merged into one turn so each human prompt is followed by one answer.
#[derive(Debug, Default)]
pub(crate) struct TurnLog {
    pub(crate) turns: Vec<Turn>,
}

impl TurnLog {
    pub(crate) fn push_user(&mut self, text: &str, timestamp: Option<DateTime<Utc>>) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        self.turns.push(Turn {
            role: Role::User,
            text: text.to_string(),
            timestamp,
            tools: Vec::new(),
        });
    }

    /// Appends assistant `texts` and `tools`, returning each tool's position
    /// for [`tool_mut`](Self::tool_mut).
    pub(crate) fn push_assistant(
        &mut self,
        texts: &[&str],
        tools: Vec<ToolAction>,
        timestamp: Option<DateTime<Utc>>,
    ) -> Vec<(usize, usize)> {
        let texts: Vec<&str> = texts
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect();
        if texts.is_empty() && tools.is_empty() {
            return Vec::new();
        }
        if self.turns.last().is_none_or(|t| t.role != Role::Assistant) {
            self.turns.push(Turn {
                role: Role::Assistant,
                text: String::new(),
                timestamp,
                tools: Vec::new(),
            });
        }
        let turn_index = self.turns.len() - 1;
        let turn = &mut self.turns[turn_index];
        for text in texts {
            if !turn.text.is_empty() {
                turn.text.push_str("\n\n");
            }
            turn.text.push_str(text);
        }
        let mut positions = Vec::with_capacity(tools.len());
        for action in tools {
            positions.push((turn_index, turn.tools.len()));
            turn.tools.push(action);
        }
        positions
    }

    pub(crate) fn tool_mut(&mut self, (turn, tool): (usize, usize)) -> &mut ToolAction {
        &mut self.turns[turn].tools[tool]
    }

    pub(crate) fn user_turn_count(&self) -> usize {
        self.turns.iter().filter(|t| t.role == Role::User).count()
    }

    pub(crate) fn first_prompt_title(&self) -> Option<String> {
        self.turns
            .iter()
            .find(|t| t.role == Role::User)
            .map(|t| one_line_title(&t.text))
    }
}

pub(crate) fn one_line_title(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, TITLE_MAX_CHARS)
}

pub(crate) fn error_marker(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map_or_else(
            || "tool returned an error".to_string(),
            |line| truncate_chars(line, ERROR_SUMMARY_MAX_CHARS),
        )
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

pub(crate) fn non_empty_str(value: &Value, key: &str) -> Option<String> {
    value[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn rfc3339_field(value: &Value, key: &str) -> Option<DateTime<Utc>> {
    let raw = value[key].as_str()?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

pub(crate) fn modified_at(path: &Path) -> Result<DateTime<Utc>> {
    let modified = fs::metadata(path)
        .and_then(|m| m.modified())
        .with_context(|| format!("failed to read modification time of {}", path.display()))?;
    Ok(DateTime::<Utc>::from(modified))
}

/// Resolves symlinks when the path exists; otherwise compares it as written.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn line_longer_than_budget_fails_loudly_naming_the_budget() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        fs::write(&path, "{\"a\":1}\n{\"b\":\"0123456789\"}\n").expect("write");

        let mut seen = 0;
        let err = read_jsonl_events_capped(&path, "Test", 12, |_| seen += 1)
            .expect_err("second line is over budget");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("max_line_bytes=12") && msg.contains("line 2"),
            "{msg}"
        );
        assert_eq!(seen, 1);
    }

    #[test]
    fn line_exactly_at_budget_is_read() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        fs::write(&path, "{\"a\":1}\n{\"a\":2}").expect("write");

        let mut seen = 0;
        read_jsonl_events_capped(&path, "Test", 7, |_| seen += 1).expect("within budget");
        assert_eq!(seen, 2);
    }
}
