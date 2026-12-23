//! Shared slash-command handling for both the TUI and CLI surfaces.

pub mod apply_plan;
pub mod export;
pub mod index_cmd;
pub mod memory;
pub(crate) mod permissions_cmd;
pub(crate) mod provider_cmd;
pub mod replay;
pub(crate) mod session_cmd;
pub mod stats;

use crate::harness::runtime::SessionRuntime;
use crate::harness::session::{Message, Role, Session};
use anyhow::Result;

/// Processes a slash command (line starts with `/`).
/// Returns `Ok(Some(output))` with one or more feedback lines, or
/// `Ok(None)` when the command produced no feedback. Returns `Exit` when the
/// user asked to quit.
pub enum CommandOutcome {
    /// Continue running; carries optional feedback lines.
    Continue(Vec<String>),
    /// User requested to exit the session.
    Exit,
}

/// Dispatches a slash command. `runtime` is mutable so commands may switch
/// provider/model (`/model`, `/provider`); `session` is mutated in place when
/// the command changes the current session (e.g. `/new`, `/resume`, `/agent`).
pub async fn handle(
    runtime: &mut SessionRuntime,
    session: &mut Session,
    line: &str,
) -> Result<CommandOutcome> {
    let mut parts = line.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim();

    let mut out: Vec<String> = Vec::new();
    match cmd {
        "/help" => {
            out.push(
                "commands: /help /new /sessions /agent <name> /skills \
                  /compact /theme [name|list] /usage /stats /memory /index /models /model <name> \
                  /provider <name> /provider add|rm|list /auth <provider> /settings /cursor \
                  /audio-settings /undo /diff /restore /fork [N] /apply-plan /image [path] \
                  /copy-code /save-code /permissions /allow-all-permissions /trust /mcp \
                  /record on|off|status /replay <file> /doctor /exit"
                    .to_string(),
            );
            out.push("keys: Ctrl+P palette · Ctrl+T theme · ? help · Ctrl+L clear".to_string());
        }
        "/doctor" => {
            let (lines, _all_ok) = crate::harness::deps::render_report();
            out.extend(lines);
        }
        "/settings" => {
            let c = &runtime.config;
            if arg.is_empty() {
                out.push(format!(
                    "settings · iterations {} · context {} · turn_timeout {}s · provider {} · model {}",
                    c.max_iterations, c.max_context_tokens, c.turn_timeout_secs, c.provider, c.model
                ));
                out.push(format!(
                    "compact_trigger_ratio {} · summary_model {}",
                    c.compact_trigger_ratio,
                    if c.summary_model.is_empty() {
                        "(same as model)"
                    } else {
                        c.summary_model.as_str()
                    }
                ));
                out.push(format!(
                    "fail_fast {} · service_tier {} · reasoning_effort {} · stt_model {} · compress_threshold {} · cache_ttl {}",
                    c.fail_fast,
                    if c.service_tier.is_empty() {
                        "(provider default)"
                    } else {
                        c.service_tier.as_str()
                    },
                    if c.reasoning_effort.is_empty() {
                        "(provider default)"
                    } else {
                        c.reasoning_effort.as_str()
                    },
                    if c.stt_model.is_empty() {
                        crate::config::DEFAULT_STT_MODEL
                    } else {
                        c.stt_model.as_str()
                    },
                    if c.compress_threshold_bytes == 0 {
                        crate::harness::tool::compress::DEFAULT_COMPRESS_THRESHOLD
                    } else {
                        c.compress_threshold_bytes
                    },
                    if c.cache_ttl.is_empty() {
                        "5m (default)"
                    } else {
                        c.cache_ttl.as_str()
                    }
                ));
                out.push(
                    "usage: /settings iterations <n> · context <n> · turn_timeout <secs> · compact_ratio <0.0-1.0> · summary_model <name|off> · fail_fast <on|off> · service_tier <tier|off> · reasoning_effort <low|medium|high|off> · stt_model <model> · compress_threshold <bytes|off> · task_timeout <secs|off> · memory_chars <chars|off>"
                        .to_string(),
                );
            } else {
                let mut parts = arg.split_whitespace();
                match parts.next() {
                    Some("iterations") => {
                        match parts.next().and_then(|v| v.parse::<usize>().ok()) {
                            Some(n) => match runtime.update_settings(Some(n), None, None, None, None, None) {
                                Ok(()) => out.push(format!("settings · max_iterations = {}", n)),
                                Err(e) => out.push(format!("[error] {}", e)),
                            },
                            None => out.push("usage: /settings iterations <n>".to_string()),
                        }
                    }
                    Some("context") => match parts.next().and_then(|v| v.parse::<usize>().ok()) {
                        Some(n) => match runtime.update_settings(None, Some(n), None, None, None, None) {
                            Ok(()) => out.push(format!("settings · max_context_tokens = {}", n)),
                            Err(e) => out.push(format!("[error] {}", e)),
                        },
                        None => out.push("usage: /settings context <tokens>".to_string()),
                    },
                    Some("turn_timeout") => {
                        match parts.next().and_then(|v| v.parse::<u64>().ok()) {
                            Some(n) => match runtime.update_settings(None, None, Some(n), None, None, None) {
                                Ok(()) => out.push(format!("settings · turn_timeout_secs = {}", n)),
                                Err(e) => out.push(format!("[error] {}", e)),
                            },
                            None => out.push("usage: /settings turn_timeout <secs>".to_string()),
                        }
                    }
                    Some("compact_ratio") => {
                        match parts.next().and_then(|v| v.parse::<f64>().ok()) {
                            Some(r) => match runtime.update_settings(None, None, None, Some(r), None, None) {
                                Ok(()) => out.push(format!("settings · compact_trigger_ratio = {}", r)),
                                Err(e) => out.push(format!("[error] {}", e)),
                            },
                            None => out.push("usage: /settings compact_ratio <0.0-1.0>".to_string()),
                        }
                    }
                    Some("summary_model") => {
                        let m = parts.next().unwrap_or("");
                        if m.is_empty() {
                            out.push("usage: /settings summary_model <name|off>".to_string());
                        } else {
                            let val = if m == "off" { "" } else { m };
                            match runtime.update_settings(None, None, None, None, Some(val), None) {
                                Ok(()) => out.push(format!(
                                    "settings · summary_model = {}",
                                    if val.is_empty() { "(same as model)" } else { val }
                                )),
                                Err(e) => out.push(format!("[error] {}", e)),
                            }
                        }
                    }
                    Some("task_timeout") => {
                        let v = parts.next().unwrap_or("");
                        let secs = if v == "off" || v == "0" {
                            Some(0)
                        } else {
                            v.parse::<u64>().ok()
                        };
                        match secs {
                            Some(n) => match runtime.update_settings(None, None, None, None, None, Some(n)) {
                                Ok(()) => out.push(format!(
                                    "settings · task_timeout_secs = {}",
                                    if n == 0 { "off (unlimited)".to_string() } else { n.to_string() }
                                )),
                                Err(e) => out.push(format!("[error] {}", e)),
                            },
                            None => out.push("usage: /settings task_timeout <secs|off>".to_string()),
                        }
                    }
                    Some("fail_fast") => {
                        let v = parts.next().unwrap_or("");
                        let enabled = match v {
                            "on" | "true" | "1" | "yes" => Some(true),
                            "off" | "false" | "0" | "no" => Some(false),
                            _ => None,
                        };
                        match enabled {
                            Some(b) => match runtime.set_fail_fast(b) {
                                Ok(()) => out.push(format!("settings · fail_fast = {}", b)),
                                Err(e) => out.push(format!("[error] {}", e)),
                            },
                            None => out.push("usage: /settings fail_fast <on|off>".to_string()),
                        }
                    }
                    Some("service_tier") => {
                        let v = parts.next().unwrap_or("");
                        if v.is_empty() {
                            out.push("usage: /settings service_tier <tier|off>".to_string());
                        } else {
                            let val = if v == "off" { "" } else { v };
                            match runtime.set_service_tier(val) {
                                Ok(()) => out.push(format!(
                                    "settings · service_tier = {}",
                                    if val.is_empty() { "(provider default)" } else { val }
                                )),
                                Err(e) => out.push(format!("[error] {}", e)),
                            }
                        }
                    }
                    Some("reasoning_effort") => {
                        let v = parts.next().unwrap_or("");
                        if v.is_empty() {
                            out.push(
                                "usage: /settings reasoning_effort <low|medium|high|off>".to_string(),
                            );
                        } else {
                            let val = if v == "off" { "" } else { v };
                            match runtime.set_reasoning_effort(val) {
                                Ok(()) => out.push(format!(
                                    "settings · reasoning_effort = {}",
                                    if val.is_empty() { "(provider default)" } else { val }
                                )),
                                Err(e) => out.push(format!("[error] {}", e)),
                            }
                        }
                    }
                    Some("stt_model") => {
                        let v = parts.next().unwrap_or("");
                        let val = if v == "off" { "" } else { v };
                        match runtime.set_stt_model(val) {
                            Ok(()) => out.push(format!(
                                "settings · stt_model = {}",
                                if val.is_empty() {
                                    crate::config::DEFAULT_STT_MODEL
                                } else {
                                    val
                                }
                            )),
                            Err(e) => out.push(format!("[error] {}", e)),
                        }
                    }
                    Some("compress_threshold") => {
                        let v = parts.next().unwrap_or("");
                        let bytes = if v == "off" {
                            Some(0)
                        } else {
                            v.parse::<usize>().ok()
                        };
                        match bytes {
                            Some(n) => match runtime.set_compress_threshold(n) {
                                Ok(()) => out.push(format!(
                                    "settings · compress_threshold = {}",
                                    if n == 0 {
                                        format!("{} (default)", crate::harness::tool::compress::DEFAULT_COMPRESS_THRESHOLD)
                                    } else {
                                        n.to_string()
                                    }
                                )),
                                Err(e) => out.push(format!("[error] {}", e)),
                            },
                            None => out.push(
                                "usage: /settings compress_threshold <bytes|off>".to_string(),
                            ),
                        }
                    }
                    Some("memory_chars") => {
                        let v = parts.next().unwrap_or("");
                        let n = if v == "off" {
                            Some(0)
                        } else {
                            v.parse::<usize>().ok()
                        };
                        match n {
                            Some(n) => match runtime.set_max_memory_chars(n) {
                                Ok(()) => out.push(format!(
                                    "settings · max_memory_chars = {}",
                                    if n == 0 {
                                        format!("{} (default)", crate::harness::project::memory::MAX_MEMORY_CHARS)
                                    } else {
                                        n.to_string()
                                    }
                                )),
                                Err(e) => out.push(format!("[error] {}", e)),
                            },
                            None => out.push("usage: /settings memory_chars <chars|off>".to_string()),
                        }
                    }
                    Some("cache_ttl") => {
                        let v = parts.next().unwrap_or("");
                        if v.is_empty() {
                            out.push("usage: /settings cache_ttl <5m|1h|off>".to_string());
                        } else {
                            let val = if v == "off" { "" } else { v };
                            match runtime.set_cache_ttl(val) {
                                Ok(()) => out.push(format!(
                                    "settings · cache_ttl = {}",
                                    if val.is_empty() { "5m (default)" } else { val }
                                )),
                                Err(e) => out.push(format!("[error] {}", e)),
                            }
                        }
                    }
                    Some(other) => out.push(format!(
                        "unknown setting: {} (iterations · context · turn_timeout · compact_ratio · summary_model · fail_fast · service_tier · reasoning_effort · stt_model · compress_threshold · cache_ttl · memory_chars)",
                        other
                    )),
                    None => {}
                }
            }
        }
        "/theme" => {
            let names = crate::harness::ui::tui::theme::Theme::names();
            if arg.is_empty() || arg == "list" {
                out.push(format!("themes: {}", names.join(", ")));
                out.push("usage: /theme <name>  (TUI also opens a picker)".to_string());
            } else if let Some(t) = crate::harness::ui::tui::theme::Theme::by_name(arg) {
                if crate::harness::ui::tui::theme::theme_locked() {
                    out.push("NO_COLOR set — mono locked".to_string());
                } else {
                    let mut s = crate::config::GlobalSettings::load();
                    s.theme = t.name.to_string();
                    match s.save() {
                        Ok(()) => out.push(format!("theme → {} (saved to config.json)", t.name)),
                        Err(e) => out.push(format!("[error] failed to persist theme: {e}")),
                    }
                }
            } else {
                out.push(format!("unknown theme: {arg} (try {})", names.join(", ")));
            }
        }
        "/copy-code" | "/save-code" => {
            out.push(
                "copy/save last code block is TUI-only (Ctrl+Y / Ctrl+S, or /copy-code /save-code \
                 in the TUI). Use /export to dump the session from the CLI."
                    .to_string(),
            );
        }
        "/usage" | "/tokens" => {
            let ctx = session.approx_tokens();
            let max = runtime.config.max_context_tokens;
            let pct = (ctx * 100).checked_div(max).unwrap_or(0);
            out.push(format!("context · ~{} / {} tokens ({}%)", ctx, max, pct));
            if session.metrics.tokens_saved > 0 {
                out.push(format!(
                    "saved    · ~{} input tokens avoided by compression/aging",
                    session.metrics.tokens_saved
                ));
            }
            out.push("full usage breakdown is shown in the TUI status bar".to_string());
        }
        "/stats" => {
            out.extend(stats::handle_stats_command(runtime, session)?);
        }
        "/new" | "/sessions" | "/agent" | "/skills" | "/compact" => {
            session_cmd::handle_session_cmd(runtime, session, cmd, arg, &mut out).await?;
        }
        "/memory" => {
            let args: Vec<&str> = arg.split_whitespace().collect();
            out.push(memory::handle_memory_command(runtime, &args)?);
        }
        "/index" => {
            let args: Vec<&str> = arg.split_whitespace().collect();
            match index_cmd::handle_index_command(runtime, &args).await {
                Ok(line) => out.push(line),
                Err(e) => out.push(format!("[error] index failed: {e:#}")),
            }
        }
        "/apply-plan" => match apply_plan::handle_apply_plan_command(runtime, session) {
            Ok(lines) => out.extend(lines),
            Err(e) => out.push(format!("[error] apply-plan failed: {e:#}")),
        },
        "/image" => {
            // CLI path: persist a user message with the image so the next turn
            // includes it. The TUI intercepts `/image` earlier for the native
            // file picker + pending-attachment UX (Ctrl/Cmd+V paste).
            if arg.is_empty() {
                out.push(
                    "usage: /image [path] — attach an image (png/jpeg/gif/webp). In the TUI, `/image` opens a file picker and Ctrl/Cmd+V pastes a screenshot."
                        .to_string(),
                );
            } else {
                match crate::harness::session::image::resolve_and_validate(arg, &session.cwd) {
                    Ok(path) => {
                        let path_s = path.to_string_lossy().into_owned();
                        let msg = Message::new(
                            Role::User,
                            vec![
                                crate::harness::session::Part::image(path_s.clone()),
                                crate::harness::session::Part::text("describe this image"),
                            ],
                        );
                        runtime
                            .store
                            .save_message(&session.id, &session.cwd, &msg)?;
                        session.push_message(msg);
                        out.push(format!(
                            "image attached: {} — included in session context",
                            path_s
                        ));
                    }
                    Err(reason) => out.push(format!("[error] {}", reason)),
                }
            }
        }
        "/export" => match export::handle_export_command(runtime, session, arg) {
            Ok(lines) => out.extend(lines),
            Err(e) => out.push(format!("[error] export failed: {e:#}")),
        },
        "/diff" => {
            let cp = &runtime.checkpoints;
            let paths = if arg.is_empty() {
                cp.list()
            } else {
                vec![session.cwd.join(arg)]
            };
            if paths.is_empty() {
                out.push("no file checkpoints yet (files change after write/edit)".to_string());
            }
            for path in paths {
                match cp.diff_since_snapshot(&path) {
                    Ok(diff) => {
                        out.push(format!("diff {} (since snapshot):", path.display()));
                        if diff.trim().is_empty() {
                            out.push("  (no changes)".to_string());
                        } else {
                            for line in diff.lines() {
                                out.push(format!("  {line}"));
                            }
                        }
                    }
                    Err(e) => out.push(format!("[error] {e:#}")),
                }
            }
        }
        "/restore" => {
            let cp = &runtime.checkpoints;
            if arg.is_empty() {
                let paths = cp.list();
                if paths.is_empty() {
                    out.push("no file checkpoints yet".to_string());
                } else {
                    out.push(format!("checkpointed files ({}):", paths.len()));
                    for p in paths {
                        out.push(format!("  {}", p.display()));
                    }
                    out.push("usage: /restore <path>".to_string());
                }
            } else {
                let path = session.cwd.join(arg);
                match cp.restore(&path) {
                    Ok(msg) => out.push(msg),
                    Err(e) => out.push(format!("[error] {e:#}")),
                }
            }
        }
        "/models" | "/model" | "/provider" | "/auth" => {
            provider_cmd::handle_provider_cmd(runtime, cmd, arg, &mut out).await?;
        }
        "/mcp" => {
            let mut parts = arg.split_whitespace();
            let sub = parts.next().unwrap_or("");
            let mcp = runtime.mcp.clone();
            match mcp {
                None => {
                    out.push(
                        "no MCP servers configured (add <base_dir>/mcp.json \
                         or `mcp` section in rustclaw.json)"
                            .to_string(),
                    );
                }
                Some(mgr) => match sub {
                    "" | "list" => {
                        let configured = mgr.configured().await;
                        if configured.is_empty() {
                            out.push("no MCP servers configured".to_string());
                        } else {
                            out.push(format!("mcp servers ({}):", configured.len()));
                            for (name, target, enabled) in configured {
                                let tools = mgr
                                    .tools()
                                    .await
                                    .iter()
                                    .filter(|t| t.server == name)
                                    .count();
                                out.push(format!(
                                    "  {} {} ({}{})",
                                    if enabled { "•" } else { "○" },
                                    name,
                                    target,
                                    if enabled {
                                        format!(", {} tools", tools)
                                    } else {
                                        ", disabled".to_string()
                                    }
                                ));
                            }
                        }
                    }
                    "status" => {
                        for (name, status) in mgr.status_snapshot().await {
                            let label = match status {
                                crate::harness::mcp::McpServerStatus::Connected => {
                                    "connected".to_string()
                                }
                                crate::harness::mcp::McpServerStatus::Failed(e) => {
                                    format!("failed: {e}")
                                }
                                crate::harness::mcp::McpServerStatus::Disabled => {
                                    "disabled".to_string()
                                }
                                crate::harness::mcp::McpServerStatus::PendingTrust => {
                                    let fp = mgr
                                        .server_config(name.as_str())
                                        .await
                                        .map(|cfg| {
                                            crate::harness::mcp::short(
                                                &crate::harness::mcp::fingerprint(
                                                    name.as_str(),
                                                    &cfg,
                                                ),
                                            )
                                        })
                                        .unwrap_or_else(|| "?".to_string());
                                    format!("pending trust (fp {fp}; /mcp trust {name})")
                                }
                            };
                            out.push(format!("  {name}: {label}"));
                        }
                        let store = mgr.trust_store();
                        out.push(format!(
                            "  trust store: {} ({} trusted)",
                            store.path().display(),
                            store.trusted().len()
                        ));
                    }
                    "trust" => {
                        let name = parts.next().unwrap_or("");
                        if name.is_empty() {
                            out.push("usage: /mcp trust <name>".to_string());
                        } else {
                            match mgr.connect_one(name).await {
                                Ok(()) => {
                                    runtime.register_mcp_tools(&mgr).await;
                                    out.push(format!("mcp server `{name}` trusted and connected"));
                                }
                                Err(e) => out.push(format!("[error] {e:#}")),
                            }
                        }
                    }
                    "untrust" => {
                        let name = parts.next().unwrap_or("");
                        if name.is_empty() {
                            out.push("usage: /mcp untrust <name>".to_string());
                        } else {
                            match mgr.untrust_one(name).await {
                                Ok(()) => out.push(format!(
                                    "mcp server `{name}` untrusted and disconnected"
                                )),
                                Err(e) => out.push(format!("[error] {e:#}")),
                            }
                        }
                    }
                    "restart" => {
                        let name = parts.next().unwrap_or("");
                        if name.is_empty() {
                            out.push("usage: /mcp restart <name>".to_string());
                        } else {
                            match mgr.restart(name).await {
                                Ok(()) => out.push(format!("mcp server `{name}` restarted")),
                                Err(e) => out.push(format!("[error] {e:#}")),
                            }
                        }
                    }
                    other => out.push(format!(
                        "usage: /mcp list|status|trust|untrust|restart (got `{other}`)"
                    )),
                },
            }
        }
        "/trust" => permissions_cmd::handle_trust_cmd(runtime, arg, &mut out),
        "/permissions" | "/allow-all-permissions" => {
            permissions_cmd::handle_permissions_cmd(runtime, cmd, arg, &mut out)?;
        }
        "/undo" => {
            // Revert the last user prompt and everything after it (replies +
            // tool results). Reuses the same truncation the TUI's revert action
            // performs, so the DB and in-memory session stay consistent.
            let last_user = session
                .messages
                .iter()
                .rposition(|m| m.role.as_str() == "user");
            match last_user {
                None => out.push("nothing to undo".to_string()),
                Some(idx) => {
                    let msg_id = session.messages[idx].id.clone();
                    match runtime
                        .store
                        .delete_messages_from(&session.id, &session.cwd, &msg_id)
                    {
                        Ok(()) => {
                            session.messages.truncate(idx);
                            session.invalidate_messages_cache();
                            match runtime.store.save_session(session) {
                                Ok(()) => {
                                    out.push("session reverted to before last prompt".to_string());
                                }
                                Err(e) => out.push(format!("[error] failed to save: {}", e)),
                            }
                        }
                        Err(e) => out.push(format!("[error] failed to revert: {}", e)),
                    }
                }
            }
        }
        "/fork" => {
            // Fork: copy messages 0..N (default: all) of the active session
            // into a brand-new session, then switch to it (same mechanism as
            // /sessions select).
            let n = if arg.is_empty() {
                None
            } else {
                match arg.parse::<usize>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        out.push(
                            "usage: /fork [N] — N must be a number of messages to copy".to_string(),
                        );
                        return Ok(CommandOutcome::Continue(out));
                    }
                }
            };
            if session.messages.is_empty() {
                out.push("nothing to fork: this session has no messages".to_string());
            } else {
                let take = n
                    .unwrap_or(session.messages.len())
                    .min(session.messages.len());
                let mut forked = runtime.store.create_session(&session.agent, &session.cwd)?;
                forked.skills = session.skills.clone();
                forked.title = session.title.clone();
                for msg in &session.messages[..take] {
                    // Message ids are globally unique (PRIMARY KEY), so the
                    // fork gets fresh ids while preserving role/parts/time.
                    let mut copy = msg.clone();
                    copy.id = crate::harness::session::new_id();
                    runtime.store.save_message(&forked.id, &forked.cwd, &copy)?;
                    forked.push_message(copy);
                }
                runtime.store.save_session(&forked)?;
                match runtime.load_session(&forked.id)? {
                    Some(mut loaded) => {
                        let note = if runtime.config.is_configured() {
                            match runtime.maybe_compact(&mut loaded, false, None).await {
                                Ok(n) if n > 0 => format!(" · auto-compacted {n} message(s)"),
                                Ok(_) => String::new(),
                                Err(e) => format!(" · auto-compact failed: {e}"),
                            }
                        } else {
                            String::new()
                        };
                        *session = loaded;
                        out.push(format!(
                            "forked session {} → {} ({} message(s) copied){note}",
                            session.id, forked.id, take
                        ));
                    }
                    None => out.push(format!(
                        "forked session {} ({} message(s) copied) — use /sessions select {}",
                        forked.id, take, forked.id
                    )),
                }
            }
        }
        "/record" => {
            let mut parts = arg.split_whitespace();
            match parts.next().unwrap_or("") {
                "on" => {
                    let path = replay::recording_path(&session.id);
                    match runtime.event_recorder.start(path.clone()) {
                        Ok(existing) => out.push(format!(
                            "recording events → {} (append; {} line(s) already there)",
                            path.display(),
                            existing
                        )),
                        Err(e) => out.push(format!("[error] {e:#}")),
                    }
                }
                "off" => match runtime.event_recorder.stop() {
                    Some((path, n)) => out.push(format!(
                        "recording stopped: {} event(s) → {}",
                        n,
                        path.display()
                    )),
                    None => out.push("not recording".to_string()),
                },
                "status" => match runtime.event_recorder.status() {
                    Some((path, n)) => out.push(format!("recording: {} ({} event(s))", path, n)),
                    None => out.push("not recording (use /record on)".to_string()),
                },
                _ => out.push("usage: /record on|off|status".to_string()),
            }
        }
        "/replay" => {
            if arg.is_empty() {
                out.push(
                    "usage: /replay <events.jsonl> — re-render a recorded event stream".to_string(),
                );
            } else {
                let path = session.cwd.join(arg);
                let path = if path.exists() {
                    path
                } else {
                    std::path::PathBuf::from(arg)
                };
                match replay::read_events(&path) {
                    Ok((events, skipped)) => {
                        let mut rendered = 0usize;
                        for ev in &events {
                            for line in replay::render_event_lines(ev) {
                                out.push(line);
                            }
                            if !matches!(
                                ev,
                                crate::harness::event::HarnessEvent::MessageUpdated { .. }
                            ) {
                                rendered += 1;
                            }
                        }
                        let note = if skipped > 0 {
                            format!(" · {} malformed line(s) skipped", skipped)
                        } else {
                            String::new()
                        };
                        out.push(format!(
                            "replayed {} event(s) from {}{}",
                            rendered,
                            path.display(),
                            note
                        ));
                    }
                    Err(e) => out.push(format!("[error] {e:#}")),
                }
            }
        }
        "/exit" | "/quit" => return Ok(CommandOutcome::Exit),
        _ => out.push(format!("unknown command: {} (try /help)", cmd)),
    }
    Ok(CommandOutcome::Continue(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::harness::session::{Message, Part, Role};
    use crate::harness::tool::context::{PermissionAskInput, PermissionAsker, UserAsker};
    use crate::harness::tool::registry::ToolRegistry;
    use std::sync::Arc;

    struct AllowAsker;
    #[async_trait::async_trait]
    impl PermissionAsker for AllowAsker {
        async fn ask(&self, _req: PermissionAskInput) -> bool {
            true
        }
    }
    struct NoUserAsker;
    #[async_trait::async_trait]
    impl UserAsker for NoUserAsker {
        async fn ask(&self, _q: String, _o: Vec<String>) -> Option<String> {
            None
        }
    }

    fn test_runtime(dir: &std::path::Path) -> Result<SessionRuntime> {
        let http = crate::harness::provider::HttpConfig {
            client: crate::harness::provider::build_http_client(),
            base_url: "https://api.deepinfra.com/v1/openai".to_string(),
            api_key: "sk-initial-test-key-123456".to_string(),
        };
        let provider =
            crate::harness::provider::opencode_go::build_provider("deepinfra", http, false, "")?;
        let db = dir.join("test.db");
        SessionRuntime::new_in(
            dir,
            provider,
            ToolRegistry::builder().build(),
            RuntimeConfig {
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
    async fn test_undo_reverts_last_turn() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();

        // First user turn + assistant reply.
        let m1 = Message::user("first prompt");
        session.push_message(m1.clone());
        rt.store
            .save_message(&session.id, &session.cwd, &m1)
            .unwrap();
        let a1 = Message::new(Role::Assistant, vec![Part::text("first reply")]);
        session.push_message(a1.clone());
        rt.store
            .save_message(&session.id, &session.cwd, &a1)
            .unwrap();

        // Second user turn + assistant reply (the one to undo).
        let m2 = Message::user("second prompt");
        session.push_message(m2.clone());
        rt.store
            .save_message(&session.id, &session.cwd, &m2)
            .unwrap();
        let a2 = Message::new(Role::Assistant, vec![Part::text("second reply")]);
        session.push_message(a2.clone());
        rt.store
            .save_message(&session.id, &session.cwd, &a2)
            .unwrap();

        assert_eq!(session.messages.len(), 4);

        let outcome = handle(&mut rt, &mut session, "/undo").await.unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("reverted")));

        // Only the first user + assistant remain.
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].parts[0].as_text(), Some("first prompt"));
        assert_eq!(session.messages[1].parts[0].as_text(), Some("first reply"));

        // Persisted state matches.
        let loaded = rt
            .store
            .load_session(&session.id, &session.cwd)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.messages.len(), 2);
    }

    #[tokio::test]
    async fn test_undo_empty_session_reports_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();

        let outcome = handle(&mut rt, &mut session, "/undo").await.unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("nothing to undo")));
    }

    #[tokio::test]
    async fn test_permissions_set_list_rm_persists() {
        use crate::harness::permission::Rule;
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();

        // set
        let outcome = handle(&mut rt, &mut session, "/permissions set bash allow")
            .await
            .unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("bash = allow")));

        // Persisted in rustclaw.json.
        let proj = crate::harness::project::config_file::ProjectConfig::load(dir.path());
        assert_eq!(proj.permission.tools.get("bash"), Some(&Rule::Allow));

        // list
        let outcome = handle(&mut rt, &mut session, "/permissions").await.unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("bash = allow")));

        // rm
        let outcome = handle(&mut rt, &mut session, "/permissions rm bash")
            .await
            .unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("removed")));

        let proj = crate::harness::project::config_file::ProjectConfig::load(dir.path());
        assert!(!proj.permission.tools.contains_key("bash"));
    }

    #[tokio::test]
    async fn test_allow_all_permissions_grants_and_persists() {
        use crate::harness::permission::Rule;
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();

        let outcome = handle(&mut rt, &mut session, "/allow-all-permissions")
            .await
            .unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("all permissions granted")));

        // Every builtin tool is persisted as allow in rustclaw.json.
        let proj = crate::harness::project::config_file::ProjectConfig::load(dir.path());
        for tool in crate::harness::permission::ALL_TOOLS {
            assert_eq!(
                proj.permission.tools.get(*tool),
                Some(&Rule::Allow),
                "tool `{}` should be persisted as allow",
                tool
            );
        }

        // The live engine now allows a mutating tool inside the project.
        let cwd = std::path::Path::new(dir.path());
        assert_eq!(
            rt.permission.check(
                "edit",
                Some(&dir.path().join("x.rs").to_string_lossy()),
                cwd
            ),
            crate::harness::permission::PermissionDecision::Allow
        );
        // Paths outside the project still escalate to Ask.
        assert_eq!(
            rt.permission.check("edit", Some("/etc/passwd"), cwd),
            crate::harness::permission::PermissionDecision::Ask
        );
    }

    #[tokio::test]
    async fn test_permissions_set_rejects_unknown_rule() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();

        let outcome = handle(&mut rt, &mut session, "/permissions set bash maybe")
            .await
            .unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("unknown rule")));
    }

    async fn seed_session(rt: &mut SessionRuntime, session: &mut Session, n: usize) {
        for i in 0..n {
            let m = Message::user(format!("prompt {i}"));
            session.push_message(m.clone());
            rt.store
                .save_message(&session.id, &session.cwd, &m)
                .unwrap();
        }
    }

    #[tokio::test]
    async fn test_fork_copies_first_n_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();
        seed_session(&mut rt, &mut session, 5).await;

        let original_id = session.id.clone();
        let outcome = handle(&mut rt, &mut session, "/fork 3").await.unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("3 message(s) copied")));

        // Active session switched to the fork, with exactly 3 messages.
        assert_ne!(session.id, original_id);
        assert_eq!(session.messages.len(), 3);
        assert_eq!(session.messages[0].parts[0].as_text(), Some("prompt 0"));
        assert_eq!(session.messages[2].parts[0].as_text(), Some("prompt 2"));

        // Original session intact with all 5 messages.
        let original = rt
            .store
            .load_session(&original_id, &session.cwd)
            .unwrap()
            .unwrap();
        assert_eq!(original.messages.len(), 5);
    }

    #[tokio::test]
    async fn test_fork_default_copies_all_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();
        seed_session(&mut rt, &mut session, 5).await;

        let outcome = handle(&mut rt, &mut session, "/fork").await.unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("5 message(s) copied")));
        assert_eq!(session.messages.len(), 5);
    }

    #[tokio::test]
    async fn test_fork_empty_session_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();

        let outcome = handle(&mut rt, &mut session, "/fork").await.unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("nothing to fork")));
    }

    #[tokio::test]
    async fn test_fork_invalid_n_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();
        seed_session(&mut rt, &mut session, 2).await;

        let outcome = handle(&mut rt, &mut session, "/fork abc").await.unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("must be a number")));
    }

    #[tokio::test]
    async fn test_doctor_reports_system_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();

        let outcome = handle(&mut rt, &mut session, "/doctor").await.unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        assert!(lines.iter().any(|l| l.contains("system dependencies")));
        // Every known dep must be mentioned (installed or missing).
        for dep in crate::harness::deps::KNOWN_DEPS {
            assert!(
                lines.iter().any(|l| l.contains(dep.name)),
                "expected /doctor to mention {}",
                dep.name
            );
        }
    }

    #[tokio::test]
    async fn test_commands_help_lists_theme_models_cursor_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(dir.path()).unwrap();
        let mut session = rt.create_session("build").await.unwrap();
        let outcome = handle(&mut rt, &mut session, "/help").await.unwrap();
        let CommandOutcome::Continue(lines) = outcome else {
            panic!("expected Continue");
        };
        let blob = lines.join(" ");
        assert!(blob.contains("/theme"), "{blob}");
        assert!(blob.contains("/models"), "{blob}");
        assert!(blob.contains("/cursor"), "{blob}");
        assert!(blob.contains("/settings"), "{blob}");
        assert!(blob.contains("/audio-settings"), "{blob}");
    }
}
