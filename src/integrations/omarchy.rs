use std::env;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;

use crate::paths;

const ACCOUNT_HOME_BIN: &str = "omarchy-agent-account-home";
const AGENT_BIN: &str = "omarchy-agent";

pub fn claude_account_home() -> Option<PathBuf> {
    let path_env = env::var_os("PATH");
    claude_account_home_in_path(path_env.as_deref())
}

pub fn claude_account_home_in_path(path_env: Option<&OsStr>) -> Option<PathBuf> {
    let bin = paths::find_in_path_env(ACCOUNT_HOME_BIN, path_env)?;
    let output = Command::new(bin).arg("claude").output().ok()?;
    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8(output.stdout).ok()?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }

    Some(PathBuf::from(trimmed))
}

pub fn build_omarchy_launch_command(harness: &str, prompt: &str) -> Option<Vec<String>> {
    let path_env = env::var_os("PATH");
    build_omarchy_launch_command_in_path(harness, prompt, path_env.as_deref())
}

pub fn build_omarchy_launch_command_in_path(
    harness: &str,
    prompt: &str,
    path_env: Option<&OsStr>,
) -> Option<Vec<String>> {
    paths::find_in_path_env(AGENT_BIN, path_env)?;

    Some(vec![
        AGENT_BIN.to_string(),
        "--inline".to_string(),
        "--agent".to_string(),
        harness.to_string(),
        "--prompt".to_string(),
        prompt.to_string(),
    ])
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    use super::*;

    fn write_executable_script(dir: &TempDir, name: &str, body: &str) {
        let path = dir.path().join(name);
        fs::write(&path, body).expect("write fake binary");
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    }

    #[test]
    fn claude_account_home_returns_none_when_binary_absent() {
        let empty_dir = TempDir::new().expect("create temp dir");
        assert_eq!(
            claude_account_home_in_path(Some(empty_dir.path().as_os_str())),
            None
        );
        assert_eq!(claude_account_home_in_path(None), None);
    }

    #[cfg(unix)]
    #[test]
    fn claude_account_home_returns_trimmed_path_on_success() {
        let bin_dir = TempDir::new().expect("create temp dir");
        write_executable_script(
            &bin_dir,
            "omarchy-agent-account-home",
            "#!/bin/sh\nif [ \"$1\" = \"claude\" ]; then\n  printf '/home/alice/.claude-work\\n'\nelse\n  exit 1\nfi\n",
        );

        assert_eq!(
            claude_account_home_in_path(Some(bin_dir.path().as_os_str())),
            Some(PathBuf::from("/home/alice/.claude-work"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_account_home_returns_none_on_nonzero_exit_or_empty_output() {
        let failing_dir = TempDir::new().expect("create temp dir");
        write_executable_script(
            &failing_dir,
            "omarchy-agent-account-home",
            "#!/bin/sh\nexit 1\n",
        );
        assert_eq!(
            claude_account_home_in_path(Some(failing_dir.path().as_os_str())),
            None
        );

        let empty_out_dir = TempDir::new().expect("create temp dir");
        write_executable_script(
            &empty_out_dir,
            "omarchy-agent-account-home",
            "#!/bin/sh\nprintf '   \\n'\n",
        );
        assert_eq!(
            claude_account_home_in_path(Some(empty_out_dir.path().as_os_str())),
            None
        );
    }

    #[test]
    fn build_omarchy_launch_command_returns_none_when_binary_absent() {
        let empty_dir = TempDir::new().expect("create temp dir");
        assert_eq!(
            build_omarchy_launch_command_in_path(
                "claude",
                "Read handoff",
                Some(empty_dir.path().as_os_str())
            ),
            None
        );
        assert_eq!(
            build_omarchy_launch_command_in_path("claude", "Read handoff", None),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn build_omarchy_launch_command_returns_expected_argv_when_present() {
        let bin_dir = TempDir::new().expect("create temp dir");
        write_executable_script(&bin_dir, "omarchy-agent", "#!/bin/sh\nexit 0\n");

        assert_eq!(
            build_omarchy_launch_command_in_path(
                "agy",
                "Read /tmp/handoff.md",
                Some(bin_dir.path().as_os_str())
            ),
            Some(vec![
                "omarchy-agent".to_string(),
                "--inline".to_string(),
                "--agent".to_string(),
                "agy".to_string(),
                "--prompt".to_string(),
                "Read /tmp/handoff.md".to_string(),
            ])
        );
    }
}
