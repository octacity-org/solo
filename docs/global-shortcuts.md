# Global shortcuts

A global shortcut runs while another application is active. Register one
through `@solo/solid`, inside a Solid component; it is removed when the
component unmounts. It works on macOS and, through the desktop's shortcut
portal, on Linux. Windows is not supported yet and throws.

```tsx
import { registerGlobalShortcut, render, Text } from "@solo/solid"

function App() {
  registerGlobalShortcut("cmd-shift-space", () => app.showWindow(), {
    id: "quick-add",
    description: "Add a task",
    onError: (error) => console.error(error.message),
  })
  return <Text>Tasks</Text>
}

const app = render(() => <App />, { appId: "dev.solo.tasks" })
```

Use [application commands](application-commands.md) for shortcuts that only
need to work while your app is active.

## Options

- The shortcut is one chord, spelled as for application commands: `cmd` is
  Command on macOS and Ctrl on Linux, `super` is the Super key. It needs
  `cmd`, `ctrl`, `alt` or `super`, or a function key (`f1`–`f12`), because a
  plain letter would be taken away from every other application.
- `id` names the shortcut to the system and defaults to the shortcut itself.
  On Linux the desktop remembers the user's key by `id`, so keep it the same
  across releases. Two live registrations cannot share an `id`.
- `description` is what the Linux desktop shows when it asks the user. It
  defaults to the shortcut.
- `onError` is called when the system refuses the shortcut. Without it the
  error goes to `console.error`.
- The returned function removes the shortcut early and is safe to call twice.

An invalid shortcut or a repeated `id` throws. A refusal by the system never
throws: on Linux it arrives later, after the user has answered, so both
platforms report it through `onError`.

Holding the keys runs the handler once.

## macOS

No permission is needed. macOS lets several applications register the same
keys without telling them, so a successful registration does not mean no other
app uses them. The shortcut follows the keyboard layout: `cmd-shift-z` stays
on the key that types Z after the user switches layout. With a layout that
has no Latin letters, the last used Latin layout decides.

## Linux

The XDG GlobalShortcuts portal owns global shortcuts, on X11 and Wayland
alike. That has consequences an app should expect:

- The desktop may ask the user the first time, and the user may choose other
  keys or refuse. The shortcut you pass is a preference, so do not promise
  exact keys in your interface.
- Not every desktop provides the portal. Without it, `onError` says so.
- The portal identifies the app by `solo.identifier` from `package.json`, and
  looks for `<identifier>.desktop`. Install the desktop entry that
  `solo package` writes; a desktop may refuse an app it cannot identify.
- The portal binds a set of shortcuts once per session. Solo collects the
  registrations made together, and opens a new session when the set changes,
  so register them together rather than one by one over time.

## Design

`registerGlobalShortcut` follows `registerApplicationCommand`: each change
sends the complete list to the native side (`setGlobalShortcuts`), and
element-0 `globalShortcut` and `globalShortcutError` events come back. They
carry a token made for each registration, so an event queued before disposal
never reaches a later registration with the same `id`.

- **macOS: Carbon `RegisterEventHotKey`.** It takes a key from other apps
  without the Accessibility or Input Monitoring permission. An `NSEvent`
  global monitor needs permission and does not stop the key from reaching the
  active app. Registrations live on the main thread, are remade when the
  keyboard layout changes, and are cleared when `solo dev` reloads the app.
- **Linux: the portal only.** Grabbing keys on the X server would work on X11
  but not on Wayland, and would make one shortcut behave differently in the
  two sessions. A thread of its own runs the D-Bus session, so the UI thread
  never waits for the user's answer.
- **Errors by callback.** A promise for the portal's answer could settle after
  the shortcut's owner has unmounted; a callback tied to the registration is
  dropped with it.
