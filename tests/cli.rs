use std::process::Command;

use anyhow::Context;

fn relai_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_relai"))
}

#[test]
fn version_flag_prints_crate_name_and_version() {
    let output = relai_bin()
        .arg("--version")
        .output()
        .expect("failed to execute relai binary");

    assert!(
        output.status.success(),
        "expected exit 0, got {:?}; stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = format!("relai {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(stdout.trim(), expected);
}

#[test]
fn help_flag_prints_usage_and_description() {
    let output = relai_bin()
        .arg("--help")
        .output()
        .expect("failed to execute relai binary");

    assert!(
        output.status.success(),
        "expected exit 0, got {:?}; stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Usage: relai"),
        "expected Usage header in help output, got:\n{stdout}"
    );
    assert!(
        stdout.contains("--version"),
        "expected --version in help output, got:\n{stdout}"
    );
    assert!(
        stdout.contains("--help"),
        "expected --help in help output, got:\n{stdout}"
    );
}

#[test]
fn unknown_flag_exits_with_nonzero_status() {
    let output = relai_bin()
        .arg("--definitely-not-a-flag")
        .output()
        .expect("failed to execute relai binary");

    assert!(
        !output.status.success(),
        "expected non-zero exit for unknown flag"
    );
}

#[test]
fn format_error_renders_full_context_chain() {
    let err: anyhow::Result<()> = Err(anyhow::anyhow!("permission denied"))
        .context("failed to read transcript at /tmp/session.jsonl");
    let formatted = relai::format_error(&err.unwrap_err());
    assert_eq!(
        formatted,
        "error: failed to read transcript at /tmp/session.jsonl: permission denied"
    );
}
