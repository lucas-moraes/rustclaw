//! Key handlers for skill/model/auth/resume pickers and settings helpers.

use crate::harness::ui::tui::theme::Theme;
use anyhow::Result;
use crossterm::event::KeyEvent;

use super::pickers_state::{
    AddProviderForm, AuthPromptState, ModelPickerState, ModelTarget, ResumePickerState,
};
use super::state::App;
use super::undo::paste_clipboard;

pub(crate) fn handle_skill_picker_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    use crossterm::event::KeyCode;
    let Some(picker) = app.skill_picker.as_mut() else {
        return Ok(false);
    };
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => picker.move_sel(-1),
        KeyCode::Down | KeyCode::Char('j') => picker.move_sel(1),
        KeyCode::Char(' ') => picker.toggle(),
        KeyCode::Char('a') => picker.toggle_all(),
        KeyCode::Enter => {
            app.apply_skill_picker()?;
            return Ok(false);
        }
        KeyCode::Esc => {
            app.apply_skill_picker()?;
            return Ok(false);
        }
        _ => {}
    }
    Ok(false)
}

/// `/cursor` — Cursor CLI settings (toggle + model). No args opens the modal;
/// `on|off` flips `cursor_agent`; `model <id>` (or `model auto`) sets the
/// model directly.
pub(crate) fn handle_cursor_command(app: &mut App, text: &str) {
    let rest = text.strip_prefix("/cursor").unwrap_or("").trim();
    let mut parts = rest.split_whitespace();
    match parts.next() {
        None => {
            app.modal = Some(crate::harness::ui::tui::app::Modal::Cursor { selected: 0 });
        }
        // Bare `on|off|model …` target the build mode (backwards compatible).
        Some("on") | Some("off") => cursor_set_toggle(app, CursorMode::Build, rest == "on"),
        Some("model") => {
            let Some(arg) = parts.next() else {
                app.add_system("usage: /cursor model <id|auto>");
                return;
            };
            cursor_set_model(app, CursorMode::Build, arg);
        }
        // `agent …` / `plan …` target a specific mode.
        Some(mode @ ("agent" | "plan")) => {
            let target = if mode == "plan" {
                CursorMode::Plan
            } else {
                CursorMode::Build
            };
            match parts.next() {
                Some(sw @ ("on" | "off")) => {
                    cursor_set_toggle(app, target, sw == "on");
                }
                Some("model") => {
                    let Some(arg) = parts.next() else {
                        app.add_system(&format!("usage: /cursor {} model <id|auto>", mode));
                        return;
                    };
                    cursor_set_model(app, target, arg);
                }
                _ => app.add_system(&format!("usage: /cursor {} [on|off|model <id|auto>]", mode)),
            }
        }
        Some(other) => {
            app.add_system(&format!(
                "usage: /cursor [agent|plan on|off|model <id|auto>]  (unknown: {})",
                other
            ));
        }
    }
}

/// Which Cursor knob a `/cursor` subcommand acts on.
#[derive(Clone, Copy)]
enum CursorMode {
    Build,
    Plan,
}

impl CursorMode {
    fn label(self) -> &'static str {
        match self {
            CursorMode::Build => "cursor_agent",
            CursorMode::Plan => "cursor_plan",
        }
    }
}

/// Flips the toggle for the given mode and reports it.
fn cursor_set_toggle(app: &mut App, mode: CursorMode, on: bool) {
    let saved = match mode {
        CursorMode::Build => app.runtime.set_cursor_agent(on),
        CursorMode::Plan => app.runtime.set_cursor_plan(on),
    };
    match saved {
        Ok(()) => app.add_system(&format!("{} = {}", mode.label(), on)),
        Err(e) => app.add_system(&format!("[error] {}", e)),
    }
}

/// Sets the model for the given mode. "auto" is stored as an empty string
/// (no `--model` flag).
fn cursor_set_model(app: &mut App, mode: CursorMode, arg: &str) {
    let stored = if arg.eq_ignore_ascii_case("auto") {
        String::new()
    } else {
        arg.to_string()
    };
    let saved = match mode {
        CursorMode::Build => app.runtime.set_cursor_model(stored.clone()),
        CursorMode::Plan => app.runtime.set_cursor_plan_model(stored.clone()),
    };
    match saved {
        Ok(()) => app.add_system(&format!(
            "{} = {} (Cursor CLI --model)",
            match mode {
                CursorMode::Build => "cursor_model",
                CursorMode::Plan => "cursor_plan_model",
            },
            if stored.is_empty() { "auto" } else { &stored }
        )),
        Err(e) => app.add_system(&format!("[error] {}", e)),
    }
}

/// `/settings` — show/update global limits (config.json), no modal needed.
pub(crate) fn handle_settings_command(app: &mut App, text: &str) {
    let rest = text.strip_prefix("/settings").unwrap_or("").trim();
    let mut parts = rest.split_whitespace();
    match parts.next() {
        None => {
            // No args → open the interactive settings modal (TUI).
            app.modal = Some(crate::harness::ui::tui::app::Modal::Settings { selected: 0 });
        }
        Some("iterations") => {
            let Some(n) = parts.next().and_then(|v| v.parse::<usize>().ok()) else {
                app.add_system("usage: /settings iterations <n> (e.g. 50)");
                return;
            };
            match app.runtime.update_settings(Some(n), None, None, None, None, None) {
                Ok(()) => app.add_system(&format!("settings · max_iterations = {}", n)),
                Err(e) => app.add_system(&format!("[error] {}", e)),
            }
        }
        Some("context") => {
            let Some(n) = parts.next().and_then(|v| v.parse::<usize>().ok()) else {
                app.add_system("usage: /settings context <tokens> (e.g. 100000)");
                return;
            };
            match app.runtime.update_settings(None, Some(n), None, None, None, None) {
                Ok(()) => app.add_system(&format!("settings · max_context_tokens = {}", n)),
                Err(e) => app.add_system(&format!("[error] {}", e)),
            }
        }
        Some("turn_timeout") => {
            let Some(n) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
                app.add_system("usage: /settings turn_timeout <secs> (e.g. 1200)");
                return;
            };
            match app.runtime.update_settings(None, None, Some(n), None, None, None) {
                Ok(()) => app.add_system(&format!("settings · turn_timeout_secs = {}", n)),
                Err(e) => app.add_system(&format!("[error] {}", e)),
            }
        }
        Some("compact_ratio") => {
            let Some(r) = parts.next().and_then(|v| v.parse::<f64>().ok()) else {
                app.add_system("usage: /settings compact_ratio <0.0-1.0> (e.g. 0.85)");
                return;
            };
            match app.runtime.update_settings(None, None, None, Some(r), None, None) {
                Ok(()) => app.add_system(&format!("settings · compact_trigger_ratio = {}", r)),
                Err(e) => app.add_system(&format!("[error] {}", e)),
            }
        }
        Some("summary_model") => {
            let m = parts.next().unwrap_or("");
            if m.is_empty() {
                app.add_system("usage: /settings summary_model <name|off>");
                return;
            }
            let val = if m == "off" { "" } else { m };
            match app.runtime.update_settings(None, None, None, None, Some(val), None) {
                Ok(()) => app.add_system(&format!(
                    "settings · summary_model = {}",
                    if val.is_empty() { "(same as model)" } else { val }
                )),
                Err(e) => app.add_system(&format!("[error] {}", e)),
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
                Some(n) => match app.runtime.update_settings(None, None, None, None, None, Some(n)) {
                    Ok(()) => app.add_system(&format!(
                        "settings · task_timeout_secs = {}",
                        if n == 0 { "off (unlimited)".to_string() } else { n.to_string() }
                    )),
                    Err(e) => app.add_system(&format!("[error] {}", e)),
                },
                None => app.add_system("usage: /settings task_timeout <secs|off>"),
            }
        }
        Some("theme") => match parts.next() {
            Some(name) if app.set_theme(name) => {
                app.add_system(&format!(
                    "theme → {} (saved to config.json)",
                    app.theme.name
                ));
            }
            Some(_) => app.add_system(&format!(
                "unknown theme (options: {})",
                Theme::names().join(", ")
            )),
            None => app.add_system(&format!("current theme: {}", app.theme.name)),
        },
        Some(other) => app.add_system(&format!(
            "unknown setting: {} (iterations · context · turn_timeout · compact_ratio · summary_model · task_timeout · theme)",
            other
        )),
    }
}

/// Persists a model in the user store (creating a builtin override when
/// needed) so custom models survive restarts. Skips models already known.
pub(crate) fn persist_custom_model(provider: &str, model: &str) -> anyhow::Result<()> {
    use crate::harness::provider::user_store::UserProviders;
    if crate::harness::provider::catalog::models_for(provider).contains(&model.to_string()) {
        return Ok(()); // already listed — nothing to persist
    }
    let mut store = UserProviders::load();
    if store.add_model_anywhere(provider, model) {
        store.save()?;
    }
    Ok(())
}

/// Removes the selected provider (non-builtin) or user-added model from
/// `providers.json`. Returns `Err(reason)` when the item cannot be removed
/// (builtin entry) and `Ok(false)` when nothing has to change.
pub(crate) fn remove_from_user_store(
    picker: &ModelPickerState,
    item: &str,
) -> anyhow::Result<bool> {
    use crate::harness::provider::user_store::UserProviders;
    if !picker.stage_models {
        if item == "add provider…" {
            return Ok(false);
        }
        crate::harness::provider::catalog::find_provider(item)
            .ok_or_else(|| anyhow::anyhow!("provider `{}` not found", item))?;
        let mut store = UserProviders::load();
        let removed = if store.find(item).is_some_and(|p| p.removed) {
            false // already hidden
        } else if store.remove(item) || store.hide_builtin(item) {
            // user-defined provider deleted outright, or builtin hidden via tombstone
            true
        } else {
            false
        };
        store.save()?;
        return Ok(removed);
    }
    let mut store = UserProviders::load();
    if !store.remove_model(&picker.provider, item) {
        return Err(anyhow::anyhow!(
            "model `{}` is builtin for `{}` — only user-added models can be removed",
            item,
            picker.provider
        ));
    }
    store.save()?;
    Ok(true)
}

/// Handles a key while the `/models` picker is open.
pub(crate) fn handle_model_picker_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let Some(picker) = app.model_picker.as_mut() else {
        return Ok(false);
    };

    // Target stage: choosing between main and cheap model.
    if picker.stage_target {
        match key.code {
            KeyCode::Esc => {
                app.model_picker = None;
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                picker.selected = (picker.selected + 1) % 2;
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                picker.selected = (picker.selected + 1) % 2;
            }
            KeyCode::Enter => {
                let target = if picker.selected == 1 {
                    ModelTarget::Cheap
                } else {
                    ModelTarget::Main
                };
                picker.pick_target(target);
                picker.provider = app.runtime.config.provider.clone();
                picker.stage_models = false;
                picker.selected = 0;
            }
            _ => {}
        }
        return Ok(false);
    }

    // Adding a provider: multi-field form (name, base_url, default_model).
    if let Some(form) = picker.add_provider.as_mut() {
        match key.code {
            KeyCode::Esc => {
                picker.add_provider = None;
            }
            KeyCode::Tab | KeyCode::Down | KeyCode::Char('j') => {
                form.field = (form.field + 1) % 3;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                form.field = (form.field + 2) % 3;
            }
            KeyCode::Backspace => {
                form.fields[form.field].pop();
            }
            KeyCode::Enter => {
                let name = form.fields[0].trim().to_string();
                let base_url = form.fields[1].trim().to_string();
                let default_model = form.fields[2].trim().to_string();
                if name.is_empty() || base_url.is_empty() {
                    app.add_system("[error] provider needs a name and base_url");
                } else {
                    use crate::harness::provider::user_store::{UserProvider, UserProviders};
                    let mut store = UserProviders::load();
                    let replaced = store.upsert(UserProvider {
                        name: name.clone(),
                        base_url: base_url.clone(),
                        default_model: default_model.clone(),
                        models: if default_model.is_empty() {
                            Vec::new()
                        } else {
                            vec![default_model.clone()]
                        },
                        removed: false,
                        prompt_cache: None,
                    });
                    match store.save() {
                        Ok(()) => {
                            app.add_system(&format!(
                                "provider `{}` {} (providers.json)",
                                name,
                                if replaced { "updated" } else { "added" }
                            ));
                            // Rebuild the picker at the provider stage so the
                            // new provider is selectable.
                            app.model_picker = Some(ModelPickerState::new());
                        }
                        Err(e) => app.add_system(&format!("[error] {}", e)),
                    }
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                form.fields[form.field].push(c);
            }
            KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(pasted) = paste_clipboard() {
                    form.fields[form.field].push_str(&pasted);
                }
            }
            _ => {}
        }
        return Ok(false);
    }

    // Typing a custom model name.
    if picker.custom_input.is_some() {
        match key.code {
            KeyCode::Esc => {
                picker.custom_input = None;
            }
            KeyCode::Backspace => {
                if let Some(inp) = picker.custom_input.as_mut() {
                    inp.pop();
                }
            }
            KeyCode::Enter => {
                if let Some(model) = picker.pick_model() {
                    let provider = picker.provider.clone();
                    let target = picker.target;
                    app.model_picker = None;
                    app.apply_model_choice(&provider, &model, target)?;
                } else if picker.custom_input.is_none() {
                    // empty input → back to the model list
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(inp) = picker.custom_input.as_mut() {
                    inp.push(c);
                }
            }
            // Ctrl+V pastes from the system clipboard.
            KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(pasted) = paste_clipboard() {
                    if let Some(inp) = picker.custom_input.as_mut() {
                        inp.push_str(&pasted);
                    }
                }
            }
            _ => {}
        }
        return Ok(false);
    }

    match key.code {
        KeyCode::Up | KeyCode::Char('k') => picker.move_sel(-1),
        KeyCode::Down | KeyCode::Char('j') => picker.move_sel(1),
        KeyCode::Esc => {
            if picker.stage_models {
                // Back to the provider stage.
                picker.stage_models = false;
                picker.selected = 0;
            } else {
                app.model_picker = None;
            }
        }
        KeyCode::Char('x') => {
            let Some(item) = picker.items().get(picker.selected).cloned() else {
                return Ok(false);
            };
            match remove_from_user_store(picker, &item) {
                Ok(true) => {
                    let len = picker.items().len();
                    picker.selected = picker.selected.min(len.saturating_sub(1));
                    app.add_system(&format!("removed `{item}` from the provider list"));
                }
                Ok(false) => {}
                Err(reason) => app.add_system(&format!("[error] {}", reason)),
            }
        }
        KeyCode::Enter => {
            if !picker.stage_models {
                if let Some(name) = picker.items().get(picker.selected).cloned() {
                    if name == "add provider…" {
                        picker.add_provider = Some(AddProviderForm::new());
                    } else {
                        picker.pick_provider(name);
                    }
                }
            } else if let Some(model) = picker.pick_model() {
                let provider = picker.provider.clone();
                let target = picker.target;
                app.model_picker = None;
                app.apply_model_choice(&provider, &model, target)?;
            }
        }
        _ => {}
    }
    Ok(false)
}

/// Handles a key while the session manager picker (/sessions) is open.
pub(crate) async fn handle_resume_picker_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let Some(picker) = app.resume_picker.as_mut() else {
        return Ok(false);
    };
    if picker.sessions.is_empty() {
        app.resume_picker = None;
        return Ok(false);
    }

    // Inline rename editing.
    if let Some(text) = picker.rename_input.as_mut() {
        match key.code {
            KeyCode::Esc => {
                picker.rename_input = None;
            }
            KeyCode::Enter => {
                let new_title = text.trim().to_string();
                picker.rename_input = None;
                if !new_title.is_empty() {
                    let id = picker.sessions[picker.selected].id.clone();
                    app.runtime.set_session_title(&id, &new_title)?;
                    // Keep the live session in sync so the sidebar updates
                    // immediately when renaming the currently open session.
                    if app.session.id == id {
                        app.session.title = Some(new_title.clone());
                    }
                    app.resume_picker = Some(ResumePickerState::new(app)?);
                    app.add_system("session renamed");
                }
            }
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                text.push(c);
            }
            KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(pasted) = paste_clipboard() {
                    text.push_str(&pasted);
                }
            }
            _ => {}
        }
        return Ok(false);
    }

    match key.code {
        KeyCode::Up | KeyCode::Char('k') => picker.move_sel(-1),
        KeyCode::Down | KeyCode::Char('j') => picker.move_sel(1),
        KeyCode::PageUp => picker.move_sel(-10),
        KeyCode::PageDown => picker.move_sel(10),
        KeyCode::Esc => {
            app.resume_picker = None;
        }
        KeyCode::Enter => {
            let id = picker.sessions[picker.selected].id.clone();
            app.resume_picker = None;
            if let Some(mut loaded) = app.runtime.load_session(&id)? {
                // Auto-compact oversized sessions when switching via /sessions.
                if app.runtime.config.is_configured() {
                    match app.runtime.maybe_compact(&mut loaded, false, None).await {
                        Ok(n) if n > 0 => {
                            app.add_system(&format!(
                                "session selected · auto-compacted {n} message(s)"
                            ));
                        }
                        Ok(_) => app.add_system("session selected"),
                        Err(e) => {
                            app.add_system(&format!("session selected · auto-compact failed: {e}"));
                        }
                    }
                } else {
                    app.add_system("session selected");
                }
                app.session = loaded;
                app.rebuild_transcript_from_session();
                app.reset_usage();
                app.sync_prompt_toggles();
            } else {
                app.add_system("session not found");
            }
        }
        // Delete the selected session.
        KeyCode::Char('d') | KeyCode::Delete => {
            let id = picker.sessions[picker.selected].id.clone();
            let keep = picker.selected;
            app.resume_picker = None;
            app.runtime.delete_session(&id)?;
            app.add_system("session deleted");
            match ResumePickerState::new(app) {
                Ok(mut next) if !next.sessions.is_empty() => {
                    next.selected = keep.min(next.sessions.len() - 1);
                    app.resume_picker = Some(next);
                }
                Ok(_) => {}
                Err(e) => app.add_system(&format!("[error] failed to refresh sessions: {e}")),
            }
        }
        // Rename the selected session.
        KeyCode::Char('r') => {
            picker.rename_input = Some(picker.selected_title());
        }
        _ => {}
    }
    Ok(false)
}

/// Handles a key while the theme picker overlay is open.
pub(crate) fn handle_theme_picker_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    use crossterm::event::KeyCode;
    let Some(picker) = app.theme_picker.as_mut() else {
        return Ok(false);
    };
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            picker.move_sel(-1);
            // Live preview: apply the highlighted theme immediately.
            if let Some(name) = picker.current() {
                app.set_theme(name);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            picker.move_sel(1);
            if let Some(name) = picker.current() {
                app.set_theme(name);
            }
        }
        KeyCode::Enter => {
            app.apply_theme_picker();
        }
        KeyCode::Esc => {
            app.cancel_theme_picker();
        }
        _ => {}
    }
    Ok(false)
}

/// Handles a key while the `/auth` token prompt is open.
pub(crate) fn handle_auth_prompt_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let Some(prompt) = app.auth_prompt.as_mut() else {
        return Ok(false);
    };
    match key.code {
        KeyCode::Esc => {
            app.auth_prompt = None;
            app.add_system("auth cancelled");
        }
        KeyCode::Enter => {
            let provider = prompt.provider.clone();
            let token = prompt.input.trim().to_string();
            app.auth_prompt = None;
            if token.is_empty() {
                app.add_system("[error] empty token — auth cancelled");
            } else {
                let mut store = crate::harness::auth::AuthStore::load();
                store.set_key(&provider, token.clone());
                match store.save() {
                    Ok(()) => {
                        let is_tool_service =
                            crate::harness::ui::tui::app::pickers_state::TOOL_SERVICES
                                .iter()
                                .any(|s| s.eq_ignore_ascii_case(&provider));
                        if is_tool_service {
                            // Tool services (e.g. tavily) are not LLM
                            // providers: never point the model runtime at
                            // them.
                            app.add_system(&format!(
                                "token saved for service `{}` (auth.json, 0600) — \
                                 will be validated on first use",
                                provider
                            ));
                            return Ok(false);
                        }
                        // Point the runtime at this provider and rebuild the
                        // provider so the freshly saved token is live. This
                        // also force-enables the prompt (`is_configured`).
                        let model = if app.runtime.config.provider == provider {
                            app.runtime.config.model.clone()
                        } else {
                            crate::harness::provider::catalog::default_model(&provider)
                                .unwrap_or_default()
                        };
                        if let Err(e) = app.runtime.switch_model(&provider, &model) {
                            app.add_system(&format!("[error] applying provider: {}", e));
                        }
                        app.runtime.config.api_key = token.clone();
                        app.add_system(&format!(
                            "token saved for model provider `{}` (auth.json, 0600){}",
                            provider,
                            if app.runtime.config.is_configured() {
                                " — ready to go"
                            } else {
                                ""
                            }
                        ));
                    }
                    Err(e) => app.add_system(&format!("[error] failed to save token: {}", e)),
                }
            }
        }
        KeyCode::Backspace => prompt.backspace(),
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => prompt.push_char(c),
        // Ctrl+V pastes from the system clipboard.
        KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(pasted) = paste_clipboard() {
                prompt.input.push_str(&pasted);
            }
        }
        _ => {}
    }
    Ok(false)
}

/// Key handler for the `/auth` picker (choose which token to set).
pub(crate) fn handle_auth_picker_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    use crossterm::event::KeyCode;
    let Some(picker) = app.auth_picker.as_mut() else {
        return Ok(false);
    };
    if picker.items.is_empty() {
        app.auth_picker = None;
        return Ok(false);
    }

    match key.code {
        KeyCode::Up | KeyCode::Char('k') => picker.move_sel(-1),
        KeyCode::Down | KeyCode::Char('j') => picker.move_sel(1),
        KeyCode::PageUp => picker.move_sel(-10),
        KeyCode::PageDown => picker.move_sel(10),
        KeyCode::Esc => {
            app.auth_picker = None;
        }
        KeyCode::Enter => {
            let name = picker.items[picker.selected].name.clone();
            app.auth_picker = None;
            app.auth_prompt = Some(AuthPromptState::new(&name));
        }
        // `d` deletes the token of the selected item immediately.
        KeyCode::Char('d') => {
            let item = &picker.items[picker.selected];
            if item.has_token {
                let name = item.name.clone();
                let mut store = crate::harness::auth::AuthStore::load();
                let removed = store.remove_key(&name);
                if removed {
                    if let Err(e) = store.save() {
                        app.add_system(&format!("[error] failed to save auth store: {}", e));
                    }
                }
                app.auth_picker =
                    Some(crate::harness::ui::tui::app::pickers_state::AuthPickerState::new());
                if removed {
                    app.add_system(&format!("token removed for `{}`", name));
                }
            }
        }
        _ => {}
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::ui::tui::transcript::LineKind;

    fn last_system(app: &App) -> String {
        app.lines
            .iter()
            .rev()
            .find(|l| l.kind == LineKind::System)
            .map(|l| l.text.clone())
            .unwrap_or_default()
    }

    /// `/settings` with no args opens the interactive settings modal.
    #[test]
    fn settings_command_no_args_opens_modal() {
        let mut app = App::inline_for_tests("test");
        app.splash = None;
        handle_settings_command(&mut app, "/settings");
        assert!(matches!(
            app.modal,
            Some(crate::harness::ui::tui::app::Modal::Settings { .. })
        ));
    }

    /// A non-numeric argument prints the usage hint and does not change config.
    #[test]
    fn settings_command_invalid_iterations_prints_usage() {
        let mut app = App::inline_for_tests("test");
        app.splash = None;
        handle_settings_command(&mut app, "/settings iterations abc");
        assert!(
            last_system(&app).contains("usage: /settings iterations"),
            "got: {}",
            last_system(&app)
        );
    }

    /// A valid numeric argument is applied and confirmed.
    #[test]
    fn settings_command_valid_iterations_applies() {
        let mut app = App::inline_for_tests("test");
        app.splash = None;
        handle_settings_command(&mut app, "/settings iterations 42");
        assert!(
            last_system(&app).contains("max_iterations = 42"),
            "got: {}",
            last_system(&app)
        );
    }

    /// `summary_model off` maps to the empty sentinel and reports it.
    #[test]
    fn settings_command_summary_model_off_uses_sentinel() {
        let mut app = App::inline_for_tests("test");
        app.splash = None;
        handle_settings_command(&mut app, "/settings summary_model off");
        assert!(
            last_system(&app).contains("(same as model)"),
            "got: {}",
            last_system(&app)
        );
    }

    /// An unknown subcommand is reported as an error, not silently ignored.
    #[test]
    fn settings_command_unknown_subcommand_reports_error() {
        let mut app = App::inline_for_tests("test");
        app.splash = None;
        handle_settings_command(&mut app, "/settings bogus");
        let msg = last_system(&app);
        assert!(
            msg.contains("unknown") || msg.contains("usage") || msg.contains("[error]"),
            "got: {msg}"
        );
    }
}
