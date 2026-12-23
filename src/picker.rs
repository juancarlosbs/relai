//! Interactive session picker: `fzf` when it is on `PATH`, otherwise a
//! numbered prompt. Callers make sure a terminal is attached.

use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Local;

use crate::models::SessionSummary;
use crate::paths;
use crate::terminal;

/// fzf exits 1 when nothing matches and 130 on Esc / Ctrl+C.
const FZF_NO_MATCH: i32 = 1;
const FZF_CANCELLED: i32 = 130;

/// Lets the user pick one of `sessions`; `None` means they cancelled.
pub fn choose(sessions: &[SessionSummary]) -> Result<Option<&SessionSummary>> {
    match paths::find_in_path("fzf") {
        Some(fzf) => choose_with_fzf(&fzf, sessions),
        None => choose_numbered(sessions, &mut io::stdin().lock(), &mut io::stderr().lock()),
    }
}

/// `<index>\t[<harness>] <YYYY-MM-DD HH:MM> | <cwd or -> | <title>`. The
/// hidden index maps fzf's output back to the exact session.
pub fn row(index: usize, session: &SessionSummary) -> String {
    format!("{index}\t{}", display(session))
}

fn display(session: &SessionSummary) -> String {
    let cwd = session
        .cwd
        .as_ref()
        .map_or_else(|| "-".to_string(), |dir| dir.display().to_string());
    format!(
        "[{}] {} | {} | {}",
        terminal::sanitize(&session.harness),
        session
            .updated_at
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M"),
        terminal::sanitize(&cwd),
        terminal::sanitize(&session.title)
    )
}

pub fn session_for_line<'a>(
    line: &str,
    sessions: &'a [SessionSummary],
) -> Result<&'a SessionSummary> {
    line.split_once('\t')
        .and_then(|(index, _)| index.parse::<usize>().ok())
        .and_then(|index| sessions.get(index))
        .ok_or_else(|| anyhow!("fzf returned an unexpected line: {line:?}"))
}

pub fn choose_with_fzf<'a>(
    fzf: &Path,
    sessions: &'a [SessionSummary],
) -> Result<Option<&'a SessionSummary>> {
    let mut child = Command::new(fzf)
        .args([
            "--delimiter=\t",
            "--with-nth=2..",
            "--no-multi",
            "--no-sort",
            "--prompt=relai> ",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to start {}", fzf.display()))?;

    let rows: String = sessions
        .iter()
        .enumerate()
        .map(|(index, session)| row(index, session) + "\n")
        .collect();
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("fzf stdin was not piped"))?;
    let writer = thread::spawn(move || stdin.write_all(rows.as_bytes()));

    let mut selected = String::new();
    child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("fzf stdout was not piped"))?
        .read_to_string(&mut selected)
        .context("failed to read the fzf selection")?;
    let status = child.wait().context("failed to wait for fzf")?;
    match writer.join() {
        Ok(Ok(())) => {}
        // fzf may exit (cancel, early pick) before reading every row.
        Ok(Err(err)) if err.kind() == ErrorKind::BrokenPipe => {}
        Ok(Err(err)) => return Err(err).context("failed to send sessions to fzf"),
        Err(_) => bail!("the thread feeding fzf panicked"),
    }

    match status.code() {
        Some(0) => session_for_line(selected.trim_end_matches('\n'), sessions).map(Some),
        Some(FZF_NO_MATCH | FZF_CANCELLED) => Ok(None),
        _ => bail!("fzf failed ({status}); rerun with a session id from `relai list --all-dirs`"),
    }
}

/// Numbered list on `out`, choice read from `input`; empty input or EOF
/// cancels, anything else invalid asks again.
pub fn choose_numbered<'a>(
    sessions: &'a [SessionSummary],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<Option<&'a SessionSummary>> {
    for (index, session) in sessions.iter().enumerate() {
        writeln!(out, "{:>3}) {}", index + 1, display(session))
            .context("failed to show sessions")?;
    }
    loop {
        write!(
            out,
            "pick a session [1-{}], empty to cancel: ",
            sessions.len()
        )
        .and_then(|()| out.flush())
        .context("failed to show the prompt")?;
        let mut answer = String::new();
        if input
            .read_line(&mut answer)
            .context("failed to read the choice")?
            == 0
        {
            return Ok(None);
        }
        let answer = answer.trim();
        if answer.is_empty() {
            return Ok(None);
        }
        match answer
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| sessions.get(i))
        {
            Some(session) => return Ok(Some(session)),
            None => {
                writeln!(out, "{answer:?} is not a choice").context("failed to show the prompt")?
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use chrono::{Local, TimeZone, Utc};
    use tempfile::TempDir;

    use super::*;

    fn session(id: &str, cwd: Option<&str>, title: &str) -> SessionSummary {
        SessionSummary {
            harness: "claude".into(),
            session_id: id.into(),
            title: title.into(),
            cwd: cwd.map(PathBuf::from),
            git_branch: None,
            updated_at: Utc
                .with_ymd_and_hms(2026, 1, 2, 9, 30, 0)
                .single()
                .expect("time"),
            turn_count: 3,
            source_path: PathBuf::from("/x.jsonl"),
        }
    }

    fn fake_fzf(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fzf");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fzf");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    #[test]
    fn row_hides_index_in_first_field_and_sanitizes_display() {
        let local = Utc
            .with_ymd_and_hms(2026, 1, 2, 9, 30, 0)
            .single()
            .expect("time")
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M");
        assert_eq!(
            row(
                7,
                &session("abc", Some("/work\tdir"), "Fix\tthe\x1b[31m bug")
            ),
            format!("7\t[claude] {local} | /work dir | Fix the [31m bug")
        );
        assert_eq!(
            row(0, &session("abc", None, "t")),
            format!("0\t[claude] {local} | - | t")
        );
    }

    #[test]
    fn selected_line_maps_back_to_its_session() {
        let sessions = [session("a", None, "one"), session("b", None, "two")];
        let line = row(1, &sessions[1]);
        assert_eq!(
            session_for_line(&line, &sessions).expect("maps").session_id,
            "b"
        );
        assert!(session_for_line("9\tnope", &sessions).is_err());
        assert!(session_for_line("garbage", &sessions).is_err());
    }

    #[test]
    fn fzf_selection_returns_chosen_session() {
        let dir = TempDir::new().expect("tempdir");
        let fzf = fake_fzf(dir.path(), "sed -n 2p");
        let sessions = [session("a", None, "one"), session("b", None, "two")];
        let picked = choose_with_fzf(&fzf, &sessions).expect("fzf ran");
        assert_eq!(picked.map(|s| s.session_id.as_str()), Some("b"));
    }

    #[test]
    fn fzf_cancel_or_no_match_returns_none_even_with_unread_input() {
        let dir = TempDir::new().expect("tempdir");
        let many: Vec<SessionSummary> = (0..5_000)
            .map(|i| {
                session(
                    &format!("s{i}"),
                    Some("/a/long/working/directory/path"),
                    "a title long enough to overflow the pipe buffer",
                )
            })
            .collect();
        for code in ["130", "1"] {
            let fzf = fake_fzf(dir.path(), &format!("exit {code}"));
            assert!(
                choose_with_fzf(&fzf, &many)
                    .expect("cancel is not an error")
                    .is_none(),
                "exit {code}"
            );
        }
        let fzf = fake_fzf(dir.path(), "cat >/dev/null; exit 2");
        let err = choose_with_fzf(&fzf, &many).expect_err("fzf failure");
        assert!(format!("{err:#}").contains("fzf"), "{err:#}");
    }

    #[test]
    fn numbered_prompt_accepts_choice_reprompts_on_invalid_and_cancels_on_empty() {
        let sessions = [session("a", Some("/w"), "one"), session("b", None, "two")];

        let mut shown = Vec::new();
        let picked =
            choose_numbered(&sessions, &mut Cursor::new("x\n9\n2\n"), &mut shown).expect("picked");
        assert_eq!(picked.map(|s| s.session_id.as_str()), Some("b"));
        let shown = String::from_utf8(shown).expect("utf8");
        assert!(
            shown.contains("  1) [claude] ") && shown.contains("| /w | one"),
            "{shown}"
        );
        assert_eq!(shown.matches("not a choice").count(), 2, "{shown}");

        for input in ["\n", ""] {
            let picked = choose_numbered(&sessions, &mut Cursor::new(input), &mut Vec::new())
                .expect("cancel");
            assert!(picked.is_none(), "{input:?}");
        }
    }
}
