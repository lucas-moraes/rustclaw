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
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub struct CliAsker {
    pub engine: Arc<PermissionEngine>,
    always: AtomicBool,
}

impl CliAsker {
    pub fn new(engine: Arc<PermissionEngine>) -> Self {
        Self {
            engine,
            always: AtomicBool::new(false),
        }
    }
}

#[async_trait::async_trait]
impl PermissionAsker for CliAsker {
    async fn ask(&self, request: PermissionAskInput) -> bool {
        if self.always.load(Ordering::Relaxed) {
            return true;
        }
        let tool = request.tool.clone();
        let answer = blocking_read_line(move || {
            eprint!("\n[permission] {} ", request.tool);
            if let Some(p) = &request.path {
                eprint!("(path: {}) ", p);
            }
            eprint!("{}\n  allow? [y]es/[n]o/[a]lways: ", request.args_summary);
        })
        .await;
        match parse_permission_response(answer) {
            CliPermissionResponse::Once => true,
            CliPermissionResponse::Always => {
                self.always.store(true, Ordering::Relaxed);
                self.engine.set_always_allow(&tool);
                true
            }
            CliPermissionResponse::Deny => false,
        }
    }
}

pub struct CliUserAsker;

#[async_trait::async_trait]
impl UserAsker for CliUserAsker {
    async fn ask(&self, question: String, options: Vec<String>) -> Option<String> {
        let prompt_options = options.clone();
        let answer = blocking_read_line(move || {
            eprint!("\n[question] {}\n", question);
            for (i, opt) in prompt_options.iter().enumerate() {
                eprintln!("  {}. {}", i + 1, opt);
            }
            eprint!("> ");
        })
        .await
        .ok()??;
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

// Shared by permission and user questions, including prompts from concurrent tools.
static CLI_PROMPT_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, PartialEq, Eq)]
enum CliPermissionResponse {
    Once,
    Always,
    Deny,
}

fn parse_permission_response(answer: io::Result<Option<String>>) -> CliPermissionResponse {
    match answer {
        Ok(Some(answer)) => match answer.to_ascii_lowercase().as_str() {
            "y" | "yes" | "" => CliPermissionResponse::Once,
            "a" | "always" => CliPermissionResponse::Always,
            _ => CliPermissionResponse::Deny,
        },
        Ok(None) | Err(_) => CliPermissionResponse::Deny,
    }
}

/// Keeps EOF distinct from an explicitly entered empty line.
fn read_prompt_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    reader.lines().next().transpose()
}

/// Serializes the entire prompt/read pair on a blocking task, not the async runtime.
async fn blocking_read_line(prompt: impl FnOnce() + Send + 'static) -> io::Result<Option<String>> {
    tokio::task::spawn_blocking(move || {
        let _guard = CLI_PROMPT_LOCK
            .lock()
            .map_err(|_| io::Error::other("CLI prompt lock poisoned"))?;
        prompt();
        io::stderr().flush()?;
        read_prompt_line(&mut io::stdin().lock())
    })
    .await
    .map_err(io::Error::other)?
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
    fn test_permission_parser_requires_input_not_eof_or_error() {
        assert_eq!(
            parse_permission_response(Ok(None)),
            CliPermissionResponse::Deny
        );
        assert_eq!(
            parse_permission_response(Err(io::Error::other("read failed"))),
            CliPermissionResponse::Deny
        );
        assert_eq!(
            parse_permission_response(Ok(Some(String::new()))),
            CliPermissionResponse::Once
        );
        assert_eq!(
            parse_permission_response(Ok(Some("YES".into()))),
            CliPermissionResponse::Once
        );
        assert_eq!(
            parse_permission_response(Ok(Some("always".into()))),
            CliPermissionResponse::Always
        );
        assert_eq!(
            parse_permission_response(Ok(Some("no".into()))),
            CliPermissionResponse::Deny
        );
    }

    #[test]
    fn test_prompt_reader_distinguishes_enter_and_eof() {
        assert_eq!(read_prompt_line(&mut io::Cursor::new(b"")).unwrap(), None);
        assert_eq!(
            read_prompt_line(&mut io::Cursor::new(b"\n")).unwrap(),
            Some(String::new())
        );
        assert_eq!(
            read_prompt_line(&mut io::Cursor::new(b"\r\n")).unwrap(),
            Some(String::new())
        );
        assert_eq!(
            read_prompt_line(&mut io::Cursor::new(b"y")).unwrap(),
            Some("y".into())
        );
        assert_eq!(
            parse_permission_response(read_prompt_line(&mut io::Cursor::new(b""))),
            CliPermissionResponse::Deny
        );
    }

    #[test]
    fn test_prompt_reader_propagates_error_and_permission_denies() {
        struct FailedReader;
        impl io::Read for FailedReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("read failed"))
            }
        }
        let mut reader = io::BufReader::new(FailedReader);
        let error = read_prompt_line(&mut reader).unwrap_err();
        assert_eq!(error.to_string(), "read failed");
        assert_eq!(
            parse_permission_response(Err(error)),
            CliPermissionResponse::Deny
        );
    }
}
