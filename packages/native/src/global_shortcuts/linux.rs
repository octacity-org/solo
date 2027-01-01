//! The XDG GlobalShortcuts portal.
//!
//! A session accepts its shortcuts once, and the user may take any time to
//! answer, so a thread of its own serves one session at a time and starts a
//! new one when the set changes. Each session has its own D-Bus connection:
//! the portal ends whatever a closed connection left behind, and accepts the
//! app's identity only as the first call of a connection.

use std::str::FromStr;
use std::sync::Mutex;
use std::time::Duration;

use ashpd::desktop::global_shortcuts::{
    BindShortcutsOptions, GlobalShortcuts as Portal, NewShortcut,
};
use ashpd::desktop::ResponseError;
use futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};
use futures::future::{select, Either};
use futures::{pin_mut, StreamExt};
use gpui::Keystroke;
use napi::bindgen_prelude::{Error, Result};

use super::{emit_error, emit_pressed, GlobalShortcuts};

/// Registrations made together arrive one by one; wait for the rest, since
/// each new session may ask the user again.
const COLLECT: Duration = Duration::from_millis(50);

static UPDATES: Mutex<Option<UnboundedSender<GlobalShortcuts>>> = Mutex::new(None);

pub(super) fn replace(update: GlobalShortcuts) -> Result<()> {
    let mut updates = UPDATES.lock().unwrap();
    if let Some(sender) = &*updates {
        if sender.unbounded_send(update.clone()).is_ok() {
            return Ok(());
        }
    }
    let (sender, receiver) = unbounded();
    sender.unbounded_send(update).ok();
    std::thread::Builder::new()
        .name("solo-global-shortcuts".into())
        .spawn(move || futures::executor::block_on(run(receiver)))
        .map_err(|error| Error::from_reason(format!("Unable to start global shortcuts: {error}")))?;
    *updates = Some(sender);
    Ok(())
}

async fn run(mut updates: UnboundedReceiver<GlobalShortcuts>) {
    let mut next = updates.next().await;
    while let Some(mut current) = next {
        std::thread::sleep(COLLECT);
        while let Ok(newer) = updates.try_recv() {
            current = newer;
        }
        if current.shortcuts.is_empty() {
            next = updates.next().await;
            continue;
        }
        next = match serve(&current, &mut updates).await {
            Ok(next) => next,
            Err(error) => {
                let message = describe(&error);
                for shortcut in &current.shortcuts {
                    emit_error(&shortcut.token, &message);
                }
                updates.next().await
            }
        };
    }
}

/// Bind `current` and report presses until the set changes; returns the new
/// set.
async fn serve(
    current: &GlobalShortcuts,
    updates: &mut UnboundedReceiver<GlobalShortcuts>,
) -> ashpd::Result<Option<GlobalShortcuts>> {
    let connection = ashpd::zbus::Connection::session().await?;
    if let Some(app_id) = current.app_id.as_deref().and_then(|id| ashpd::AppID::from_str(id).ok()) {
        // Fails on portals without the registry and for an app with no
        // installed desktop entry. The portal may still know the app by other
        // means; if it does not, it refuses the session below.
        if let Err(error) = ashpd::register_host_app_with_connection(connection.clone(), app_id).await {
            log::warn!("The desktop portal did not accept the app's identifier: {error}");
        }
    }
    let portal = Portal::with_connection(connection).await?;
    let session = portal.create_session(Default::default()).await?;
    let pressed = portal.receive_activated().await?;
    let closed = session.receive_closed().await?;
    pin_mut!(pressed, closed);

    let wanted: Vec<NewShortcut> = current
        .shortcuts
        .iter()
        .map(|shortcut| {
            NewShortcut::new(&shortcut.id, &shortcut.description)
                .preferred_trigger(trigger(&shortcut.keystroke).as_str())
        })
        .collect();
    let bind = async {
        portal
            .bind_shortcuts(&session, &wanted, None, BindShortcutsOptions::default())
            .await?
            .response()
    };
    pin_mut!(bind);
    let bound = match select(bind, updates.next()).await {
        Either::Left((bound, _)) => bound?,
        Either::Right((next, _)) => return Ok(next),
    };
    for shortcut in &current.shortcuts {
        if !bound.shortcuts().iter().any(|bound| bound.id() == shortcut.id) {
            emit_error(&shortcut.token, "the desktop or the user did not allow it");
        }
    }

    loop {
        match select(select(pressed.next(), closed.next()), updates.next()).await {
            Either::Left((Either::Left((Some(event), _)), _)) => {
                let shortcut = current.shortcuts.iter().find(|entry| entry.id == event.shortcut_id());
                if let Some(shortcut) = shortcut {
                    emit_pressed(&shortcut.token);
                }
            }
            Either::Left(_) => {
                for shortcut in &current.shortcuts {
                    emit_error(&shortcut.token, "the desktop ended it");
                }
                return Ok(updates.next().await);
            }
            Either::Right((next, _)) => {
                session.close().await.ok();
                return Ok(next);
            }
        }
    }
}

fn describe(error: &ashpd::Error) -> String {
    match error {
        ashpd::Error::PortalNotFound(_) => "this desktop has no global shortcuts portal".into(),
        ashpd::Error::Response(ResponseError::Cancelled) => {
            "the desktop or the user did not allow it".into()
        }
        error => format!("the global shortcuts portal failed: {error}"),
    }
}

/// The chord in the XDG "shortcuts" format: modifiers, then an xkb keysym.
fn trigger(keystroke: &Keystroke) -> String {
    let modifiers = keystroke.modifiers;
    let mut trigger = String::new();
    for (held, name) in [
        (modifiers.control, "CTRL+"),
        (modifiers.alt, "ALT+"),
        (modifiers.shift, "SHIFT+"),
        (modifiers.platform, "LOGO+"),
    ] {
        if held {
            trigger.push_str(name);
        }
    }
    let key = keystroke.key.as_str();
    trigger.push_str(match key {
        "enter" => "Return",
        "escape" => "Escape",
        "up" => "Up",
        "down" => "Down",
        "left" => "Left",
        "right" => "Right",
        "home" => "Home",
        "end" => "End",
        "pageup" => "Prior",
        "pagedown" => "Next",
        "backspace" => "BackSpace",
        "delete" => "Delete",
        "-" => "minus",
        "=" => "equal",
        "+" => "plus",
        "," => "comma",
        "." => "period",
        "/" => "slash",
        "\\" => "backslash",
        ";" => "semicolon",
        "'" => "apostrophe",
        "`" => "grave",
        "[" => "bracketleft",
        "]" => "bracketright",
        _ if super::function_key(key).is_some() => {
            trigger.push_str(&key.to_uppercase());
            return trigger;
        }
        // Letters, digits and `space` are their own keysym names.
        _ => key,
    });
    trigger
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_triggers_as_keysyms() {
        for (shortcut, expected) in [
            ("cmd-shift-p", "CTRL+SHIFT+p"),
            ("super-space", "LOGO+space"),
            ("ctrl-alt-pageup", "CTRL+ALT+Prior"),
            ("f5", "F5"),
            ("alt-/", "ALT+slash"),
        ] {
            assert_eq!(trigger(&super::super::parse_shortcut(shortcut).unwrap()), expected);
        }
    }
}
