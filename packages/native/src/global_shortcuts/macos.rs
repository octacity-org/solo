//! Carbon hot keys. All state lives on the main thread.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::null_mut;

use gpui::Modifiers;

use super::{emit_error, emit_pressed, function_key, GlobalShortcut};

type OSStatus = i32;
type CarbonRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

#[repr(C)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

type EventHandler = extern "C" fn(CarbonRef, CarbonRef, *mut c_void) -> OSStatus;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;

    fn GetApplicationEventTarget() -> CarbonRef;
    fn InstallEventHandler(
        target: CarbonRef,
        handler: EventHandler,
        type_count: usize,
        types: *const EventTypeSpec,
        user_data: *mut c_void,
        handler_ref: *mut CarbonRef,
    ) -> OSStatus;
    fn GetEventParameter(
        event: CarbonRef,
        name: u32,
        desired_type: u32,
        actual_type: *mut u32,
        size: usize,
        actual_size: *mut usize,
        data: *mut c_void,
    ) -> OSStatus;
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        id: EventHotKeyID,
        target: CarbonRef,
        options: u32,
        hot_key: *mut CarbonRef,
    ) -> OSStatus;
    fn UnregisterEventHotKey(hot_key: CarbonRef) -> OSStatus;

    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *const c_void;
    fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const u8,
        key_code: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead_keys: *mut u32,
        capacity: usize,
        length: *mut usize,
        string: *mut u16,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFRelease(object: *const c_void);
}

const SIGNATURE: u32 = u32::from_be_bytes(*b"Solo");
const KEYBOARD_CLASS: u32 = u32::from_be_bytes(*b"keyb");
const HOT_KEY_PRESSED: u32 = 5;
const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const HOT_KEY_ID_TYPE: u32 = u32::from_be_bytes(*b"hkid");
const EVENT_NOT_HANDLED: OSStatus = -9874;
const HOT_KEY_EXISTS: OSStatus = -9878;

struct Registered {
    shortcut: GlobalShortcut,
    /// Never reused, so a press queued before a change matches nothing.
    hot_key_id: u32,
    /// `None` when macOS refused it; retried when the layout changes.
    hot_key: Option<CarbonRef>,
}

#[derive(Default)]
struct State {
    handler_installed: bool,
    last_id: u32,
    registered: Vec<Registered>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// Replace the registered shortcuts, leaving unchanged registrations alone.
pub(super) fn replace(shortcuts: Vec<GlobalShortcut>) {
    STATE.with_borrow_mut(|state| {
        // Remove first: a new registration may reuse a removed one's keys.
        state.registered.retain(|entry| {
            let keep = shortcuts.iter().any(|shortcut| shortcut.token == entry.shortcut.token);
            if !keep {
                unregister(entry.hot_key);
            }
            keep
        });
        for shortcut in shortcuts {
            if !state.registered.iter().any(|entry| entry.shortcut.token == shortcut.token) {
                state.register(shortcut);
            }
        }
    });
}

/// Dev reload: the previous app's shortcuts go with it.
pub(crate) fn reset() {
    replace(Vec::new());
}

/// Hot keys are physical keys; move them to where the new layout types them.
pub(crate) fn layout_changed() {
    STATE.with_borrow_mut(|state| {
        let previous = std::mem::take(&mut state.registered);
        for entry in &previous {
            unregister(entry.hot_key);
        }
        for entry in previous {
            state.register(entry.shortcut);
        }
    });
}

fn unregister(hot_key: Option<CarbonRef>) {
    if let Some(hot_key) = hot_key {
        unsafe { UnregisterEventHotKey(hot_key) };
    }
}

impl State {
    fn register(&mut self, shortcut: GlobalShortcut) {
        self.last_id += 1;
        let hot_key = match self.register_hot_key(&shortcut) {
            Ok(hot_key) => Some(hot_key),
            Err(message) => {
                emit_error(&shortcut.token, &message);
                None
            }
        };
        self.registered.push(Registered { shortcut, hot_key_id: self.last_id, hot_key });
    }

    fn register_hot_key(&mut self, shortcut: &GlobalShortcut) -> Result<CarbonRef, String> {
        let key = &shortcut.keystroke.key;
        let key_code =
            key_code(key).ok_or_else(|| format!("no key of the current keyboard layout types {key:?}"))?;
        self.install_handler()?;
        let id = EventHotKeyID { signature: SIGNATURE, id: self.last_id };
        let modifiers = carbon_modifiers(shortcut.keystroke.modifiers);
        let mut hot_key = null_mut();
        let status = unsafe {
            RegisterEventHotKey(key_code, modifiers, id, GetApplicationEventTarget(), 0, &mut hot_key)
        };
        match status {
            0 => Ok(hot_key),
            HOT_KEY_EXISTS => Err("another shortcut already uses these keys".into()),
            _ => Err(format!("macOS refused it (error {status})")),
        }
    }

    fn install_handler(&mut self) -> Result<(), String> {
        if self.handler_installed {
            return Ok(());
        }
        let pressed = EventTypeSpec { event_class: KEYBOARD_CLASS, event_kind: HOT_KEY_PRESSED };
        let status = unsafe {
            InstallEventHandler(GetApplicationEventTarget(), on_hot_key, 1, &pressed, null_mut(), null_mut())
        };
        if status != 0 {
            return Err(format!("macOS refused the event handler (error {status})"));
        }
        self.handler_installed = true;
        Ok(())
    }
}

extern "C" fn on_hot_key(_next: CarbonRef, event: CarbonRef, _data: *mut c_void) -> OSStatus {
    let mut id = EventHotKeyID::default();
    let status = unsafe {
        GetEventParameter(
            event,
            DIRECT_OBJECT,
            HOT_KEY_ID_TYPE,
            null_mut(),
            size_of::<EventHotKeyID>(),
            null_mut(),
            (&raw mut id).cast(),
        )
    };
    if status != 0 || id.signature != SIGNATURE {
        return EVENT_NOT_HANDLED;
    }
    let token = STATE.with_borrow(|state| {
        state
            .registered
            .iter()
            .find(|entry| entry.hot_key_id == id.id)
            .map(|entry| entry.shortcut.token.clone())
    });
    if let Some(token) = token {
        emit_pressed(&token);
    }
    0
}

fn carbon_modifiers(modifiers: Modifiers) -> u32 {
    [
        (modifiers.platform, 0x0100),
        (modifiers.shift, 0x0200),
        (modifiers.alt, 0x0800),
        (modifiers.control, 0x1000),
    ]
    .into_iter()
    .filter_map(|(held, flag)| held.then_some(flag))
    .sum()
}

/// The virtual key code of a named key, or of the key that types `key` in the
/// current Latin layout.
fn key_code(key: &str) -> Option<u32> {
    const FUNCTION_KEYS: [u32; 12] =
        [0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F];
    if let Some(number) = function_key(key) {
        return Some(FUNCTION_KEYS[number - 1]);
    }
    Some(match key {
        "space" => 0x31,
        "enter" => 0x24,
        "escape" => 0x35,
        "backspace" => 0x33,
        "delete" => 0x75,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" => 0x74,
        "pagedown" => 0x79,
        "left" => 0x7B,
        "right" => 0x7C,
        "down" => 0x7D,
        "up" => 0x7E,
        _ => return layout_key_code(key),
    })
}

fn layout_key_code(key: &str) -> Option<u32> {
    unsafe {
        let source = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
        if source.is_null() {
            return None;
        }
        let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
        let code = (!data.is_null())
            .then(|| CFDataGetBytePtr(data))
            .and_then(|layout| (0..128).find(|code| typed_by(layout, *code).as_deref() == Some(key)));
        CFRelease(source);
        code.map(u32::from)
    }
}

/// What the key types without modifiers. Keypad keys type digits too, but
/// have higher codes than the ones in the main rows.
unsafe fn typed_by(layout: *const u8, key_code: u16) -> Option<String> {
    const KEY_DOWN: u16 = 0;
    const NO_DEAD_KEYS: u32 = 1;
    let (mut dead_keys, mut length, mut buffer) = (0, 0, [0u16; 4]);
    let status = unsafe {
        UCKeyTranslate(
            layout,
            key_code,
            KEY_DOWN,
            0,
            u32::from(LMGetKbdType()),
            NO_DEAD_KEYS,
            &mut dead_keys,
            buffer.len(),
            &mut length,
            buffer.as_mut_ptr(),
        )
    };
    (status == 0).then(|| String::from_utf16_lossy(&buffer[..length]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_keys_and_modifiers() {
        assert_eq!(key_code("space"), Some(0x31));
        assert_eq!(key_code("f12"), Some(0x6F));
        // Every Latin layout types these somewhere in the main rows.
        for key in ["a", "q", "z", "m"] {
            assert!(key_code(key).is_some_and(|code| code < 0x33), "{key}");
        }
        assert_eq!(key_code("☃"), None);
        let modifiers = Modifiers { platform: true, alt: true, ..Default::default() };
        assert_eq!(carbon_modifiers(modifiers), 0x0900);
    }
}
