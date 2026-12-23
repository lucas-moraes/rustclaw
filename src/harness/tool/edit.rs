//! `edit` tool: exact string replacement in files.

use super::{Tool, ToolResult};
use crate::harness::session::preview;
use crate::harness::tool::context::ToolContext;
use serde_json::{json, Value};

pub struct EditTool;

#[async_trait::async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Replaces an exact `old_string` with `new_string` in a file. \
`old_string` must match exactly once unless `replace_all` is true. \
Read the file first to get exact content including whitespace."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path (relative to cwd or absolute)"},
                "old_string": {"type": "string", "description": "Exact text to replace"},
                "new_string": {"type": "string", "description": "Replacement text"},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)"}
            },
            "required": ["path", "old_string", "new_string"]
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult, String> {
        if ctx.abort.is_aborted() {
            return Err("aborted".to_string());
        }
        let raw_path = args["path"]
            .as_str()
            .ok_or_else(|| "missing required argument: path".to_string())?;
        let old_string = args["old_string"]
            .as_str()
            .ok_or_else(|| "missing required argument: old_string".to_string())?;
        let new_string = args["new_string"]
            .as_str()
            .ok_or_else(|| "missing required argument: new_string".to_string())?;
        let replace_all = args["replace_all"].as_bool().unwrap_or(false);

        if old_string.is_empty() {
            return Err("old_string is empty".to_string());
        }

        let path = ctx.cwd.resolve(raw_path);
        if !path.is_file() {
            return Err(format!("file not found: {}", path.display()));
        }

        // Serialize concurrent edits to the same file (parallel tools) and
        // hold the lock across read → snapshot → write so the snapshot always
        // reflects the pre-modification state.
        let lock = ctx.checkpoints.lock(&path);
        let _guard = lock.lock().await;

        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;

        ctx.checkpoints.snapshot(&path);

        // Match on raw bytes: decoding lossily and writing the result back would
        // corrupt every non-UTF-8 byte of the file, not just the edited span.
        let matches = find_matches(&bytes, old_string.as_bytes());
        if matches.is_empty() {
            return Err(format!(
                "old_string not found in {}. Read the file first and use exact content.",
                path.display()
            ));
        }

        let occurrences = matches.len();
        if occurrences > 1 && !replace_all {
            return Err(format!(
                "old_string matches {} locations; make it unique or pass replace_all=true",
                occurrences
            ));
        }

        if !new_string.is_ascii() && std::str::from_utf8(&bytes).is_err() {
            return Err(format!(
                "{} is not UTF-8; only ASCII replacements are supported in it",
                path.display()
            ));
        }
        let updated = replace_at(&bytes, &matches, old_string.len(), new_string.as_bytes());

        // Atomic write (temp file + rename) so a failure never leaves the file
        // truncated, and the write lands on the canonical path.
        tokio::task::spawn_blocking({
            let path = path.clone();
            let updated = updated.clone();
            move || super::checkpoint::atomic_write(&path, &updated)
        })
        .await
        .map_err(|e| format!("write task failed: {}", e))?
        .map_err(|e| format!("failed to write {}: {}", path.display(), e))?;

        let count = if replace_all { occurrences } else { 1 };
        let diff = super::diff::unified_diff(
            &String::from_utf8_lossy(&bytes),
            &String::from_utf8_lossy(&updated),
        );
        let metadata = serde_json::json!({
            "path": path.display().to_string(),
            "diff": diff,
            "diff_truncated": false,
        });
        Ok(ToolResult {
            title: format!("edit {}", preview(raw_path, 40)),
            output: format!(
                "Replaced {} occurrence(s) in {} ({} -> {} chars).",
                count,
                path.display(),
                old_string.len(),
                new_string.len()
            ),
            metadata,
        })
    }
}

/// Start offsets of the non-overlapping occurrences of `needle` (non-empty).
fn find_matches(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(pos) = haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
    {
        out.push(from + pos);
        from += pos + needle.len();
    }
    out
}

/// Replaces the `len` bytes at each of `matches` (ascending) with `new`.
fn replace_at(content: &[u8], matches: &[usize], len: usize, new: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len());
    let mut from = 0;
    for &at in matches {
        out.extend_from_slice(&content[from..at]);
        out.extend_from_slice(new);
        from = at + len;
    }
    out.extend_from_slice(&content[from..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::permission::PermissionEngine;
    use crate::harness::tool::context::{
        AbortSignal, PathBufGuard, PermissionAsker, ToolContext, UserAsker,
    };
    use std::sync::Arc;

    struct AllowAsker;
    struct NoUserAsker;

    #[async_trait::async_trait]
    impl PermissionAsker for AllowAsker {
        async fn ask(&self, _r: crate::harness::tool::context::PermissionAskInput) -> bool {
            true
        }
    }
    #[async_trait::async_trait]
    impl UserAsker for NoUserAsker {
        async fn ask(&self, _q: String, _o: Vec<String>) -> Option<String> {
            None
        }
    }

    fn test_ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            session_id: "s".into(),
            agent: "build".into(),
            agent_tools: vec![],
            cwd: PathBufGuard(dir.to_path_buf()),
            abort: AbortSignal::new(),
            permission: Arc::new(PermissionEngine::default()),
            asker: Arc::new(AllowAsker),
            user_asker: Arc::new(NoUserAsker),
            todos: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            task_runner: None,
            depth: 0,
            events: crate::harness::event::event_channel().0,
            project_memory: None,
            hooks: Default::default(),
            checkpoints: std::sync::Arc::new(
                crate::harness::tool::checkpoint::FileCheckpoints::new(),
            ),
            jobs: std::sync::Arc::new(crate::harness::tool::jobs::JobRegistry::new()),
            semantic_index: None,
            embedder: None,
            sandbox_policy: None,
            message_bus: None,
            shared_memory: None,
            delivery: Default::default(),
        }
    }

    async fn edit(
        dir: &std::path::Path,
        old: &str,
        new: &str,
        all: bool,
    ) -> Result<ToolResult, String> {
        let args = json!({"path": "x.txt", "old_string": old, "new_string": new,
                          "replace_all": all});
        EditTool.execute(args, &test_ctx(dir)).await
    }

    #[tokio::test]
    async fn test_edit_preserves_non_utf8_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.txt");
        std::fs::write(&file, b"caf\xe9 foo\nfoo\n").unwrap();

        // Inserting UTF-8 text would leave the file with mixed encodings.
        assert!(edit(dir.path(), "foo", "\u{e7}", true).await.is_err());
        assert!(edit(dir.path(), "foo", "bar", false).await.is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"caf\xe9 foo\nfoo\n");

        edit(dir.path(), "foo", "bar", true).await.unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"caf\xe9 bar\nbar\n");
    }

    #[tokio::test]
    async fn test_edit_produces_diff_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.txt");
        std::fs::write(&file, "line1\nline2\nline3\n").unwrap();
        let ctx = test_ctx(dir.path());

        let tool = EditTool;
        let result = tool
            .execute(
                serde_json::json!({
                    "path": "x.txt",
                    "old_string": "line2",
                    "new_string": "CHANGED"
                }),
                &ctx,
            )
            .await
            .unwrap();

        assert!(result.output.contains("Replaced 1 occurrence"));
        let diff = result.metadata["diff"].as_str().unwrap();
        assert!(diff.contains("- line2"), "diff:\n{}", diff);
        assert!(diff.contains("+ CHANGED"), "diff:\n{}", diff);
    }
}
