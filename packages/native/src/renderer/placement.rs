//! Where a window is, and where a new one opens.
//!
//! Positions are measured from the top-left corner of the window's screen, as
//! `getScreens()` measures its rectangles, so an app stores them with the
//! screen's id. GPUI reports a maximized window's current bounds on macOS and
//! X11, not the ones it returns to, so each `SoloView` remembers the last
//! bounds the window settled on while it was neither maximized nor fullscreen.

use super::*;
use std::time::Duration;

/// Listened to on a window's root element: the window moved, resized or
/// changed its maximized or fullscreen state. `value` is a JSON placement.
pub(crate) const WINDOW_PLACEMENT_EVENT: &str = "windowPlacementChange";

/// Maximizing and entering fullscreen are animated, and the frames in between
/// look like ordinary bounds. Bounds count as settled once they stop changing.
const SETTLE_DELAY: Duration = Duration::from_millis(300);

/// How much of a window's top edge must be on screen for the user to be able
/// to drag it back.
const REACHABLE_WIDTH: f32 = 80.0;
const REACHABLE_HEIGHT: f32 = 24.0;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[napi(object)]
pub struct WindowPlacement {
    /// Left edge from the screen's left edge. Unset on Wayland, where a client
    /// cannot learn its position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    /// Top edge from the screen's top edge; unset like `x`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    /// Content size, as the `width` and `height` window options take it.
    pub width: f64,
    pub height: f64,
    /// The `id` of the window's screen in `getScreens()`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen: Option<String>,
    pub maximized: bool,
    pub fullscreen: bool,
}

/// The bounds a window returns to: its top-left corner in GPUI's coordinates
/// and its content size.
#[derive(Debug, Clone, Copy, PartialEq)]
struct RestoreBounds {
    origin: gpui::Point<gpui::Pixels>,
    size: gpui::Size<gpui::Pixels>,
}

impl RestoreBounds {
    fn read(window: &gpui::Window) -> Self {
        Self {
            origin: window.window_bounds().get_bounds().origin,
            size: window.viewport_size(),
        }
    }
}

#[derive(Default)]
pub(crate) struct PlacementTracker {
    restore: Option<RestoreBounds>,
    reported: Option<WindowPlacement>,
    observer: Option<gpui::Subscription>,
    settling: Option<gpui::Task<()>>,
}

impl SoloView {
    /// Follow the window's bounds from its first render on.
    pub(super) fn track_placement(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.placement.observer.is_some() {
            return;
        }
        self.settle_placement(window);
        self.placement.reported = Some(self.window_placement(window, cx));
        self.placement.observer = Some(cx.observe_window_bounds(window, |view, window, cx| {
            view.report_placement(window, cx);
            view.placement.settling = Some(cx.spawn_in(window, async move |view, cx| {
                cx.background_executor().timer(SETTLE_DELAY).await;
                view.update_in(cx, |view, window, cx| {
                    view.settle_placement(window);
                    view.report_placement(window, cx);
                })
                .ok();
            }));
        }));
    }

    fn settle_placement(&mut self, window: &gpui::Window) {
        let bounds = RestoreBounds::read(window);
        // A minimized Win32 window has no content area.
        if !is_expanded(window) && bounds.size.width > gpui::px(0.0) {
            self.placement.restore = Some(bounds);
        }
    }

    pub(crate) fn window_placement(
        &self,
        window: &gpui::Window,
        cx: &gpui::App,
    ) -> WindowPlacement {
        let current = RestoreBounds::read(window);
        let bounds = if is_expanded(window) || current.size.width <= gpui::px(0.0) {
            self.placement.restore.unwrap_or(current)
        } else {
            current
        };
        let display = window.display(cx);
        let screen_origin = display
            .as_ref()
            .map(|display| display.bounds().origin)
            .unwrap_or_default();
        let position = (!is_wayland(window)).then(|| bounds.origin - screen_origin);
        WindowPlacement {
            x: position.map(|position| f64::from(f32::from(position.x))),
            y: position.map(|position| f64::from(f32::from(position.y))),
            width: f64::from(f32::from(bounds.size.width)),
            height: f64::from(f32::from(bounds.size.height)),
            screen: display.and_then(|display| crate::screens::id_of(display.id(), cx)),
            maximized: window.is_maximized() && !window.is_fullscreen(),
            fullscreen: window.is_fullscreen(),
        }
    }

    /// Tell every window painted here that listens, once per change.
    fn report_placement(&mut self, window: &gpui::Window, cx: &gpui::App) {
        let placement = self.window_placement(window, cx);
        if self.placement.reported.as_ref() == Some(&placement) {
            return;
        }
        let listening: Vec<u64> = {
            let tree = self.tree.lock().unwrap();
            self.tabs
                .iter()
                .filter_map(|tab| tab.root.or(tree.root_id))
                .filter(|root| {
                    tree.elements
                        .get(root)
                        .is_some_and(|element| element.events.contains(WINDOW_PLACEMENT_EVENT))
                })
                .collect()
        };
        let value = serde_json::to_string(&placement).ok();
        self.placement.reported = Some(placement);
        for root in listening {
            emit_event_full(&self.event_callback, root, WINDOW_PLACEMENT_EVENT, |payload| {
                payload.value = value.clone();
            });
        }
    }
}

/// Maximized or fullscreen: the current bounds are not the ones to restore.
fn is_expanded(window: &gpui::Window) -> bool {
    window.is_maximized() || window.is_fullscreen()
}

fn is_wayland(window: &gpui::Window) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    HasWindowHandle::window_handle(window)
        .is_ok_and(|handle| matches!(handle.as_raw(), RawWindowHandle::Wayland(_)))
}

pub(super) fn validate_position(options: &WindowOptions) -> Result<()> {
    match (options.x, options.y) {
        (None, None) => Ok(()),
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => Ok(()),
        (Some(x), Some(y)) => Err(Error::from_reason(format!(
            "Window position must be finite, got {x}, {y}"
        ))),
        _ => Err(Error::from_reason(
            "Window options x and y must be given together",
        )),
    }
}

/// The bounds a new window opens with: at `x` and `y` on `display` (or the
/// main screen), or centered there without them.
pub(super) fn initial_window_bounds(
    options: &WindowOptions,
    display: Option<gpui::DisplayId>,
    cx: &gpui::App,
) -> gpui::Bounds<gpui::Pixels> {
    let size = gpui::size(
        gpui::px(options.width.unwrap_or(800.0) as f32),
        gpui::px(options.height.unwrap_or(600.0) as f32),
    );
    let screen = display
        .and_then(|id| cx.find_display(id))
        .or_else(|| cx.primary_display());
    let (Some(x), Some(y), Some(screen)) = (options.x, options.y, screen) else {
        return gpui::Bounds::centered(display, size, cx);
    };
    let position = gpui::point(gpui::px(x as f32), gpui::px(y as f32));
    reachable_bounds(
        gpui::Bounds::new(screen.bounds().origin + position, size),
        screen.visible_bounds(),
    )
}

/// Put a newly mapped X11 window at `origin`. GPUI creates it there but does not
/// mark the position as the app's choice, so window managers place it
/// themselves. Static gravity makes `origin` the content's corner, which is what
/// placements report, rather than the corner of the manager's title bar.
/// Does nothing on Wayland.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub(super) fn move_x11_window(window: &gpui::Window, origin: gpui::Point<gpui::Pixels>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ClientMessageEvent, ConnectionExt as _, EventMask, Gravity};

    let xid = match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Xcb(handle)) => handle.window.get(),
        Ok(RawWindowHandle::Xlib(handle)) => handle.window as u32,
        _ => return,
    };
    let scale = window.scale_factor();
    let to_device = |value: gpui::Pixels| (f32::from(value) * scale).round() as i32 as u32;
    let request = || -> std::result::Result<(), Box<dyn std::error::Error>> {
        const X_AND_Y: u32 = 1 << 8 | 1 << 9;
        const FROM_APPLICATION: u32 = 1 << 12;
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let message = conn.intern_atom(false, b"_NET_MOVERESIZE_WINDOW")?.reply()?.atom;
        let flags = u32::from(Gravity::STATIC) | X_AND_Y | FROM_APPLICATION;
        let data = [flags, to_device(origin.x), to_device(origin.y), 0, 0];
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ClientMessageEvent::new(32, xid, message, data),
        )?
        .check()?;
        Ok(())
    };
    if let Err(error) = request() {
        log::error!("Failed to position the window: {error}");
    }
}

/// `bounds`, moved inside `visible` when the user could not reach the
/// window's top edge to drag it. A window left partly off screen on purpose
/// stays where it was.
fn reachable_bounds(
    bounds: gpui::Bounds<gpui::Pixels>,
    visible: gpui::Bounds<gpui::Pixels>,
) -> gpui::Bounds<gpui::Pixels> {
    let width = gpui::px(REACHABLE_WIDTH).min(bounds.size.width);
    let reachable = bounds.right() >= visible.left() + width
        && bounds.left() <= visible.right() - width
        && bounds.top() >= visible.top()
        && bounds.top() <= visible.bottom() - gpui::px(REACHABLE_HEIGHT);
    if reachable {
        return bounds;
    }
    let inside = |start: gpui::Pixels, length, low: gpui::Pixels, high: gpui::Pixels| {
        start.min(high - length).max(low)
    };
    gpui::Bounds::new(
        gpui::point(
            inside(bounds.left(), bounds.size.width, visible.left(), visible.right()),
            inside(bounds.top(), bounds.size.height, visible.top(), visible.bottom()),
        ),
        bounds.size,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> gpui::Bounds<gpui::Pixels> {
        gpui::Bounds::new(
            gpui::point(gpui::px(x), gpui::px(y)),
            gpui::size(gpui::px(width), gpui::px(height)),
        )
    }

    #[test]
    fn a_reachable_window_keeps_its_position() {
        let visible = bounds(0., 25., 1440., 800.);
        for window in [
            bounds(100., 80., 400., 300.),
            // Partly past the left, right and bottom edges.
            bounds(-300., 80., 400., 300.),
            bounds(1300., 80., 400., 300.),
            bounds(100., 700., 400., 300.),
        ] {
            assert_eq!(reachable_bounds(window, visible), window);
        }
    }

    #[test]
    fn an_unreachable_window_moves_into_the_visible_area() {
        let visible = bounds(0., 25., 1440., 800.);
        assert_eq!(
            reachable_bounds(bounds(3000., 100., 400., 300.), visible),
            bounds(1040., 100., 400., 300.)
        );
        assert_eq!(
            reachable_bounds(bounds(-390., 100., 400., 300.), visible),
            bounds(0., 100., 400., 300.)
        );
        assert_eq!(
            reachable_bounds(bounds(100., 0., 400., 300.), visible),
            bounds(100., 25., 400., 300.)
        );
        assert_eq!(
            reachable_bounds(bounds(100., 2000., 400., 300.), visible),
            bounds(100., 525., 400., 300.)
        );
        // Larger than the screen: the top-left corner wins.
        assert_eq!(
            reachable_bounds(bounds(2000., 2000., 2000., 1000.), visible),
            bounds(0., 25., 2000., 1000.)
        );
    }

    #[test]
    fn a_position_needs_both_finite_coordinates() {
        let options = |x, y| WindowOptions { x, y, ..Default::default() };
        assert!(validate_position(&options(None, None)).is_ok());
        assert!(validate_position(&options(Some(-20.0), Some(0.0))).is_ok());
        assert!(validate_position(&options(Some(1.0), None)).is_err());
        assert!(validate_position(&options(None, Some(1.0))).is_err());
        assert!(validate_position(&options(Some(f64::NAN), Some(1.0))).is_err());
    }
}
