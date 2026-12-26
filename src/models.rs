use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub harness: String,
    pub session_id: String,
    pub title: String,
    pub cwd: Option<PathBuf>,
    pub git_branch: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub turn_count: usize,
    pub source_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAction {
    pub name: String,
    pub target: Option<String>,
    pub summary: Option<String>,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub role: Role,
    pub text: String,
    pub timestamp: Option<DateTime<Utc>>,
    pub tools: Vec<ToolAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedSession {
    pub summary: SessionSummary,
    pub turns: Vec<Turn>,
    pub artifacts: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BootstrapMode {
    #[default]
    Safe,
    Auto,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LauncherMode {
    #[default]
    Direct,
    Omarchy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffOptions {
    pub max_chars: usize,
    pub redact: bool,
    pub include_git: bool,
}

impl Default for HandoffOptions {
    fn default() -> Self {
        Self {
            max_chars: crate::handoff::DEFAULT_MAX_CHARS,
            redact: true,
            include_git: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::{TimeZone, Utc};

    use super::*;

    #[test]
    fn extracted_session_roundtrips_through_json() {
        let timestamp = Utc
            .with_ymd_and_hms(2026, 12, 21, 23, 0, 0)
            .single()
            .expect("valid UTC timestamp");

        let session = ExtractedSession {
            summary: SessionSummary {
                harness: "claude".to_string(),
                session_id: "sess-123".to_string(),
                title: "Bootstrap relai".to_string(),
                cwd: Some(PathBuf::from("/tmp/relai")),
                git_branch: Some("main".to_string()),
                updated_at: timestamp,
                turn_count: 2,
                source_path: PathBuf::from("/tmp/projects/relai/sess-123.jsonl"),
            },
            turns: vec![
                Turn {
                    role: Role::User,
                    text: "Setup cargo project".to_string(),
                    timestamp: Some(timestamp),
                    tools: vec![],
                },
                Turn {
                    role: Role::Assistant,
                    text: "Created Cargo.toml".to_string(),
                    timestamp: None,
                    tools: vec![ToolAction {
                        name: "write_file".to_string(),
                        target: Some("Cargo.toml".to_string()),
                        summary: Some("wrote manifest".to_string()),
                        is_error: false,
                    }],
                },
            ],
            artifacts: vec![PathBuf::from("/tmp/plan.md")],
        };

        let json = serde_json::to_string(&session).expect("serialize ExtractedSession");
        let decoded: ExtractedSession =
            serde_json::from_str(&json).expect("deserialize ExtractedSession");
        assert_eq!(decoded, session);
    }

    #[test]
    fn mode_defaults_and_options_work() {
        assert_eq!(BootstrapMode::default(), BootstrapMode::Safe);
        assert_eq!(LauncherMode::default(), LauncherMode::Direct);

        let opts = HandoffOptions {
            max_chars: 16_000,
            redact: true,
            include_git: true,
        };
        let cloned = opts;
        assert_eq!(cloned.max_chars, 16_000);
        assert!(cloned.redact);
        assert!(cloned.include_git);
    }
}
