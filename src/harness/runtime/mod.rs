//! SessionRuntime: the harness facade connecting provider, tools, processor,
//! permissions and sessions.

use crate::harness::agent::{build_system_prompt, AgentSpec};
use crate::harness::event::{EventSender, HarnessEvent};
use crate::harness::permission::PermissionEngine;
use crate::harness::project::config_file::ProjectConfig;
use crate::harness::project::memory::AUTO_GC_MIN_INTERVAL;
use crate::harness::project::trust::ProjectTrust;
use crate::harness::project::{ProjectMemoryStore, ProjectProfiler};
use crate::harness::provider::opencode_go::build_provider as build_provider_from;
use crate::harness::provider::{HttpConfig, Provider};
use crate::harness::session::processor::{ProcessorConfig, SessionProcessor, TurnOutcome};
use crate::harness::session::store::SessionStore;
use crate::harness::session::Session;
use crate::harness::skill::{inject, SkillCatalog};
use crate::harness::tool::context::{PathBufGuard, PermissionAsker, ToolContext, UserAsker};
#[cfg(test)]
use crate::harness::tool::context::{SubagentRunner, TaskOutcome};
use crate::harness::tool::registry::ToolRegistry;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod context;
mod registry;
pub mod scheduler;
mod task_runner;

#[cfg(test)]
mod tests;

pub use registry::build_default_registry;
pub use task_runner::TaskRunner;

/// Effective prompt-caching flag for a provider:
/// global kill-switch (`config.json prompt_caching`) AND the per-provider
/// override from `providers.json` (when present) OR the provider default
/// (`true` for anthropic, `false` otherwise).
pub fn effective_prompt_cache(provider: &str) -> bool {
    let global = crate::config::GlobalSettings::load().prompt_caching;
    if !global {
        return false;
    }
    let store = crate::harness::provider::user_store::UserProviders::load();
    store
        .find(provider)
        .and_then(|p| p.prompt_cache)
        .unwrap_or_else(|| crate::harness::provider::opencode_go::default_prompt_cache(provider))
}

/// Result of a prompt call.
pub struct PromptResult {
    /// Delivery state observed during the turn (mutations + verifications).
    pub delivery: crate::harness::session::delivery::DeliveryReport,
    pub final_text: String,
    pub iterations: usize,
    pub usage: crate::harness::provider::Usage,
    /// Estimated cost of the turn at the model that served it.
    pub cost_usd: f64,
    /// True when the turn was cancelled by the user (Esc / abort signal).
    pub aborted: bool,
}

pub struct SessionRuntime {
    pub store: Arc<SessionStore>,
    pub provider: Arc<dyn Provider>,
    pub registry: ToolRegistry,
    pub permission: Arc<PermissionEngine>,
    pub asker: Arc<dyn PermissionAsker>,
    pub user_asker: Arc<dyn UserAsker>,
    pub config: crate::config::RuntimeConfig,
    /// Discovered skills catalog (this session's available "memory").
    pub skills: Arc<SkillCatalog>,
    /// Auto-discovered project profiler (stack/commands).
    pub project: Arc<std::sync::Mutex<ProjectProfiler>>,
    /// SQLite-backed project memory cache.
    pub project_memory: Arc<ProjectMemoryStore>,
    /// Project root (cwd); used to scope sessions and permission rules.
    pub project_root: std::path::PathBuf,
    /// Custom agents injected by the CLI (overrides builtins).
    pub custom_agents: std::collections::HashMap<String, AgentSpec>,
    /// MCP manager (None when no servers are configured).
    pub mcp: Option<Arc<crate::harness::mcp::McpManager>>,
    /// Approvals for the project's `rustclaw.json` (`/trust`).
    pub project_trust: ProjectTrust,
    /// Frozen per-session structural summaries (session_id → summary).
    ///
    /// The system prompt must stay byte-stable across turns so provider
    /// prompt caches (Anthropic `cache_control` / OpenAI automatic) keep
    /// hitting; the structural summary is therefore computed once per
    /// session (and re-frozen after compaction rewrites the context).
    pub summary_cache: Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// File checkpoints (pre-agent snapshots) powering `/diff` and `/restore`.
    pub checkpoints: Arc<crate::harness::tool::checkpoint::FileCheckpoints>,
    /// Background bash jobs (`bash --background`); shared across sessions.
    pub jobs: Arc<crate::harness::tool::jobs::JobRegistry>,
    /// Semantic code index (SQLite + FTS5 + optional embeddings). `None` when
    /// the index could not be opened; the `semantic_search` tool then reports
    /// that the index is unavailable.
    pub semantic_index: Option<Arc<crate::harness::index::SemanticIndex>>,
    /// Embeddings backend for semantic search (from `rustclaw.json`). `None`
    /// degrades search to BM25-only.
    pub embedder: Option<Arc<dyn crate::harness::index::Embedder>>,
    /// Sandbox policy for the `bash` tool (from `rustclaw.json` `sandbox`).
    pub sandbox_policy: Option<String>,
    /// Daily USD budget tracker (per-day cost, persisted to usage-*.json).
    pub budget: Arc<tokio::sync::Mutex<crate::harness::budget::BudgetTracker>>,
    /// Event recording (`/record`): shared tee target for the UI event loops.
    pub event_recorder: Arc<crate::harness::ui::commands::replay::EventRecorder>,
    /// Message bus shared by every agent of the project (`message_send` /
    /// `message_inbox`). `None` when the DB could not be opened.
    pub message_bus: Option<Arc<crate::harness::swarm::MessageBus>>,
    /// Shared key/value memory of the project (`shared_memory` tool).
    pub shared_memory: Option<Arc<crate::harness::swarm::SharedMemory>>,
    /// Process-wide subagent concurrency limiter, shared by every `TaskRunner`
    /// so parallel batches and nested spawns queue behind the same cap.
    pub subagent_scheduler: crate::harness::runtime::scheduler::SubagentScheduler,
    /// Scheduler slot of the subagent this runtime clone runs. `None` for the
    /// root agent, which does not take a slot.
    pub agent_slot: Option<Arc<crate::harness::runtime::scheduler::AgentSlot>>,
}

impl SessionRuntime {
    /// Builds a runtime. Convenience wrapper over [`new_in`] that resolves the
    /// cwd from the environment; the UI entry points use `new_in` directly.
    #[allow(dead_code)]
    pub fn new(
        provider: Arc<dyn Provider>,
        registry: ToolRegistry,
        config: crate::config::RuntimeConfig,
        db_path: &std::path::Path,
        permission: Arc<PermissionEngine>,
        asker: Arc<dyn PermissionAsker>,
        user_asker: Arc<dyn UserAsker>,
    ) -> Result<Self> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::new_in(
            &cwd, provider, registry, config, db_path, permission, asker, user_asker,
        )
    }

    /// Builds a runtime with an explicit project root (used by tests and by
    /// the UI entry points, which know the session cwd up front).
    #[allow(clippy::too_many_arguments)]
    pub fn new_in(
        project_root: &std::path::Path,
        provider: Arc<dyn Provider>,
        registry: ToolRegistry,
        config: crate::config::RuntimeConfig,
        db_path: &std::path::Path,
        permission: Arc<PermissionEngine>,
        asker: Arc<dyn PermissionAsker>,
        user_asker: Arc<dyn UserAsker>,
    ) -> Result<Self> {
        let cwd = project_root.to_path_buf();
        // Apply the `cursor_agent` kill-switch: the `cursor` tool is only
        // present in the registry when the toggle is on.
        let registry = registry::apply_cursor_toggle(registry, &config);
        let store = Arc::new(SessionStore::open(db_path).context("failed to open session store")?);
        let skills = Arc::new(crate::harness::skill::loader::load_catalog(&cwd));
        let custom_agents = crate::harness::agent::custom::load_custom_agents(&cwd);
        if !custom_agents.is_empty() {
            tracing::info!(
                "loaded {} custom agent(s) from .agents/agents",
                custom_agents.len()
            );
        }
        let project_memory = Arc::new(
            ProjectMemoryStore::open(db_path).context("failed to open project memory store")?,
        );

        // Automatic memory maintenance (dedup + archive stale + compact),
        // throttled to at most once per day per project. Runs on a blocking
        // thread so startup is never stalled; failures are logged, not fatal.
        {
            let store = project_memory.clone();
            let cwd = cwd.clone();
            let db_path = db_path.to_path_buf();
            std::thread::Builder::new()
                .name("memory-gc".into())
                .spawn(move || {
                    if let Err(e) = store.maybe_auto_gc(&cwd, AUTO_GC_MIN_INTERVAL) {
                        tracing::warn!("memory auto-gc failed: {e}");
                    }
                    // Swarm memory TTL cleanup (cheap DELETE of stale rows).
                    if let Ok(sm) = crate::harness::swarm::SharedMemory::open(&db_path, &cwd) {
                        match sm.gc_expired(crate::harness::swarm::SharedMemory::TTL_DAYS) {
                            Ok(0) => {}
                            Ok(n) => tracing::info!("swarm memory TTL: removed {n} stale keys"),
                            Err(e) => tracing::warn!("swarm memory TTL gc failed: {e}"),
                        }
                    }
                })
                .ok();
        }

        // Load persistent per-tool permission rules from the project config and
        // install a callback so "always allow" decisions are persisted too.
        // Settings that loosen the defaults only apply once approved (`/trust`).
        let project_trust = ProjectTrust::at(db_path.parent().unwrap_or(Path::new(".")));
        let proj = project_trust.filter(&cwd, ProjectConfig::load(&cwd));
        permission.apply_project_config(&proj.permission);

        // Semantic code index: opened lazily (best-effort). A failure to open
        // the index must not prevent the runtime from starting.
        let semantic_index = match crate::harness::index::SemanticIndex::open(db_path) {
            Ok(idx) => {
                if let Err(e) = idx.ensure_project(&cwd) {
                    tracing::warn!("semantic index migration failed: {e}");
                }
                Some(Arc::new(idx))
            }
            Err(e) => {
                tracing::warn!("semantic index unavailable: {e}");
                None
            }
        };
        let embedder = Some(crate::harness::index::build_embedder(
            proj.embeddings.clone(),
        ));
        // GC of saved (compressed) tool outputs: best-effort, off the hot
        // path. Files older than 7 days that no live session references are
        // removed. Failures are logged, never fatal.
        {
            let base = crate::harness::paths::base_dir();
            std::thread::spawn(move || {
                match crate::harness::tool::output_store::gc(&base, &[], 7 * 24 * 3600) {
                    Ok(n) if n > 0 => tracing::info!("tool-outputs GC removed {n} file(s)"),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("tool-outputs GC failed: {e}"),
                }
            });
        }
        let persist_root = cwd.clone();
        let persist_trust = project_trust.clone();
        // Serialize load+save of rustclaw.json so concurrent "always allow"
        // decisions don't lose updates (read-modify-write race).
        let persist_lock = Arc::new(std::sync::Mutex::new(()));
        permission.set_persist(Some(Arc::new(move |tool: &str| {
            let _guard = persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            ProjectConfig::update(&persist_root, |p| {
                p.permission
                    .tools
                    .insert(tool.to_string(), crate::harness::permission::Rule::Allow);
            })
            .and_then(|()| persist_trust.set_tool_allowed(&persist_root, tool, true))
            .map_err(|e| format!("{e:#}"))
        })));

        // Swarm coordination (message bus + shared memory). Best-effort: a
        // failure to open them disables the tools instead of the runtime.
        let message_bus = match crate::harness::swarm::MessageBus::open(db_path, &cwd) {
            Ok(bus) => {
                // Drop traffic older than the TTL so the table does not grow
                // across sessions. Best-effort: a failure only means stale
                // rows survive one more run.
                if let Err(e) = bus.gc() {
                    tracing::warn!("message bus gc failed: {e}");
                }
                Some(Arc::new(bus))
            }
            Err(e) => {
                tracing::warn!("message bus unavailable: {e}");
                None
            }
        };
        let shared_memory = match crate::harness::swarm::SharedMemory::open(db_path, &cwd) {
            Ok(mem) => Some(Arc::new(mem)),
            Err(e) => {
                tracing::warn!("shared memory unavailable: {e}");
                None
            }
        };

        Ok(Self {
            store,
            provider,
            registry,
            permission,
            asker,
            user_asker,
            config,
            skills,
            project: Arc::new(std::sync::Mutex::new(ProjectProfiler::new(&cwd))),
            project_memory,
            project_root: cwd,
            custom_agents,
            mcp: None,
            project_trust,
            summary_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            checkpoints: Arc::new(crate::harness::tool::checkpoint::FileCheckpoints::new()),
            jobs: Arc::new(crate::harness::tool::jobs::JobRegistry::new()),
            semantic_index,
            embedder,
            sandbox_policy: proj.sandbox.clone(),
            event_recorder: Arc::new(crate::harness::ui::commands::replay::EventRecorder::new()),
            budget: Arc::new(tokio::sync::Mutex::new(
                crate::harness::budget::BudgetTracker::default(),
            )),
            message_bus,
            shared_memory,
            subagent_scheduler: crate::harness::runtime::scheduler::SubagentScheduler::default(),
            agent_slot: None,
        })
    }

    /// Builds a runtime directly from a resolved [`RuntimeConfig`], building
    /// the provider from its provider/base_url/api_key. Only used by tests.
    #[cfg(test)]
    pub fn from_config(
        cfg: &crate::config::RuntimeConfig,
        registry: ToolRegistry,
        db_path: &std::path::Path,
        permission: Arc<PermissionEngine>,
        asker: Arc<dyn PermissionAsker>,
        user_asker: Arc<dyn UserAsker>,
    ) -> Result<Self> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::from_config_in(&cwd, cfg, registry, db_path, permission, asker, user_asker)
    }

    /// `from_config` with an explicit project root (see `new_in`).
    #[allow(clippy::too_many_arguments)]
    pub fn from_config_in(
        project_root: &std::path::Path,
        cfg: &crate::config::RuntimeConfig,
        registry: ToolRegistry,
        db_path: &std::path::Path,
        permission: Arc<PermissionEngine>,
        asker: Arc<dyn PermissionAsker>,
        user_asker: Arc<dyn UserAsker>,
    ) -> Result<Self> {
        // `RuntimeConfig` already resolved provider/model/base_url and picked
        // the token from the auth store; we just build the provider from it.
        let http = HttpConfig {
            client: crate::harness::provider::build_http_client(),
            base_url: cfg.base_url.clone(),
            api_key: cfg.api_key.clone(),
        };
        let provider = build_provider_from(
            &cfg.provider,
            http,
            effective_prompt_cache(&cfg.provider),
            &cfg.cache_ttl,
        )?;
        Self::new_in(
            project_root,
            provider,
            registry,
            cfg.clone(),
            db_path,
            permission,
            asker,
            user_asker,
        )
    }

    /// Switches provider/model at runtime (opencode-style `/models`).
    ///
    /// Rebuilds the provider with the API key from the auth store (falling
    /// back to the current key) and persists the selection in the global
    /// `config.json`. Applies from the next turn on.
    pub fn switch_model(&mut self, provider: &str, model: &str) -> Result<()> {
        let auth = crate::harness::auth::AuthStore::load();
        let root = self.project_root.clone();
        self.switch_model_with_auth(&root, &auth, provider, model)
    }

    /// Like [`switch_model`] but persists to an explicit project root (testable).
    /// Kept as a public convenience; the UI uses `switch_model` directly.
    #[allow(dead_code)]
    pub fn switch_model_at(
        &mut self,
        project_root: &std::path::Path,
        provider: &str,
        model: &str,
    ) -> Result<()> {
        let auth = crate::harness::auth::AuthStore::load();
        self.switch_model_with_auth(project_root, &auth, provider, model)
    }

    /// Model switch with an explicit auth store (hermetic tests).
    ///
    /// The selection is persisted globally (config.json), not per-project.
    /// `project_root` is unused for persistence and kept only to preserve the
    /// testable signature.
    pub fn switch_model_with_auth(
        &mut self,
        _project_root: &std::path::Path,
        auth: &crate::harness::auth::AuthStore,
        provider: &str,
        model: &str,
    ) -> Result<()> {
        let base_url = crate::harness::provider::catalog::default_base_url(provider)
            .unwrap_or_else(|| self.config.base_url.clone());
        // Only use a token that actually belongs to the *new* provider. Never
        // fall back to the previous provider's token: that would leak the old
        // credential to a different API. If the new provider has no token, the
        // caller (TUI/CLI) is expected to prompt for one.
        let api_key = auth
            .get_key(provider)
            .filter(|k| !k.trim().is_empty())
            .unwrap_or_default();

        let http = HttpConfig {
            client: crate::harness::provider::build_http_client(),
            base_url: base_url.clone(),
            api_key: api_key.clone(),
        };
        self.config.api_key = api_key;
        self.provider = build_provider_from(provider, http, effective_prompt_cache(provider), "")?;
        self.config.provider = provider.to_string();
        self.config.model = model.to_string();
        self.config.base_url = base_url.clone();

        // Persist the selection globally (config.json), not in the project's
        // rustclaw.json. base_url follows the provider catalog default.
        let mut settings = crate::config::GlobalSettings::load();
        settings.provider = provider.to_string();
        settings.model = model.to_string();
        settings.base_url = base_url;
        settings
            .save()
            .context("failed to persist global config.json")?;
        Ok(())
    }

    /// True when the auth store holds a usable token for `provider`.
    pub fn has_token_for(&self, provider: &str) -> bool {
        crate::harness::auth::AuthStore::load()
            .get_key(provider)
            .map(|k| k.trim().len() >= 10)
            .unwrap_or(false)
    }

    /// Sets a persistent per-tool permission rule in the project config and
    /// applies it to the live engine.
    pub fn set_permission_rule(
        &self,
        tool: &str,
        rule: crate::harness::permission::Rule,
    ) -> Result<()> {
        self.permission.set_rule(tool, rule);
        ProjectConfig::update(&self.project_root, |proj| {
            proj.permission.tools.insert(tool.to_string(), rule);
        })
        .context("failed to persist rustclaw.json")?;
        let allowed = rule == crate::harness::permission::Rule::Allow;
        self.project_trust
            .set_tool_allowed(&self.project_root, tool, allowed)
    }

    /// Removes a persistent per-tool permission rule from the project config
    /// and the live engine. Returns true if a rule existed.
    pub fn remove_permission_rule(&self, tool: &str) -> Result<bool> {
        let removed = self.permission.remove_rule(tool);
        let mut existed = false;
        ProjectConfig::update(&self.project_root, |proj| {
            existed = proj.permission.tools.remove(tool).is_some();
        })
        .context("failed to persist rustclaw.json")?;
        self.project_trust
            .set_tool_allowed(&self.project_root, tool, false)?;
        Ok(removed || existed)
    }

    /// Grants the harness full freedom to run any tool on files inside the
    /// project. Marks every known tool as `always_allow` in the live engine and
    /// persists an `allow` rule for each in `rustclaw.json`, so the freedom
    /// survives restarts. Paths outside the project still require approval.
    pub fn allow_all_permissions(&self) -> Result<()> {
        self.permission.allow_all();
        ProjectConfig::update(&self.project_root, |proj| {
            for tool in crate::harness::permission::ALL_TOOLS {
                proj.permission
                    .tools
                    .insert(tool.to_string(), crate::harness::permission::Rule::Allow);
            }
        })
        .context("failed to persist rustclaw.json")?;
        for tool in crate::harness::permission::ALL_TOOLS {
            self.project_trust
                .set_tool_allowed(&self.project_root, tool, true)?;
        }
        Ok(())
    }

    /// `rustclaw.json` settings ignored until the user approves them.
    pub fn pending_trust(&self) -> Result<Vec<String>> {
        let config = ProjectConfig::load_from(&ProjectConfig::path(&self.project_root))?;
        Ok(self.project_trust.pending(&self.project_root, &config))
    }

    /// Startup warning when `rustclaw.json` has ignored settings.
    pub fn trust_notice(&self) -> Option<String> {
        match self.pending_trust() {
            Ok(pending) if pending.is_empty() => None,
            Ok(pending) => Some(format!(
                "[warn] rustclaw.json has {} setting(s) ignored until approved; review with /trust",
                pending.len()
            )),
            Err(e) => Some(format!("[warn] rustclaw.json ignored: {e:#}")),
        }
    }

    /// Approves and applies the current `rustclaw.json`. Returns what was approved.
    pub fn accept_trust(&mut self) -> Result<Vec<String>> {
        let config = ProjectConfig::load_from(&ProjectConfig::path(&self.project_root))?;
        let approved = self.project_trust.pending(&self.project_root, &config);
        self.project_trust.accept(&self.project_root, &config)?;
        self.permission.apply_project_config(&config.permission);
        self.embedder = Some(crate::harness::index::build_embedder(config.embeddings));
        Ok(approved)
    }

    /// Snapshot of the current per-tool permission rules.
    pub fn permission_rules(&self) -> Vec<(String, crate::harness::permission::Rule)> {
        self.permission.rules_snapshot()
    }

    pub fn resolve_agent(&self, name: &str) -> AgentSpec {
        if let Some(spec) = self.custom_agents.get(name) {
            return spec.clone();
        }
        // Cursor delegation: when the toggle is on, the `build` mode is served
        // by the `cursor` agent (whose only tool delegates to the Cursor CLI).
        // The native build agent is left untouched and still reachable by name.
        if self.config.cursor_agent && name == crate::harness::agent::builtin::BUILD {
            return crate::harness::agent::builtin::cursor();
        }
        // Same for the `reason` mode: served by `cursor_plan` (read-only) when
        // `cursor_plan` is on. Native reason stays reachable by name.
        // `chat-free` is also served by `cursor_plan` under the same toggle.
        if self.config.cursor_plan
            && (name == crate::harness::agent::builtin::REASON
                || name == crate::harness::agent::builtin::CHAT_FREE)
        {
            return crate::harness::agent::builtin::cursor_plan();
        }
        // Tiered routing: when on (and a cheap model is configured), read-only
        // modes are served by the cheaper model. The agent spec is unchanged —
        // only `model` is injected — so toolsets, prompts and the delivery
        // gate behave exactly as before. `build` (and any agent with write)
        // always stays on the main model.
        if self.config.tiered_routing && !self.config.tiered_cheap_model.is_empty() {
            let read_only = matches!(
                name,
                crate::harness::agent::builtin::REASON
                    | crate::harness::agent::builtin::CHAT_FREE
                    | crate::harness::agent::builtin::EXPLORE
            );
            if read_only {
                let mut spec = crate::harness::agent::find_builtin(name)
                    .unwrap_or_else(crate::harness::agent::builtin::reason);
                spec.model = Some(self.config.tiered_cheap_model.clone());
                return spec;
            }
        }
        // F3.4: unknown/stale agent names fall back to the configured
        // default (not hardcoded `build`), loudly.
        if let Some(spec) = crate::harness::agent::find_builtin(name) {
            return spec;
        }
        let default = &self.config.default_agent;
        tracing::warn!("unknown agent `{name}` (not builtin/custom); falling back to `{default}`");
        crate::harness::agent::find_builtin(default)
            .or_else(|| crate::harness::agent::find_builtin("build"))
            .unwrap_or_else(crate::harness::agent::builtin::build)
    }

    /// Effective sampling temperature for an agent (spec override wins,
    /// else the calibrated default for the mode). Public convenience; the
    /// processor reads the temperature via `resolve_agent` directly.
    #[allow(dead_code)]
    pub fn turn_temperature(&self, agent_name: &str) -> f32 {
        self.resolve_agent(agent_name).turn_temperature()
    }

    /// Updates global runtime limits (persisted in `config.json`) and
    /// applies them to the live config. `None` = leave unchanged.
    pub fn update_settings(
        &mut self,
        max_iterations: Option<usize>,
        max_context_tokens: Option<usize>,
        turn_timeout_secs: Option<u64>,
        compact_trigger_ratio: Option<f64>,
        summary_model: Option<&str>,
        task_timeout_secs: Option<u64>,
    ) -> Result<()> {
        if let Some(n) = max_iterations {
            anyhow::ensure!(n > 0, "max_iterations must be > 0");
            self.config.max_iterations = n;
        }
        if let Some(n) = max_context_tokens {
            anyhow::ensure!(n >= 1000, "max_context_tokens must be at least 1000");
            self.config.max_context_tokens = n;
        }
        if let Some(n) = turn_timeout_secs {
            anyhow::ensure!(n >= 30, "turn_timeout_secs must be at least 30");
            self.config.turn_timeout_secs = n as usize;
        }
        if let Some(r) = compact_trigger_ratio {
            anyhow::ensure!(
                (0.0..=1.0).contains(&r),
                "compact_trigger_ratio must be between 0.0 and 1.0"
            );
            self.config.compact_trigger_ratio = r;
        }
        if let Some(m) = summary_model {
            self.config.summary_model = m.to_string();
        }
        if let Some(n) = task_timeout_secs {
            self.config.task_timeout_secs = n;
        }
        let mut s = crate::config::GlobalSettings::load();
        s.max_iterations = self.config.max_iterations;
        s.max_context_tokens = self.config.max_context_tokens;
        s.turn_timeout_secs = self.config.turn_timeout_secs;
        s.provider = self.config.provider.clone();
        s.model = self.config.model.clone();
        s.compact_trigger_ratio = self.config.compact_trigger_ratio;
        s.summary_model = self.config.summary_model.clone();
        s.task_timeout_secs = self.config.task_timeout_secs;
        s.max_memory_chars = self.config.max_memory_chars;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets the character budget for the `<project-memory>` block injected
    /// per turn. `0` resets to the built-in default (2048). Persists to
    /// `config.json`.
    pub fn set_max_memory_chars(&mut self, n: usize) -> Result<()> {
        anyhow::ensure!(
            n == 0 || n >= 256,
            "max_memory_chars must be 0 (default) or at least 256"
        );
        self.config.max_memory_chars = n;
        let mut s = crate::config::GlobalSettings::load();
        s.max_memory_chars = n;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets the Anthropic prompt-cache TTL (`"5m"` default / `"1h"`). An
    /// empty string resets to the default. Persists to `config.json`.
    pub fn set_cache_ttl(&mut self, ttl: impl Into<String>) -> Result<()> {
        let ttl = ttl.into();
        anyhow::ensure!(
            ttl.is_empty() || ttl == "5m" || ttl == "1h",
            "cache_ttl must be \"5m\", \"1h\" or empty (default)"
        );
        self.config.cache_ttl = ttl.clone();
        let mut s = crate::config::GlobalSettings::load();
        s.cache_ttl = ttl;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets DeepInfra `fail_fast`: when `true`, a request fails immediately
    /// instead of waiting for a cold model to warm up (enables failover).
    /// Persists to `config.json`; takes effect on the next turn.
    pub fn set_fail_fast(&mut self, enabled: bool) -> Result<()> {
        self.config.fail_fast = enabled;
        let mut s = crate::config::GlobalSettings::load();
        s.fail_fast = enabled;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets DeepInfra `service_tier` (e.g. `"priority"` / `"flex"`). An empty
    /// string omits the field. Persists to `config.json`; next turn.
    pub fn set_service_tier(&mut self, tier: impl Into<String>) -> Result<()> {
        let tier = tier.into();
        self.config.service_tier = tier.clone();
        let mut s = crate::config::GlobalSettings::load();
        s.service_tier = tier;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets the reasoning effort for reasoning models (`"low"` / `"medium"` /
    /// `"high"`). An empty string omits the field. Persists to `config.json`.
    pub fn set_reasoning_effort(&mut self, effort: impl Into<String>) -> Result<()> {
        let effort = effort.into();
        self.config.reasoning_effort = effort.clone();
        let mut s = crate::config::GlobalSettings::load();
        s.reasoning_effort = effort;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets the tool-output compression threshold in bytes. `0` resets to
    /// the built-in default (4 KiB). Persists to `config.json`.
    pub fn set_compress_threshold(&mut self, bytes: usize) -> Result<()> {
        self.config.compress_threshold_bytes = bytes;
        let mut s = crate::config::GlobalSettings::load();
        s.compress_threshold_bytes = bytes;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets the speech-to-text model for push-to-talk (persisted to config.json).
    /// Empty string resets to the default (`openai/whisper-large-v3`).
    pub fn set_stt_model(&mut self, model: impl Into<String>) -> Result<()> {
        let model = model.into();
        self.config.stt_model = model.clone();
        let mut s = crate::config::GlobalSettings::load();
        s.stt_model = model;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Enables or disables push-to-talk (`Ctrl+R` in the TUI). Persists the
    /// flag to `config.json`; takes effect immediately (the key handler checks
    /// this flag before starting a recording).
    pub fn set_voice_enabled(&mut self, enabled: bool) -> Result<()> {
        self.config.voice_enabled = enabled;
        let mut s = crate::config::GlobalSettings::load();
        s.voice_enabled = enabled;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Enables or disables the Cursor CLI delegation for the `build` mode.
    ///
    /// Updates the in-memory config, re-syncs the tool registry (kill-switch)
    /// and persists the flag to `config.json`. Takes effect on the next turn.
    pub fn set_cursor_agent(&mut self, enabled: bool) -> Result<()> {
        self.config.cursor_agent = enabled;
        self.registry = registry::apply_cursor_toggle(self.registry.clone(), &self.config);
        let mut s = crate::config::GlobalSettings::load();
        s.cursor_agent = enabled;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets the Cursor CLI model (`--model <id>`) used when `cursor_agent` is
    /// on. An empty string means "auto" (the CLI's own default). Re-syncs the
    /// registry and persists to `config.json`; takes effect on the next turn.
    pub fn set_cursor_model(&mut self, model: impl Into<String>) -> Result<()> {
        let model = model.into();
        self.config.cursor_model = model.clone();
        self.registry = registry::apply_cursor_toggle(self.registry.clone(), &self.config);
        let mut s = crate::config::GlobalSettings::load();
        s.cursor_model = model;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Enables or disables the Cursor CLI delegation for the `plan` mode.
    ///
    /// Independent from `cursor_agent`: plan can run on the Cursor CLI while
    /// build stays native (and vice versa). Re-syncs the tool registry and
    /// persists to `config.json`; takes effect on the next turn.
    pub fn set_cursor_plan(&mut self, enabled: bool) -> Result<()> {
        self.config.cursor_plan = enabled;
        self.registry = registry::apply_cursor_toggle(self.registry.clone(), &self.config);
        let mut s = crate::config::GlobalSettings::load();
        s.cursor_plan = enabled;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets the Cursor CLI model (`--model <id>`) used in plan mode. Empty
    /// means "auto". Re-syncs the registry and persists to `config.json`.
    pub fn set_cursor_plan_model(&mut self, model: impl Into<String>) -> Result<()> {
        let model = model.into();
        self.config.cursor_plan_model = model.clone();
        self.registry = registry::apply_cursor_toggle(self.registry.clone(), &self.config);
        let mut s = crate::config::GlobalSettings::load();
        s.cursor_plan_model = model;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Toggles tiered routing: when on (and `tiered_cheap_model` is set),
    /// read-only modes (`reason`, `chat-free`, `explore`) are served by the
    /// cheaper model. Persists to `config.json`; takes effect on the next
    /// turn.
    pub fn set_tiered_routing(&mut self, enabled: bool) -> Result<()> {
        self.config.tiered_routing = enabled;
        let mut s = crate::config::GlobalSettings::load();
        s.tiered_routing = enabled;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    /// Sets the cheaper model id used for read-only modes when
    /// `tiered_routing` is on. Empty disables tiered routing even if the
    /// toggle is on (kill-switch requires an explicit model). Persists to
    /// `config.json`; takes effect on the next turn.
    #[allow(dead_code)] // wired to the settings UI in a follow-up; kept for parity with set_cursor_agent
    pub fn set_tiered_cheap_model(&mut self, model: impl Into<String>) -> Result<()> {
        let model = model.into();
        self.config.tiered_cheap_model = model.clone();
        let mut s = crate::config::GlobalSettings::load();
        s.tiered_cheap_model = model;
        s.save().context("failed to persist config.json")?;
        Ok(())
    }

    pub async fn create_session(&self, agent_name: &str) -> Result<Session> {
        let store = self.store.clone();
        let agent = agent_name.to_string();
        let root = self.project_root.clone();
        tokio::task::spawn_blocking(move || store.create_session(&agent, &root))
            .await
            .map_err(|e| anyhow::anyhow!("join error: {e}"))?
    }

    pub fn load_session(&self, id: &str) -> Result<Option<Session>> {
        self.store.load_session(id, &self.project_root)
    }

    /// Loads the most recently used session of the current project, if any.
    /// `list_sessions` orders by `updated_at DESC`, so the first entry is the
    /// latest. Returns `None` when the project has no sessions yet.
    pub fn load_last_session(&self) -> Result<Option<Session>> {
        self.load_last_session_at(&self.project_root)
    }

    /// Compacts `session` when it exceeds the configured context budget.
    ///
    /// Used on session open/resume (auto-compact) and by `/compact` (force).
    /// When `force` is true the token budget is treated as zero so any session
    /// with enough messages is summarized. Returns the number of messages
    /// summarized away (`0` when nothing changed). Persists the result.
    pub async fn maybe_compact(
        &self,
        session: &mut Session,
        force: bool,
        events: Option<&EventSender>,
    ) -> Result<usize> {
        let summarized = crate::harness::session::compaction::compact_if_needed(
            session,
            self.provider.clone(),
            &self.store,
            self.config.max_context_tokens,
            force,
            events,
            &self.config.model,
            self.config.compact_trigger_ratio,
            &self.config.summary_model,
        )
        .await?;
        // Compaction rewrote the conversation context: drop the frozen
        // structural summary so the next turn recomputes (and re-freezes) it.
        if summarized > 0 {
            self.summary_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session.id);
        }
        Ok(summarized)
    }

    /// Like [`load_last_session`] but scoped to an explicit project root
    /// (testable).
    pub fn load_last_session_at(&self, cwd: &Path) -> Result<Option<Session>> {
        let latest = self
            .store
            .list_sessions(cwd)?
            .into_iter()
            .next()
            .map(|s| s.id);
        match latest {
            Some(id) => self.store.load_session(&id, cwd),
            None => Ok(None),
        }
    }

    pub fn list_sessions(&self) -> Result<Vec<crate::harness::session::store::SessionSummary>> {
        self.store.list_sessions(&self.project_root)
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        // Garbage-collect child (subagent) sessions of the deleted parent.
        let _ = self.store.delete_children_of(id, &self.project_root);
        self.store.delete_session(id, &self.project_root)
    }

    /// Sets a user-defined title for a session.
    pub fn set_session_title(&self, id: &str, title: &str) -> Result<()> {
        self.store.set_session_title(id, &self.project_root, title)
    }

    /// Runs one user turn against `session`. `abort` lets the caller cancel the
    /// run (e.g. Ctrl+C in the TUI); the processor checks it between iterations.
    ///
    /// `enabled_skills` is the set of skill ids to inject into the system prompt
    /// for this turn. When `None`, falls back to the session's `include_by_default`.
    pub async fn prompt(
        &self,
        session: &mut Session,
        events: &EventSender,
        user_text: &str,
        abort: crate::harness::tool::context::AbortSignal,
        enabled_skills: Option<&[String]>,
    ) -> Result<PromptResult> {
        self.prompt_at_depth(session, events, user_text, abort, enabled_skills, 0)
            .await
    }

    /// Like `prompt`, but runs the turn at an explicit subagent nesting depth
    /// (root agent = 0). Used by `TaskRunner` to propagate depth to children.
    pub async fn prompt_at_depth(
        &self,
        session: &mut Session,
        events: &EventSender,
        user_text: &str,
        abort: crate::harness::tool::context::AbortSignal,
        enabled_skills: Option<&[String]>,
        depth: usize,
    ) -> Result<PromptResult> {
        self.prompt_with_parts_at_depth(
            session,
            events,
            vec![crate::harness::session::Part::text(user_text)],
            abort,
            enabled_skills,
            depth,
        )
        .await
    }

    /// Like `prompt`, but the user message is built from explicit parts
    /// (used by `/image <path>` to attach a `Part::Image`).
    pub async fn prompt_with_parts(
        &self,
        session: &mut Session,
        events: &EventSender,
        user_parts: Vec<crate::harness::session::Part>,
        abort: crate::harness::tool::context::AbortSignal,
        enabled_skills: Option<&[String]>,
    ) -> Result<PromptResult> {
        self.prompt_with_parts_at_depth(session, events, user_parts, abort, enabled_skills, 0)
            .await
    }

    /// Like `prompt_with_parts`, but at an explicit subagent nesting depth.
    pub async fn prompt_with_parts_at_depth(
        &self,
        session: &mut Session,
        events: &EventSender,
        mut user_parts: Vec<crate::harness::session::Part>,
        abort: crate::harness::tool::context::AbortSignal,
        enabled_skills: Option<&[String]>,
        depth: usize,
    ) -> Result<PromptResult> {
        let user_text = user_parts
            .iter()
            .filter_map(|p| p.as_text())
            .collect::<Vec<_>>()
            .join("\n");
        let _ = events.send(HarnessEvent::RunStarted {
            session_id: session.id.clone(),
            parent_session_id: None,
            subagent: None,
        });

        // 1. Append + persist user message. The per-turn project memory block
        //    is injected as a leading part (kept out of the system prompt so
        //    the prompt prefix stays byte-stable for provider prompt caches).
        let memory_block = self.memory_block_for(&session.cwd, &user_text).await?;
        if !memory_block.is_empty() {
            user_parts.insert(0, crate::harness::session::Part::text(memory_block));
        }
        let user_msg =
            crate::harness::session::Message::new(crate::harness::session::Role::User, user_parts);
        let _ = events.send(HarnessEvent::UserMessage {
            session_id: session.id.clone(),
            message_id: user_msg.id.clone(),
        });
        session.push_message(user_msg.clone());
        {
            let store = self.store.clone();
            let sid = session.id.clone();
            let cwd = session.cwd.clone();
            let msg = user_msg.clone();
            tokio::task::spawn_blocking(move || store.save_message(&sid, &cwd, &msg))
                .await
                .map_err(|e| anyhow::anyhow!("join error: {e}"))??;
        }

        // 2. Resolve agent + build system prompt (with enabled skills).
        let agent = self.resolve_agent(&session.agent);
        // Defensive re-sync of the Cursor kill-switch: the registry is normally
        // kept in sync by `new_in`/`set_cursor_agent`, but re-applying here
        // guarantees the tool set matches the current config for this turn.
        let turn_registry = registry::apply_cursor_toggle(self.registry.clone(), &self.config);
        let enabled: Vec<String> = match enabled_skills {
            Some(ids) => ids.to_vec(),
            None => inject::enabled_for_turn(&session.skills, None),
        };
        let skills_block = if inject::context_modes_active(&session.agent) {
            inject::render_enabled(&self.skills, &session.skills, &enabled)
        } else {
            String::new()
        };
        let project_context = self.frozen_summary_for(&session.id, &session.cwd).await?;
        let available_tools = turn_registry.specs(&agent.tools);
        let system_prompt = build_system_prompt(
            &agent,
            &session.cwd,
            &skills_block,
            &project_context,
            &available_tools,
        );

        // 3. Build tool context.
        let ctx = ToolContext {
            session_id: session.id.clone(),
            agent: session.agent.clone(),
            agent_tools: agent.tools.clone(),
            cwd: PathBufGuard(session.cwd.clone()),
            abort,
            permission: self.permission.clone(),
            asker: self.asker.clone(),
            user_asker: self.user_asker.clone(),
            todos: Arc::new(tokio::sync::RwLock::new(session.todos.clone())),
            task_runner: Some(Arc::new(TaskRunner {
                scheduler: self.subagent_scheduler.clone(),
                runtime: Arc::new(self.clone_shareable()),
                parent_session_id: session.id.clone(),
                allow_write: session.agent == crate::harness::agent::builtin::BUILD,
                task_timeout_secs: (self.config.task_timeout_secs != 0)
                    .then_some(self.config.task_timeout_secs),
            })),
            events: events.clone(),
            jobs: self.jobs.clone(),
            project_memory: Some(self.project_memory.clone()),
            hooks: self.project_trust.filter_hooks(
                &session.cwd,
                crate::harness::hooks::HooksConfig::load_for_cwd(&session.cwd),
            ),
            checkpoints: self.checkpoints.clone(),
            depth,
            semantic_index: self.semantic_index.clone(),
            embedder: self.embedder.clone(),
            sandbox_policy: self.sandbox_policy.clone(),
            message_bus: self.message_bus.clone(),
            shared_memory: self.shared_memory.clone(),
            delivery: std::sync::Arc::new(
                crate::harness::session::delivery::DeliveryTracker::default(),
            ),
        };

        // 4. Run the processor turn.
        let turn_started = std::time::Instant::now();
        // Tiered routing and custom agents can use another model than the main
        // one; the cost below must be computed with the same model.
        let model = agent
            .model
            .clone()
            .unwrap_or_else(|| self.config.model.clone());
        let processor = SessionProcessor {
            provider: self.provider.clone(),
            registry: turn_registry.clone(),
            events: events.clone(),
            store: self.store.clone(),
            config: ProcessorConfig {
                model: model.clone(),
                max_iterations: self.config.max_iterations,
                max_context_tokens: self.config.max_context_tokens,
                turn_timeout_secs: self.config.turn_timeout_secs as u64,
                max_total_iterations: (self.config.max_total_iterations != 0)
                    .then_some(self.config.max_total_iterations),
                compact_trigger_ratio: self.config.compact_trigger_ratio,
                summary_model: self.config.summary_model.clone(),
                fail_fast: self.config.fail_fast,
                service_tier: self.config.service_tier.clone(),
                reasoning_effort: self.config.reasoning_effort.clone(),
                // Headroom (C2/C3) only in build/reason; 0 = disabled sentinel.
                compress_threshold_bytes: if inject::context_modes_active(&session.agent) {
                    self.config.compress_threshold_bytes
                } else {
                    0
                },
            },
        };

        let TurnOutcome {
            final_text,
            iterations,
            continuations: _,
            usage,
            aborted,
        } = processor
            .run_turn(session, &agent, &system_prompt, &ctx)
            .await
            .context("agent turn failed")?;

        // If the user cancelled mid-turn (Esc), drop the just-submitted user
        // message so an accidental Enter can be retried cleanly. Only roll back
        // when no assistant reply was persisted yet (abort before first save).
        if aborted {
            // Prefer rolling back the user message we just appended when the
            // turn produced no assistant content worth keeping.
            let only_user_pending = session
                .messages
                .last()
                .map(|m| m.id == user_msg.id)
                .unwrap_or(false);
            if only_user_pending {
                let store = self.store.clone();
                let sid = session.id.clone();
                let cwd = session.cwd.clone();
                let msg_id = user_msg.id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    store.delete_messages_from(&sid, &cwd, &msg_id)
                })
                .await;
                session.messages.pop();
                session.invalidate_messages_cache();
            }
        }

        // 5. Sync todos back and persist session.
        session.todos = ctx.todos.read().await.clone();

        // Per-session metrics: record the turn (iterations, tokens, cost, wall
        // time) before persisting, so `/stats` can report and aggregate them.
        let turn_cost_usd = if usage.input_tokens + usage.output_tokens > 0 {
            crate::harness::budget::turn_cost(&self.config.provider, &model, &usage)
        } else {
            0.0
        };
        session.metrics.record_turn(
            iterations,
            crate::harness::session::metrics::TurnTokens {
                input: usage.input_tokens,
                output: usage.output_tokens,
                cache_read: usage.cache_read_tokens,
                cache_write: usage.cache_write_tokens,
            },
            turn_cost_usd,
            turn_started.elapsed().as_millis() as u64,
        );

        {
            let store = self.store.clone();
            let snapshot = session.clone();
            tokio::task::spawn_blocking(move || store.save_session(&snapshot))
                .await
                .map_err(|e| anyhow::anyhow!("join error: {e}"))??;
        }

        // Daily budget: accumulate the turn cost and warn at 80%/100%.
        // Never breaks the turn; warn is emitted as a system event.
        if turn_cost_usd > 0.0 {
            let limit = self.config.daily_budget_usd;
            // `record` does disk I/O (persist); run it on a blocking thread so
            // the async executor isn't stalled, and treat a poisoned lock by
            // recovering its inner value rather than silently disabling tracking.
            let budget = self.budget.clone();
            let joined = tokio::task::spawn_blocking(move || {
                let mut t = budget.blocking_lock();
                let w = t.record(turn_cost_usd, limit);
                (w, t.spent_today())
            })
            .await;
            let (warn, spent) = match joined {
                Ok(v) => v,
                Err(join_err) => {
                    tracing::warn!("budget record task failed; cost tracking skipped: {join_err}");
                    (None, 0.0)
                }
            };
            if let Some(w) = warn {
                let _ = events.send(HarnessEvent::BudgetWarn {
                    session_id: session.id.clone(),
                    message: w.message(spent, limit),
                });
            }
        }

        let _ = events.send(HarnessEvent::RunFinished {
            session_id: session.id.clone(),
            parent_session_id: None,
        });

        Ok(PromptResult {
            final_text,
            iterations,
            usage,
            cost_usd: turn_cost_usd,
            aborted,
            delivery: ctx.delivery.snapshot(),
        })
    }

    /// Connects to configured MCP servers (global + project config) and
    /// registers their tools into the runtime registry. Safe to call once at
    /// startup; a no-op when no servers are configured.
    pub async fn init_mcp(&mut self) {
        let cfg = match crate::harness::mcp::config::McpConfig::load_merged(&self.project_root) {
            Ok(cfg) if !cfg.servers.is_empty() => cfg,
            Ok(_) => return,
            Err(e) => {
                eprintln!("[warn] failed to load mcp config: {e:#}");
                return;
            }
        };
        let trust = crate::harness::mcp::McpTrustStore::global();
        let manager = crate::harness::mcp::McpManager::connect_all(cfg, trust).await;
        manager.start_health_checks();
        self.register_mcp_tools(&manager).await;
        self.mcp = Some(manager);
    }

    /// Adds the connected servers' tools to the runtime registry.
    pub async fn register_mcp_tools(&mut self, manager: &Arc<crate::harness::mcp::McpManager>) {
        let mut registry = self.registry.clone();
        for tool in manager.tools().await {
            registry = registry.with_tool(tool);
        }
        self.registry = registry;
    }

    /// Returns an Arc to this runtime (for subagent spawning). Clones shared fields.
    pub fn clone_shareable(&self) -> Self {
        Self {
            store: self.store.clone(),
            provider: self.provider.clone(),
            registry: self.registry.clone(),
            permission: self.permission.clone(),
            asker: self.asker.clone(),
            user_asker: self.user_asker.clone(),
            config: self.config.clone(),
            skills: self.skills.clone(),
            project: self.project.clone(),
            project_memory: self.project_memory.clone(),
            project_root: self.project_root.clone(),
            custom_agents: self.custom_agents.clone(),
            mcp: self.mcp.clone(),
            project_trust: self.project_trust.clone(),
            summary_cache: self.summary_cache.clone(),
            checkpoints: self.checkpoints.clone(),
            jobs: self.jobs.clone(),
            semantic_index: self.semantic_index.clone(),
            embedder: self.embedder.clone(),
            sandbox_policy: self.sandbox_policy.clone(),
            budget: self.budget.clone(),
            event_recorder: self.event_recorder.clone(),
            message_bus: self.message_bus.clone(),
            shared_memory: self.shared_memory.clone(),
            subagent_scheduler: self.subagent_scheduler.clone(),
            agent_slot: self.agent_slot.clone(),
        }
    }

    fn frozen_summary_for<'a>(
        &'a self,
        session_id: &'a str,
        cwd: &'a std::path::Path,
    ) -> impl std::future::Future<Output = Result<String>> + Send + 'a {
        context::frozen_summary_for(self, session_id, cwd)
    }

    /// Builds the per-turn `<project-memory>` block (top curated facts,
    /// ranked by relevance to the current query). Injected as a prefix of the
    /// user message — NOT into the system prompt — so the prompt prefix
    /// stays cacheable.
    fn memory_block_for<'a>(
        &'a self,
        cwd: &'a std::path::Path,
        query: &str,
    ) -> impl std::future::Future<Output = Result<String>> + Send + 'a {
        context::memory_block_for(self, cwd, query)
    }
}
