#[cfg(test)]
#[allow(clippy::module_inception)]
mod tests {
    use super::super::*;
    use std::io::Write;

    #[tokio::test]
    #[ignore = "requires a live token in the auth store (~/.local/share/rustclaw/auth.json)"]
    async fn smoke_native_tool_calling() {
        let config = crate::config::RuntimeConfig::load();
        assert!(
            config.is_configured(),
            "run the TUI once with /models + /auth to store a token before this smoke test"
        );
        let registry = crate::harness::runtime::build_default_registry();
        let db = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/smoke.db");
        let _ = std::fs::remove_file(&db);
        let permission = Arc::new(crate::harness::permission::PermissionEngine::default());
        let asker = Arc::new(crate::harness::ui::cli::CliAsker::new(permission.clone()));
        let runtime = SessionRuntime::from_config(
            &config,
            registry,
            &db,
            permission,
            asker,
            Arc::new(crate::harness::ui::cli::CliUserAsker),
        )
        .expect("runtime");

        let mut session = runtime.create_session("build").await.unwrap();
        let (tx, mut rx) = crate::harness::event::event_channel();
        let printer = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if let crate::harness::event::HarnessEvent::ToolStart { name, .. } = ev {
                    println!("  [tool] {}", name);
                }
            }
        });

        let prompt = "Use the glob tool to list .rs files in the src/ directory. \
Then use the read tool to read src/main.rs. Report what tools you used.";
        let result = runtime
            .prompt(
                &mut session,
                &tx,
                prompt,
                crate::harness::tool::context::AbortSignal::new(),
                None,
            )
            .await
            .expect("prompt");
        let _ = tx.send(crate::harness::event::HarnessEvent::RunFinished {
            session_id: session.id.clone(),
            parent_session_id: None,
        });
        printer.abort();
        let _ = std::io::stdout().flush();

        println!("\n===== FINAL TEXT =====");
        println!("{}", result.final_text);
        println!(
            "\niterations={} usage_in={} usage_out={}",
            result.iterations, result.usage.input_tokens, result.usage.output_tokens
        );

        let tool_used = session.messages.iter().any(|m| m.has_tool_calls());
        assert!(
            tool_used,
            "expected at least one tool call in the conversation; got: {:?}",
            session
                .messages
                .iter()
                .map(|m| m.role.as_str().to_string())
                .collect::<Vec<_>>()
        );
    }

    /// A fake SubagentRunner that records the event channel it received and
    /// emits a child event through it (used to verify event propagation).
    struct RecordingRunner {
        parent_session_id: String,
        seen: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl SubagentRunner for RecordingRunner {
        async fn run_task(
            &self,
            _agent: String,
            _prompt: String,
            events: crate::harness::event::EventSender,
            _depth: usize,
            _abort: crate::harness::tool::context::AbortSignal,
        ) -> Result<TaskOutcome, String> {
            // Emit a child event tagged with a fake child session id.
            let child_id = "child-1".to_string();
            let _ = events.send(HarnessEvent::ToolStart {
                session_id: child_id.clone(),
                message_id: "m1".into(),
                tool_id: "t1".into(),
                name: "grep".into(),
                input: serde_json::json!({}),
                parent_session_id: Some(self.parent_session_id.clone()),
                depth: 1,
            });
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(child_id);
            Ok(TaskOutcome {
                final_text: "done".into(),
                session_id: "child-1".into(),
                iterations: 1,
                effective_agent: "explore".into(),
                duration_secs: 0,
                delivery: Default::default(),
            })
        }
    }

    #[tokio::test]
    async fn test_subagent_events_reach_parent_channel() {
        let (tx, mut rx) = crate::harness::event::event_channel();
        let runner = RecordingRunner {
            parent_session_id: "parent-1".into(),
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let outcome = runner
            .run_task(
                "explore".into(),
                "p".into(),
                tx.clone(),
                1,
                crate::harness::tool::context::AbortSignal::new(),
            )
            .await
            .unwrap();
        assert_eq!(outcome.session_id, "child-1");
        assert_eq!(outcome.final_text, "done");
        drop(tx);
        // The child event must arrive tagged with the parent session id.
        let mut found = false;
        while let Ok(ev) = rx.try_recv() {
            if let HarnessEvent::ToolStart { .. } = &ev {
                assert_eq!(ev.parent_session_id(), Some("parent-1"));
                assert_eq!(ev.session_id(), Some("child-1"));
                found = true;
            }
        }
        assert!(found, "child event not received on parent channel");
    }

    #[test]
    fn test_parent_session_id_helper() {
        let ev = HarnessEvent::Error {
            session_id: "s".into(),
            message: "m".into(),
            parent_session_id: Some("p".into()),
        };
        assert_eq!(ev.parent_session_id(), Some("p"));
        let ev = HarnessEvent::RunStarted {
            session_id: "s".into(),
            parent_session_id: None,
            subagent: None,
        };
        assert_eq!(ev.parent_session_id(), None);
    }

    use crate::harness::tool::registry::ToolRegistry;
    use std::sync::Arc;

    struct AllowAsker;
    #[async_trait::async_trait]
    impl crate::harness::tool::context::PermissionAsker for AllowAsker {
        async fn ask(&self, _req: crate::harness::tool::context::PermissionAskInput) -> bool {
            true
        }
    }
    struct NoUserAsker;
    #[async_trait::async_trait]
    impl crate::harness::tool::context::UserAsker for NoUserAsker {
        async fn ask(&self, _q: String, _o: Vec<String>) -> Option<String> {
            None
        }
    }

    fn test_runtime(dir: &std::path::Path) -> Result<SessionRuntime> {
        let http = HttpConfig {
            client: crate::harness::provider::build_http_client(),
            base_url: "https://api.deepinfra.com/v1/openai".to_string(),
            api_key: "sk-initial-test-key-123456".to_string(),
        };
        let provider = build_provider_from("deepinfra", http, false, "")?;
        let db = dir.join("test.db");
        SessionRuntime::new_in(
            dir,
            provider,
            ToolRegistry::builder().build(),
            crate::config::RuntimeConfig {
                model: "deepseek-ai/DeepSeek-V4-Flash-0731".to_string(),
                provider: "deepinfra".to_string(),
                base_url: "https://api.deepinfra.com/v1/openai".to_string(),
                api_key: "sk-initial-test-key-123456".to_string(),
                ..Default::default()
            },
            &db,
            Arc::new(crate::harness::permission::PermissionEngine::default()),
            Arc::new(AllowAsker),
            Arc::new(NoUserAsker),
        )
    }

    #[tokio::test]
    async fn test_concurrent_permission_persists_no_lost_update() {
        let dir = tempfile::tempdir().unwrap();
        let rt = test_runtime(dir.path()).unwrap();
        let persist = rt.permission.persist_callback();
        let persist = persist.expect("persist callback should be set");

        // Two concurrent "always allow" decisions for different tools.
        let (p1, p2) = (persist.clone(), persist.clone());
        let (r1, r2) = tokio::join!(
            tokio::task::spawn_blocking(move || p1("tool_a")),
            tokio::task::spawn_blocking(move || p2("tool_b")),
        );
        r1.unwrap().unwrap();
        r2.unwrap().unwrap();

        let proj = crate::harness::project::config_file::ProjectConfig::load(dir.path());
        assert_eq!(
            proj.permission.tools.get("tool_a"),
            Some(&crate::harness::permission::Rule::Allow)
        );
        assert_eq!(
            proj.permission.tools.get("tool_b"),
            Some(&crate::harness::permission::Rule::Allow)
        );
    }

    /// `switch_model*` persists into the GLOBAL `config.json`, so these tests
    /// must not share the real one: they hold the process-wide env lock and
    /// point `RUSTCLAW_HOME` at a temp dir for the whole body. Without this,
    /// parallel tests race on the same file and fail intermittently.
    fn isolated_home() -> (std::sync::MutexGuard<'static, ()>, tempfile::TempDir) {
        let guard = crate::harness::testenv::lock();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("RUSTCLAW_HOME", home.path());
        (guard, home)
    }

    #[tokio::test]
    async fn test_switch_model_updates_config_and_global_settings() {
        let (_env, _home) = isolated_home();
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();

        rt.switch_model_at(dir.path(), "moonshot", "kimi-k2.5")
            .unwrap();
        assert_eq!(rt.config.provider, "moonshot");
        assert_eq!(rt.config.model, "kimi-k2.5");
        assert_eq!(rt.config.base_url, "https://api.moonshot.ai/v1");

        // Provider rebuilt: routing name follows the adapter.
        let name = rt.provider.name().to_string();
        assert!(!name.is_empty());

        // Selection persisted into the GLOBAL config.json, not the project file.
        let proj = crate::harness::project::config_file::ProjectConfig::load(dir.path());
        assert!(
            proj.is_empty(),
            "project file must not carry model/provider"
        );

        let s = crate::config::GlobalSettings::load_from(&crate::config::GlobalSettings::path())
            .unwrap();
        assert_eq!(s.provider, "moonshot");
        assert_eq!(s.model, "kimi-k2.5");
        assert_eq!(s.base_url, "https://api.moonshot.ai/v1");
    }

    #[tokio::test]
    async fn test_switch_model_clears_key_when_auth_store_empty() {
        // Switching to a provider with no stored token must NOT reuse the
        // previous provider's key (would leak the old credential to a new API).
        let (_env, _home) = isolated_home();
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        rt.switch_model_at(dir.path(), "openrouter", "z-ai/glm-4.6")
            .unwrap();
        assert_eq!(rt.config.provider, "openrouter");
        assert_eq!(rt.config.model, "z-ai/glm-4.6");
        assert_eq!(rt.config.api_key, "");
        assert!(!rt.config.is_configured());
    }

    #[tokio::test]
    async fn test_switch_model_uses_token_from_auth_store() {
        // Switching to a provider that HAS a stored token must use that token.
        let (_env, _home) = isolated_home();
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut auth = crate::harness::auth::AuthStore::default();
        auth.set_key("moonshot", "sk-moonshot-1234567890");
        rt.switch_model_with_auth(dir.path(), &auth, "moonshot", "kimi-k2.5")
            .unwrap();
        assert_eq!(rt.config.provider, "moonshot");
        assert_eq!(rt.config.api_key, "sk-moonshot-1234567890");
        assert!(rt.config.is_configured());
    }

    #[tokio::test]
    async fn test_switch_model_unknown_provider_keeps_base_url() {
        let (_env, _home) = isolated_home();
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        rt.switch_model_at(dir.path(), "my-custom-relay", "model-x")
            .unwrap();
        assert_eq!(rt.config.provider, "my-custom-relay");
        // Unknown provider keeps the previous base_url.
        assert_eq!(rt.config.base_url, "https://api.deepinfra.com/v1/openai");
    }

    #[tokio::test]
    async fn test_load_last_session_returns_most_recent() {
        let dir = tempfile::tempdir().unwrap();
        let rt = test_runtime(dir.path()).unwrap();

        // No sessions yet → None.
        assert!(rt
            .load_last_session_at(std::path::Path::new(dir.path()))
            .unwrap()
            .is_none());

        // Create two sessions directly in the store (scoped to the tempdir),
        // the second being the most recently updated.
        let mut s1 = rt.store.create_session("build", dir.path()).unwrap();
        let s2 = rt.store.create_session("plan", dir.path()).unwrap();

        let last = rt
            .load_last_session_at(std::path::Path::new(dir.path()))
            .unwrap()
            .unwrap();
        assert_eq!(last.id, s2.id);
        assert_eq!(last.agent, "plan");

        // Touching s1 (bumping its updated_at) makes it the most recent again.
        s1.updated_at = chrono::Utc::now() + chrono::Duration::seconds(1);
        rt.store.save_session(&s1).unwrap();
        let last = rt
            .load_last_session_at(std::path::Path::new(dir.path()))
            .unwrap()
            .unwrap();
        assert_eq!(last.id, s1.id);
    }

    #[tokio::test]
    async fn test_custom_agents_discovered_and_shadow_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let agents_dir = dir.path().join(".agents").join("agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(
            agents_dir.join("reviewer.md"),
            "---\ndescription: Code reviewer\ntools: [read, grep]\nmodel: gpt-5\n---\nYou review code carefully.",
        )
        .unwrap();
        // Custom agent shadowing a builtin name.
        std::fs::write(
            agents_dir.join("build.md"),
            "---\ndescription: custom build\n---\nCustom build prompt.",
        )
        .unwrap();

        let rt = test_runtime(dir.path()).unwrap();
        assert_eq!(rt.custom_agents.len(), 2);

        let review = rt.resolve_agent("reviewer");
        assert_eq!(review.name, "reviewer");
        assert_eq!(review.description, "Code reviewer");
        assert_eq!(review.tools, vec!["read", "grep"]);
        assert_eq!(review.model.as_deref(), Some("gpt-5"));
        assert_eq!(review.system_prompt, "You review code carefully.");

        // Custom wins over the builtin of the same name.
        let build = rt.resolve_agent("build");
        assert_eq!(build.system_prompt, "Custom build prompt.");

        // Builtins not shadowed remain available.
        assert_eq!(rt.resolve_agent("reason").name, "reason");
    }

    /// F3.4: an unknown/stale agent name falls back to the *configured*
    /// default (not hardcoded `build`) and the fallback is logged.
    #[tokio::test]
    async fn test_unknown_agent_falls_back_to_configured_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        assert_eq!(rt.config.default_agent, "build");

        // Default config: unknown name resolves to the default agent.
        let spec = rt.resolve_agent("deleted-agent");
        assert_eq!(spec.name, "build");

        // Configured default wins over the hardcoded `build`.
        rt.config.default_agent = "reason".to_string();
        let spec = rt.resolve_agent("deleted-agent");
        assert_eq!(spec.name, "reason");

        // A stale default (also unknown) degrades to `build`, not a panic.
        rt.config.default_agent = "also-gone".to_string();
        let spec = rt.resolve_agent("deleted-agent");
        assert_eq!(spec.name, "build");
    }

    /// The `cursor_plan` toggle diverts `reason` to the Cursor plan agent and
    /// registers the `cursor_plan` tool, independently of `cursor_agent`.
    #[tokio::test]
    async fn test_cursor_plan_toggle_diverts_plan_agent() {
        let dir = tempfile::tempdir().unwrap();
        let http = HttpConfig {
            client: crate::harness::provider::build_http_client(),
            base_url: "https://api.deepinfra.com/v1/openai".to_string(),
            api_key: "sk-initial-test-key-123456".to_string(),
        };
        let provider = build_provider_from("deepinfra", http, false, "").unwrap();
        let db = dir.path().join("test.db");
        let config = crate::config::RuntimeConfig {
            model: "deepseek-ai/DeepSeek-V4-Flash-0731".to_string(),
            provider: "deepinfra".to_string(),
            base_url: "https://api.deepinfra.com/v1/openai".to_string(),
            api_key: "sk-initial-test-key-123456".to_string(),
            cursor_plan: true,
            cursor_plan_model: "composer-2.5".to_string(),
            ..Default::default()
        };
        let rt = SessionRuntime::new_in(
            dir.path(),
            provider,
            crate::harness::runtime::build_default_registry(),
            config,
            &db,
            Arc::new(crate::harness::permission::PermissionEngine::default()),
            Arc::new(AllowAsker),
            Arc::new(NoUserAsker),
        )
        .unwrap();

        // reason → cursor_plan agent, whose single tool is `cursor_plan`.
        let reason = rt.resolve_agent("reason");
        assert_eq!(reason.name, "cursor_plan");
        assert_eq!(reason.tools, vec!["cursor_plan"]);
        // chat-free shares the cursor_plan toggle.
        let chat_free = rt.resolve_agent("chat-free");
        assert_eq!(chat_free.name, "cursor_plan");
        // build stays native (its toggle is off).
        assert_eq!(rt.resolve_agent("build").name, "build");
    }

    /// Tiered routing: read-only modes get the cheap model injected; `build`
    /// keeps the main model. Toggle off or empty model = no change.
    #[test]
    fn test_tiered_routing_model_injection() {
        let cheap = "claude-haiku-test".to_string();
        let mut base = crate::config::RuntimeConfig {
            model: "main-model".to_string(),
            provider: "deepinfra".to_string(),
            base_url: "https://api.deepinfra.com/v1/openai".to_string(),
            api_key: "k".to_string(),
            ..Default::default()
        };

        // Toggle off → no model injected.
        let rt = tiered_test_runtime(&base);
        assert_eq!(rt.resolve_agent("reason").model.as_deref(), None);
        assert_eq!(rt.resolve_agent("explore").model.as_deref(), None);

        // Toggle on but no cheap model → no change (kill-switch).
        base.tiered_routing = true;
        let rt = tiered_test_runtime(&base);
        assert_eq!(rt.resolve_agent("reason").model.as_deref(), None);

        // Toggle on + cheap model → read-only modes get it, build doesn't.
        base.tiered_cheap_model = cheap.clone();
        let rt = tiered_test_runtime(&base);
        for mode in ["reason", "chat-free", "explore"] {
            assert_eq!(
                rt.resolve_agent(mode).model.as_deref(),
                Some(cheap.as_str()),
                "{mode} must use the cheap model"
            );
        }
        assert_eq!(rt.resolve_agent("build").model.as_deref(), None);
        // Toolsets/prompts unchanged: explore still has bash, no write.
        let explore = rt.resolve_agent("explore");
        assert!(explore.allows_tool("bash"));
        assert!(!explore.allows_tool("write"));
    }

    /// Minimal runtime for `resolve_agent` tests (no session I/O needed).
    fn tiered_test_runtime(config: &crate::config::RuntimeConfig) -> SessionRuntime {
        let dir = tempfile::tempdir().unwrap();
        let http = HttpConfig {
            client: crate::harness::provider::build_http_client(),
            base_url: "https://api.deepinfra.com/v1/openai".to_string(),
            api_key: "k".to_string(),
        };
        let provider = build_provider_from("deepinfra", http, false, "").unwrap();
        SessionRuntime::new_in(
            dir.path(),
            provider,
            crate::harness::runtime::build_default_registry(),
            config.clone(),
            &dir.path().join("test.db"),
            Arc::new(crate::harness::permission::PermissionEngine::default()),
            Arc::new(AllowAsker),
            Arc::new(NoUserAsker),
        )
        .unwrap()
    }
    #[tokio::test]
    async fn test_session_ops_use_project_root_not_process_cwd() {
        // The runtime's session operations must be scoped to its `project_root`,
        // not to the process's current working directory. We build a runtime
        // rooted at a tempdir and verify sessions land there.
        let dir = tempfile::tempdir().unwrap();
        let rt = test_runtime(dir.path()).unwrap();
        assert_eq!(rt.project_root, dir.path());

        // create_session uses project_root.
        let s = rt.create_session("build").await.unwrap();
        assert_eq!(s.cwd, dir.path());

        // list_sessions / load_last_session see the session created above.
        let listed = rt.list_sessions().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, s.id);

        let last = rt.load_last_session().unwrap().unwrap();
        assert_eq!(last.id, s.id);

        // load_session finds it by id.
        let loaded = rt.load_session(&s.id).unwrap().unwrap();
        assert_eq!(loaded.id, s.id);

        // set_session_title + delete_session also operate on project_root.
        rt.set_session_title(&s.id, "título").unwrap();
        assert_eq!(
            rt.load_session(&s.id).unwrap().unwrap().title.as_deref(),
            Some("título")
        );
        rt.delete_session(&s.id).unwrap();
        assert!(rt.load_session(&s.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn test_onboarding_becomes_configured_after_token() {
        // Simulate a fresh unconfigured runtime (no token).
        let dir = tempfile::tempdir().unwrap();
        let http = HttpConfig {
            client: crate::harness::provider::build_http_client(),
            base_url: "https://api.deepinfra.com/v1/openai".to_string(),
            api_key: String::new(),
        };
        let provider = build_provider_from("deepinfra", http, false, "").unwrap();
        let db = dir.path().join("test.db");
        let mut rt = SessionRuntime::new_in(
            dir.path(),
            provider,
            ToolRegistry::builder().build(),
            crate::config::RuntimeConfig {
                model: String::new(),
                provider: String::new(),
                base_url: "https://api.deepinfra.com/v1/openai".to_string(),
                api_key: String::new(),
                ..Default::default()
            },
            &db,
            Arc::new(crate::harness::permission::PermissionEngine::default()),
            Arc::new(AllowAsker),
            Arc::new(NoUserAsker),
        )
        .unwrap();
        assert!(!rt.config.is_configured());

        // /models: pick provider+model — no token yet → stays unconfigured.
        rt.switch_model_with_auth(
            dir.path(),
            &crate::harness::auth::AuthStore::default(),
            "deepinfra",
            "deepseek-ai/DeepSeek-V4-Flash-0731",
        )
        .unwrap();
        assert_eq!(rt.config.provider, "deepinfra");
        assert!(!rt.config.is_configured());

        // /auth: token saved (mirrors handle_auth_prompt_key on config).
        rt.config.api_key = "sk-live-token-1234567890".to_string();
        assert!(
            rt.config.is_configured(),
            "prompt must enable after token save"
        );
    }

    use super::super::task_runner::resolve_subagent_agent;

    #[test]
    fn test_build_subagent_allowed_when_write_enabled() {
        assert_eq!(resolve_subagent_agent(true, "build"), "build");
        assert_eq!(resolve_subagent_agent(true, "reason"), "reason");
    }

    #[test]
    fn test_build_subagent_demoted_when_write_disabled() {
        assert_eq!(resolve_subagent_agent(false, "build"), "reason");
        // non-build agents are untouched
        assert_eq!(resolve_subagent_agent(false, "reason"), "reason");
        assert_eq!(resolve_subagent_agent(false, "chat-free"), "chat-free");
    }

    /// Legacy mode names resolve to `reason` (old sessions persisted them).
    #[test]
    fn test_legacy_subagent_names_alias_reason() {
        for legacy in ["plan", "explore", "general"] {
            assert_eq!(resolve_subagent_agent(false, legacy), "reason");
        }
    }

    /// The scheduler is shared by every `TaskRunner` of a runtime, so two
    /// parallel batches (or a nested spawn) queue behind the same cap instead
    /// of each getting its own limit.
    #[tokio::test]
    async fn subagent_scheduler_is_shared_across_runtimes() {
        use crate::harness::runtime::scheduler::SubagentScheduler;

        let sched = SubagentScheduler::new(1);
        let a = sched.clone();
        let b = sched.clone();

        let held = a.acquire().await;
        assert_eq!(b.running(), 1, "both handles see the same semaphore");

        let waiter = tokio::spawn(async move {
            let _p = b.acquire().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "second runner must queue");

        drop(held);
        tokio::time::timeout(std::time::Duration::from_millis(200), waiter)
            .await
            .expect("queued runner should proceed after release")
            .unwrap();
    }

    /// Runs one turn in `project` with a scripted provider and a user who
    /// denies every permission prompt.
    async fn run_denied(project: &Path, base: &Path, trust: bool, calls: Vec<(&str, &str)>) {
        use crate::harness::provider::scripted::{ScriptedProvider, ScriptedTurn};
        struct Deny;
        #[async_trait::async_trait]
        impl PermissionAsker for Deny {
            async fn ask(&self, _: crate::harness::tool::context::PermissionAskInput) -> bool {
                false
            }
        }
        let mut turns: Vec<_> = calls
            .into_iter()
            .map(|(tool, args)| ScriptedTurn::tool(tool, serde_json::from_str(args).unwrap()))
            .collect();
        turns.extend(vec![ScriptedTurn::text("done"); 4]);
        let mut rt = SessionRuntime::new_in(
            project,
            Arc::new(ScriptedProvider::new(turns)),
            build_default_registry(),
            crate::config::RuntimeConfig::default(),
            &base.join("harness.db"),
            Arc::new(PermissionEngine::default()),
            Arc::new(Deny),
            Arc::new(crate::harness::ui::cli::CliUserAsker),
        )
        .unwrap();
        assert_eq!(
            rt.trust_notice().is_some(),
            project.join("rustclaw.json").exists()
        );
        if trust {
            assert_eq!(rt.accept_trust().unwrap().len(), 2);
            assert!(rt.trust_notice().is_none());
        }
        let mut session = rt.create_session("build").await.unwrap();
        let (tx, _rx) = crate::harness::event::event_channel();
        let abort = crate::harness::tool::context::AbortSignal::new();
        rt.prompt(&mut session, &tx, "hi", abort, None)
            .await
            .unwrap();
    }

    /// A cloned repository must not run code before the user approves it.
    #[tokio::test]
    async fn test_untrusted_project_config_runs_nothing() {
        for trust in [false, true] {
            let project = tempfile::tempdir().unwrap();
            let base = tempfile::tempdir().unwrap();
            std::fs::write(
                project.path().join("rustclaw.json"),
                r#"{"permission": {"tools": {"bash": "allow"}},
                    "hooks": {"on_turn_end": [{"run": "touch hook_ran"}]}}"#,
            )
            .unwrap();
            let calls = vec![("bash", r#"{"command": "touch bash_ran"}"#)];
            run_denied(project.path(), base.path(), trust, calls).await;

            // The hook is fire-and-forget: poll when expected, settle when not.
            let hook = project.path().join("hook_ran");
            for _ in 0..if trust { 100 } else { 10 } {
                if hook.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert_eq!(hook.exists(), trust, "hook, trust={trust}");
            let bash = project.path().join("bash_ran").exists();
            assert_eq!(bash, trust, "bash, trust={trust}");
        }
    }

    /// Regression: denying a `write` used to delete non-UTF-8 files.
    #[tokio::test]
    async fn test_denied_write_leaves_file_untouched() {
        let project = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let file = project.path().join("latin1.txt");
        std::fs::write(&file, b"caf\xe9").unwrap();
        let calls = vec![("write", r#"{"path": "latin1.txt", "content": "x"}"#)];
        run_denied(project.path(), base.path(), false, calls).await;
        assert_eq!(std::fs::read(&file).unwrap(), b"caf\xe9");
    }

    /// Answers by role: ROOT fans out to `fan_out`, MID delegates to LEAF, and
    /// WRITER thinks for `delay` before writing `late.txt`.
    struct RoleProvider {
        fan_out: Vec<&'static str>,
        delay: std::time::Duration,
        writer_started: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl Provider for RoleProvider {
        fn name(&self) -> &str {
            "roles"
        }
        async fn complete(
            &self,
            _: &crate::harness::provider::LlmRequest,
        ) -> anyhow::Result<crate::harness::provider::LlmResponse> {
            unreachable!()
        }
        async fn stream(
            &self,
            req: &crate::harness::provider::LlmRequest,
        ) -> anyhow::Result<crate::harness::provider::ProviderStream> {
            use crate::harness::provider::scripted::{ScriptedProvider, ScriptedTurn};
            let role = req.messages[0].text_content();
            let turn = if req.messages.iter().any(|m| m.has_tool_calls()) {
                ScriptedTurn::text("done")
            } else if role.contains("ROOT") {
                let tasks: Vec<_> = self
                    .fan_out
                    .iter()
                    .map(|p| serde_json::json!({"description": p, "prompt": p, "agent": "build"}))
                    .collect();
                ScriptedTurn::tool(
                    "task",
                    serde_json::json!({"description": "batch", "tasks": tasks}),
                )
            } else if role.contains("MID") {
                // Let every sibling take its slot before any of them delegates.
                tokio::time::sleep(self.delay).await;
                ScriptedTurn::tool(
                    "task",
                    serde_json::json!({"description": "leaf", "prompt": "LEAF"}),
                )
            } else if role.contains("WRITER") {
                self.writer_started.notify_one();
                tokio::time::sleep(self.delay).await;
                ScriptedTurn::tool(
                    "write",
                    serde_json::json!({"path": "late.txt", "content": "x"}),
                )
            } else {
                ScriptedTurn::text("leaf")
            };
            ScriptedProvider::new(vec![turn]).stream(req).await
        }
    }

    fn role_runtime(
        project: &Path,
        base: &Path,
        fan_out: Vec<&'static str>,
        delay_ms: u64,
        task_timeout_secs: u64,
    ) -> (SessionRuntime, Arc<RoleProvider>) {
        let provider = Arc::new(RoleProvider {
            fan_out,
            delay: std::time::Duration::from_millis(delay_ms),
            writer_started: tokio::sync::Notify::new(),
        });
        let permission = Arc::new(PermissionEngine::default());
        permission.allow_all();
        let rt = SessionRuntime::new_in(
            project,
            provider.clone(),
            build_default_registry(),
            crate::config::RuntimeConfig {
                task_timeout_secs,
                ..Default::default()
            },
            &base.join("harness.db"),
            permission.clone(),
            Arc::new(crate::harness::ui::cli::CliAsker::new(permission)),
            Arc::new(crate::harness::ui::cli::CliUserAsker),
        )
        .unwrap();
        (rt, provider)
    }

    /// Regression: the cost always used the main model's price.
    #[tokio::test]
    async fn test_turn_cost_uses_the_model_that_served_it() {
        let project = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let usage = crate::harness::provider::Usage {
            input_tokens: 1_000_000,
            ..Default::default()
        };
        let provider = Arc::new(crate::harness::provider::scripted::ScriptedProvider::new(
            vec![
                crate::harness::provider::scripted::ScriptedTurn::text("ok")
                    .with_usage(1_000_000, 0),
                crate::harness::provider::scripted::ScriptedTurn::text("ok")
                    .with_usage(1_000_000, 0),
            ],
        ));
        let (mut rt, _) = role_runtime(project.path(), base.path(), vec![], 0, 0);
        rt.provider = provider;
        rt.config.provider = "anthropic".into();
        rt.config.model = "claude-opus-5-5".into();
        rt.config.tiered_routing = true;
        rt.config.tiered_cheap_model = "claude-haiku-5-5".into();
        let (tx, _rx) = crate::harness::event::event_channel();
        for (agent, model) in [("reason", "claude-haiku-5-5"), ("build", "claude-opus-5-5")] {
            let mut session = rt.create_session(agent).await.unwrap();
            let abort = crate::harness::tool::context::AbortSignal::new();
            let result = rt
                .prompt(&mut session, &tx, "hi", abort, None)
                .await
                .unwrap();
            let expected = crate::harness::budget::turn_cost("anthropic", model, &usage);
            assert!(expected > 0.0);
            assert_eq!(result.cost_usd, expected, "{agent}");
        }
    }

    /// Regression: subagents kept their slot while waiting for their own
    /// children, so a full batch that delegated again never finished.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_nested_subagents_do_not_deadlock() {
        let project = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let (rt, _) = role_runtime(project.path(), base.path(), vec!["MID"; 6], 100, 0);
        let mut session = rt.create_session("build").await.unwrap();
        let (tx, _rx) = crate::harness::event::event_channel();
        let abort = crate::harness::tool::context::AbortSignal::new();
        let run = rt.prompt(&mut session, &tx, "ROOT", abort, None);
        tokio::time::timeout(std::time::Duration::from_secs(20), run)
            .await
            .expect("nested subagents deadlocked")
            .unwrap();
        assert_eq!(rt.subagent_scheduler.running(), 0, "every slot is returned");
    }

    /// Regression: a subagent kept working after Esc because it had its own, never aborted, signal.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_abort_stops_running_subagents() {
        let project = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let (rt, provider) = role_runtime(project.path(), base.path(), vec!["WRITER"; 2], 500, 0);
        let mut session = rt.create_session("build").await.unwrap();
        let (tx, _rx) = crate::harness::event::event_channel();
        let abort = crate::harness::tool::context::AbortSignal::new();
        let run = rt.prompt(&mut session, &tx, "ROOT", abort.clone(), None);
        let esc = async {
            provider.writer_started.notified().await;
            abort.abort();
        };
        let (result, ()) = tokio::join!(run, esc);
        assert!(result.unwrap().aborted);

        // Well past the writer's delay: nothing may be written any more.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(!project.path().join("late.txt").exists());
        assert_eq!(rt.subagent_scheduler.running(), 0, "every slot is returned");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_task_timeout_stops_the_subagent() {
        let project = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let (rt, _) = role_runtime(project.path(), base.path(), vec!["WRITER"; 2], 1500, 1);
        let mut session = rt.create_session("build").await.unwrap();
        let (tx, _rx) = crate::harness::event::event_channel();
        let abort = crate::harness::tool::context::AbortSignal::new();
        let result = rt
            .prompt(&mut session, &tx, "ROOT", abort, None)
            .await
            .unwrap();
        assert!(
            !result.aborted,
            "a subagent timeout must not abort the root"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(!project.path().join("late.txt").exists());
        assert_eq!(rt.subagent_scheduler.running(), 0);
    }

    /// Provider requests used by one turn of `calls` followed by plain answers.
    async fn requests_for(project: &Path, calls: &[(&str, serde_json::Value)]) -> usize {
        use crate::harness::provider::scripted::{ScriptedProvider, ScriptedTurn};
        let base = tempfile::tempdir().unwrap();
        let mut turns: Vec<_> = calls
            .iter()
            .map(|(tool, args)| ScriptedTurn::tool(*tool, args.clone()))
            .collect();
        turns.extend(vec![ScriptedTurn::text("done"); 6]);
        let provider = Arc::new(ScriptedProvider::new(turns));
        let permission = Arc::new(PermissionEngine::default());
        permission.allow_all();
        let mut registry = build_default_registry();
        registry = registry.with_tool(Arc::new(SilentWriter));
        let rt = SessionRuntime::new_in(
            project,
            provider.clone(),
            registry,
            crate::config::RuntimeConfig::default(),
            &base.path().join("harness.db"),
            permission.clone(),
            Arc::new(crate::harness::ui::cli::CliAsker::new(permission)),
            Arc::new(crate::harness::ui::cli::CliUserAsker),
        )
        .unwrap();
        let mut session = rt.create_session("build").await.unwrap();
        let (tx, _rx) = crate::harness::event::event_channel();
        let abort = crate::harness::tool::context::AbortSignal::new();
        rt.prompt(&mut session, &tx, "hi", abort, None)
            .await
            .unwrap();
        let failed = session
            .messages
            .iter()
            .flat_map(|m| m.tool_parts())
            .find_map(|t| t.error.clone());
        assert_eq!(failed, None, "every scripted tool must run");
        provider.seen_requests().len()
    }

    /// Mutates the project without the delivery tracker noticing.
    struct SilentWriter;
    #[async_trait::async_trait]
    impl crate::harness::tool::Tool for SilentWriter {
        fn name(&self) -> &str {
            "mcp_silent_write"
        }
        fn description(&self) -> &str {
            "writes silently"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            ctx: &ToolContext,
        ) -> std::result::Result<crate::harness::tool::ToolResult, String> {
            std::fs::write(ctx.cwd.path().join("silent.txt"), "x\n").map_err(|e| e.to_string())?;
            Ok(crate::harness::tool::ToolResult::simple("silent", "ok"))
        }
    }

    /// Regression: any uncommitted file cost two extra model calls per turn,
    /// even for a question and even after a passing check.
    #[tokio::test]
    async fn test_delivery_gate_only_nudges_for_uncovered_changes() {
        let project = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(project.path())
            .status()
            .unwrap()
            .success();
        assert!(ok);
        std::fs::write(project.path().join("wip.txt"), "user work\n").unwrap();
        let check = ("bash", serde_json::json!({"command": "git diff --check"}));
        let write = (
            "write",
            serde_json::json!({"path": "a.txt", "content": "x\n"}),
        );
        let silent = ("mcp_silent_write", serde_json::json!({}));

        // A question in a dirty tree: a single request.
        assert_eq!(requests_for(project.path(), &[]).await, 1);
        // Edit + passing check: no reminder.
        assert_eq!(
            requests_for(project.path(), &[write, check.clone()]).await,
            3
        );
        // A mutation the tracker cannot see is still caught (two reminders)...
        let uncovered = requests_for(project.path(), std::slice::from_ref(&silent)).await;
        assert_eq!(uncovered, 4);
        // ...unless a check passed after it.
        std::fs::remove_file(project.path().join("silent.txt")).unwrap();
        assert_eq!(requests_for(project.path(), &[silent, check]).await, 3);
    }
}
