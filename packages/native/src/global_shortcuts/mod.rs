//! System-wide shortcuts (`registerGlobalShortcut`).
//!
//! macOS registers Carbon hot keys on the main thread; Linux asks the XDG
//! GlobalShortcuts portal from a thread of its own. JS sends the complete list
//! on every change. A press and a refusal by the system come back as element-0
//! events carrying the registration's token, so JS can drop events queued for
//! a registration that is gone. See docs/global-shortcuts.md.

use std::collections::{HashMap, HashSet};

use gpui::Keystroke;
use napi::bindgen_prelude::{Error, Result};
use serde::Deserialize;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::{layout_changed, reset};

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

/// Element-0 event: the user pressed a shortcut; `value` is its token.
const GLOBAL_SHORTCUT_EVENT: &str = "globalShortcut";
/// Element-0 event: the system refused one; `value` is JSON `{token, message}`.
const GLOBAL_SHORTCUT_ERROR_EVENT: &str = "globalShortcutError";

#[derive(Debug, Deserialize)]
struct Descriptor {
    token: String,
    id: String,
    shortcut: String,
    description: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Update {
    app_id: Option<String>,
    shortcuts: Vec<Descriptor>,
}

#[derive(Clone, Debug)]
#[cfg_attr(not(any(target_os = "linux", target_os = "freebsd")), allow(dead_code))]
pub(crate) struct GlobalShortcut {
    /// Identifies this registration to JS.
    token: String,
    /// Names the shortcut to the portal, which remembers the user's keys by it.
    id: String,
    description: String,
    keystroke: Keystroke,
}

#[derive(Clone, Debug)]
#[cfg_attr(not(any(target_os = "linux", target_os = "freebsd")), allow(dead_code))]
pub(crate) struct GlobalShortcuts {
    app_id: Option<String>,
    shortcuts: Vec<GlobalShortcut>,
}

/// Parse and validate the complete list, so an invalid one changes nothing.
pub(crate) fn parse(json: &str) -> Result<GlobalShortcuts> {
    let update: Update = serde_json::from_str(json)
        .map_err(|error| Error::from_reason(format!("Invalid global shortcuts JSON: {error}")))?;
    let mut ids = HashSet::new();
    let mut chords = HashMap::new();
    let mut shortcuts = Vec::with_capacity(update.shortcuts.len());
    for Descriptor { token, id, shortcut, description } in update.shortcuts {
        if !ids.insert(id.clone()) {
            return Err(Error::from_reason(format!("Duplicate global shortcut id {id:?}")));
        }
        let keystroke = parse_shortcut(&shortcut)?;
        if let Some(other) = chords.insert((keystroke.modifiers, keystroke.key.clone()), id.clone()) {
            return Err(Error::from_reason(format!(
                "Global shortcut {shortcut:?} is already registered by {other:?}"
            )));
        }
        shortcuts.push(GlobalShortcut { token, id, description, keystroke });
    }
    Ok(GlobalShortcuts { app_id: update.app_id, shortcuts })
}

fn parse_shortcut(source: &str) -> Result<Keystroke> {
    let invalid = |reason: &str| Error::from_reason(format!("Global shortcut {source:?} {reason}"));
    if source.split_whitespace().count() != 1 {
        return Err(invalid("must be a single chord"));
    }
    let keystroke = crate::application_commands::parse_chord(source)
        .map_err(|error| invalid(&format!("is not a valid shortcut: {error}")))?;
    let modifiers = keystroke.modifiers;
    if modifiers.function {
        return Err(invalid("must not use fn"));
    }
    let key = keystroke.key.as_str();
    if key.chars().count() != 1 && !is_named_key(key) {
        return Err(invalid("needs one letter, digit, symbol or named key"));
    }
    if !(modifiers.control || modifiers.alt || modifiers.platform || function_key(key).is_some()) {
        return Err(invalid("needs cmd, ctrl, alt or super, or a function key"));
    }
    Ok(keystroke)
}

/// The named keys application commands document, without Tab.
fn is_named_key(key: &str) -> bool {
    function_key(key).is_some()
        || matches!(
            key,
            "space" | "enter" | "escape" | "up" | "down" | "left" | "right" | "home" | "end"
                | "pageup" | "pagedown" | "backspace" | "delete"
        )
}

/// 1–12 for `f1`–`f12`.
fn function_key(key: &str) -> Option<usize> {
    key.strip_prefix('f')?.parse().ok().filter(|number| (1..=12).contains(number))
}

/// Install `update` in the live app, replacing the previous shortcuts.
#[cfg(target_os = "macos")]
pub(crate) fn replace(update: GlobalShortcuts) -> Result<()> {
    crate::application::with_app("registerGlobalShortcut", move |_cx| macos::replace(update.shortcuts))
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub(crate) fn replace(update: GlobalShortcuts) -> Result<()> {
    linux::replace(update)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "freebsd")))]
pub(crate) fn replace(_update: GlobalShortcuts) -> Result<()> {
    Err(Error::from_reason(
        "Global shortcuts are not supported on this operating system",
    ))
}

#[cfg(any(target_os = "macos", ui_thread))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn emit(event: &str, value: String) {
    crate::renderer::emit_event_full(&crate::renderer::app_event_callback(), 0, event, |payload| {
        payload.value = Some(value)
    });
}

#[cfg(any(target_os = "macos", ui_thread))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn emit_pressed(token: &str) {
    emit(GLOBAL_SHORTCUT_EVENT, token.to_string());
}

#[cfg(any(target_os = "macos", ui_thread))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn emit_error(token: &str, message: &str) {
    let value = serde_json::json!({ "token": token, "message": message });
    emit(GLOBAL_SHORTCUT_ERROR_EVENT, value.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(shortcuts: &[(&str, &str)]) -> String {
        let shortcuts: Vec<_> = shortcuts
            .iter()
            .enumerate()
            .map(|(index, (id, shortcut))| {
                serde_json::json!({
                    "token": index.to_string(), "id": id, "shortcut": shortcut, "description": id,
                })
            })
            .collect();
        serde_json::json!({ "appId": "dev.solo.test", "shortcuts": shortcuts }).to_string()
    }

    fn error(shortcuts: &[(&str, &str)]) -> String {
        parse(&update(shortcuts)).unwrap_err().reason.to_string()
    }

    #[test]
    fn accepts_modified_keys_and_function_keys() {
        let parsed = parse(&update(&[("a", "cmd-shift-p"), ("b", "f5"), ("c", "option-space")])).unwrap();
        assert_eq!(parsed.app_id.as_deref(), Some("dev.solo.test"));
        assert_eq!(parsed.shortcuts.len(), 3);
        let first = &parsed.shortcuts[0];
        assert_eq!(first.keystroke.key, "p");
        assert!(first.keystroke.modifiers.shift);
        assert!(crate::secondary_held(first.keystroke.modifiers));
    }

    #[test]
    fn rejects_keys_that_would_block_typing_or_do_not_exist() {
        for shortcut in ["p", "shift-p", "space", "enter"] {
            assert!(error(&[("a", shortcut)]).contains("needs cmd"), "{shortcut}");
        }
        for shortcut in ["cmd-tab", "cmd-nope", "cmd-f13"] {
            assert!(error(&[("a", shortcut)]).contains("named key"), "{shortcut}");
        }
        assert!(error(&[("a", "cmd-k cmd-p")]).contains("single chord"));
    }

    #[test]
    fn rejects_repeated_ids_and_keys() {
        assert!(error(&[("a", "cmd-1"), ("a", "cmd-2")]).contains("Duplicate"));
        assert!(error(&[("a", "alt-shift-1"), ("b", "shift-option-1")]).contains("already registered"));
    }
}
