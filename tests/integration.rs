use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

struct Env {
    root: TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Self {
            root: TempDir::new().expect("tempdir"),
        };
        for dir in ["bin", "home", "project", "elsewhere"] {
            fs::create_dir_all(env.path(dir)).expect("create env dir");
        }
        env
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_relai"))
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", self.path("home"))
            .env("PATH", self.path("bin"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("AGY_HOME", self.path("agy"))
            .env("RELAI_STATE_DIR", self.path("state"))
            .output()
            .expect("run relai")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.path("project"), args)
    }

    fn handoffs(&self) -> PathBuf {
        self.path("state/handoffs")
    }

    fn add_claude_session(&self, id: &str, cwd: &Path, prompt: &str, age_secs: u64) {
        let dir = self.path("claude/projects/p");
        fs::create_dir_all(&dir).expect("project dir");
        let line = serde_json::json!({
            "type": "user",
            "sessionId": id,
            "cwd": cwd,
            "timestamp": "2026-01-02T10:00:00Z",
            "message": {"role": "user", "content": prompt},
        });
        let answer = serde_json::json!({
            "type": "assistant",
            "sessionId": id,
            "timestamp": "2026-01-02T10:00:05Z",
            "message": {"role": "assistant", "content": [{"type": "text", "text": format!("answer to {prompt}")}]},
        });
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(&path, format!("{line}\n{answer}\n")).expect("write session");
        set_age(&path, age_secs);
    }
}

fn set_age(path: &Path, age_secs: u64) {
    File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(SystemTime::now() - Duration::from_secs(age_secs)))
        .expect("set mtime");
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_ok(output: &Output) {
    assert!(
        output.status.success(),
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

fn assert_fails_with(output: &Output, needle: &str) {
    assert_eq!(output.status.code(), Some(1), "stdout:\n{}", stdout(output));
    assert!(
        stderr(output).lines().any(|l| l.starts_with("error: ")),
        "{}",
        stderr(output)
    );
    assert!(stderr(output).contains(needle), "{}", stderr(output));
}

#[test]
fn every_subcommand_has_help() {
    let env = Env::new();
    for (sub, needle) in [
        ("adapters", "adapters"),
        ("list", "--all-dirs"),
        ("export", "--no-redact"),
        ("clean", "--older-than-days"),
    ] {
        let out = env.run(&[sub, "--help"]);
        assert_ok(&out);
        assert!(
            stdout(&out).contains(needle),
            "{sub} --help:\n{}",
            stdout(&out)
        );
    }
}

#[test]
fn adapters_reports_availability_per_harness() {
    let env = Env::new();
    let out = env.run(&["adapters"]);
    assert_ok(&out);
    let text = stdout(&out);
    let line = |name: &str| {
        text.lines()
            .find(|l| l.starts_with(name))
            .unwrap_or_else(|| panic!("no {name} row:\n{text}"))
            .to_string()
    };
    assert!(line("agy").ends_with("not found"), "{text}");
    assert!(line("claude").ends_with("not found"), "{text}");

    fs::create_dir_all(env.path("claude")).expect("claude dir");
    let text = stdout(&env.run(&["adapters"]));
    let claude = text
        .lines()
        .find(|l| l.starts_with("claude"))
        .expect("claude row");
    assert!(
        claude.contains("Claude Code") && claude.ends_with("available"),
        "{text}"
    );
}

#[test]
fn list_scopes_to_cwd_unless_all_dirs_and_respects_limit() {
    let env = Env::new();
    env.add_claude_session("aaaa-here-new", &env.path("project"), "here newer", 10);
    env.add_claude_session("aaaa-here-old", &env.path("project"), "here older", 100);
    env.add_claude_session(
        "bbbb-elsewhere",
        &env.path("elsewhere"),
        "other project",
        50,
    );

    let scoped = env.run(&["list"]);
    assert_ok(&scoped);
    let text = stdout(&scoped);
    assert!(
        text.contains("aaaa-here-new") && text.contains("aaaa-here-old"),
        "{text}"
    );
    assert!(!text.contains("bbbb-elsewhere"), "{text}");
    assert!(
        text.find("aaaa-here-new") < text.find("aaaa-here-old"),
        "newest first:\n{text}"
    );

    let all = stdout(&env.run(&["list", "--all-dirs", "--from", "claude"]));
    assert!(all.contains("bbbb-elsewhere"), "{all}");

    let limited = stdout(&env.run(&["list", "--all-dirs", "--limit", "1"]));
    assert!(
        limited.contains("aaaa-here-new") && !limited.contains("bbbb"),
        "{limited}"
    );
}

#[test]
fn list_strips_terminal_control_sequences_from_titles() {
    let env = Env::new();
    env.add_claude_session(
        "gggg-session",
        &env.path("project"),
        "\u{1b}]0;pwned\u{7}evil\u{1b}[2Jtitle",
        5,
    );
    let out = env.run(&["list"]);
    assert_ok(&out);
    let text = stdout(&out);
    assert!(
        !text.chars().any(|c| c.is_control() && c != '\n'),
        "{text:?}"
    );
    assert!(text.contains("pwned evil [2Jtitle"), "{text:?}");
}

#[test]
fn list_without_sessions_explains_how_to_widen_the_search() {
    let env = Env::new();
    let out = env.run(&["list"]);
    assert_ok(&out);
    assert!(stdout(&out).is_empty(), "{}", stdout(&out));
    assert!(stderr(&out).contains("--all-dirs"), "{}", stderr(&out));
}

#[test]
fn list_fails_when_every_adapter_fails() {
    let env = Env::new();
    let out = Command::new(env!("CARGO_BIN_EXE_relai"))
        .arg("list")
        .current_dir(env.path("project"))
        .env_clear()
        .env("PATH", env.path("bin"))
        .output()
        .expect("run relai");
    assert_fails_with(&out, "every adapter failed");
}

#[test]
fn unknown_adapter_fails_listing_valid_names() {
    let env = Env::new();
    let out = env.run(&["list", "--from", "codex"]);
    assert_fails_with(&out, "agy, claude");
}

#[cfg(unix)]
#[test]
fn export_writes_private_handoff_and_prints_only_its_path() {
    use std::os::unix::fs::PermissionsExt;

    let env = Env::new();
    env.add_claude_session(
        "cccc-1234-session",
        &env.path("project"),
        "Add a health endpoint",
        5,
    );

    let out = env.run(&["export", "--from", "claude"]);
    assert_ok(&out);
    let printed = stdout(&out);
    assert_eq!(printed.lines().count(), 1, "{printed}");
    let path = PathBuf::from(printed.trim());
    assert_eq!(path.parent(), Some(env.handoffs().as_path()));
    let mode = |p: &Path| fs::metadata(p).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&env.handoffs()), 0o700);

    let doc = fs::read_to_string(&path).expect("read handoff");
    assert!(
        doc.starts_with("# Session Handoff (claude -> agy)"),
        "{doc}"
    );
    assert!(
        doc.contains("Add a health endpoint") && doc.contains("cccc-1234-session"),
        "{doc}"
    );
}

#[test]
fn export_accepts_id_prefix_target_output_path_and_budget() {
    let env = Env::new();
    env.add_claude_session(
        "dddd-5678-session",
        &env.path("elsewhere"),
        &"long prompt ".repeat(50),
        5,
    );
    let output = env.path("out/handoff.md");
    fs::create_dir_all(output.parent().expect("parent")).expect("out dir");

    let out = env.run(&[
        "export",
        "--from",
        "claude",
        "dddd",
        "--to",
        "claude",
        "--max-chars",
        "200",
        "-o",
        output.to_str().expect("utf8"),
    ]);
    assert_ok(&out);
    assert_eq!(PathBuf::from(stdout(&out).trim()), output);
    let doc = fs::read_to_string(&output).expect("read");
    assert!(
        doc.starts_with("# Session Handoff (claude -> claude)"),
        "{doc}"
    );
    let transcript = doc
        .split("## Conversation Transcript\n\n")
        .nth(1)
        .expect("transcript");
    assert!(
        transcript.chars().count() <= 200,
        "{}",
        transcript.chars().count()
    );
}

#[test]
fn export_redacts_unless_no_redact() {
    let env = Env::new();
    let secret = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
    env.add_claude_session(
        "eeee-session",
        &env.path("project"),
        &format!("use {secret}"),
        5,
    );

    let redacted = env.run(&["export", "--from", "claude"]);
    assert_ok(&redacted);
    let doc = fs::read_to_string(stdout(&redacted).trim()).expect("read");
    assert!(!doc.contains(secret) && doc.contains("[REDACTED]"), "{doc}");

    let raw = env.run(&["export", "--from", "claude", "--no-redact", "-o", "raw.md"]);
    assert_ok(&raw);
    assert!(
        fs::read_to_string(env.path("project/raw.md"))
            .expect("read")
            .contains(secret)
    );
}

#[test]
fn export_without_matching_session_fails_with_hint() {
    let env = Env::new();
    env.add_claude_session("ffff-session", &env.path("elsewhere"), "elsewhere", 5);
    assert_fails_with(&env.run(&["export", "--from", "claude"]), "--all-dirs");
    assert_fails_with(&env.run(&["export", "--from", "claude", "zzzz"]), "zzzz");
}

#[test]
fn clean_removes_only_old_handoffs_and_dry_run_keeps_them() {
    let env = Env::new();
    let dir = env.handoffs();
    fs::create_dir_all(&dir).expect("handoffs dir");
    for (name, age_days) in [("old.md", 40), ("new.md", 1), ("notes.txt", 40)] {
        let path = dir.join(name);
        fs::write(&path, "x").expect("write");
        set_age(&path, age_days * 86_400);
    }

    let dry = env.run(&["clean", "--dry-run"]);
    assert_ok(&dry);
    assert!(
        stdout(&dry).contains("would remove") && stdout(&dry).contains("old.md"),
        "{}",
        stdout(&dry)
    );
    assert!(!stdout(&dry).contains("new.md"), "{}", stdout(&dry));
    assert!(dir.join("old.md").exists(), "dry run must not delete");

    let real = env.run(&["clean"]);
    assert_ok(&real);
    assert!(!dir.join("old.md").exists());
    assert!(dir.join("new.md").exists() && dir.join("notes.txt").exists());

    let none = env.run(&["clean", "--older-than-days", "5"]);
    assert_ok(&none);
    assert!(stdout(&none).is_empty(), "{}", stdout(&none));
}

#[test]
fn clean_without_state_dir_is_a_no_op() {
    let env = Env::new();
    let out = env.run(&["clean"]);
    assert_ok(&out);
    assert!(stderr(&out).contains("no handoffs"), "{}", stderr(&out));
}

#[cfg(unix)]
fn write_fake_binary(env: &Env, name: &str, record: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let path = env.path("bin").join(name);
    let script = format!(
        "#!/bin/sh\npwd > '{rec}'\nfor arg in \"$@\"; do printf '%s\\n---\\n' \"$arg\" >> '{rec}'; done\n",
        rec = record.display()
    );
    fs::write(&path, script).expect("write fake binary");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn dry_run_field(text: &str, field: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{field}: ")))
        .unwrap_or_else(|| panic!("no {field} line:\n{text}"))
        .to_string()
}

#[test]
fn from_dry_run_writes_handoff_and_shows_safe_launch_in_session_cwd() {
    let env = Env::new();
    env.add_claude_session(
        "hhhh-session",
        &env.path("project"),
        "SECRET TRANSCRIPT TEXT",
        5,
    );

    let out = env.run_in(
        &env.path("elsewhere"),
        &["from", "claude", "--all-dirs", "--dry-run"],
    );
    assert_ok(&out);
    let text = stdout(&out);
    assert_eq!(
        PathBuf::from(dry_run_field(&text, "cwd")),
        env.path("project")
    );
    let handoff = PathBuf::from(dry_run_field(&text, "handoff"));
    assert_eq!(handoff.parent(), Some(env.handoffs().as_path()));
    assert!(handoff.is_file(), "dry run still writes the handoff");
    let command = dry_run_field(&text, "command");
    assert!(
        command.starts_with("agy --prompt-interactive '"),
        "{command}"
    );
    assert!(
        command.contains(&handoff.display().to_string()),
        "{command}"
    );
    assert!(command.contains("wait for my confirmation"), "{command}");
    assert!(
        !command.contains("SECRET TRANSCRIPT TEXT"),
        "transcript leaked into argv: {command}"
    );
}

#[test]
fn from_auto_extra_prompt_and_no_cd_change_the_plan() {
    let env = Env::new();
    env.add_claude_session("iiii-session", &env.path("project"), "goal", 5);

    let out = env.run_in(
        &env.path("elsewhere"),
        &[
            "from",
            "claude",
            "iiii",
            "--to",
            "claude",
            "--no-cd",
            "--auto",
            "--extra-prompt",
            "Run tests first.",
            "--dry-run",
        ],
    );
    assert_ok(&out);
    let text = stdout(&out);
    assert_eq!(
        PathBuf::from(dry_run_field(&text, "cwd")),
        env.path("elsewhere").canonicalize().expect("canonical")
    );
    let command = dry_run_field(&text, "command");
    assert!(command.starts_with("claude -- '"), "{command}");
    assert!(
        command.contains("Resume the pending work immediately")
            && command.contains("Run tests first."),
        "{command}"
    );
}

#[test]
fn from_fails_with_hint_when_recorded_cwd_is_gone() {
    let env = Env::new();
    env.add_claude_session("jjjj-session", &env.path("deleted-project"), "goal", 5);
    let out = env.run(&["from", "claude", "jjjj", "--dry-run"]);
    assert_fails_with(&out, "--no-cd");
    assert!(
        !env.handoffs().exists(),
        "failed launch must not leave a handoff behind"
    );
}

#[test]
fn omarchy_launcher_errors_cleanly_when_absent() {
    let env = Env::new();
    env.add_claude_session("kkkk-session", &env.path("project"), "goal", 5);
    let out = env.run(&["from", "claude", "--launcher", "omarchy", "--dry-run"]);
    assert_fails_with(&out, "omarchy-agent");
}

#[cfg(unix)]
#[test]
fn omarchy_launcher_via_flag_or_env_builds_omarchy_command() {
    let env = Env::new();
    env.add_claude_session("llll-session", &env.path("project"), "goal", 5);
    write_fake_binary(&env, "omarchy-agent", &env.path("omarchy-record"));

    let flag = stdout(&env.run(&["from", "claude", "--launcher", "omarchy", "--dry-run"]));
    assert!(
        dry_run_field(&flag, "command")
            .starts_with("omarchy-agent --inline --agent agy --prompt '"),
        "{flag}"
    );

    let out = Command::new(env!("CARGO_BIN_EXE_relai"))
        .args(["from", "claude", "--dry-run"])
        .current_dir(env.path("project"))
        .env_clear()
        .env("HOME", env.path("home"))
        .env("PATH", env.path("bin"))
        .env("CLAUDE_CONFIG_DIR", env.path("claude"))
        .env("AGY_HOME", env.path("agy"))
        .env("RELAI_STATE_DIR", env.path("state"))
        .env("RELAI_LAUNCHER", "omarchy")
        .output()
        .expect("run relai");
    assert_ok(&out);
    assert!(
        dry_run_field(&stdout(&out), "command").starts_with("omarchy-agent "),
        "{}",
        stdout(&out)
    );
}

#[test]
fn open_dry_run_uses_given_handoff_target_and_cwd() {
    let env = Env::new();
    let handoff = env.path("project/notes.md");
    fs::write(&handoff, "# handoff").expect("write handoff");

    let out = env.run(&[
        "open",
        "notes.md",
        "--to",
        "agy",
        "--cwd",
        env.path("elsewhere").to_str().expect("utf8"),
        "--dry-run",
    ]);
    assert_ok(&out);
    let text = stdout(&out);
    assert_eq!(
        PathBuf::from(dry_run_field(&text, "cwd")),
        env.path("elsewhere").canonicalize().expect("canonical")
    );
    assert_eq!(
        PathBuf::from(dry_run_field(&text, "handoff")),
        handoff.canonicalize().expect("canonical")
    );
    assert!(
        dry_run_field(&text, "command").starts_with("agy --prompt-interactive '"),
        "{text}"
    );

    assert_fails_with(
        &env.run(&["open", "missing.md", "--to", "agy", "--dry-run"]),
        "missing.md",
    );
}

#[cfg(unix)]
#[test]
fn from_execs_target_harness_in_session_cwd_with_only_the_bootstrap_prompt() {
    let env = Env::new();
    env.add_claude_session(
        "mmmm-session",
        &env.path("project"),
        "SECRET TRANSCRIPT TEXT",
        5,
    );
    let record = env.path("agy-record");
    write_fake_binary(&env, "agy", &record);

    let out = env.run_in(&env.path("elsewhere"), &["from", "claude", "--all-dirs"]);
    assert_ok(&out);
    let recorded = fs::read_to_string(&record).expect("fake agy ran");
    let (pwd, args) = recorded.split_once('\n').expect("pwd line");
    assert_eq!(
        PathBuf::from(pwd).canonicalize().expect("pwd"),
        env.path("project").canonicalize().expect("project")
    );
    let args: Vec<&str> = args.split("\n---\n").filter(|a| !a.is_empty()).collect();
    assert_eq!(args.len(), 2, "{args:?}");
    assert_eq!(args[0], "--prompt-interactive");
    assert!(
        args[1].contains("wait for my confirmation") && !args[1].contains("SECRET TRANSCRIPT TEXT"),
        "{}",
        args[1]
    );
}

#[test]
fn pick_without_a_terminal_fails_fast_pointing_at_list() {
    let env = Env::new();
    env.add_claude_session("nnnn-session", &env.path("project"), "goal", 5);
    for args in [
        &["export", "--from", "claude", "-p"][..],
        &["from", "claude", "--pick", "--dry-run"][..],
    ] {
        let out = env.run(args);
        assert_fails_with(&out, "relai list --all-dirs");
        assert!(
            stderr(&out).contains("interactive terminal"),
            "{}",
            stderr(&out)
        );
    }
    assert!(
        !env.handoffs().exists(),
        "no handoff without a picked session"
    );
}

#[test]
fn pick_conflicts_with_an_explicit_session_id() {
    let env = Env::new();
    let out = env.run(&["export", "--from", "claude", "-p", "abcd"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("cannot be used with"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn missing_cwd_session_without_a_terminal_points_at_list() {
    let env = Env::new();
    env.add_claude_session("oooo-session", &env.path("elsewhere"), "goal", 5);
    assert_fails_with(
        &env.run(&["export", "--from", "claude"]),
        "relai list --all-dirs",
    );
}

#[cfg(unix)]
fn write_fake_summarizer(env: &Env, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    let path = env.path("bin").join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake summarizer");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
}

#[cfg(unix)]
#[test]
fn summarize_prepends_target_model_summary_fed_through_stdin() {
    let env = Env::new();
    env.add_claude_session(
        "pppp-session",
        &env.path("project"),
        "SECRET TRANSCRIPT TEXT",
        5,
    );
    let stdin_copy = env.path("summarizer-stdin");
    let args_copy = env.path("summarizer-args");
    write_fake_summarizer(
        &env,
        "agy",
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\n/bin/cat > '{}'\nprintf -- '- **Objective:** ship it ghp_%s\\n' 0123456789abcdefghijklmnopqrstuvwxyz",
            args_copy.display(),
            stdin_copy.display()
        ),
    );

    let out = env.run(&["export", "--from", "claude", "--summarize"]);
    assert_ok(&out);
    let handoff = fs::read_to_string(stdout(&out).trim()).expect("read handoff");
    let summary = handoff
        .find("## Executive Summary")
        .expect("summary section");
    let workspace = handoff
        .find("## Workspace & Git State")
        .expect("workspace section");
    assert!(
        handoff.starts_with("# Session Handoff") && summary < workspace,
        "{handoff}"
    );
    assert!(handoff.contains("> - **Objective:** ship it"), "{handoff}");
    assert!(
        !handoff.contains("ghp_0123456789"),
        "summary must be redacted: {handoff}"
    );

    let fed = fs::read_to_string(&stdin_copy).expect("summarizer stdin");
    assert!(
        fed.starts_with("# Session Handoff") && fed.contains("SECRET TRANSCRIPT TEXT"),
        "{fed}"
    );
    let args = fs::read_to_string(&args_copy).expect("summarizer args");
    assert!(args.starts_with("-p\n--model\nflash\n"), "{args}");
    assert!(
        !args.contains("SECRET TRANSCRIPT TEXT"),
        "transcript leaked into argv: {args}"
    );
}

#[cfg(unix)]
#[test]
fn summarize_failure_or_missing_binary_keeps_the_deterministic_handoff() {
    let env = Env::new();
    env.add_claude_session("qqqq-session", &env.path("project"), "goal", 5);
    let assert_fallback = |out: &Output| {
        assert_ok(out);
        let err = stderr(out);
        let warnings = err.lines().filter(|l| l.contains("--summarize")).count();
        assert_eq!(warnings, 1, "{err}");
        let handoff = fs::read_to_string(stdout(out).trim()).expect("read handoff");
        assert!(
            handoff.contains("## Workspace & Git State")
                && !handoff.contains("## Executive Summary"),
            "{handoff}"
        );
    };

    assert_fallback(&env.run(&["export", "--from", "claude", "--summarize"]));
    write_fake_summarizer(
        &env,
        "agy",
        "/bin/cat >/dev/null; echo 'quota exceeded' >&2; exit 3",
    );
    let out = env.run(&["export", "--from", "claude", "--summarize"]);
    assert_fallback(&out);
    assert!(stderr(&out).contains("quota exceeded"), "{}", stderr(&out));
    write_fake_summarizer(&env, "agy", "/bin/cat >/dev/null");
    assert_fallback(&env.run(&["export", "--from", "claude", "--summarize"]));
}

#[cfg(unix)]
#[test]
fn from_summarize_uses_the_launch_target() {
    let env = Env::new();
    env.add_claude_session("rrrr-session", &env.path("project"), "goal", 5);
    write_fake_summarizer(
        &env,
        "claude",
        "/bin/cat >/dev/null; echo '- **Next Step:** test'",
    );
    let out = env.run(&[
        "from",
        "claude",
        "--to",
        "claude",
        "--summarize",
        "--dry-run",
    ]);
    assert_ok(&out);
    let handoff = PathBuf::from(dry_run_field(&stdout(&out), "handoff"));
    let text = fs::read_to_string(handoff).expect("read handoff");
    assert!(
        text.contains("## Executive Summary\n\n> - **Next Step:** test"),
        "{text}"
    );
}

#[cfg(unix)]
mod install_skill {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    const SKILL: &str = include_str!("../skills/handoff/SKILL.md");

    fn canonical(env: &Env) -> PathBuf {
        env.path("home").join(".agents/skills/handoff")
    }

    fn claude_dir(env: &Env) -> PathBuf {
        env.path("home").join(".claude/skills/handoff")
    }

    fn agy_dir(env: &Env) -> PathBuf {
        env.path("home").join(".gemini/config/skills/handoff")
    }

    #[test]
    fn install_skill_symlinks_every_adapter_to_the_canonical_copy() {
        let env = Env::new();
        assert_ok(&env.run(&["install-skill"]));
        assert_eq!(
            fs::read_to_string(canonical(&env).join("SKILL.md")).expect("canonical"),
            SKILL
        );
        for dir in [claude_dir(&env), agy_dir(&env)] {
            assert_eq!(
                fs::read_link(&dir).expect("symlink"),
                canonical(&env),
                "{}",
                dir.display()
            );
            assert_eq!(
                fs::read_to_string(dir.join("SKILL.md")).expect("via link"),
                SKILL
            );
        }

        let again = env.run(&["install-skill"]);
        assert_ok(&again);
        assert_eq!(
            stdout(&again)
                .lines()
                .filter(|l| l.starts_with("unchanged"))
                .count(),
            3,
            "{}",
            stdout(&again)
        );
    }

    #[test]
    fn install_skill_copy_mode_respects_targets() {
        let env = Env::new();
        assert_ok(&env.run(&["install-skill", "--mode", "copy", "--targets", "claude"]));
        let installed = claude_dir(&env);
        assert!(
            !fs::symlink_metadata(&installed)
                .expect("dir")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(installed.join("SKILL.md")).expect("copy"),
            SKILL
        );
        assert!(
            fs::symlink_metadata(agy_dir(&env)).is_err(),
            "agy not selected"
        );
        assert_ok(&env.run(&["install-skill", "--mode", "copy", "--targets", "claude"]));

        assert_ok(&env.run(&["install-skill", "--targets", "claude"]));
        assert_eq!(
            fs::read_link(&installed).expect("pristine copy swapped for a link"),
            canonical(&env)
        );
    }

    #[test]
    fn install_skill_refuses_to_overwrite_modified_files_without_force() {
        let env = Env::new();
        let edited = claude_dir(&env).join("SKILL.md");
        fs::create_dir_all(claude_dir(&env)).expect("mkdir");
        fs::write(&edited, "my own handoff skill").expect("write");

        let out = env.run(&["install-skill"]);
        assert_fails_with(&out, "--force");
        assert!(
            stderr(&out).contains(&claude_dir(&env).display().to_string()),
            "{}",
            stderr(&out)
        );
        assert!(
            fs::symlink_metadata(canonical(&env)).is_err(),
            "nothing written on conflict"
        );
        assert_eq!(
            fs::read_to_string(&edited).expect("kept"),
            "my own handoff skill"
        );

        let out = env.run(&["install-skill", "--force"]);
        assert_ok(&out);
        assert_eq!(
            fs::read_link(claude_dir(&env)).expect("linked"),
            canonical(&env)
        );
        let backup = fs::read_dir(env.path("home").join(".claude/skills"))
            .expect("skills dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("handoff.relai-backup-"))
            })
            .expect("backup kept");
        assert_eq!(
            fs::read_to_string(backup.join("SKILL.md")).expect("backup"),
            "my own handoff skill"
        );
    }

    #[test]
    fn install_skill_treats_a_skills_dir_aliasing_the_canonical_one_as_installed() {
        let env = Env::new();
        let agents_skills = env.path("home").join(".agents/skills");
        fs::create_dir_all(&agents_skills).expect("mkdir");
        fs::create_dir_all(env.path("home").join(".claude")).expect("mkdir");
        std::os::unix::fs::symlink(&agents_skills, env.path("home").join(".claude/skills"))
            .expect("alias");

        for _ in 0..2 {
            assert_ok(&env.run(&["install-skill", "--targets", "claude"]));
            let meta = fs::symlink_metadata(canonical(&env)).expect("canonical kept");
            assert!(meta.is_dir(), "canonical must stay a real directory");
            assert_eq!(
                fs::read_to_string(canonical(&env).join("SKILL.md")).expect("canonical"),
                SKILL
            );
        }
    }

    #[test]
    fn install_skill_treats_a_symlinked_skill_file_as_a_conflict() {
        let env = Env::new();
        let outside = env.path("outside-target");
        fs::create_dir_all(claude_dir(&env)).expect("mkdir");
        std::os::unix::fs::symlink(&outside, claude_dir(&env).join("SKILL.md"))
            .expect("dangling link");
        assert_fails_with(
            &env.run(&["install-skill", "--mode", "copy", "--targets", "claude"]),
            "--force",
        );
        assert!(
            fs::symlink_metadata(&outside).is_err(),
            "must not write through the link"
        );
    }

    #[test]
    fn install_skill_dry_run_changes_nothing() {
        let env = Env::new();
        let out = env.run(&["install-skill", "--dry-run"]);
        assert_ok(&out);
        assert!(stdout(&out).contains("would create"), "{}", stdout(&out));
        assert!(fs::symlink_metadata(env.path("home").join(".agents")).is_err());
        assert!(fs::symlink_metadata(env.path("home").join(".claude")).is_err());
    }

    #[test]
    fn install_skill_rejects_unknown_targets() {
        let env = Env::new();
        assert_fails_with(&env.run(&["install-skill", "--targets", "nope"]), "nope");
    }

    #[test]
    fn install_skill_switches_from_symlink_to_copy_mode() {
        let env = Env::new();
        assert_ok(&env.run(&["install-skill"]));
        let claude = claude_dir(&env);
        assert!(
            fs::symlink_metadata(&claude)
                .expect("meta")
                .file_type()
                .is_symlink()
        );

        let switched = env.run(&["install-skill", "--mode", "copy", "--targets", "claude"]);
        assert_ok(&switched);
        let meta = fs::symlink_metadata(&claude).expect("meta after copy");
        assert!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "symlink should be replaced by real dir copy; stdout:\n{}",
            stdout(&switched)
        );
        assert_eq!(
            fs::read_to_string(claude.join("SKILL.md")).expect("read"),
            SKILL
        );
    }
}

#[cfg(unix)]
#[test]
fn clean_rejects_symlinked_handoffs_dir() {
    use std::os::unix::fs::symlink;

    let env = Env::new();
    let target = env.path("victim");
    fs::create_dir_all(&target).expect("victim dir");
    let victim_file = target.join("old.md");
    fs::write(&victim_file, "keep").expect("write");
    set_age(&victim_file, 40 * 86_400);

    let handoffs = env.handoffs();
    fs::create_dir_all(handoffs.parent().expect("parent")).expect("parent");
    symlink(&target, &handoffs).expect("symlink");

    assert_fails_with(&env.run(&["clean"]), "symlink");
    assert!(
        victim_file.exists(),
        "symlink target file must not be deleted"
    );
}
