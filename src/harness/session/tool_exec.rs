//! Tool execution for the session processor.
//!
//! Extracted from `processor.rs`: runs the pending tool calls of an assistant
//! message concurrently (JoinSet), permission-checked, with panic isolation
//! so one broken tool does not contaminate the rest of the batch.

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures_util::FutureExt as _;

use crate::harness::event::{HarnessEvent, ToolStatus};
use crate::harness::session::processor::SessionProcessor;
use crate::harness::session::verification::WorkingTree;
use crate::harness::session::{Message, Part, Session, ToolPart};
use crate::harness::tool::context::ToolContext;

/// Reads the process exit code a tool reported in its result metadata.
/// Returns `None` when absent or not a valid `i32`. This is the stable signal
/// the verification gate reads; it survives output truncation, unlike the
/// `[exit: N]` suffix.
fn exit_code_from_metadata(metadata: &serde_json::Value) -> Option<i32> {
    metadata
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .and_then(|n| i32::try_from(n).ok())
}

/// Executes all pending tool calls of the assistant message `assistant_id`,
/// applying results back onto the session in completion order. Aborts the
/// remaining batch if the shared abort signal fires mid-execution.
pub async fn execute_tool_calls(
    processor: &SessionProcessor,
    session: &mut Session,
    assistant_id: &str,
    ctx: &ToolContext,
) {
    // Mark running + emit start events.
    let pending: Vec<(String, String, serde_json::Value)> = {
        let Some(msg) = session.messages.iter_mut().find(|m| m.id == *assistant_id) else {
            return;
        };
        msg.parts
            .iter_mut()
            .filter_map(|p| match p {
                Part::Tool(t) => Some(t),
                _ => None,
            })
            .filter(|t| t.status == ToolStatus::Pending)
            .map(|t| {
                t.status = ToolStatus::Running;
                processor.emit(HarnessEvent::ToolStart {
                    session_id: session.id.clone(),
                    message_id: assistant_id.to_string(),
                    tool_id: t.id.clone(),
                    name: t.name.clone(),
                    input: t.input.clone(),
                    parent_session_id: None,
                    depth: ctx.depth,
                });
                (t.id.clone(), t.name.clone(), t.input.clone())
            })
            .collect()
    };
    // Ledger: record file touches and subagent spawns as soon as the calls are
    // known (before execution), so the facts survive even if a tool fails.
    for (_, name, input) in &pending {
        if let (Some(path), Some(op)) = (
            crate::harness::session::ledger::file_path_from_tool(name, input),
            crate::harness::session::ledger::file_op_from_tool(name),
        ) {
            session.ledger.touch_file(&path, op);
        }
        if name == "task" {
            let agent = input["agent"].as_str().unwrap_or("explore");
            session.ledger.record_subagent(agent);
            session.metrics.record_subagent();
        }
        if name == "bash" {
            if let Some(cmd) = input["command"].as_str() {
                session.ledger.record_command(cmd);
            }
        }
    }
    if let Some(msg) = session.messages.iter().find(|m| m.id == *assistant_id) {
        let snapshot = msg.clone();
        processor
            .persist(&session.id, &session.cwd, &snapshot)
            .await;
    }

    // R6: pre-iteration state of every file a *mutable* tool call touches, so
    // the whole batch can be rolled back if it fails entirely. Each call adds
    // its file right before running: a denied or blocked call never touched
    // anything, so its file (which the user may be editing) is left alone.
    let iteration_snapshot =
        std::sync::Arc::new(std::sync::Mutex::new(IterationSnapshot::default()));

    // Delivery tracking: the revision *before* this batch. Any verification
    // that started in this batch is stamped with it, so a mutation recorded
    // later in the same batch (or a later one) invalidates the check.
    let batch_started_revision = ctx.delivery.revision();
    let inputs: std::collections::HashMap<String, serde_json::Value> = pending
        .iter()
        .map(|(id, _, input)| (id.clone(), input.clone()))
        .collect();

    // Spawn executions (permission-checked, then run concurrently).
    let mut join_set = tokio::task::JoinSet::new();
    for (tool_id, name, input) in pending {
        if ctx.abort.is_aborted() {
            if let Some(msg) = session.messages.iter_mut().find(|m| m.id == *assistant_id) {
                if let Some(t) = found_tool(msg, &tool_id) {
                    if t.status == ToolStatus::Pending || t.status == ToolStatus::Running {
                        t.status = ToolStatus::Error;
                        t.error = Some("aborted".to_string());
                    }
                }
            }
            continue;
        }
        let registry = processor.registry.clone();
        let snapshot = iteration_snapshot.clone();
        let mut ctx2 = ctx.clone();
        ctx2.session_id = session.id.clone();
        join_set.spawn(async move {
            if ctx2.abort.is_aborted() {
                return (tool_id, name, Err("aborted".to_string()));
            }
            let result = match ctx2.check_permission(&name, &input).await {
                Ok(()) => {
                    if ctx2.abort.is_aborted() {
                        Err("aborted".to_string())
                    } else {
                        match crate::harness::hooks::run_pre_tool(
                            &ctx2.hooks,
                            &name,
                            &input,
                            ctx2.cwd.path(),
                        )
                        .await
                        {
                            Ok(()) => {
                                snapshot.lock().unwrap_or_else(|e| e.into_inner()).capture(
                                    &name,
                                    &input,
                                    ctx2.cwd.path(),
                                );
                                // Catch panics so one broken tool does
                                // not contaminate the rest of the batch
                                // (JoinSet would otherwise lose the
                                // tool_id and mark every Running tool
                                // as Error).
                                let fut_name = name.clone();
                                let fut = async move {
                                    let out =
                                        registry.execute(&fut_name, input.clone(), &ctx2).await;
                                    crate::harness::hooks::spawn_post_tool(
                                        &ctx2.hooks,
                                        &fut_name,
                                        &input,
                                        ctx2.cwd.path(),
                                    );
                                    out
                                };
                                match tokio::task::spawn(async move {
                                    #[cfg(panic = "unwind")]
                                    {
                                        AssertUnwindSafe(fut).catch_unwind().await.unwrap_or_else(
                                            |p| {
                                                Err(format!("tool panicked: {}", panic_message(&p)))
                                            },
                                        )
                                    }
                                    #[cfg(not(panic = "unwind"))]
                                    {
                                        fut.await
                                    }
                                })
                                .await
                                {
                                    Ok(r) => r,
                                    Err(e) if e.is_cancelled() => Err("aborted".to_string()),
                                    Err(e) => Err(format!("tool task failed: {}", e)),
                                }
                            }
                            Err(e) => Err(e),
                        }
                    }
                }
                Err(e) => Err(e),
            };
            (tool_id, name, result)
        });
    }

    // Apply results in completion order. Esc mid-batch aborts the rest.
    while !join_set.is_empty() {
        if ctx.abort.is_aborted() {
            join_set.abort_all();
            if let Some(msg) = session.messages.iter_mut().find(|m| m.id == *assistant_id) {
                for p in &mut msg.parts {
                    if let Part::Tool(t) = p {
                        if t.status == ToolStatus::Running || t.status == ToolStatus::Pending {
                            t.status = ToolStatus::Error;
                            t.error = Some("aborted".to_string());
                            processor.emit(HarnessEvent::ToolEnd {
                                session_id: session.id.clone(),
                                message_id: assistant_id.to_string(),
                                tool_id: t.id.clone(),
                                name: t.name.clone(),
                                status: ToolStatus::Error,
                                title: String::new(),
                                output_preview: "aborted".to_string(),
                                diff: None,
                                parent_session_id: None,
                                depth: ctx.depth,
                            });
                        }
                    }
                }
            }
            break;
        }
        let joined = tokio::select! {
            biased;
            _ = async {
                loop {
                    if ctx.abort.is_aborted() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            } => {
                continue;
            }
            j = join_set.join_next() => j,
        };
        let Some(joined) = joined else { break };
        let (tool_id, name, result) = match joined {
            Ok(tuple) => tuple,
            Err(e) => {
                if e.is_cancelled() {
                    continue;
                }
                if let Some(msg) = session.messages.iter_mut().find(|m| m.id == *assistant_id) {
                    for p in &mut msg.parts {
                        if let Part::Tool(t) = p {
                            if t.status == ToolStatus::Running {
                                t.status = ToolStatus::Error;
                                t.error = Some(format!("tool task failed: {}", e));
                            }
                        }
                    }
                }
                continue;
            }
        };

        match result {
            Ok(r) => {
                tracing::debug!("tool call completed: {} (session={})", name, session.id);
                session.metrics.record_tool_call(&name, false);
                observe_delivery(ctx, &name, inputs.get(&tool_id), &r, batch_started_revision);
                if ctx.delivery.baseline_is_stale() {
                    ctx.delivery
                        .set_baseline(WorkingTree::capture(&session.cwd).await);
                }
                // C2: compress large structured outputs before they enter the
                // context. The original is saved to disk (content-addressed)
                // and the summary carries a pointer the model can `read`.
                // Only the *content* is replaced — the tool part (and thus
                // the tool_use/tool_result pairing) is never restructured.
                let threshold = if processor.config.compress_threshold_bytes == 0 {
                    crate::harness::tool::compress::DEFAULT_COMPRESS_THRESHOLD
                } else {
                    processor.config.compress_threshold_bytes
                };
                let output = match crate::harness::tool::compress::compress(&r.output, threshold) {
                    Some(c) => {
                        let original = r.output.clone();
                        let base = crate::harness::paths::base_dir();
                        let saved = tokio::task::spawn_blocking(move || {
                            crate::harness::tool::output_store::save(&base, &original)
                        })
                        .await
                        .unwrap_or_else(|e| Err(anyhow::anyhow!("join error: {}", e)));
                        match saved {
                            Ok(path) => {
                                let hash = crate::harness::tool::output_store::hash_text(&r.output);
                                // C4: account the bytes kept out of the context.
                                let saved_bytes = r.output.len().saturating_sub(c.summary.len());
                                session.metrics.record_tokens_saved(saved_bytes);
                                format!(
                                    "{}\n[compressed: original {} bytes saved to {} (sha256 {}…); \
                                     use `read` on that path to recover it]",
                                    c.summary,
                                    r.output.len(),
                                    path.display(),
                                    &hash[..16]
                                )
                            }
                            Err(err) => {
                                // Never lose data: if the original cannot be
                                // saved, keep it uncompressed.
                                tracing::warn!("failed to save tool output: {}", err);
                                r.output.clone()
                            }
                        }
                    }
                    None => r.output,
                };
                if let Some(msg) = session.messages.iter_mut().find(|m| m.id == *assistant_id) {
                    if let Some(t) = found_tool(msg, &tool_id) {
                        t.status = ToolStatus::Completed;
                        t.output = output;
                        t.title = if r.title.is_empty() {
                            name.clone()
                        } else {
                            r.title
                        };
                        t.error = None;
                        // Stable success signal for the verification gate.
                        // Status stays `Completed` even on a non-zero exit so
                        // the model still sees the full output.
                        t.exit_code = exit_code_from_metadata(&r.metadata);
                    }
                }
                processor.emit(HarnessEvent::ToolEnd {
                    session_id: session.id.clone(),
                    message_id: assistant_id.to_string(),
                    tool_id: tool_id.clone(),
                    name: name.clone(),
                    status: ToolStatus::Completed,
                    title: name.clone(),
                    output_preview: String::new(),
                    diff: r
                        .metadata
                        .get("diff")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    parent_session_id: None,
                    depth: ctx.depth,
                });
            }
            Err(e) => {
                tracing::warn!("tool call failed: {} (session={}): {}", name, session.id, e);
                session.metrics.record_tool_call(&name, true);
                observe_failed_delivery(ctx, &name, inputs.get(&tool_id), batch_started_revision);
                if let Some(msg) = session.messages.iter_mut().find(|m| m.id == *assistant_id) {
                    if let Some(t) = found_tool(msg, &tool_id) {
                        t.status = ToolStatus::Error;
                        t.output = String::new();
                        t.error = Some(e.clone());
                        t.title = name.clone();
                    }
                }
                processor.emit(HarnessEvent::ToolEnd {
                    session_id: session.id.clone(),
                    message_id: assistant_id.to_string(),
                    tool_id: tool_id.clone(),
                    name,
                    status: ToolStatus::Error,
                    title: String::new(),
                    output_preview: crate::harness::session::preview(&e, 160),
                    diff: None,
                    parent_session_id: None,
                    depth: ctx.depth,
                });
            }
        }
    }

    // R6: if the batch touched files but *every* mutable tool call failed,
    // roll the files back to their pre-iteration state. A single successful
    // mutation disables the rollback (never revert good work).
    if let Some(msg) = session.messages.iter().find(|m| m.id == *assistant_id) {
        let mutable: Vec<&ToolPart> = msg
            .tool_parts()
            .into_iter()
            .filter(|t| is_mutable_tool(&t.name))
            .collect();
        let any_succeeded = mutable.iter().any(|t| t.status == ToolStatus::Completed);
        if !mutable.is_empty() && !any_succeeded {
            let restored = iteration_snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rollback();
            if !restored.is_empty() {
                tracing::warn!(
                    "iteration rollback: all {} mutable tool call(s) failed; restored {} file(s) \
                     (session={})",
                    mutable.len(),
                    restored.len(),
                    session.id
                );
                processor.emit(HarnessEvent::Rollback {
                    session_id: session.id.clone(),
                    paths: restored.clone(),
                    parent_session_id: None,
                });
                let note = Message::user(format!(
                    "System note: every file edit in the last step failed, so the touched \
                     file(s) were rolled back to their previous state: {}.",
                    restored.join(", ")
                ));
                session.push_message(note.clone());
                processor.persist(&session.id, &session.cwd, &note).await;
            }
        }
    }

    // Persist tool results.
    if let Some(msg) = session.messages.iter().find(|m| m.id == *assistant_id) {
        let snapshot = msg.clone();
        processor
            .persist(&session.id, &session.cwd, &snapshot)
            .await;
    }
}

/// Updates the delivery tracker after a tool call completes.
///
/// - `write`/`edit`: the mutation invalidates any prior verification.
/// - `bash`: a recognized verification command records evidence; anything
///   else is a possible (unobservable) mutation.
/// - `task`: child delivery reports are merged into the parent tracker.
fn observe_delivery(
    ctx: &ToolContext,
    name: &str,
    input: Option<&serde_json::Value>,
    r: &crate::harness::tool::ToolResult,
    started_revision: u64,
) {
    match name {
        "write" | "edit" => {
            if let Some(path) = input.and_then(|i| i.get("path")).and_then(|v| v.as_str()) {
                ctx.delivery.record_changes([path.to_string()]);
            }
        }
        "bash" => {
            if let Some(cmd) = input
                .and_then(|i| i.get("command"))
                .and_then(|v| v.as_str())
            {
                match crate::harness::session::verification::verification_command(cmd) {
                    Some(label) => {
                        let success = exit_code_from_metadata(&r.metadata) == Some(0);
                        ctx.delivery
                            .record_verification(label, started_revision, success);
                    }
                    None if crate::harness::session::verification::is_read_only_command(cmd) => {}
                    None => {
                        ctx.delivery
                            .mark_uncertain(format!("bash: {}", truncate_cmd(cmd)));
                    }
                }
            }
        }
        "task" => merge_child_delivery(ctx, &r.metadata, started_revision),
        _ => {}
    }
}

/// A failed tool call still carries delivery information: a verification
/// command that ran and failed is evidence of a failed check, and a bash
/// command that failed may still have mutated something.
fn observe_failed_delivery(
    ctx: &ToolContext,
    name: &str,
    input: Option<&serde_json::Value>,
    started_revision: u64,
) {
    if name == "bash" {
        if let Some(cmd) = input
            .and_then(|i| i.get("command"))
            .and_then(|v| v.as_str())
        {
            match crate::harness::session::verification::verification_command(cmd) {
                Some(label) => {
                    ctx.delivery
                        .record_verification(label, started_revision, false);
                }
                None if crate::harness::session::verification::is_read_only_command(cmd) => {}
                None => {
                    ctx.delivery
                        .mark_uncertain(format!("bash: {}", truncate_cmd(cmd)));
                }
            }
        }
    }
    // write/edit/task failures are recorded as errors by the tool itself;
    // a failed mutation did not complete, so nothing to record.
}

/// Merges child delivery reports carried in `task` metadata into the parent
/// tracker. Single tasks use `{"delivery": report}`; batches use
/// `{"deliveries": [report, ...]}` (successful children only, original order).
fn merge_child_delivery(ctx: &ToolContext, metadata: &serde_json::Value, started_revision: u64) {
    let reports: Vec<crate::harness::session::delivery::DeliveryReport> =
        if let Some(list) = metadata.get("deliveries").and_then(|v| v.as_array()) {
            list.iter()
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect()
        } else if let Some(report) = metadata.get("delivery") {
            serde_json::from_value(report.clone())
                .ok()
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
    for report in reports {
        ctx.delivery
            .record_changes(report.changed_files.iter().cloned());
        for op in &report.operations {
            ctx.delivery.mark_uncertain(op.clone());
        }
        for check in &report.checks {
            if check.success {
                ctx.delivery
                    .record_verification(check.label.clone(), started_revision, true);
            } else {
                ctx.delivery
                    .mark_uncertain(format!("failed check: {}", check.label));
            }
        }
    }
}

fn truncate_cmd(cmd: &str) -> &str {
    let cut = cmd
        .char_indices()
        .nth(80)
        .map(|(i, _)| i)
        .unwrap_or(cmd.len());
    &cmd[..cut]
}

/// Tools that mutate files on disk (participate in iteration rollback).
fn is_mutable_tool(name: &str) -> bool {
    matches!(name, "write" | "edit")
}

/// The path a mutable tool call targets, resolved against `cwd`.
fn mutable_target_path(
    name: &str,
    input: &serde_json::Value,
    cwd: &std::path::Path,
) -> Option<std::path::PathBuf> {
    if !is_mutable_tool(name) {
        return None;
    }
    let raw = input.get("path").and_then(|v| v.as_str())?;
    let p = std::path::Path::new(raw);
    Some(if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    })
}

/// Pre-iteration snapshot of the files a batch of mutable tool calls will
/// touch. Restoring writes back the captured content (or deletes a file that
/// did not exist), independent of the session-wide `FileCheckpoints` (which
/// keeps the *pre-agent* state for `/restore`).
#[derive(Default)]
struct IterationSnapshot {
    /// path -> prior bytes (`None` = file did not exist).
    files: Vec<(std::path::PathBuf, Option<Vec<u8>>)>,
}

impl IterationSnapshot {
    /// Records the current state of the file `name` is about to touch. Only the
    /// first capture of a path counts. A file that exists but cannot be read is
    /// skipped: treating it as missing would delete it on rollback.
    fn capture(&mut self, name: &str, input: &serde_json::Value, cwd: &std::path::Path) {
        let Some(path) = mutable_target_path(name, input, cwd) else {
            return;
        };
        if self.files.iter().any(|(p, _)| p == &path) {
            return;
        }
        match std::fs::read(&path) {
            Ok(bytes) => self.files.push((path, Some(bytes))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.files.push((path, None)),
            Err(e) => tracing::warn!("no rollback snapshot for {}: {e}", path.display()),
        }
    }

    /// Restores every captured file. Returns the paths actually restored.
    fn rollback(&self) -> Vec<String> {
        let mut restored = Vec::new();
        for (path, prior) in &self.files {
            let ok = match prior {
                Some(content) => std::fs::write(path, content).is_ok(),
                None => match std::fs::remove_file(path) {
                    Ok(()) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                    Err(_) => false,
                },
            };
            if ok {
                restored.push(path.display().to_string());
            }
        }
        restored
    }
}

fn found_tool<'a>(msg: &'a mut Message, tool_id: &str) -> Option<&'a mut ToolPart> {
    msg.parts.iter_mut().find_map(|p| match p {
        Part::Tool(t) if t.id == tool_id => Some(t),
        _ => None,
    })
}

fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn captured(name: &str, path: &std::path::Path) -> IterationSnapshot {
        let mut snap = IterationSnapshot::default();
        snap.capture(
            name,
            &json!({"path": path.to_str().unwrap()}),
            std::path::Path::new("/"),
        );
        snap
    }

    #[test]
    fn test_mutable_target_path_resolves_relative() {
        let cwd = std::path::Path::new("/work");
        let p = mutable_target_path("write", &json!({"path": "a.rs"}), cwd).unwrap();
        assert_eq!(p, std::path::PathBuf::from("/work/a.rs"));
        let abs = mutable_target_path("edit", &json!({"path": "/tmp/b.rs"}), cwd).unwrap();
        assert_eq!(abs, std::path::PathBuf::from("/tmp/b.rs"));
        // Non-mutable tools and missing path → None.
        assert!(mutable_target_path("read", &json!({"path": "a.rs"}), cwd).is_none());
        assert!(mutable_target_path("write", &json!({}), cwd).is_none());
    }

    #[test]
    fn test_rollback_restores_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "original").unwrap();

        let snap = captured("write", &file);
        // Simulate a failed edit that still changed the file.
        std::fs::write(&file, "broken").unwrap();

        let restored = snap.rollback();
        assert_eq!(restored.len(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
    }

    #[test]
    fn test_rollback_deletes_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new.rs");
        // File does not exist at capture time.
        let snap = captured("write", &file);
        // A failed write created it anyway.
        std::fs::write(&file, "created").unwrap();

        let restored = snap.rollback();
        assert_eq!(restored.len(), 1);
        assert!(!file.exists(), "new file must be deleted on rollback");
    }

    #[test]
    fn test_rollback_restores_non_utf8_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("latin1.txt");
        std::fs::write(&file, b"caf\xe9").unwrap();
        let snap = captured("write", &file);
        std::fs::write(&file, "broken").unwrap();
        snap.rollback();
        assert_eq!(std::fs::read(&file).unwrap(), b"caf\xe9");
    }

    #[test]
    fn test_unreadable_target_is_never_deleted() {
        // A directory exists but cannot be read as a file.
        let dir = tempfile::tempdir().unwrap();
        let snap = captured("write", dir.path());
        assert!(snap.files.is_empty());
    }

    #[test]
    fn test_capture_ignores_non_mutable_tools() {
        let dir = tempfile::tempdir().unwrap();
        let snap = captured("read", &dir.path().join("a.rs"));
        assert!(snap.files.is_empty());
        assert!(snap.rollback().is_empty());
    }

    #[test]
    fn test_capture_dedups_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "v1").unwrap();
        let mut snap = captured("write", &file);
        std::fs::write(&file, "v2").unwrap();
        snap.capture("edit", &json!({"path": file.to_str().unwrap()}), dir.path());
        assert_eq!(snap.files.len(), 1, "same path captured once");
    }

    #[test]
    fn test_exit_code_from_metadata() {
        use serde_json::json;
        assert_eq!(exit_code_from_metadata(&json!({"exit_code": 0})), Some(0));
        assert_eq!(exit_code_from_metadata(&json!({"exit_code": 1})), Some(1));
        assert_eq!(
            exit_code_from_metadata(&json!({"exit_code": 101})),
            Some(101)
        );
        // Absent, wrong type, or out of i32 range -> None.
        assert_eq!(exit_code_from_metadata(&json!({})), None);
        assert_eq!(exit_code_from_metadata(&json!({"exit_code": "0"})), None);
        assert_eq!(exit_code_from_metadata(&json!({"exit_code": null})), None);
        assert_eq!(
            exit_code_from_metadata(&json!({"exit_code": 5_000_000_000i64})),
            None
        );
    }
}
