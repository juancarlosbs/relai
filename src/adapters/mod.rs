//! Pluggable harness adapter contract and registry.
//!
//! Every supported coding agent harness (such as Claude Code, Antigravity, or
//! future community adapters like Codex, OpenCode, and Gemini CLI) implements
//! [`HarnessAdapter`] and registers itself in [`AdapterRegistry`]. Core handoff
//! generation, redaction, and CLI subcommands talk only to this trait so new
//! harnesses can be added without modifying core logic.

pub mod agy;
pub mod claude;
pub(crate) mod transcript;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

use crate::models::{ExtractedSession, SessionSummary};

/// Contract implemented by every coding agent harness supported by `relai`.
///
/// The trait is object-safe and requires `Send + Sync` so adapters can be stored
/// as trait objects (`Box<dyn HarnessAdapter>`) inside [`AdapterRegistry`].
///
/// # Implementing a new adapter
///
/// 1. Create a new module under `src/adapters/<name>.rs`.
/// 2. Implement [`HarnessAdapter`] for your adapter struct:
///    - Return a short, lowercase CLI identifier from [`name`](Self::name) (e.g. `"claude"`).
///    - Return a human-friendly label from [`display_name`](Self::display_name) (e.g. `"Claude Code"`).
///    - Keep session discovery and extraction strictly offline and read-only.
///    - Never embed raw transcript contents in argv returned by
///      [`build_launch_command`](Self::build_launch_command); pass only a short
///      bootstrap prompt referencing the `0600` handoff file path.
/// 3. Register your adapter inside [`AdapterRegistry::with_defaults`].
pub trait HarnessAdapter: Send + Sync {
    /// Canonical short identifier used on the CLI (for example, `"claude"` or `"agy"`).
    fn name(&self) -> &'static str;

    /// Human-readable display name shown in CLI tables and diagnostics
    /// (for example, `"Claude Code"` or `"Antigravity"`).
    fn display_name(&self) -> &'static str;

    /// Default directory under `home` where `relai install-skill` installs the
    /// bundled handoff skill for this harness.
    fn default_skill_dir(&self, home: &Path) -> PathBuf;

    /// Returns `true` if this harness appears to be installed locally (either
    /// its CLI binary is on `$PATH` or its local data directory exists).
    fn is_available(&self) -> bool;

    /// Lists sessions discovered locally for this harness.
    ///
    /// When `all_dirs` is `false` and `cwd` is `Some`, implementations should
    /// filter to sessions matching `cwd`. When `all_dirs` is `true`, sessions
    /// across all working directories should be returned.
    fn list_sessions(&self, cwd: Option<&Path>, all_dirs: bool) -> Result<Vec<SessionSummary>>;

    /// Extracts the normalized transcript and artifact paths for a single
    /// session identified by `session_id`.
    fn extract_session(&self, session_id: &str) -> Result<ExtractedSession>;

    /// Builds the argv (`[program, arg1, ...]`) to launch this harness
    /// interactively with a short `bootstrap_prompt` pointing at a handoff file.
    ///
    /// Implementations must never pass raw transcript contents in argv.
    fn build_launch_command(&self, bootstrap_prompt: &str) -> Vec<String>;

    /// Builds the argv (`[program, arg1, ...]`) to run a non-interactive
    /// summarization pass using this harness when `--summarize` is requested.
    fn build_summarize_command(&self, prompt: &str) -> Vec<String>;
}

/// Registry of available [`HarnessAdapter`] implementations.
///
/// Adapters are indexed by their canonical lowercase [`HarnessAdapter::name`]
/// inside a [`BTreeMap`], guaranteeing case-insensitive lookup and
/// deterministic alphabetical ordering.
#[derive(Default)]
pub struct AdapterRegistry {
    adapters: BTreeMap<String, Box<dyn HarnessAdapter>>,
}

impl fmt::Debug for AdapterRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.adapters.values().map(|a| a.name()).collect();
        f.debug_struct("AdapterRegistry")
            .field("adapters", &names)
            .finish()
    }
}

impl AdapterRegistry {
    /// Creates an empty adapter registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry populated with all built-in adapters.
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();
        registry.register(Box::new(agy::AgyAdapter::new()));
        registry.register(Box::new(claude::ClaudeAdapter::new()));
        registry
    }

    /// Registers an adapter, replacing any existing adapter with the same
    /// canonical lowercase name.
    pub fn register(&mut self, adapter: Box<dyn HarnessAdapter>) {
        let key = normalize_name(adapter.name());
        self.adapters.insert(key, adapter);
    }

    /// Looks up a registered adapter by name (case-insensitive).
    ///
    /// Returns an actionable error listing all available adapter names if no
    /// adapter matches `name`.
    pub fn get(&self, name: &str) -> Result<&dyn HarnessAdapter> {
        let key = normalize_name(name);
        if let Some(adapter) = self.adapters.get(&key) {
            return Ok(adapter.as_ref());
        }

        if self.adapters.is_empty() {
            return Err(anyhow!(
                "unknown adapter '{name}'; no adapters are registered"
            ));
        }

        let available = self.available_names_csv();
        Err(anyhow!(
            "unknown adapter '{name}'; available adapters: {available}"
        ))
    }

    /// Returns all registered adapters in deterministic alphabetical order.
    pub fn list(&self) -> Vec<&dyn HarnessAdapter> {
        self.adapters.values().map(|a| a.as_ref()).collect()
    }

    /// Infers the default target adapter for a handoff starting from `source`.
    ///
    /// - When exactly two adapters are registered and `source` matches one of
    ///   them, returns the other adapter.
    /// - When `source` is unknown, or when fewer than two or three or more
    ///   adapters are registered, returns an actionable error instructing the
    ///   caller to pass `--to <target>`.
    pub fn default_target_for(&self, source: &str) -> Result<&dyn HarnessAdapter> {
        let source_key = normalize_name(source);
        if !self.adapters.contains_key(&source_key) {
            if self.adapters.is_empty() {
                return Err(anyhow!(
                    "unknown source adapter '{source}'; no adapters are registered"
                ));
            }
            let available = self.available_names_csv();
            return Err(anyhow!(
                "unknown source adapter '{source}'; available adapters: {available} (specify a valid source or pass --to <target>)"
            ));
        }

        let candidates: Vec<&dyn HarnessAdapter> = self
            .adapters
            .iter()
            .filter(|(key, _)| key.as_str() != source_key.as_str())
            .map(|(_, adapter)| adapter.as_ref())
            .collect();

        match candidates.as_slice() {
            [target] => Ok(*target),
            [] => Err(anyhow!(
                "cannot infer default target for '{source}': only one adapter is registered; register another adapter or specify --to <target>"
            )),
            many => {
                let candidate_names = many.iter().map(|a| a.name()).collect::<Vec<_>>().join(", ");
                Err(anyhow!(
                    "cannot infer default target for '{source}' with {} adapters registered; specify --to <target> (candidates: {candidate_names})",
                    self.adapters.len()
                ))
            }
        }
    }

    fn available_names_csv(&self) -> String {
        self.adapters
            .values()
            .map(|a| a.name())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn normalize_name(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use anyhow::anyhow;
    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::models::{Role, Turn};

    struct MockAdapter {
        name: &'static str,
        display_name: &'static str,
        available: bool,
    }

    impl MockAdapter {
        fn new(name: &'static str, display_name: &'static str) -> Self {
            Self {
                name,
                display_name,
                available: true,
            }
        }
    }

    impl HarnessAdapter for MockAdapter {
        fn name(&self) -> &'static str {
            self.name
        }

        fn display_name(&self) -> &'static str {
            self.display_name
        }

        fn default_skill_dir(&self, home: &Path) -> PathBuf {
            home.join(format!(".{}", self.name)).join("skills")
        }

        fn is_available(&self) -> bool {
            self.available
        }

        fn list_sessions(&self, cwd: Option<&Path>, all_dirs: bool) -> Result<Vec<SessionSummary>> {
            let timestamp = Utc
                .with_ymd_and_hms(2026, 12, 22, 9, 0, 0)
                .single()
                .expect("valid UTC timestamp");

            Ok(vec![SessionSummary {
                harness: self.name.to_string(),
                session_id: format!("{}-sess-1", self.name),
                title: if all_dirs {
                    "All dirs session".to_string()
                } else {
                    "Scoped session".to_string()
                },
                cwd: cwd.map(Path::to_path_buf),
                git_branch: Some("main".to_string()),
                updated_at: timestamp,
                turn_count: 1,
                source_path: PathBuf::from(format!("/tmp/{}.jsonl", self.name)),
            }])
        }

        fn extract_session(&self, session_id: &str) -> Result<ExtractedSession> {
            if session_id == "missing" {
                return Err(anyhow!("session '{session_id}' not found"));
            }

            let summary = self
                .list_sessions(Some(Path::new("/tmp/repo")), false)?
                .into_iter()
                .next()
                .expect("mock returns one summary");

            Ok(ExtractedSession {
                summary: SessionSummary {
                    session_id: session_id.to_string(),
                    ..summary
                },
                turns: vec![Turn {
                    role: Role::User,
                    text: "Continue task".to_string(),
                    timestamp: None,
                    tools: vec![],
                }],
                artifacts: vec![],
            })
        }

        fn build_launch_command(&self, bootstrap_prompt: &str) -> Vec<String> {
            vec![self.name.to_string(), bootstrap_prompt.to_string()]
        }

        fn build_summarize_command(&self, prompt: &str) -> Vec<String> {
            vec![
                self.name.to_string(),
                "--print".to_string(),
                prompt.to_string(),
            ]
        }
    }

    fn assert_send_sync<T: Send + Sync + ?Sized>() {}

    #[test]
    fn harness_adapter_is_object_safe_and_send_sync() {
        assert_send_sync::<dyn HarnessAdapter>();
        assert_send_sync::<Box<dyn HarnessAdapter>>();
        assert_send_sync::<AdapterRegistry>();

        let adapter: Box<dyn HarnessAdapter> = Box::new(MockAdapter::new("claude", "Claude Code"));
        let dyn_ref: &dyn HarnessAdapter = adapter.as_ref();

        assert_eq!(dyn_ref.name(), "claude");
        assert_eq!(dyn_ref.display_name(), "Claude Code");
        assert_eq!(
            dyn_ref.default_skill_dir(Path::new("/home/alice")),
            PathBuf::from("/home/alice/.claude/skills")
        );
        assert!(dyn_ref.is_available());
        assert_eq!(
            dyn_ref
                .list_sessions(Some(Path::new("/tmp/work")), false)
                .expect("list_sessions")
                .len(),
            1
        );
        assert_eq!(
            dyn_ref
                .extract_session("abc")
                .expect("extract_session")
                .summary
                .session_id,
            "abc"
        );
        assert_eq!(
            dyn_ref.build_launch_command("Read handoff"),
            vec!["claude", "Read handoff"]
        );
        assert_eq!(
            dyn_ref.build_summarize_command("Summarize"),
            vec!["claude", "--print", "Summarize"]
        );
    }

    #[test]
    fn registry_lists_adapters_in_deterministic_alphabetical_order() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("codex", "Codex")));
        registry.register(Box::new(MockAdapter::new("claude", "Claude Code")));
        registry.register(Box::new(MockAdapter::new("agy", "Antigravity")));

        let names: Vec<&str> = registry.list().into_iter().map(|a| a.name()).collect();
        assert_eq!(names, vec!["agy", "claude", "codex"]);
    }

    #[test]
    fn registry_get_is_case_insensitive() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("claude", "Claude Code")));
        registry.register(Box::new(MockAdapter::new("agy", "Antigravity")));

        assert_eq!(registry.get("claude").expect("lowercase").name(), "claude");
        assert_eq!(registry.get("CLAUDE").expect("uppercase").name(), "claude");
        assert_eq!(registry.get("Claude").expect("mixed case").name(), "claude");
        assert_eq!(registry.get("AGY").expect("agy uppercase").name(), "agy");
    }

    #[test]
    fn registry_get_returns_helpful_error_listing_available_adapters() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("claude", "Claude Code")));
        registry.register(Box::new(MockAdapter::new("agy", "Antigravity")));

        let err = registry
            .get("codex")
            .err()
            .expect("unknown adapter should error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("codex") && msg.contains("agy") && msg.contains("claude"),
            "expected error to mention requested name and available adapters, got: {msg}"
        );
    }

    #[test]
    fn registry_get_on_empty_registry_returns_clear_error() {
        let registry = AdapterRegistry::new();

        let err = registry
            .get("claude")
            .err()
            .expect("empty registry lookup should error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("claude") && msg.contains("no adapters"),
            "expected empty registry error, got: {msg}"
        );
    }

    #[test]
    fn registry_register_replaces_existing_adapter_with_same_canonical_name() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("claude", "Old Claude")));
        registry.register(Box::new(MockAdapter::new("CLAUDE", "Claude Code")));

        assert_eq!(registry.list().len(), 1);
        assert_eq!(
            registry.get("claude").expect("replaced").display_name(),
            "Claude Code"
        );
    }

    #[test]
    fn default_target_for_picks_opposite_adapter_when_two_registered() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("claude", "Claude Code")));
        registry.register(Box::new(MockAdapter::new("agy", "Antigravity")));

        assert_eq!(
            registry
                .default_target_for("claude")
                .expect("claude -> agy")
                .name(),
            "agy"
        );
        assert_eq!(
            registry
                .default_target_for("CLAUDE")
                .expect("CLAUDE -> agy")
                .name(),
            "agy"
        );
        assert_eq!(
            registry
                .default_target_for("agy")
                .expect("agy -> claude")
                .name(),
            "claude"
        );
    }

    #[test]
    fn default_target_for_errors_when_only_one_adapter_registered() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("claude", "Claude Code")));

        let err = registry
            .default_target_for("claude")
            .err()
            .expect("single adapter should have no default target");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("claude") && msg.contains("--to"),
            "expected actionable error mentioning source and --to, got: {msg}"
        );
    }

    #[test]
    fn default_target_for_requires_to_flag_when_three_or_more_registered() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("claude", "Claude Code")));
        registry.register(Box::new(MockAdapter::new("agy", "Antigravity")));
        registry.register(Box::new(MockAdapter::new("codex", "Codex")));

        let err = registry
            .default_target_for("claude")
            .err()
            .expect("3 adapters should require explicit --to");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("--to") && msg.contains("agy") && msg.contains("codex"),
            "expected error asking for --to and listing candidates, got: {msg}"
        );
    }

    #[test]
    fn default_target_for_errors_when_source_is_unknown() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("claude", "Claude Code")));
        registry.register(Box::new(MockAdapter::new("agy", "Antigravity")));

        let err = registry
            .default_target_for("unknown")
            .err()
            .expect("unknown source should error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unknown") && msg.contains("agy") && msg.contains("claude"),
            "expected error naming unknown source and available adapters, got: {msg}"
        );
    }

    #[test]
    fn default_target_for_errors_on_empty_registry() {
        let registry = AdapterRegistry::new();

        let err = registry
            .default_target_for("claude")
            .err()
            .expect("empty registry should error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("claude") && msg.contains("no adapters"),
            "expected empty registry error, got: {msg}"
        );
    }

    #[test]
    fn registry_get_rejects_empty_and_whitespace_names() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("claude", "Claude Code")));

        assert!(registry.get("").is_err());
        assert!(registry.get("   ").is_err());
    }

    #[test]
    fn registry_debug_lists_registered_adapter_names() {
        let mut registry = AdapterRegistry::new();
        registry.register(Box::new(MockAdapter::new("claude", "Claude Code")));
        registry.register(Box::new(MockAdapter::new("agy", "Antigravity")));

        let debug = format!("{registry:?}");
        assert!(
            debug.contains("AdapterRegistry") && debug.contains("agy") && debug.contains("claude"),
            "unexpected Debug output: {debug}"
        );
    }

    #[test]
    fn with_defaults_registers_builtin_adapters_and_default_starts_empty() {
        let names: Vec<&str> = AdapterRegistry::with_defaults()
            .list()
            .into_iter()
            .map(|a| a.name())
            .collect();
        assert_eq!(names, vec!["agy", "claude"]);
        assert!(AdapterRegistry::default().list().is_empty());
    }
}
