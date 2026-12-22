use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
}

pub fn current_platform() -> Platform {
    #[cfg(target_os = "macos")]
    {
        Platform::MacOs
    }
    #[cfg(not(target_os = "macos"))]
    {
        Platform::Linux
    }
}

pub fn handoffs_dir() -> Result<PathBuf> {
    let relai_state_dir = env::var("RELAI_STATE_DIR").ok();
    let xdg_state_home = env::var("XDG_STATE_HOME").ok();
    let home = home_dir().ok();

    resolve_handoffs_dir(
        relai_state_dir.as_deref(),
        xdg_state_home.as_deref(),
        home.as_deref(),
        current_platform(),
    )
}

pub fn resolve_handoffs_dir(
    relai_state_dir: Option<&str>,
    xdg_state_home: Option<&str>,
    home: Option<&Path>,
    platform: Platform,
) -> Result<PathBuf> {
    if let Some(dir) = relai_state_dir.filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(dir).join("handoffs"));
    }

    if let Some(dir) = xdg_state_home.filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(dir).join("relai").join("handoffs"));
    }

    let home = home
        .filter(|h| !h.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "could not determine handoffs directory: neither RELAI_STATE_DIR, XDG_STATE_HOME, nor HOME is set"
            )
        })?;

    match platform {
        Platform::MacOs => Ok(home
            .join("Library")
            .join("Application Support")
            .join("relai")
            .join("handoffs")),
        Platform::Linux => Ok(home
            .join(".local")
            .join("state")
            .join("relai")
            .join("handoffs")),
    }
}

pub fn home_dir() -> Result<PathBuf> {
    let home = env::var("HOME").ok();
    resolve_home_dir(home.as_deref())
}

pub fn resolve_home_dir(home: Option<&str>) -> Result<PathBuf> {
    let home = home
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("HOME environment variable is not set or empty"))?;
    Ok(PathBuf::from(home))
}

pub fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_env = env::var_os("PATH");
    find_in_path_env(binary, path_env.as_deref())
}

pub fn find_in_path_env(binary: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    if binary.is_empty() {
        return None;
    }

    if binary.contains(std::path::MAIN_SEPARATOR) || binary.contains('/') {
        let candidate = PathBuf::from(binary);
        return is_executable_file(&candidate).then_some(candidate);
    }

    let path_env = path_env?;
    for dir in env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn handoffs_dir_prefers_relai_state_dir_over_all_others() {
        let dir = resolve_handoffs_dir(
            Some("/custom/relai-state"),
            Some("/xdg/state"),
            Some(Path::new("/Users/alice")),
            Platform::MacOs,
        )
        .expect("should resolve RELAI_STATE_DIR");

        assert_eq!(dir, PathBuf::from("/custom/relai-state/handoffs"));
    }

    #[test]
    fn handoffs_dir_skips_empty_relai_state_dir_and_uses_xdg_state_home() {
        let dir = resolve_handoffs_dir(
            Some(""),
            Some("/xdg/state"),
            Some(Path::new("/home/alice")),
            Platform::Linux,
        )
        .expect("should fall through to XDG_STATE_HOME");

        assert_eq!(dir, PathBuf::from("/xdg/state/relai/handoffs"));
    }

    #[test]
    fn handoffs_dir_uses_macos_application_support_when_env_unset() {
        let dir =
            resolve_handoffs_dir(None, None, Some(Path::new("/Users/alice")), Platform::MacOs)
                .expect("should resolve macOS default");

        assert_eq!(
            dir,
            PathBuf::from("/Users/alice/Library/Application Support/relai/handoffs")
        );
    }

    #[test]
    fn handoffs_dir_uses_linux_local_state_when_env_unset() {
        let dir = resolve_handoffs_dir(
            None,
            Some(""),
            Some(Path::new("/home/alice")),
            Platform::Linux,
        )
        .expect("should resolve Linux default");

        assert_eq!(
            dir,
            PathBuf::from("/home/alice/.local/state/relai/handoffs")
        );
    }

    #[test]
    fn handoffs_dir_errors_when_no_env_or_home_available() {
        let err = resolve_handoffs_dir(None, None, None, Platform::Linux)
            .expect_err("expected error when no base dir is available");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("RELAI_STATE_DIR") && msg.contains("HOME"),
            "expected actionable error message, got: {msg}"
        );
    }

    #[test]
    fn resolve_home_dir_handles_set_and_missing_values() {
        assert_eq!(
            resolve_home_dir(Some("/home/tester")).expect("valid HOME"),
            PathBuf::from("/home/tester")
        );
        assert!(resolve_home_dir(None).is_err());
        assert!(resolve_home_dir(Some("")).is_err());
    }

    #[test]
    fn find_in_path_env_locates_executable_and_ignores_non_executable_and_dirs() {
        let dir1 = TempDir::new().expect("create temp dir 1");
        let dir2 = TempDir::new().expect("create temp dir 2");

        // Non-executable file in dir1 with same name should be skipped.
        let non_exec = dir1.path().join("mytool");
        fs::write(&non_exec, "#!/bin/sh\n").expect("write non-exec file");
        #[cfg(unix)]
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

        // Directory with the same name in dir1 should be skipped.
        let subdir = dir1.path().join("adir");
        fs::create_dir(&subdir).expect("create subdir");

        // Executable file in dir2 should be found.
        let exec = dir2.path().join("mytool");
        fs::write(&exec, "#!/bin/sh\necho ok\n").expect("write exec file");
        #[cfg(unix)]
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).expect("chmod 0755");

        let joined = std::env::join_paths([dir1.path(), dir2.path()]).expect("join PATH");

        assert_eq!(find_in_path_env("mytool", Some(&joined)), Some(exec));
        assert_eq!(find_in_path_env("adir", Some(&joined)), None);
        assert_eq!(find_in_path_env("missing-tool", Some(&joined)), None);
        assert_eq!(find_in_path_env("", Some(&joined)), None);
        assert_eq!(find_in_path_env("mytool", None), None);
        assert_eq!(find_in_path_env("mytool", Some(&OsString::from(""))), None);
    }
}
