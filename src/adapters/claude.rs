//! Claude Code adapter: offline discovery and extraction of the JSONL
//! transcripts Claude Code writes under `<config_dir>/projects/*/*.jsonl`.

use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::HarnessAdapter;
use crate::integrations::omarchy;
use crate::models::{ExtractedSession, Role, SessionSummary, ToolAction, Turn};
use crate::paths;

const NAME: &str = "claude";
const TITLE_MAX_CHARS: usize = 80;
const ERROR_SUMMARY_MAX_CHARS: usize = 200;
const TRACKED_TOOLS: [&str; 5] = ["Read", "Edit", "Write", "MultiEdit", "Bash"];

/// Reads Claude Code sessions straight from disk, without any API call.
#[derive(Debug, Default)]
pub struct ClaudeAdapter {
    config_dir_override: Option<PathBuf>,
}

impl ClaudeAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses `dir` as the Claude Code config directory, bypassing
    /// `CLAUDE_CONFIG_DIR`, Omarchy and `~/.claude`.
    pub fn with_config_dir(dir: PathBuf) -> Self {
        Self {
            config_dir_override: Some(dir),
        }
    }

    fn config_dir(&self) -> Result<PathBuf> {
        let env_dir = env::var("CLAUDE_CONFIG_DIR").ok();
        let home = paths::home_dir().ok();
        resolve_config_dir(
            self.config_dir_override.as_deref(),
            env_dir.as_deref(),
            omarchy::claude_account_home,
            home.as_deref(),
        )
    }

    fn projects_dir(&self) -> Result<PathBuf> {
        Ok(self.config_dir()?.join("projects"))
    }

    fn session_files(&self, projects: &Path) -> Result<Vec<PathBuf>> {
        let read_error = || {
            format!(
                "failed to read Claude Code projects directory {}",
                projects.display()
            )
        };
        let entries = match fs::read_dir(projects) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err).with_context(read_error),
        };

        let mut files = Vec::new();
        for entry in entries {
            let project = entry.with_context(read_error)?.path();
            if !project.is_dir() {
                continue;
            }
            let project_entries = match fs::read_dir(&project) {
                Ok(entries) => entries,
                Err(err) => {
                    eprintln!(
                        "warning: skipping unreadable Claude Code project directory {}: {err}",
                        project.display()
                    );
                    continue;
                }
            };
            for file in project_entries {
                let path = file
                    .with_context(|| format!("failed to read entry in {}", project.display()))?
                    .path();
                if path.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") {
                    files.push(path);
                }
            }
        }
        Ok(files)
    }
}

/// Resolves the Claude Code config directory: explicit override, then
/// `CLAUDE_CONFIG_DIR`, then the Omarchy account home, then `~/.claude`.
pub fn resolve_config_dir(
    override_dir: Option<&Path>,
    env_dir: Option<&str>,
    omarchy_home: impl FnOnce() -> Option<PathBuf>,
    home: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    if let Some(dir) = env_dir.filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    if let Some(dir) = omarchy_home() {
        return Ok(dir);
    }
    let home = home.filter(|h| !h.as_os_str().is_empty()).ok_or_else(|| {
        anyhow!("could not determine Claude Code config directory: neither CLAUDE_CONFIG_DIR nor HOME is set")
    })?;
    Ok(home.join(".claude"))
}

impl HarnessAdapter for ClaudeAdapter {
    fn name(&self) -> &'static str {
        NAME
    }

    fn display_name(&self) -> &'static str {
        "Claude Code"
    }

    fn default_skill_dir(&self, home: &Path) -> PathBuf {
        home.join(".claude").join("skills").join("handoff")
    }

    fn is_available(&self) -> bool {
        paths::find_in_path(NAME).is_some() || self.config_dir().is_ok_and(|dir| dir.is_dir())
    }

    fn list_sessions(&self, cwd: Option<&Path>, all_dirs: bool) -> Result<Vec<SessionSummary>> {
        let wanted_cwd = cwd.filter(|_| !all_dirs).map(canonical);
        let mut sessions = Vec::new();
        for path in self.session_files(&self.projects_dir()?)? {
            let transcript = match parse_transcript(&path) {
                Ok(transcript) => transcript,
                Err(err) => {
                    eprintln!("warning: skipping Claude Code session: {err:#}");
                    continue;
                }
            };
            if transcript.turns.is_empty() {
                continue;
            }
            let summary = summarize(&path, &transcript)?;
            if let Some(wanted) = &wanted_cwd {
                let matches = summary
                    .cwd
                    .as_deref()
                    .is_some_and(|c| canonical(c) == *wanted);
                if !matches {
                    continue;
                }
            }
            sessions.push(summary);
        }
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        Ok(sessions)
    }

    fn extract_session(&self, session_id: &str) -> Result<ExtractedSession> {
        let wanted = session_id.trim();
        if wanted.is_empty() {
            bail!("Claude Code session id must not be empty");
        }

        let projects = self.projects_dir()?;
        let files = self.session_files(&projects)?;
        let exact: Vec<&PathBuf> = files.iter().filter(|p| file_stem(p) == wanted).collect();
        let mut candidates = if exact.is_empty() {
            files
                .iter()
                .filter(|p| file_stem(p).starts_with(wanted))
                .collect()
        } else {
            exact
        };
        candidates.sort();

        let path = match candidates.as_slice() {
            [path] => *path,
            [] => bail!(
                "no Claude Code session matches '{wanted}' under {}",
                projects.display()
            ),
            many => bail!(
                "Claude Code session id '{wanted}' is ambiguous; matches: {}",
                many.iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };

        let transcript = parse_transcript(path)?;
        Ok(ExtractedSession {
            summary: summarize(path, &transcript)?,
            turns: transcript.turns,
            artifacts: Vec::new(),
        })
    }

    fn build_launch_command(&self, bootstrap_prompt: &str) -> Vec<String> {
        vec![
            NAME.to_string(),
            "--".to_string(),
            bootstrap_prompt.to_string(),
        ]
    }

    fn build_summarize_command(&self, prompt: &str) -> Vec<String> {
        [NAME, "-p", "--model", "haiku", prompt]
            .map(str::to_string)
            .to_vec()
    }
}

#[derive(Debug, Default)]
struct Transcript {
    cwd: Option<PathBuf>,
    git_branch: Option<String>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    turns: Vec<Turn>,
    tool_positions: HashMap<String, (usize, usize)>,
}

impl Transcript {
    fn apply(&mut self, event: &Value) {
        match event["type"].as_str() {
            Some("custom-title") => {
                if let Some(title) = non_empty_str(event, "customTitle") {
                    self.custom_title = Some(title);
                }
            }
            Some("ai-title") => {
                if let Some(title) = non_empty_str(event, "aiTitle") {
                    self.ai_title = Some(title);
                }
            }
            Some(kind @ ("user" | "assistant"))
                if !is_flagged(event, "isSidechain") && !is_flagged(event, "isMeta") =>
            {
                self.record_context(event);
                if kind == "user" {
                    self.apply_user(event);
                } else {
                    self.apply_assistant(event);
                }
            }
            _ => {}
        }
    }

    fn record_context(&mut self, event: &Value) {
        if self.cwd.is_none() {
            self.cwd = non_empty_str(event, "cwd").map(PathBuf::from);
        }
        if let Some(branch) = non_empty_str(event, "gitBranch") {
            self.git_branch = Some(branch);
        }
    }

    fn apply_user(&mut self, event: &Value) {
        let timestamp = parse_timestamp(event);
        let content = &event["message"]["content"];
        if let Some(text) = content.as_str() {
            self.push_user(text, timestamp);
            return;
        }
        let Some(blocks) = content.as_array() else {
            return;
        };

        let mut texts = Vec::new();
        for block in blocks {
            match block["type"].as_str() {
                Some("text") => texts.extend(block["text"].as_str()),
                Some("tool_result") if is_flagged(block, "is_error") => self.mark_tool_error(block),
                _ => {}
            }
        }
        self.push_user(&texts.join("\n\n"), timestamp);
    }

    fn push_user(&mut self, text: &str, timestamp: Option<DateTime<Utc>>) {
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

    fn mark_tool_error(&mut self, block: &Value) {
        let Some(id) = block["tool_use_id"].as_str() else {
            return;
        };
        let Some(&(turn, tool)) = self.tool_positions.get(id) else {
            return;
        };
        let action = &mut self.turns[turn].tools[tool];
        action.is_error = true;
        action.summary = Some(error_summary(&block["content"]));
    }

    fn apply_assistant(&mut self, event: &Value) {
        let Some(blocks) = event["message"]["content"].as_array() else {
            return;
        };
        let texts: Vec<&str> = blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        let tools: Vec<(String, ToolAction)> = blocks
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .filter_map(tool_action)
            .collect();
        if texts.is_empty() && tools.is_empty() {
            return;
        }

        if self.turns.last().is_none_or(|t| t.role != Role::Assistant) {
            self.turns.push(Turn {
                role: Role::Assistant,
                text: String::new(),
                timestamp: parse_timestamp(event),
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
        for (id, action) in tools {
            self.tool_positions
                .insert(id, (turn_index, turn.tools.len()));
            turn.tools.push(action);
        }
    }
}

fn tool_action(block: &Value) -> Option<(String, ToolAction)> {
    let name = block["name"]
        .as_str()
        .filter(|n| TRACKED_TOOLS.contains(n))?;
    let input = &block["input"];
    let target = ["file_path", "path", "command"]
        .iter()
        .find_map(|key| non_empty_str(input, key));
    let action = ToolAction {
        name: name.to_string(),
        target,
        summary: non_empty_str(input, "description"),
        is_error: false,
    };
    Some((block["id"].as_str().unwrap_or_default().to_string(), action))
}

fn error_summary(content: &Value) -> String {
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let first_line = text.lines().map(str::trim).find(|l| !l.is_empty());
    first_line.map_or_else(
        || "tool returned an error".to_string(),
        |line| truncate_chars(line, ERROR_SUMMARY_MAX_CHARS),
    )
}

fn parse_transcript(path: &Path) -> Result<Transcript> {
    let file = File::open(path)
        .with_context(|| format!("failed to open Claude Code transcript {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut transcript = Transcript::default();
    let mut line = Vec::new();
    let mut line_number = 0;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).with_context(|| {
            format!(
                "failed to read line {} of {}",
                line_number + 1,
                path.display()
            )
        })?;
        if read == 0 {
            break;
        }
        line_number += 1;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Value>(&line) {
            Ok(event) => transcript.apply(&event),
            Err(err) => eprintln!(
                "warning: skipping malformed line {line_number} in {}: {err}",
                path.display()
            ),
        }
    }
    Ok(transcript)
}

fn summarize(path: &Path, transcript: &Transcript) -> Result<SessionSummary> {
    let stem = file_stem(path);
    let session_id = stem.to_string();
    let modified = fs::metadata(path)
        .and_then(|m| m.modified())
        .with_context(|| format!("failed to read modification time of {}", path.display()))?;
    let first_prompt = transcript
        .turns
        .iter()
        .find(|t| t.role == Role::User)
        .map(|t| one_line_title(&t.text));

    let title = custom_title_file(path, stem)
        .or_else(|| transcript.custom_title.clone())
        .or_else(|| transcript.ai_title.clone())
        .or(first_prompt)
        .unwrap_or_else(|| session_id.clone());

    Ok(SessionSummary {
        harness: NAME.to_string(),
        session_id,
        title,
        cwd: transcript.cwd.clone(),
        git_branch: transcript.git_branch.clone(),
        updated_at: DateTime::<Utc>::from(modified),
        turn_count: transcript
            .turns
            .iter()
            .filter(|t| t.role == Role::User)
            .count(),
        source_path: path.to_path_buf(),
    })
}

fn custom_title_file(transcript_path: &Path, stem: &str) -> Option<String> {
    let path = transcript_path
        .parent()?
        .join(stem)
        .join("custom-title.json");
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            eprintln!("warning: ignoring unreadable {}: {err}", path.display());
            return None;
        }
    };
    match serde_json::from_slice::<Value>(&raw) {
        Ok(json) => non_empty_str(&json, "title").or_else(|| non_empty_str(&json, "customTitle")),
        Err(err) => {
            eprintln!("warning: ignoring malformed {}: {err}", path.display());
            None
        }
    }
}

fn one_line_title(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, TITLE_MAX_CHARS)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

fn non_empty_str(value: &Value, key: &str) -> Option<String> {
    value[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_flagged(value: &Value, key: &str) -> bool {
    value[key].as_bool().unwrap_or(false)
}

fn parse_timestamp(event: &Value) -> Option<DateTime<Utc>> {
    let raw = event["timestamp"].as_str()?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn file_stem(path: &Path) -> &str {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use tempfile::TempDir;

    use super::*;
    use crate::models::Role;

    const FIXTURE: &str = include_str!("../../tests/fixtures/claude_sample.jsonl");
    const FIXTURE_ID: &str = "11111111-1111-4111-8111-111111111111";

    fn write_session(config: &Path, project: &str, id: &str, body: &str, age_secs: u64) -> PathBuf {
        let dir = config.join("projects").join(project);
        fs::create_dir_all(&dir).expect("create project dir");
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(&path, body).expect("write session");
        let mtime = SystemTime::now() - Duration::from_secs(age_secs);
        File::options()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_modified(mtime))
            .expect("set mtime");
        path
    }

    fn user_line(id: &str, cwd: &Path, text: &str) -> String {
        serde_json::json!({
            "type": "user",
            "sessionId": id,
            "cwd": cwd,
            "gitBranch": "main",
            "timestamp": "2026-01-02T10:00:00Z",
            "message": {"role": "user", "content": text},
        })
        .to_string()
    }

    fn adapter(config: &TempDir) -> ClaudeAdapter {
        ClaudeAdapter::with_config_dir(config.path().to_path_buf())
    }

    #[test]
    fn config_dir_prefers_override_then_env_then_omarchy_then_home() {
        let home = Path::new("/home/alice");
        let omarchy = || Some(PathBuf::from("/home/alice/.claude-work"));

        assert_eq!(
            resolve_config_dir(
                Some(Path::new("/override")),
                Some("/env"),
                omarchy,
                Some(home)
            )
            .expect("override"),
            PathBuf::from("/override")
        );
        assert_eq!(
            resolve_config_dir(None, Some("/env/claude"), omarchy, Some(home)).expect("env"),
            PathBuf::from("/env/claude")
        );
        assert_eq!(
            resolve_config_dir(None, Some(""), omarchy, Some(home)).expect("omarchy"),
            PathBuf::from("/home/alice/.claude-work")
        );
        assert_eq!(
            resolve_config_dir(None, None, || None, Some(home)).expect("home"),
            PathBuf::from("/home/alice/.claude")
        );
    }

    #[test]
    fn config_dir_skips_omarchy_lookup_when_env_is_set() {
        let dir = resolve_config_dir(
            None,
            Some("/env/claude"),
            || panic!("omarchy must not run when CLAUDE_CONFIG_DIR is set"),
            None,
        )
        .expect("env");
        assert_eq!(dir, PathBuf::from("/env/claude"));
    }

    #[test]
    fn config_dir_errors_naming_env_var_when_nothing_resolves() {
        let err = resolve_config_dir(None, None, || None, None).expect_err("no base dir");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("CLAUDE_CONFIG_DIR") && msg.contains("HOME"),
            "{msg}"
        );
    }

    #[test]
    fn list_sessions_returns_empty_when_projects_dir_missing() {
        let config = TempDir::new().expect("tempdir");
        let sessions = adapter(&config).list_sessions(None, true).expect("list");
        assert!(sessions.is_empty());
    }

    #[test]
    fn list_sessions_filters_by_cwd_unless_all_dirs_and_sorts_newest_first() {
        let config = TempDir::new().expect("tempdir");
        let work = TempDir::new().expect("work dir");
        let other = TempDir::new().expect("other dir");
        let a = work.path();
        let b = other.path();

        write_session(
            config.path(),
            "p-a",
            "aaaa-old",
            &user_line("aaaa-old", a, "old task"),
            300,
        );
        write_session(
            config.path(),
            "p-a",
            "aaaa-new",
            &user_line("aaaa-new", a, "new task"),
            10,
        );
        write_session(
            config.path(),
            "p-b",
            "bbbb",
            &user_line("bbbb", b, "other task"),
            100,
        );

        let scoped = adapter(&config)
            .list_sessions(Some(a), false)
            .expect("scoped");
        let ids: Vec<&str> = scoped.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, vec!["aaaa-new", "aaaa-old"]);

        let all = adapter(&config).list_sessions(Some(a), true).expect("all");
        let ids: Vec<&str> = all.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, vec!["aaaa-new", "bbbb", "aaaa-old"]);
    }

    #[test]
    fn list_sessions_reports_summary_fields_from_fixture() {
        let config = TempDir::new().expect("tempdir");
        let path = write_session(config.path(), "p-fixture", FIXTURE_ID, FIXTURE, 5);

        let sessions = adapter(&config).list_sessions(None, true).expect("list");
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.harness, "claude");
        assert_eq!(s.session_id, FIXTURE_ID);
        assert_eq!(s.title, "Server health work");
        assert_eq!(s.cwd, Some(PathBuf::from("/tmp/relai-fixture/project")));
        assert_eq!(s.git_branch.as_deref(), Some("feat/health"));
        assert_eq!(s.turn_count, 2);
        assert_eq!(s.source_path, path);
    }

    #[test]
    fn list_sessions_skips_files_without_conversation_turns() {
        let config = TempDir::new().expect("tempdir");
        let cwd = Path::new("/tmp/relai-fixture/project");
        write_session(
            config.path(),
            "p",
            "real",
            &user_line("real", cwd, "task"),
            1,
        );
        let sidechain_only = r#"{"type":"user","isSidechain":true,"message":{"content":"side"}}"#;
        write_session(config.path(), "p", "agent-side", sidechain_only, 2);
        write_session(config.path(), "p", "empty", "", 3);

        let sessions = adapter(&config).list_sessions(None, true).expect("list");
        let ids: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, vec!["real"]);
    }

    #[test]
    fn session_id_is_file_stem_even_when_events_carry_another_id() {
        let config = TempDir::new().expect("tempdir");
        let cwd = Path::new("/tmp/relai-fixture/project");
        write_session(
            config.path(),
            "p",
            "resumed",
            &user_line("older-id", cwd, "task"),
            1,
        );

        let adapter = adapter(&config);
        let listed = adapter.list_sessions(None, true).expect("list");
        assert_eq!(listed[0].session_id, "resumed");
        let extracted = adapter
            .extract_session(&listed[0].session_id)
            .expect("extract");
        assert_eq!(extracted.summary.session_id, "resumed");
    }

    #[cfg(unix)]
    #[test]
    fn list_sessions_warns_and_skips_unreadable_transcripts() {
        use std::os::unix::fs::PermissionsExt;

        let config = TempDir::new().expect("tempdir");
        let cwd = Path::new("/tmp/relai-fixture/project");
        write_session(config.path(), "p", "ok", &user_line("ok", cwd, "task"), 1);
        let locked = write_session(
            config.path(),
            "p",
            "locked",
            &user_line("locked", cwd, "x"),
            2,
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        if File::open(&locked).is_ok() {
            return;
        }

        let sessions = adapter(&config).list_sessions(None, true).expect("list");
        let ids: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, vec!["ok"]);
    }

    #[test]
    fn title_prefers_custom_title_json_over_events() {
        let config = TempDir::new().expect("tempdir");
        write_session(config.path(), "p", FIXTURE_ID, FIXTURE, 5);
        let meta_dir = config.path().join("projects/p").join(FIXTURE_ID);
        fs::create_dir_all(&meta_dir).expect("meta dir");
        fs::write(
            meta_dir.join("custom-title.json"),
            r#"{"title":"Pinned title"}"#,
        )
        .expect("write custom-title.json");

        let sessions = adapter(&config).list_sessions(None, true).expect("list");
        assert_eq!(sessions[0].title, "Pinned title");
    }

    #[test]
    fn title_falls_back_from_ai_title_to_first_prompt_to_session_id() {
        let config = TempDir::new().expect("tempdir");
        let cwd = Path::new("/tmp/relai-fixture/project");
        let ai = format!(
            "{}\n{}\n",
            user_line("s-ai", cwd, "first prompt"),
            r#"{"type":"ai-title","aiTitle":"Generated title","sessionId":"s-ai"}"#
        );
        let long_prompt = format!("Fix   the\nbug {}", "x".repeat(200));
        write_session(config.path(), "p", "s-ai", &ai, 1);
        write_session(
            config.path(),
            "p",
            "s-prompt",
            &user_line("s-prompt", cwd, &long_prompt),
            2,
        );
        write_session(
            config.path(),
            "p",
            "s-no-prompt",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
            3,
        );

        let sessions = adapter(&config).list_sessions(None, true).expect("list");
        let title = |id: &str| {
            sessions
                .iter()
                .find(|s| s.session_id == id)
                .map(|s| s.title.clone())
                .expect("session listed")
        };
        assert_eq!(title("s-ai"), "Generated title");
        let prompt_title = title("s-prompt");
        assert!(
            prompt_title.starts_with("Fix the bug xxx"),
            "{prompt_title}"
        );
        assert!(prompt_title.ends_with('…'), "{prompt_title}");
        assert_eq!(prompt_title.chars().count(), TITLE_MAX_CHARS + 1);
        assert_eq!(title("s-no-prompt"), "s-no-prompt");
    }

    #[test]
    fn extract_session_keeps_conversation_and_compact_tool_actions() {
        let config = TempDir::new().expect("tempdir");
        write_session(config.path(), "p", FIXTURE_ID, FIXTURE, 5);

        let session = adapter(&config)
            .extract_session(FIXTURE_ID)
            .expect("extract");
        let turns = &session.turns;
        assert_eq!(turns.len(), 4, "{turns:#?}");

        assert_eq!(turns[0].role, Role::User);
        assert_eq!(turns[0].text, "Add a health check endpoint to the server");
        assert!(turns[0].timestamp.is_some());

        assert_eq!(turns[1].role, Role::Assistant);
        assert_eq!(
            turns[1].text,
            "I'll read the server first.\n\nAdded the endpoint."
        );
        let tools: Vec<(&str, Option<&str>, bool)> = turns[1]
            .tools
            .iter()
            .map(|t| (t.name.as_str(), t.target.as_deref(), t.is_error))
            .collect();
        assert_eq!(
            tools,
            vec![
                (
                    "Read",
                    Some("/tmp/relai-fixture/project/src/server.rs"),
                    false
                ),
                ("Bash", Some("cargo test"), true),
                (
                    "Edit",
                    Some("/tmp/relai-fixture/project/src/server.rs"),
                    false
                ),
                (
                    "Write",
                    Some("/tmp/relai-fixture/project/src/health.rs"),
                    false
                ),
                (
                    "MultiEdit",
                    Some("/tmp/relai-fixture/project/src/lib.rs"),
                    false
                ),
            ]
        );
        assert_eq!(
            turns[1].tools[1].summary.as_deref(),
            Some("error[E0425]: cannot find value `port`")
        );

        assert_eq!(turns[2].role, Role::User);
        assert_eq!(turns[2].text, "Now add a test");
        assert_eq!(turns[3].text, "Done.");
        assert_eq!(session.summary.turn_count, 2);
    }

    #[test]
    fn extract_session_drops_tool_output_thinking_meta_sidechain_and_internal_events() {
        let config = TempDir::new().expect("tempdir");
        write_session(config.path(), "p", FIXTURE_ID, FIXTURE, 5);

        let session = adapter(&config)
            .extract_session(FIXTURE_ID)
            .expect("extract");
        let dump = serde_json::to_string(&session.turns).expect("serialize turns");
        for leaked in [
            "HUGE",
            "Private reasoning",
            "Meta caveat",
            "Sidechain",
            "attachment that must be skipped",
            "truncated by a cra",
        ] {
            assert!(
                !dump.contains(leaked),
                "leaked {leaked:?} into turns: {dump}"
            );
        }
    }

    #[test]
    fn extract_session_matches_unique_prefix_and_rejects_ambiguous_or_missing() {
        let config = TempDir::new().expect("tempdir");
        let cwd = Path::new("/tmp/relai-fixture/project");
        write_session(
            config.path(),
            "p1",
            "abc-111",
            &user_line("abc-111", cwd, "one"),
            1,
        );
        write_session(
            config.path(),
            "p2",
            "abc-222",
            &user_line("abc-222", cwd, "two"),
            2,
        );
        write_session(
            config.path(),
            "p2",
            "abc",
            &user_line("abc", cwd, "exact"),
            3,
        );

        let adapter = adapter(&config);
        assert_eq!(
            adapter
                .extract_session("abc-1")
                .expect("prefix")
                .summary
                .session_id,
            "abc-111"
        );
        assert_eq!(
            adapter.extract_session("abc").expect("exact wins").turns[0].text,
            "exact"
        );

        let ambiguous = format!(
            "{:#}",
            adapter.extract_session("abc-").expect_err("ambiguous")
        );
        assert!(
            ambiguous.contains("abc-111") && ambiguous.contains("abc-222"),
            "{ambiguous}"
        );

        let missing = format!("{:#}", adapter.extract_session("zzz").expect_err("missing"));
        assert!(missing.contains("zzz"), "{missing}");

        let empty = format!("{:#}", adapter.extract_session("  ").expect_err("empty id"));
        assert!(empty.contains("session id"), "{empty}");
    }

    #[test]
    fn launch_summarize_and_skill_dir_match_claude_cli() {
        let adapter = ClaudeAdapter::new();
        assert_eq!(adapter.name(), "claude");
        assert_eq!(adapter.display_name(), "Claude Code");
        assert_eq!(
            adapter.default_skill_dir(Path::new("/home/alice")),
            PathBuf::from("/home/alice/.claude/skills/handoff")
        );
        assert_eq!(
            adapter.build_launch_command("Read /tmp/h.md"),
            vec!["claude", "--", "Read /tmp/h.md"]
        );
        assert_eq!(
            adapter.build_summarize_command("Summarize"),
            vec!["claude", "-p", "--model", "haiku", "Summarize"]
        );
    }

    #[test]
    fn is_available_when_config_dir_exists() {
        let config = TempDir::new().expect("tempdir");
        assert!(adapter(&config).is_available());
    }
}
