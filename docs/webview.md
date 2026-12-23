# Native web views

`<webview>` embeds a real web view inside a Solo window: a WKWebView on
macOS, a WebKitGTK window on Linux/X11. Solo owns layout; the web engine
owns pixels and input. The view follows the element's layout, so window
resizes and sibling-driven reflows move it automatically.

On macOS the page is part of the window's content: elements painted after the
`<webview>` appear over it and get their own mouse input. A `Popover`,
`Select`, `Tooltip` or `Dialog` works over a page like anywhere else. On Linux
and Windows the page is a child window above everything Solo paints, so it
covers such elements; lay them out beside the page there, or unmount it while
they are open.

```tsx
import { View } from "@solo/solid"

function Pane() {
  return (
    <webview
      url="https://example.com"
      userAgent="MyApp/1.0"
      onNavigation={(event) => setStatus(`navigating: ${event.value ?? ""}`)}
      onLoad={(event) => setStatus(`loaded: ${event.value ?? ""}`)}
      onLoadError={(event) => setStatus(`failed: ${event.value ?? ""}`)}
      style={{ flexGrow: 1, minHeight: 0 }}
    />
  )
}
```

## Props

- `url` or `html` (with optional `baseUrl`): the source. They are mutually
  exclusive; `baseUrl` requires `html`.
- `userAgent`: a custom user agent, applied immediately.

The view sends `navigation`, `load` and `loadError` events with the URL, as
on macOS. Solo's host installs a controller the app can also drive directly
(`ready()`, `focus()`, `evaluateJavaScript(script)`, `allowNavigation(id)` /
`cancelNavigation(id)`) — see `packages/solid/src/webview.ts`.

## Mouse and keyboard (macOS)

- Over the uncovered page the mouse belongs to the page. Elements around the
  `<webview>`, including its ancestors, get no mouse events there, except that
  `onMouseDownOutside` still fires, so a click on the page closes a popover.
- A page gets the keyboard when the user clicks into it, or when the app calls
  `focus()` on the controller. It cannot take the keyboard itself: `autofocus`
  and a script's `element.focus()` choose which field gets the keys once the
  page has them. `focus()` throws on Linux and Windows.
- While the page has the keyboard, application command shortcuts with a
  modifier run before the page sees the key. All other keys go to the page.

## Platform support

- macOS: WKWebView, attached through GPUI's native views.
- Windows: Microsoft Edge WebView2 (Chromium-based) child view attached directly
  to GPUI's Win32 HWND. Uses the system-installed Evergreen WebView2 Runtime
  (pre-installed on modern Windows 10 and 11). If the runtime is absent, reports
  a diagnostic `loadError` instead of crashing.
- Linux (X11): a WebKitGTK child window. GTK runs on its own thread, so a
  build that includes `<webview>` links the system libraries `gtk-3`,
  `libwebkit2gtk-4.1` and the JavaScriptCore runtime; the `webview-linux`
  Cargo feature is opt-in so other apps need none of them. Builds without
  it report a `loadError` (see [linux-packaging.md](linux-packaging.md)).
- Wayland: embedding another toolkit's surface is not possible, and WPE
  off-screen rendering is not implemented. The placeholder reports a clear
  error via `onLoadError` instead of painting nothing.

Two intentional differences from macOS on Linux:

- A WebKitGTK document that starts loading also emits the matching
  `navigation`/`load` for the initial blank page, which macOS does not.
- `evaluateJavaScript` results are delivered through a script message (the
  binding cannot unwrap returned Promises), and navigation decisions are
  fire-and-forget: `cancelNavigation` for an already-decided request is
  dropped instead of reported.
- `element.click()` on an anchor and a real in-page link click are both
  link-clicked activations, so both go through `onNavigationRequest`; the
  bindings do not expose the target frame, so `isNewWindow` is always
  `false` on Linux (new-window destinations never exist because Solo does
  not implement `create-web-view`).

### Windows differences

- **Base URL & Origin**: On Windows WebView2, inline HTML loaded via `NavigateToString` retains an opaque origin. Setting `baseUrl` injects a `<base href="...">` tag so relative URLs (scripts, images, stylesheets) resolve correctly against that base URL, but does not grant the document the base URL's origin (unlike WebKit's `loadHTMLString:baseURL:` on macOS).
- **Per-app isolation**: WebView2 user data is stored under `%LOCALAPPDATA%\<app_id>\webview2` (using the app's `solo.identifier`), ensuring cookies, cache, and `localStorage` are strictly isolated per application.

## Lifecycle

Unmounted (or zero-area) views are destroyed or hidden rather than left
mounted: WebKit keeps compositing layers alive for an empty frame. Quitting
the app destroys every view. Reacting to the `url`/`html` props never
rebuilds the native view, so an in-place change does not lose scroll or
history.
