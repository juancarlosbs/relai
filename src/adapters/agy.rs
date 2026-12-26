//! Antigravity (`agy`) adapter: reads the read-only SQLite conversation index
//! and the per-conversation `transcript.jsonl` logs under `brain/<id>/`.

use std::collections::{HashSet, VecDeque};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use super::HarnessAdapter;
use super::transcript::{
    TurnLog, canonical, error_marker, modified_at, non_empty_str, read_jsonl_events, rfc3339_field,
    select_session,
};
use crate::models::{ExtractedSession, SessionSummary, ToolAction};
use crate::paths;

const NAME: &str = "agy";
const HARNESS: &str = "Antigravity";
const INDEX_DB: &str = "conversation_summaries.db";
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const FILE_TOOLS: [&str; 3] = ["read_file", "write_file", "edit_file"];

static USER_REQUEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<USER_REQUEST>(.*?)</USER_REQUEST>").expect("valid USER_REQUEST pattern")
});
static METADATA_WRAPPERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)<ADDITIONAL_METADATA>.*?</ADDITIONAL_METADATA>|<USER_SETTINGS_CHANGE>.*?</USER_SETTINGS_CHANGE>",
    )
    .expect("valid metadata pattern")
});

/// Reads Antigravity sessions from disk, without spending model quota.
#[derive(Debug, Default)]
pub struct AgyAdapter {
    home_override: Option<PathBuf>,
}

impl AgyAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses `dir` as the Antigravity data directory, bypassing `AGY_HOME` and
    /// `~/.gemini/antigravity-cli`.
    pub fn with_home(dir: PathBuf) -> Self {
        Self {
            home_override: Some(dir),
        }
    }

    fn agy_home(&self) -> Result<PathBuf> {
        let env_dir = env::var("AGY_HOME").ok();
        let home = paths::home_dir().ok();
        resolve_agy_home(
            self.home_override.as_deref(),
            env_dir.as_deref(),
            home.as_deref(),
        )
    }
}

/// Resolves the Antigravity data directory: explicit override, then
/// `AGY_HOME`, then `~/.gemini/antigravity-cli`.
pub fn resolve_agy_home(
    override_dir: Option<&Path>,
    env_dir: Option<&str>,
    home: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    if let Some(dir) = env_dir.filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = home.filter(|h| !h.as_os_str().is_empty()).ok_or_else(|| {
        anyhow!("could not determine Antigravity data directory: neither AGY_HOME nor HOME is set")
    })?;
    Ok(home.join(".gemini").join("antigravity-cli"))
}

impl HarnessAdapter for AgyAdapter {
    fn name(&self) -> &'static str {
        NAME
    }

    fn display_name(&self) -> &'static str {
        HARNESS
    }

    fn default_skill_dir(&self, home: &Path) -> PathBuf {
        home.join(".gemini")
            .join("config")
            .join("skills")
            .join("handoff")
    }

    fn is_available(&self) -> bool {
        paths::find_in_path(NAME).is_some() || self.agy_home().is_ok_and(|dir| dir.is_dir())
    }

    /// Sessions come from the index, plus `brain/` transcripts the index does
    /// not know yet. Transcripts carry no workspace, so those unindexed
    /// sessions (and every session when the index is unusable) have no `cwd`
    /// and only appear when `all_dirs` is set.
    fn list_sessions(&self, cwd: Option<&Path>, all_dirs: bool) -> Result<Vec<SessionSummary>> {
        let home = self.agy_home()?;
        let brain = home.join("brain");
        let index = load_index(&home).unwrap_or_default();
        let indexed: HashSet<&str> = index.iter().map(|row| row.id.as_str()).collect();

        let mut candidates = Vec::new();
        for row in index.iter().filter(|row| row.is_top_level_conversation()) {
            candidates.extend(listable(&brain, &row.id, Some(row)));
        }
        for dir in session_dirs(&brain)? {
            let id = dir_name(&dir);
            if !indexed.contains(id) {
                candidates.extend(listable(&brain, id, None).filter(|(s, _)| s.turn_count > 0));
            }
        }

        let wanted_cwd = cwd.filter(|_| !all_dirs).map(canonical);
        let mut sessions: Vec<SessionSummary> = candidates
            .into_iter()
            .filter(|(_, workspaces)| {
                wanted_cwd
                    .as_ref()
                    .is_none_or(|wanted| workspaces.iter().any(|w| canonical(w) == *wanted))
            })
            .map(|(summary, _)| summary)
            .collect();
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        Ok(sessions)
    }

    fn extract_session(&self, session_id: &str) -> Result<ExtractedSession> {
        let home = self.agy_home()?;
        let brain = home.join("brain");
        let index = load_index(&home).unwrap_or_default();
        let hidden: HashSet<&str> = index
            .iter()
            .filter(|row| !row.is_top_level_conversation())
            .map(|row| row.id.as_str())
            .collect();
        let wanted = session_id.trim();
        let candidates = session_dirs(&brain)?
            .into_iter()
            .filter(|dir| dir_name(dir) == wanted || !hidden.contains(dir_name(dir)))
            .collect();
        let dir = select_session(HARNESS, session_id, candidates, dir_name, &brain)?;
        let id = dir_name(&dir);
        let row = index.iter().find(|row| row.id == id);

        let transcript = parse_transcript(&transcript_path(&brain, id))?;
        Ok(ExtractedSession {
            summary: summarize(&brain, id, row, &transcript)?,
            turns: transcript.log.turns,
            artifacts: markdown_artifacts(&dir)?,
        })
    }

    fn build_launch_command(&self, bootstrap_prompt: &str) -> Vec<String> {
        [NAME, "--prompt-interactive", bootstrap_prompt]
            .map(str::to_string)
            .to_vec()
    }

    fn build_summarize_command(&self, prompt: &str) -> Vec<String> {
        [NAME, "-p", "--model", "flash", prompt]
            .map(str::to_string)
            .to_vec()
    }
}

#[derive(Debug)]
struct IndexRow {
    id: String,
    title: String,
    step_count: i64,
    parent_id: String,
    workspaces: Vec<PathBuf>,
    updated_at: Option<DateTime<Utc>>,
}

impl IndexRow {
    fn is_top_level_conversation(&self) -> bool {
        self.parent_id.is_empty() && self.step_count > 0
    }
}

/// Reads every row of the conversation index, or `None` when the index is
/// absent or unusable so callers fall back to scanning `brain/`.
fn load_index(home: &Path) -> Option<Vec<IndexRow>> {
    let db = home.join(INDEX_DB);
    if !db.exists() {
        return None;
    }
    match read_index(&db) {
        Ok(rows) => Some(rows),
        Err(err) => {
            eprintln!(
                "warning: {err:#}; scanning {} instead",
                home.join("brain").display()
            );
            None
        }
    }
}

/// Reads the index without ever writing next to it. While agy runs, the
/// database has a `-wal` file and a plain read-only connection sees its latest
/// commits. When agy is closed the `-wal`/`-shm` files are gone, and a
/// read-only connection would create them, so the file is opened immutable.
fn read_index(db: &Path) -> Result<Vec<IndexRow>> {
    let context = || format!("failed to read Antigravity index {}", db.display());
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let conn = if wal.exists() {
        Connection::open_with_flags(db, flags)
    } else {
        Connection::open_with_flags(
            sqlite_immutable_uri(db)?,
            flags | OpenFlags::SQLITE_OPEN_URI,
        )
    }
    .with_context(context)?;
    query_index(&conn).with_context(context)
}

fn query_index(conn: &Connection) -> Result<Vec<IndexRow>> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let mut stmt = conn.prepare(
        "SELECT conversation_id, title, step_count, parent_conversation_id, workspace_uris, last_modified_time FROM conversation_summaries",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut index = Vec::new();
    for row in rows {
        let (id, title, step_count, parent_id, uris, modified) = row?;
        index.push(IndexRow {
            workspaces: decode_workspace_uris(&id, uris.as_deref().unwrap_or_default()),
            updated_at: modified.as_deref().and_then(parse_index_time),
            title: title.unwrap_or_default().trim().to_string(),
            step_count: step_count.unwrap_or_default(),
            parent_id: parent_id.unwrap_or_default(),
            id,
        });
    }
    Ok(index)
}

fn sqlite_immutable_uri(db: &Path) -> Result<String> {
    let path = db.to_str().ok_or_else(|| {
        anyhow!(
            "Antigravity index path is not valid UTF-8: {}",
            db.display()
        )
    })?;
    let mut uri = String::from("file:");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?immutable=1");
    Ok(uri)
}

fn parse_index_time(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f%:z")
        .or_else(|_| DateTime::parse_from_rfc3339(raw))
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn decode_workspace_uris(id: &str, raw: &str) -> Vec<PathBuf> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<String>>(raw) {
        Ok(uris) => uris.iter().filter_map(|uri| decode_file_uri(uri)).collect(),
        Err(err) => {
            eprintln!(
                "warning: ignoring malformed workspace_uris of Antigravity session {id}: {err}"
            );
            Vec::new()
        }
    }
}

fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = rest.get(i + 1..i + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).ok().map(PathBuf::from)
}

/// Builds a listing entry, warning and skipping sessions whose transcript
/// exists but cannot be read.
fn listable(
    brain: &Path,
    id: &str,
    row: Option<&IndexRow>,
) -> Option<(SessionSummary, Vec<PathBuf>)> {
    let path = transcript_path(brain, id);
    let transcript = if path.exists() {
        match parse_transcript(&path) {
            Ok(transcript) => transcript,
            Err(err) => {
                eprintln!("warning: skipping Antigravity session: {err:#}");
                return None;
            }
        }
    } else {
        Transcript::default()
    };
    match summarize(brain, id, row, &transcript) {
        Ok(summary) => Some((
            summary,
            row.map(|r| r.workspaces.clone()).unwrap_or_default(),
        )),
        Err(err) => {
            eprintln!("warning: skipping Antigravity session {id}: {err:#}");
            None
        }
    }
}

fn summarize(
    brain: &Path,
    id: &str,
    row: Option<&IndexRow>,
    transcript: &Transcript,
) -> Result<SessionSummary> {
    let path = transcript_path(brain, id);
    let transcript_time = if path.exists() {
        Some(modified_at(&path)?)
    } else {
        None
    };
    let updated_at = transcript_time
        .max(row.and_then(|r| r.updated_at))
        .ok_or_else(|| {
            anyhow!("Antigravity session {id} has neither a transcript nor an index timestamp")
        })?;
    let title = row
        .map(|r| r.title.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| transcript.log.first_prompt_title())
        .unwrap_or_else(|| id.to_string());

    Ok(SessionSummary {
        harness: NAME.to_string(),
        session_id: id.to_string(),
        title,
        cwd: row.and_then(|r| r.workspaces.first().cloned()),
        git_branch: None,
        updated_at,
        turn_count: transcript.log.user_turn_count(),
        source_path: path,
    })
}

fn transcript_path(brain: &Path, id: &str) -> PathBuf {
    brain
        .join(id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl")
}

fn session_dirs(brain: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(brain) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to read Antigravity brain directory {}",
                    brain.display()
                )
            });
        }
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let dir = entry
            .with_context(|| format!("failed to read entry in {}", brain.display()))?
            .path();
        if transcript_path(brain, dir_name(&dir)).is_file() {
            dirs.push(dir);
        }
    }
    Ok(dirs)
}

fn markdown_artifacts(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = fs::read_dir(dir).with_context(|| {
        format!(
            "failed to read Antigravity session directory {}",
            dir.display()
        )
    })?;
    let mut artifacts = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("failed to read entry in {}", dir.display()))?
            .path();
        if path.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            artifacts.push(path);
        }
    }
    artifacts.sort();
    Ok(artifacts)
}

fn dir_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}

#[derive(Debug, Default)]
struct Transcript {
    log: TurnLog,
    pending_results: VecDeque<Option<(usize, usize)>>,
}

impl Transcript {
    fn apply(&mut self, event: &Value) {
        let timestamp = rfc3339_field(event, "created_at");
        match event["type"].as_str() {
            Some("USER_INPUT") => {
                self.pending_results.clear();
                let content = event["content"].as_str().unwrap_or_default();
                self.log.push_user(&user_request(content), timestamp);
            }
            Some("PLANNER_RESPONSE") => self.apply_planner(event, timestamp),
            Some("GENERIC") => {
                let slot = self.pending_results.pop_front().flatten();
                if let (Some(position), Some(marker)) = (slot, generic_error(event)) {
                    let action = self.log.tool_mut(position);
                    action.is_error = true;
                    action.summary = Some(marker);
                }
            }
            _ => {}
        }
    }

    /// Antigravity logs one `GENERIC` result per tool call, in call order, so
    /// each call reserves a slot that the next `GENERIC` fills.
    fn apply_planner(&mut self, event: &Value, timestamp: Option<DateTime<Utc>>) {
        let calls = event["tool_calls"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut tools = Vec::new();
        let slots: Vec<Option<usize>> = calls
            .iter()
            .map(|call| {
                tool_action(call).map(|action| {
                    tools.push(action);
                    tools.len() - 1
                })
            })
            .collect();
        let texts: Vec<&str> = event["content"].as_str().into_iter().collect();
        let positions = self.log.push_assistant(&texts, tools, timestamp);
        self.pending_results.clear();
        self.pending_results
            .extend(slots.into_iter().map(|slot| slot.map(|i| positions[i])));
    }
}

fn parse_transcript(path: &Path) -> Result<Transcript> {
    let mut transcript = Transcript::default();
    read_jsonl_events(path, HARNESS, |event| transcript.apply(event))?;
    Ok(transcript)
}

fn user_request(content: &str) -> String {
    let requests: Vec<&str> = USER_REQUEST
        .captures_iter(content)
        .filter_map(|c| c.get(1))
        .map(|m| m.as_str().trim())
        .collect();
    if requests.is_empty() {
        METADATA_WRAPPERS
            .replace_all(content, "")
            .trim()
            .to_string()
    } else {
        requests.join("\n\n")
    }
}

fn tool_action(call: &Value) -> Option<ToolAction> {
    let name = call["name"].as_str()?;
    let args = &call["args"];
    let (target, summary) = if FILE_TOOLS.contains(&name) {
        (tool_arg(args, "Path"), None)
    } else if name == "run_command" {
        (tool_arg(args, "CommandLine"), tool_arg(args, "toolSummary"))
    } else {
        return None;
    };
    Some(ToolAction {
        name: name.to_string(),
        target,
        summary,
        is_error: false,
    })
}

fn tool_arg(args: &Value, key: &str) -> Option<String> {
    let value = unquote_arg(args[key].as_str()?);
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Antigravity stores tool arguments JSON-encoded a second time
/// (`"\"/path\""`); decode those, leaving plain values untouched.
fn unquote_arg(raw: &str) -> String {
    if raw.starts_with('"')
        && let Ok(decoded) = serde_json::from_str::<String>(raw)
    {
        return decoded;
    }
    raw.to_string()
}

fn generic_error(event: &Value) -> Option<String> {
    if let Some(error) = non_empty_str(event, "error") {
        return Some(error_marker(&error));
    }
    match event["exit_code"].as_i64() {
        Some(code) if code != 0 => Some(format!("exit code {code}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use rusqlite::{Connection, params};
    use tempfile::TempDir;

    use super::*;
    use crate::models::Role;

    const FIXTURE: &str = include_str!("../../tests/fixtures/agy_sample_transcript.jsonl");
    const MAIN: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const SUBAGENT: &str = "aaaaaaaa-0000-4000-8000-000000000002";
    const NO_STEPS: &str = "aaaaaaaa-0000-4000-8000-000000000003";
    const UNINDEXED: &str = "bbbbbbbb-0000-4000-8000-000000000004";
    const INDEX_ONLY: &str = "cccccccc-0000-4000-8000-000000000005";

    const REAL_SCHEMA: &str = r#"CREATE TABLE `conversation_summaries` (`conversation_id` text,`title` text NOT NULL DEFAULT "",`preview` text NOT NULL DEFAULT "",`step_count` integer NOT NULL DEFAULT 0,`last_modified_time` datetime NOT NULL,`workspace_uris` text NOT NULL,`status` text NOT NULL DEFAULT "",`source` text NOT NULL DEFAULT "",`project_id` text NOT NULL DEFAULT "",`agent_name` text NOT NULL DEFAULT "",`parent_conversation_id` text NOT NULL DEFAULT "",`nesting_depth` integer NOT NULL DEFAULT 0,`battle_id` text NOT NULL DEFAULT "",`winning_conversation_id` text NOT NULL DEFAULT "",`not_fully_idle` numeric NOT NULL DEFAULT false,`killed` numeric NOT NULL DEFAULT false,`last_user_input_time` datetime NOT NULL,`last_user_input_step_index` integer NOT NULL DEFAULT -1,`app_data_dir` text NOT NULL DEFAULT "",`raw_summary` blob,`group_id` text NOT NULL DEFAULT "",PRIMARY KEY (`conversation_id`));"#;

    struct Fixture {
        home: TempDir,
        workspace: TempDir,
    }

    impl Fixture {
        fn adapter(&self) -> AgyAdapter {
            AgyAdapter::with_home(self.home.path().to_path_buf())
        }

        fn brain(&self, id: &str) -> PathBuf {
            self.home.path().join("brain").join(id)
        }

        fn db(&self) -> PathBuf {
            self.home.path().join("conversation_summaries.db")
        }
    }

    fn workspace_uri(path: &Path) -> String {
        format!("file://{}", path.display()).replace(' ', "%20")
    }

    fn write_transcript(home: &Path, id: &str, body: &str, age_secs: u64) {
        let logs = home.join("brain").join(id).join(".system_generated/logs");
        fs::create_dir_all(&logs).expect("create logs dir");
        let path = logs.join("transcript.jsonl");
        fs::write(&path, body).expect("write transcript");
        let mtime = SystemTime::now() - Duration::from_secs(age_secs);
        File::options()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_modified(mtime))
            .expect("set mtime");
    }

    fn user_input(text: &str) -> String {
        serde_json::json!({"type": "USER_INPUT", "created_at": "2026-01-02T10:00:00Z", "content": text})
            .to_string()
    }

    fn create_db(path: &Path, rows: &[(&str, &str, i64, &str, &str, &str)]) {
        let conn = Connection::open(path).expect("create db");
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("enable WAL");
        conn.execute_batch(REAL_SCHEMA).expect("create schema");
        for (id, title, steps, parent, uris, modified) in rows {
            conn.execute(
                "INSERT INTO conversation_summaries (conversation_id, title, step_count, parent_conversation_id, workspace_uris, last_modified_time, last_user_input_time) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![id, title, steps, parent, uris, modified],
            )
            .expect("insert row");
        }
    }

    fn fixture() -> Fixture {
        let home = TempDir::new().expect("agy home");
        let workspace = tempfile::Builder::new()
            .prefix("work dir ")
            .tempdir()
            .expect("workspace with space");
        let uris = format!("[\"{}\"]", workspace_uri(workspace.path()));

        create_db(
            &home.path().join("conversation_summaries.db"),
            &[
                (
                    MAIN,
                    "Retry work",
                    12,
                    "",
                    &uris,
                    "2026-01-02 10:05:00.123456+00:00",
                ),
                (
                    SUBAGENT,
                    "Sub task",
                    4,
                    MAIN,
                    &uris,
                    "2026-01-02 10:06:00+00:00",
                ),
                (NO_STEPS, "Empty", 0, "", &uris, "2026-01-02 10:07:00+00:00"),
                (
                    INDEX_ONLY,
                    "Indexed only",
                    3,
                    "",
                    "",
                    "2000-01-01 00:00:00+00:00",
                ),
            ],
        );
        write_transcript(home.path(), MAIN, FIXTURE, 300);
        write_transcript(home.path(), SUBAGENT, &user_input("sub prompt"), 10);
        write_transcript(home.path(), UNINDEXED, &user_input("Brand new session"), 5);
        Fixture { home, workspace }
    }

    fn ids(sessions: &[SessionSummary]) -> Vec<&str> {
        sessions.iter().map(|s| s.session_id.as_str()).collect()
    }

    #[test]
    fn agy_home_prefers_override_then_env_then_default() {
        let home = Some(Path::new("/home/alice"));
        assert_eq!(
            resolve_agy_home(Some(Path::new("/override")), Some("/env"), home).expect("override"),
            PathBuf::from("/override")
        );
        assert_eq!(
            resolve_agy_home(None, Some("/env/agy"), home).expect("env"),
            PathBuf::from("/env/agy")
        );
        assert_eq!(
            resolve_agy_home(None, Some(""), home).expect("default"),
            PathBuf::from("/home/alice/.gemini/antigravity-cli")
        );
        let err = format!(
            "{:#}",
            resolve_agy_home(None, None, None).expect_err("nothing set")
        );
        assert!(err.contains("AGY_HOME") && err.contains("HOME"), "{err}");
    }

    #[test]
    fn list_sessions_reads_wal_index_without_wal_files_and_never_writes_next_to_it() {
        let fx = fixture();
        let wal = fx.db().with_extension("db-wal");
        let shm = fx.db().with_extension("db-shm");
        assert!(
            !wal.exists() && !shm.exists(),
            "fixture must mimic a closed agy"
        );

        let sessions = fx.adapter().list_sessions(None, true).expect("list");
        assert_eq!(ids(&sessions), vec![UNINDEXED, MAIN, INDEX_ONLY]);
        assert!(
            !wal.exists() && !shm.exists(),
            "listing must not create WAL files"
        );

        let main = &sessions[1];
        assert_eq!(main.harness, "agy");
        assert_eq!(main.title, "Retry work");
        assert_eq!(main.cwd.as_deref(), Some(fx.workspace.path()));
        assert_eq!(main.turn_count, 2);
        assert_eq!(
            main.source_path,
            fx.brain(MAIN)
                .join(".system_generated/logs/transcript.jsonl")
        );

        assert_eq!(sessions[0].title, "Brand new session");
        assert_eq!(sessions[0].cwd, None);
        assert_eq!(sessions[2].title, "Indexed only");
        assert_eq!(sessions[2].turn_count, 0);
        assert_eq!(
            sessions[2].updated_at.to_rfc3339(),
            "2000-01-01T00:00:00+00:00"
        );
    }

    #[test]
    fn list_sessions_sees_rows_still_in_the_wal_while_agy_runs() {
        let fx = fixture();
        let writer = Connection::open(fx.db()).expect("agy writer");
        writer
            .pragma_update(None, "wal_autocheckpoint", 0)
            .expect("disable checkpoints");
        writer
            .execute(
                "UPDATE conversation_summaries SET title = 'Live title' WHERE conversation_id = ?1",
                params![MAIN],
            )
            .expect("live update");
        assert!(
            fx.db().with_extension("db-wal").exists(),
            "writer keeps a WAL"
        );

        let sessions = fx.adapter().list_sessions(None, true).expect("list");
        let main = sessions
            .iter()
            .find(|s| s.session_id == MAIN)
            .expect("main");
        assert_eq!(main.title, "Live title");
        drop(writer);
    }

    #[test]
    fn list_sessions_filters_by_workspace_unless_all_dirs() {
        let fx = fixture();
        let scoped = fx
            .adapter()
            .list_sessions(Some(fx.workspace.path()), false)
            .expect("scoped");
        assert_eq!(ids(&scoped), vec![MAIN]);

        let elsewhere = TempDir::new().expect("other dir");
        let none = fx
            .adapter()
            .list_sessions(Some(elsewhere.path()), false)
            .expect("other");
        assert!(none.is_empty());
    }

    #[test]
    fn list_sessions_falls_back_to_brain_scan_when_index_missing() {
        let fx = fixture();
        fs::remove_file(fx.db()).expect("remove db");

        let sessions = fx.adapter().list_sessions(None, true).expect("list");
        assert_eq!(ids(&sessions), vec![UNINDEXED, SUBAGENT, MAIN]);
        let main = sessions
            .iter()
            .find(|s| s.session_id == MAIN)
            .expect("main listed");
        assert_eq!(main.title, "Add retry logic to the fetcher");
    }

    #[test]
    fn list_sessions_falls_back_to_brain_scan_when_index_unreadable() {
        let fx = fixture();
        fs::write(fx.db(), b"not a sqlite database").expect("corrupt db");

        let sessions = fx.adapter().list_sessions(None, true).expect("list");
        assert!(ids(&sessions).contains(&MAIN), "{:?}", ids(&sessions));
    }

    #[test]
    fn list_sessions_returns_empty_when_home_is_empty() {
        let home = TempDir::new().expect("empty home");
        let sessions = AgyAdapter::with_home(home.path().to_path_buf())
            .list_sessions(None, true)
            .expect("list");
        assert!(sessions.is_empty());
    }

    #[test]
    fn extract_session_keeps_requests_answers_and_compact_tool_actions() {
        let fx = fixture();
        let session = fx.adapter().extract_session(MAIN).expect("extract");
        let turns = &session.turns;
        assert_eq!(turns.len(), 4, "{turns:#?}");

        assert_eq!(turns[0].role, Role::User);
        assert_eq!(turns[0].text, "Add retry logic to the fetcher");
        assert!(turns[0].timestamp.is_some());

        assert_eq!(turns[1].role, Role::Assistant);
        assert_eq!(
            turns[1].text,
            "Let me look at the fetcher.\n\nRetry logic added."
        );
        let tools: Vec<(&str, Option<&str>, bool, Option<&str>)> = turns[1]
            .tools
            .iter()
            .map(|t| {
                (
                    t.name.as_str(),
                    t.target.as_deref(),
                    t.is_error,
                    t.summary.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            tools,
            vec![
                (
                    "read_file",
                    Some("/tmp/agy-fixture/project/src/fetch.rs"),
                    false,
                    None
                ),
                (
                    "run_command",
                    Some("cargo test"),
                    true,
                    Some("test failed: 2 errors")
                ),
                (
                    "edit_file",
                    Some("/tmp/agy-fixture/project/src/fetch.rs"),
                    false,
                    None
                ),
                (
                    "write_file",
                    Some("/tmp/agy-fixture/project/src/retry.rs"),
                    true,
                    Some("exit code 1")
                ),
            ]
        );

        assert_eq!(turns[2].text, "Also add a backoff test");
        assert_eq!(turns[3].text, "Done.");
        assert_eq!(session.summary.title, "Retry work");
        assert_eq!(session.summary.turn_count, 2);
    }

    #[test]
    fn extract_session_drops_metadata_thinking_system_and_tool_output() {
        let fx = fixture();
        let session = fx.adapter().extract_session(MAIN).expect("extract");
        let dump = serde_json::to_string(&session.turns).expect("serialize");
        for leaked in [
            "must be stripped",
            "Private thoughts",
            "System notice",
            "HUGE",
            "synthetic transient error",
            "truncated by a cra",
            "ADDITIONAL_METADATA",
        ] {
            assert!(!dump.contains(leaked), "leaked {leaked:?}: {dump}");
        }
    }

    #[test]
    fn extract_session_lists_top_level_markdown_artifacts_only() {
        let fx = fixture();
        let dir = fx.brain(MAIN);
        for (rel, body) in [
            ("plan.md", "plan"),
            ("notes.MD", "notes"),
            ("image.png", "png"),
            ("scratch/draft.md", "draft"),
            (".user_uploaded/upload.md", "upload"),
            (".system_generated/internal.md", "internal"),
        ] {
            let path = dir.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, body).expect("write artifact");
        }

        let session = fx.adapter().extract_session(MAIN).expect("extract");
        assert_eq!(
            session.artifacts,
            vec![dir.join("notes.MD"), dir.join("plan.md")]
        );
    }

    #[test]
    fn extract_session_matches_unique_prefix_and_rejects_ambiguous_or_missing() {
        let fx = fixture();
        let sibling = "aaaaaaaa-9999-4000-8000-000000000009";
        write_transcript(fx.home.path(), sibling, &user_input("sibling"), 1);
        let adapter = fx.adapter();
        assert_eq!(
            adapter
                .extract_session("bbbb")
                .expect("prefix")
                .summary
                .session_id,
            UNINDEXED
        );

        let ambiguous = format!(
            "{:#}",
            adapter.extract_session("aaaaaaaa").expect_err("ambiguous")
        );
        assert!(
            ambiguous.contains(MAIN) && ambiguous.contains(sibling),
            "{ambiguous}"
        );
        assert!(
            !ambiguous.contains(SUBAGENT),
            "hidden subagent offered: {ambiguous}"
        );
        let hidden = adapter
            .extract_session("aaaaaaaa-0000")
            .expect("subagent hidden");
        assert_eq!(hidden.summary.session_id, MAIN);
        let exact = adapter.extract_session(SUBAGENT).expect("exact subagent");
        assert_eq!(exact.summary.session_id, SUBAGENT);

        let missing = format!(
            "{:#}",
            adapter.extract_session("zzzz").expect_err("missing")
        );
        assert!(missing.contains("zzzz"), "{missing}");
    }

    #[test]
    fn file_uri_decoding_handles_percent_escapes_and_rejects_others() {
        assert_eq!(
            decode_file_uri("file:///Users/alice/my%20project"),
            Some(PathBuf::from("/Users/alice/my project"))
        );
        assert_eq!(
            decode_file_uri("file://localhost/tmp/a%C3%A7%C3%A3o"),
            Some(PathBuf::from("/tmp/ação"))
        );
        assert_eq!(decode_file_uri("https://example.com/x"), None);
        assert_eq!(decode_file_uri("file:///bad%zz"), None);
        assert_eq!(decode_file_uri("file:///bad%FF"), None);
    }

    #[test]
    fn tool_args_are_unquoted_only_when_double_serialized() {
        assert_eq!(unquote_arg("\"/tmp/a b\""), "/tmp/a b");
        assert_eq!(unquote_arg("plain"), "plain");
        assert_eq!(unquote_arg("\"unterminated"), "\"unterminated");
    }

    #[test]
    fn launch_summarize_and_skill_dir_match_agy_cli() {
        let adapter = AgyAdapter::new();
        assert_eq!(adapter.name(), "agy");
        assert_eq!(adapter.display_name(), "Antigravity");
        assert_eq!(
            adapter.default_skill_dir(Path::new("/home/alice")),
            PathBuf::from("/home/alice/.gemini/config/skills/handoff")
        );
        assert_eq!(
            adapter.build_launch_command("Read /tmp/h.md"),
            vec!["agy", "--prompt-interactive", "Read /tmp/h.md"]
        );
        assert_eq!(
            adapter.build_summarize_command("Summarize"),
            vec!["agy", "-p", "--model", "flash", "Summarize"]
        );
    }
}
