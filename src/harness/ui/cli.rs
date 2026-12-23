//! Streaming CLI for the harness. REPL with slash commands, live event output,
//! and stdin-based permission/user prompts.

use crate::harness::event::{EventReceiver, HarnessEvent, ToolStatus};
use crate::harness::permission::PermissionEngine;
use crate::harness::runtime::SessionRuntime;
use crate::harness::tool::context::{PermissionAskInput, PermissionAsker, UserAsker};
use crate::harness::ui::commands;
use crate::harness::ui::commands::replay::EventRecorder;
use anyhow::Result;
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;
use std::io::IsTerminal;
use std::sync::Arc;

pub struct CliAsker {
    pub engine: Arc<PermissionEngine>,
}

impl CliAsker {
    pub fn new(engine: Arc<PermissionEngine>) -> Self {
        Self { engine }
    }
}

#[async_trait::async_trait]
impl PermissionAsker for CliAsker {
    async fn ask(&self, request: PermissionAskInput) -> bool {
        eprint!("\n[permission] {} ", request.tool);
        if let Some(p) = &request.path {
            eprint!("(path: {}) ", p);
        }
        eprint!("{}\n  allow? [y]es/[n]o/[a]lways: ", request.args_summary);
        match parse_permission_answer(blocking_read_line()) {
            PermissionAnswer::Once => true,
            PermissionAnswer::Always => {
                // The engine remembers it for this tool only.
                self.engine.set_always_allow(&request.tool);
                true
            }
            PermissionAnswer::Deny => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PermissionAnswer {
    Once,
    Always,
    Deny,
}

/// `None` means stdin ended or could not be read: nobody answered, so it
/// denies. An empty line is the user pressing Enter, which approves.
fn parse_permission_answer(line: Option<String>) -> PermissionAnswer {
    match line.map(|l| l.to_lowercase()).as_deref() {
        Some("" | "y" | "yes") => PermissionAnswer::Once,
        Some("a" | "always") => PermissionAnswer::Always,
        _ => PermissionAnswer::Deny,
    }
}

pub struct CliUserAsker;

#[async_trait::async_trait]
impl UserAsker for CliUserAsker {
    async fn ask(&self, question: String, options: Vec<String>) -> Option<String> {
        eprint!("\n[question] {}\n", question);
        for (i, opt) in options.iter().enumerate() {
            eprintln!("  {}. {}", i + 1, opt);
        }
        eprint!("> ");
        let answer = blocking_read_line().unwrap_or_default();
        if answer.is_empty() {
            return None;
        }
        // Allow selecting an option by number.
        if let Ok(num) = answer.trim().parse::<usize>() {
            if num >= 1 && num <= options.len() {
                return Some(options[num - 1].clone());
            }
        }
        Some(answer)
    }
}

/// Reads a line on a blocking task to avoid stalling the runtime.
fn blocking_read_line() -> Option<String> {
    std::io::stdin().lines().next().and_then(|r| r.ok())
}

/// Consumes events and renders them to the terminal.
/// Events from subagent (child) sessions are prefixed with `[agent#n]` so the
/// parent transcript stays readable.
pub async fn print_events(mut rx: EventReceiver, recorder: Option<Arc<EventRecorder>>) {
    let mut streaming_text = false;
    let mut child_labels: std::collections::HashMap<String, String> = Default::default();
    let mut next_child = 1usize;
    while let Some(event) = rx.recv().await {
        if let Some(rec) = &recorder {
            rec.record(&event);
        }
        // Child sessions: prefix + suppress text streaming (only tool activity).
        let child_prefix = match event.parent_session_id() {
            Some(_) => {
                let sid = event.session_id().unwrap_or("").to_string();
                let label = child_labels
                    .entry(sid)
                    .or_insert_with(|| {
                        let n = next_child;
                        next_child += 1;
                        format!("[sub#{}]", n)
                    })
                    .clone();
                format!("  {} ", label)
            }
            None => String::new(),
        };
        match event {
            HarnessEvent::TextDelta { delta, .. } => {
                if !child_prefix.is_empty() {
                    // Child text is not streamed; the summary arrives via ToolEnd.
                    continue;
                }
                if !streaming_text {
                    print!("\nassistant: ");
                    streaming_text = true;
                }
                print!("{}", delta);
                flush_stdout();
            }
            HarnessEvent::ReasoningDelta { delta, .. } => {
                // Rendered faint with a `· thinking:` prefix (one line per delta).
                if !child_prefix.is_empty() {
                    continue;
                }
                let text = delta.trim();
                if !text.is_empty() {
                    println!("{}· thinking: {}", child_prefix, text);
                    flush_stdout();
                }
            }
            HarnessEvent::MessageUpdated { .. } => {
                if streaming_text {
                    println!();
                    streaming_text = false;
                    flush_stdout();
                }
            }
            HarnessEvent::ToolStart { name, input, .. } => {
                if streaming_text {
                    println!();
                    streaming_text = false;
                }
                println!(
                    "\n{}● {}",
                    child_prefix,
                    tool_card(&name, &input.to_string())
                );
                flush_stdout();
            }
            HarnessEvent::ToolEnd {
                name,
                status,
                title,
                ..
            } => {
                let mark = match status {
                    ToolStatus::Completed => "✓",
                    ToolStatus::Error => "✗",
                    _ => "·",
                };
                let label = if title.is_empty() { name } else { title };
                println!("{}{} {}", child_prefix, mark, label);
                flush_stdout();
            }
            HarnessEvent::CompactionStarted { .. } => {
                println!("\n{}[compacting context…]", child_prefix);
            }
            HarnessEvent::AutoContinue {
                round,
                total,
                reason,
                ..
            } => {
                println!(
                    "\n{}[auto-continue {}/{}] {} — resuming…",
                    child_prefix, round, total, reason
                );
            }
            HarnessEvent::CompactionFinished {
                summarized_messages,
                ..
            } => {
                println!(
                    "{}[compaction: summarized {} message(s)]",
                    child_prefix, summarized_messages
                );
            }
            HarnessEvent::Error { message, .. } => {
                println!("\n{}[error] {}", child_prefix, message);
            }
            HarnessEvent::Rollback { paths, .. } => {
                println!(
                    "\n{}[rollback] restored {} file(s): {}",
                    child_prefix,
                    paths.len(),
                    paths.join(", ")
                );
                flush_stdout();
            }
            HarnessEvent::PermissionAsk { .. } | HarnessEvent::PermissionResolved { .. } => {}
            HarnessEvent::BudgetWarn { message, .. } => {
                println!("\n[budget] {}", message);
                flush_stdout();
            }
            HarnessEvent::RunStarted { .. } => {
                if child_prefix.is_empty() {
                    // Progress hint: the model may think for a while before the
                    // first delta/tool arrives.
                    print!("\nworking… ");
                    flush_stdout();
                }
            }
            HarnessEvent::RunFinished { .. } => {
                if child_prefix.is_empty() {
                    println!();
                    flush_stdout();
                }
            }
            HarnessEvent::UserMessage { .. } => {}
            HarnessEvent::JobFinished {
                job_id, exit_code, ..
            } => {
                println!(
                    "\n{}[background job {} finished · exit {}]",
                    child_prefix,
                    job_id,
                    exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into())
                );
                flush_stdout();
            }
        }
    }
}

fn tool_card(name: &str, args: &str) -> String {
    let preview = crate::harness::session::preview(args, 100);
    format!("{} {}", name, preview)
}

fn flush_stdout() {
    use std::io::Write;
    let _ = std::io::stdout().flush();
}

/// Runs the interactive harness CLI.
pub async fn run(config: crate::config::RuntimeConfig, cwd: std::path::PathBuf) -> Result<()> {
    let db_path = data_db_path();
    let permission = Arc::new(PermissionEngine::default());
    let asker = Arc::new(CliAsker::new(permission.clone()));
    let user_asker = Arc::new(CliUserAsker);

    let registry = crate::harness::runtime::build_default_registry();
    let mut runtime = SessionRuntime::from_config_in(
        &cwd,
        &config,
        registry,
        &db_path,
        permission.clone(),
        asker,
        user_asker,
    )?;
    runtime.init_mcp().await;
    if let Some(notice) = runtime.trust_notice() {
        eprintln!("{notice}");
    }

    // Reopen the most recently used session of this project when one exists;
    // otherwise start a fresh session.
    let mut session = match runtime.load_last_session()? {
        Some(s) => s,
        None => {
            runtime
                .create_session(&runtime.config.default_agent)
                .await?
        }
    };

    // Auto-compact oversized sessions on open so the first turn doesn't start
    // already over the context budget.
    if runtime.config.is_configured() {
        match runtime.maybe_compact(&mut session, false, None).await {
            Ok(n) if n > 0 => {
                println!("[auto-compact] summarized {n} message(s) on open");
            }
            Ok(_) => {}
            Err(e) => eprintln!("[warn] auto-compact on open failed: {e}"),
        }
    }

    // Warn (non-fatally) when the tavily tool service has no token: web_search
    // still works via the HTML fallback, but with lower quality. `/auth` sets it.
    if let Some(hint) = crate::harness::tool::web_search::tavily_status_hint() {
        eprintln!("{}", hint);
    }

    println!(
        "RustClaw harness — agent: {}, model: {}",
        session.agent, runtime.config.model
    );
    println!("Working directory: {}", cwd.display());

    // Choose skills for this session's memory (empty = none). Only prompt
    // interactively when stdin is a TTY; when input is piped, rely on the
    // RUSTCLAW_SKILLS env var so the first piped line is not consumed.
    if !runtime.skills.skills.is_empty() {
        let names = runtime.skills.names().join(", ");
        println!("Available skills (session memory): {}", names);
        if let Ok(env) = std::env::var("RUSTCLAW_SKILLS") {
            for id in env.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
                if runtime.skills.get(id).is_some() {
                    session
                        .skills
                        .push(crate::harness::skill::SessionSkill::new(id, true));
                }
            }
            println!("skills from RUSTCLAW_SKILLS: {}", session.skills.len());
        } else if std::io::stdin().is_terminal() {
            println!("skills (comma-separated ids, empty = none):");
            if let Some(Ok(line)) = std::io::stdin().lines().next() {
                if !line.trim().is_empty() {
                    for id in line.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        if runtime.skills.get(id).is_some() {
                            session
                                .skills
                                .push(crate::harness::skill::SessionSkill::new(id, true));
                        }
                    }
                }
            }
        }
        runtime.store.save_session(&session)?;
        if !session.skills.is_empty() {
            println!(
                "session skills: {}",
                session
                    .skills
                    .iter()
                    .map(|s| s.skill_id.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    println!("Type /help for commands.\n");

    let mut editor = DefaultEditor::new()?;

    loop {
        let line = match editor.readline(&format!("{} › ", session.agent)) {
            Ok(line) => line,
            Err(ReadlineError::Interrupted | ReadlineError::Eof) => break,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        // Slash commands are handled separately; everything else is a prompt.
        if line.trim().starts_with('/') {
            match commands::handle(&mut runtime, &mut session, line.trim()).await? {
                crate::harness::ui::commands::CommandOutcome::Exit => break,
                crate::harness::ui::commands::CommandOutcome::Continue(lines) => {
                    for l in lines {
                        println!("{}", l);
                    }
                }
            }
            continue;
        }

        let (tx, rx) = crate::harness::event::event_channel();
        let recorder = runtime.event_recorder.clone();
        let printer = tokio::spawn(print_events(rx, Some(recorder)));

        let result = runtime
            .prompt(
                &mut session,
                &tx,
                &line,
                crate::harness::tool::context::AbortSignal::new(),
                None,
            )
            .await;
        // Drop the sender so the printer's recv() returns and the task can end.
        drop(tx);
        let _ = printer.await;

        match result {
            Ok(r) => {
                println!("\n[iterations: {}]", r.iterations);
            }
            Err(e) => {
                eprintln!("\n[error] {}", e);
            }
        }
        let _ = editor.add_history_entry(&line);
    }

    println!("\nbye.");
    Ok(())
}

fn data_db_path() -> std::path::PathBuf {
    crate::harness::paths::harness_db()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_end_of_input_denies_permission() {
        let parse = |s: &str| parse_permission_answer(Some(s.to_string()));
        assert_eq!(parse_permission_answer(None), PermissionAnswer::Deny);
        assert_eq!(parse(""), PermissionAnswer::Once);
        assert_eq!(parse("Y"), PermissionAnswer::Once);
        assert_eq!(parse("always"), PermissionAnswer::Always);
        assert_eq!(parse("n"), PermissionAnswer::Deny);
        assert_eq!(parse("what?"), PermissionAnswer::Deny);
    }
}
