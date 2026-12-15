//! Agent specs: named tool/prompt/persona bundles (build, plan, explore, general).

pub mod builtin;
pub mod custom;

use crate::harness::tool::ToolSpec;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentSpec {
    pub name: String,
    pub description: String,
    /// Tool allowlist. Empty = all registered tools.
    pub tools: Vec<String>,
    /// Full system prompt identity/instructions for this agent.
    pub system_prompt: String,
    /// Optional model override (falls back to config default).
    pub model: Option<String>,
    /// Optional temperature override.
    pub temperature: Option<f32>,
    /// Agent-specific permission overrides (tool -> rule string).
    pub permission_overrides: std::collections::HashMap<String, String>,
}

impl AgentSpec {
    /// Whether the agent's allowlist admits the given tool (empty = all).
    /// Only used by tests.
    #[cfg(test)]
    pub fn allows_tool(&self, name: &str) -> bool {
        self.tools.is_empty() || self.tools.iter().any(|t| t == name)
    }

    /// Fallback sampling temperature for agents that carry no explicit
    /// `temperature` override (custom/unknown agents). Builtins set their own
    /// calibrated temperature in `builtin::*()`; this is only the safety net.
    pub fn default_temperature(&self) -> f32 {
        0.0
    }

    /// Effective turn temperature: an explicit spec override wins;
    /// otherwise the calibrated default for the mode applies.
    pub fn turn_temperature(&self) -> f32 {
        self.temperature
            .unwrap_or_else(|| self.default_temperature())
    }
}

/// Builds the final system prompt for a turn: identity + project context +
/// injected context (skills). `injected_context` is the session's enabled
/// skills block (empty when the user opted out for this turn).
///
/// `project_context` is the auto-discovered + curated project memory
/// (`# Project context`). The manual `AGENTS.md` is NOT inlined here: the
/// agent is instructed to read it on demand with the `read` tool. This keeps
/// the system prompt small and cache-stable even for projects with large
/// instruction files.
pub fn build_system_prompt(
    agent: &AgentSpec,
    cwd: &std::path::Path,
    injected_context: &str,
    project_context: &str,
    available_tools: &[ToolSpec],
) -> String {
    let mut prompt = String::new();
    prompt.push_str(&agent.system_prompt);
    prompt.push_str("\n\n# Environment\n");
    prompt.push_str(&format!("- Working directory: {}\n", cwd.display()));
    prompt.push_str(
        "- Today: you are operating inside this project directory. \
Paths in tool calls are resolved relative to it.\n",
    );
    // The current date is injected per-turn (see `runtime::mod`), not here:
    // a date that changes daily would invalidate the prompt cache prefix.

    prompt.push_str(
        "\n# Discovery Protocol\n\
- On initial startup or when tackling a task in an unfamiliar module, use \
`glob` or `grep` to map the relevant project subdirectories before modifying \
code.\n",
    );

    // AGENTS.md is not inlined: instruct the agent to read it on demand.
    // This keeps the system prompt small and cache-stable regardless of the
    // project's instruction-file size.
    if load_agents_md(cwd).is_some() {
        prompt.push_str(
            "\n# Project instructions\n\
This project has an `AGENTS.md` file with build commands, code style and \
project conventions. Read it with the `read` tool before making changes \
(it is the primary source of project instructions).\n",
        );
    }

    if !project_context.trim().is_empty() {
        prompt.push('\n');
        prompt.push_str(project_context);
        prompt.push('\n');
    }

    if !injected_context.trim().is_empty() {
        prompt.push_str(injected_context);
        prompt.push('\n');
    }

    // List the tool names the agent can invoke. Full descriptions + JSON
    // schemas already travel in the request's `tools:` field, so repeating
    // them here would be redundant context.
    if !available_tools.is_empty() {
        prompt.push_str("\n# Available tools\n");
        prompt.push_str(
            "You can invoke any of the following tools natively (full JSON Schema \
is provided with each request):\n",
        );
        for spec in available_tools {
            prompt.push_str(&format!("- `{}`\n", spec.name));
        }
    }

    // Only agents that can actually spawn or talk to other agents get the
    // coordination rules; for everyone else it is dead weight.
    let can_swarm = available_tools.iter().any(|t| {
        matches!(
            t.name.as_str(),
            "task" | "message_send" | "message_ask" | "message_reply"
        )
    });
    if can_swarm {
        prompt.push_str(
            "\n# Talking to other agents\n\
Sessions coordinate through a message bus. Rules:\n\
- A subagent's messages only reach you between your tool calls, so check \
`message_inbox` before concluding a subagent is silent.\n\
- If a subagent asks you a question (`message_ask`), answer it with \
`message_reply` — the subagent is blocked waiting. Do this before anything \
else; an unanswered question stalls real work.\n\
- Prefer `message_send` for findings you want recorded without an answer, and \
`shared_memory` for data several agents need.\n",
        );
    }

    prompt.push_str(
        "\n# Operating rules\n\
1. Reply in the user's language: detect the language of the user's message \
and write all your responses in it (keep code, paths and identifiers unchanged).\n\
2. Use the provided tools to accomplish the task. Tools are called natively - just decide which to call.\n\
3. Read before writing: inspect files with `read`/`grep`/`glob` before editing.\n\
4. Keep responses concise; summarize what you did rather than dumping full file contents.\n\
5. If a tool fails, adjust the input and retry differently - do not repeat the identical failing call.\n\
6. When finished, give a short final answer describing the outcome.\n\
7. When you discover a hidden convention, a tricky code pattern, or a specific \
build/test command that is not obvious from the repo, persist it with the \
`remember` tool so future sessions can reuse it.\n",
    );
    prompt
}

fn load_agents_md(cwd: &std::path::Path) -> Option<String> {
    let path = cwd.join("AGENTS.md");
    let content = std::fs::read_to_string(path).ok()?;
    const MAX: usize = 12_000;
    if content.len() > MAX {
        Some(format!(
            "{}\n[AGENTS.md was truncated at the {}-byte limit; content beyond \
this point was dropped. If you need the rest, read the file directly.]",
            crate::harness::tool::truncate::truncate_output(&content, MAX),
            MAX
        ))
    } else {
        Some(content)
    }
}

/// Validates tool names in a spec against the registry (helper for tests/CLI).
/// Only used by tests.
#[cfg(test)]
pub fn unknown_tools(spec: &AgentSpec, available: &[String]) -> Vec<String> {
    spec.tools
        .iter()
        .filter(|t| !available.contains(t))
        .cloned()
        .collect()
}

/// Union of builtin agent names. Only used by tests.
#[cfg(test)]
pub fn builtin_names() -> Vec<String> {
    vec![
        builtin::BUILD.to_string(),
        builtin::REASON.to_string(),
        builtin::CHAT_FREE.to_string(),
        builtin::CURSOR.to_string(),
        builtin::CURSOR_PLAN.to_string(),
        builtin::EXPLORE.to_string(),
    ]
}

/// Looks up a builtin agent by name (case-insensitive).
pub fn find_builtin(name: &str) -> Option<AgentSpec> {
    let lower = name.to_lowercase();
    let agent = match lower.as_str() {
        "build" => builtin::build(),
        "reason" => builtin::reason(),
        // Legacy aliases: sessions recorded before plan/explore/general were
        // merged into `reason` still resolve to a valid agent.
        "plan" | "general" => builtin::reason(),
        "explore" => builtin::explore(),
        "chat-free" | "chat_free" | "chatfree" => builtin::chat_free(),
        "cursor" => builtin::cursor(),
        "cursor_plan" | "cursor-plan" | "cursorplan" => builtin::cursor_plan(),
        _ => return None,
    };
    Some(agent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_find_builtin_agents() {
        for name in builtin_names() {
            let spec = find_builtin(&name);
            assert!(spec.is_some(), "missing builtin: {}", name);
        }
        assert!(find_builtin("nope").is_none());
    }

    #[test]
    fn test_explore_toolset() {
        let explore = builtin::explore();
        // Read/execution/web/git present.
        for tool in [
            "read",
            "glob",
            "grep",
            "tree",
            "ast_search",
            "semantic_search",
            "diagnostics",
            "bash",
            "jobs",
            "web_search",
            "fetch_webpage",
            "git_status",
            "git_diff",
            "git_log",
        ] {
            assert!(explore.allows_tool(tool), "explore must allow {}", tool);
        }
        // No writing, no subagent dispatch, no checkpoint.
        for tool in [
            "write",
            "edit",
            "checkpoint",
            "task",
            "question",
            "remember",
        ] {
            assert!(
                !explore.allows_tool(tool),
                "explore must NOT allow {}",
                tool
            );
        }
        // Served by the cheaper model: no model of its own.
        assert!(explore.model.is_none());
    }

    #[test]
    fn test_reason_has_build_tools_except_write() {
        let reason = builtin::reason();
        assert!(reason.allows_tool("read"));
        assert!(reason.allows_tool("grep"));
        assert!(reason.allows_tool("bash"));
        assert!(reason.allows_tool("task"));
        assert!(reason.allows_tool("remember"));
        assert!(!reason.allows_tool("write"));
        assert!(!reason.allows_tool("edit"));
    }

    /// The reason prompt must frame planning as the *primary* task (it is the
    /// dominant read-only use), and must keep the plan distinct from the todo
    /// list — a todo list is progress tracking, not a deliverable.
    #[test]
    fn test_reason_prompt_prioritises_planning_over_todos() {
        let prompt = builtin::reason().system_prompt;

        // Planning is stated up front, not hedged behind a conditional.
        assert!(
            prompt.contains("your final answer is the plan itself"),
            "reason must declare the plan as its deliverable"
        );
        // The plan/todo distinction is explicit.
        assert!(
            prompt.contains("they are not the plan"),
            "reason must separate the todo list from the plan"
        );
        // Research remains a secondary, still-supported case.
        assert!(prompt.contains("cite file paths"));
    }

    /// `plan`/`general` were merged into `reason`; the old names must still
    /// resolve (sessions and transcripts persist them). `explore` is now a
    /// distinct builtin (cheap-model read-only agent), not a legacy alias.
    #[test]
    fn test_legacy_mode_names_alias_reason() {
        for legacy in ["plan", "general"] {
            let spec = find_builtin(legacy).unwrap();
            assert_eq!(spec.name, "reason", "{legacy} must alias reason");
        }
        assert_eq!(find_builtin("explore").unwrap().name, "explore");
    }

    /// Every non-build mode gets the full build toolset except file writing
    /// (write/edit). bash/remember/task are allowed.
    #[test]
    fn test_non_build_modes_allow_all_except_write_edit() {
        let file_writing = ["write", "edit"];
        let build_tools = [
            "bash",
            "read",
            "glob",
            "grep",
            "ast_search",
            "todo_read",
            "todo_write",
            "question",
            "task",
            "remember",
            "fetch_webpage",
            "web_search",
            "git_status",
            "git_diff",
            "git_log",
        ];
        for name in ["reason", "chat-free"] {
            let spec = crate::harness::agent::find_builtin(name).unwrap();
            for m in file_writing {
                assert!(!spec.allows_tool(m), "{name} must not allow {m}");
            }
            for t in build_tools {
                assert!(spec.allows_tool(t), "{name} must allow {t}");
            }
        }
        let build = crate::harness::agent::find_builtin("build").unwrap();
        for m in file_writing {
            assert!(build.allows_tool(m));
        }
    }

    #[test]
    fn test_build_has_all_tools() {
        let build = builtin::build();
        assert!(build.tools.is_empty()); // all tools
    }

    #[test]
    fn test_chat_free_agent() {
        let chat = builtin::chat_free();
        assert_eq!(chat.name, "chat-free");
        // Conversational: higher temperature.
        assert_eq!(chat.turn_temperature(), 0.5);
        // Full build toolset except file writing.
        assert!(chat.allows_tool("web_search"));
        assert!(chat.allows_tool("fetch_webpage"));
        assert!(chat.allows_tool("read"));
        assert!(chat.allows_tool("bash"));
        assert!(chat.allows_tool("task"));
        assert!(!chat.allows_tool("write"));
        assert!(!chat.allows_tool("edit"));
        // Prompt is conversational, not coding-focused.
        assert!(chat.system_prompt.contains("friendly"));
        assert!(chat
            .system_prompt
            .contains("not limited to software development"));
    }

    #[test]
    fn test_system_prompt_contains_env_and_rules() {
        let build = builtin::build();
        let prompt = build_system_prompt(
            &build,
            &PathBuf::from("/proj"),
            "injected ctx",
            "# Project context\n- Stack: rust",
            &[],
        );
        assert!(prompt.contains("/proj"));
        assert!(prompt.contains("injected ctx"));
        assert!(prompt.contains("Operating rules"));
        assert!(prompt.contains("user's language"));
        assert!(prompt.contains("Project context"));
        assert!(prompt.contains("Stack: rust"));
    }

    #[test]
    fn test_system_prompt_lists_available_tools() {
        let build = builtin::build();
        let tools = vec![
            ToolSpec {
                name: "read".into(),
                description: "Reads a file".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
            ToolSpec {
                name: "ast_search".into(),
                description: "Syntactic search over .rs files".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        ];
        let prompt = build_system_prompt(&build, &PathBuf::from("/proj"), "", "", &tools);
        assert!(prompt.contains("# Available tools"));
        assert!(prompt.contains("`read`"));
        assert!(!prompt.contains("Reads a file"));
    }

    #[test]
    fn test_system_prompt_omits_tools_section_when_empty() {
        let build = builtin::build();
        let prompt = build_system_prompt(&build, &PathBuf::from("/proj"), "", "", &[]);
        assert!(!prompt.contains("# Available tools"));
    }

    #[test]
    fn test_precedence_manual_and_auto_separate_sections() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("AGENTS.md"),
            "# Manual\n- always use tabs\n- stack must be rust",
        )
        .unwrap();
        let build = builtin::build();
        let prompt = build_system_prompt(
            &build,
            d.path(),
            "",
            "# Project context\n- Stack: rust\n- Build: cargo build",
            &[],
        );
        // AGENTS.md is not inlined; the agent is told to read it on demand.
        assert!(prompt.contains("# Project instructions"));
        assert!(prompt.contains("Read it with the `read` tool"));
        assert!(!prompt.contains("always use tabs"));
        // ...and the auto summary is a separate, complementary section.
        assert!(prompt.contains("# Project context"));
        assert!(prompt.contains("Build: cargo build"));
        // Instructions pointer appears before the auto summary.
        let manual_pos = prompt.find("Project instructions").unwrap();
        let auto_pos = prompt.find("Project context").unwrap();
        assert!(manual_pos < auto_pos);
    }

    #[test]
    fn test_no_agents_md_pointer_when_file_absent() {
        let d = tempfile::tempdir().unwrap();
        let build = builtin::build();
        let prompt = build_system_prompt(&build, d.path(), "", "", &[]);
        assert!(!prompt.contains("# Project instructions"));
    }

    #[test]
    fn test_default_temperature_per_mode() {
        // Builtins carry an explicit temperature override; `turn_temperature`
        // is the effective value used at runtime.
        let cases = [("build", 0.0), ("reason", 0.3), ("chat-free", 0.5)];
        for (name, expected) in cases {
            let spec = find_builtin(name).unwrap();
            assert!(
                (spec.turn_temperature() - expected).abs() < 1e-6,
                "mode: {}",
                name
            );
        }
        // Custom/unknown agent falls back to 0.0 (no explicit override).
        let custom = AgentSpec {
            name: "my-custom".into(),
            description: String::new(),
            tools: vec![],
            system_prompt: String::new(),
            model: None,
            temperature: None,
            permission_overrides: Default::default(),
        };
        assert_eq!(custom.default_temperature(), 0.0);
        assert_eq!(custom.turn_temperature(), 0.0);
    }

    #[test]
    fn test_turn_temperature_override_wins() {
        let mut custom = find_builtin("reason").unwrap();
        custom.temperature = Some(1.0);
        assert!((custom.turn_temperature() - 1.0).abs() < 1e-6);
        // The explicit override wins over the builtin's own temperature.
        assert!((find_builtin("reason").unwrap().turn_temperature() - 0.3).abs() < 1e-6);
        // `default_temperature` is only the fallback for agents without an
        // override; it is not the per-mode calibration anymore.
        assert_eq!(custom.default_temperature(), 0.0);
    }

    #[test]
    fn test_unknown_tools() {
        let spec = AgentSpec {
            name: "t".into(),
            description: String::new(),
            tools: vec!["read".into(), "ghost".into()],
            system_prompt: String::new(),
            model: None,
            temperature: None,
            permission_overrides: Default::default(),
        };
        let unknown = unknown_tools(&spec, &["read".to_string()]);
        assert_eq!(unknown, vec!["ghost".to_string()]);
    }
}
