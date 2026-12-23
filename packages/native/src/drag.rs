//! In-app drag and drop between elements.
//!
//! A `draggable` element starts a GPUI drag of [`SoloDrag`] carrying its
//! `dragData` prop. The payload stays here, as a JSON value, while the drag
//! moves: only elements listening for `dragOver`/`dragLeave`/`drop` get
//! events, and GPUI applies the `dragOver` pseudo-style natively.
//!
//! Event order for one gesture:
//!
//! ```text
//! dragStart (source) → dragOver… / dragLeave (targets, per move)
//!   → drop (innermost target under the pointer, if any)
//!   → dragLeave (targets still under the pointer) → dragEnd (source)
//! ```
//!
//! `dragOver` fires on every pointer move over a listening element, so a
//! target can work out an insertion point from the position.
//!
//! A source with `dragFiles` also offers those files to other apps: when the
//! pointer leaves the window, GPUI hands the drag to the platform. Back over
//! the window it is the in-app drag again. The platform reports its end with
//! [`gpui::FileDropEvent::Ended`] instead of a mouse up; see [`end_tracker`].

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    px, Context, Div, ExternalDragPayload, FileDragPaths, Hsla, Pixels, Size, Stateful, Window,
};

use crate::element_tree::EventPayload;
use crate::renderer::{emit_event_full, EventCallback};
use crate::retained_tree::RetainedElement;
use crate::style::StyleDesc;

/// The value GPUI carries for a drag started inside the app.
pub(crate) struct SoloDrag {
    source: u64,
    data: Arc<serde_json::Value>,
}

/// The source of the drag in progress.
struct ActiveSource {
    id: u64,
    /// Where `dragEnd` goes, when the source listens for it.
    end: Option<Option<EventCallback>>,
}

thread_local! {
    /// Set when a drag starts, taken when it ends.
    static ACTIVE_SOURCE: RefCell<Option<ActiveSource>> = const { RefCell::new(None) };
    /// Listening targets the pointer is over, so `dragLeave` fires once on the
    /// way out and once more when the drag ends over them.
    static INSIDE: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
}

/// Whether the element asked to be draggable.
pub(crate) fn is_draggable(element: &RetainedElement) -> bool {
    element.custom_props.get("draggable").and_then(|v| v.as_bool()) == Some(true)
}

/// The files the element offers other apps while it is dragged.
fn drag_files(element: &RetainedElement) -> Vec<PathBuf> {
    element
        .custom_props
        .get("dragFiles")
        .and_then(|value| value.as_array())
        .map(|paths| paths.iter().filter_map(|path| path.as_str().map(PathBuf::from)).collect())
        .unwrap_or_default()
}

/// The payload for the platform, without the files that no longer exist.
fn file_payload(files: &[PathBuf]) -> Option<ExternalDragPayload> {
    let entries: Vec<_> = files
        .iter()
        .filter_map(|path| match std::fs::metadata(path) {
            Ok(metadata) => Some((path.clone(), metadata.is_dir())),
            Err(error) => {
                log::warn!("Not dragging {}: {error}", path.display());
                None
            }
        })
        .collect();
    (!entries.is_empty()).then(|| ExternalDragPayload::Files(FileDragPaths::new(entries)))
}

/// Whether this platform can hand a drag to other apps.
#[napi_derive::napi]
pub fn can_drag_files_out() -> bool {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    return gpui::guess_compositor() == "Wayland";
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    cfg!(target_os = "macos")
}

/// Emits `dragEnd` for a drag that ended in another app, or was cancelled
/// there. A drag dropped in the window has ended with its mouse up by then.
pub(crate) fn end_tracker() -> impl IntoElement {
    gpui::canvas(
        |_, _, _| {},
        |_, _, window, _| {
            window.on_mouse_event(|event: &gpui::FileDropEvent, phase, window, _| {
                if phase != gpui::DispatchPhase::Capture || !matches!(event, gpui::FileDropEvent::Ended) {
                    return;
                }
                let source = ACTIVE_SOURCE.with(|s| s.borrow_mut().take());
                if let Some(ActiveSource { id, end: Some(callback) }) = source {
                    emit_with_data(&callback, id, "dragEnd", window.mouse_position(), None);
                }
            });
        },
    )
    .absolute()
}

fn listens(element: &RetainedElement, event: &str) -> bool {
    element.events.contains(event)
}

/// The floating preview under the pointer: a translucent copy of the source's
/// box (size, background, corner radius). It has no listeners, so it never
/// takes the hit test from the target under it.
struct DragPreview {
    size: Size<Pixels>,
    background: Hsla,
    radius: Pixels,
}

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::div()
            .w(self.size.width)
            .h(self.size.height)
            .rounded(self.radius)
            .bg(self.background)
            .opacity(0.7)
    }
}

fn emit_with_data(
    callback: &Option<EventCallback>,
    id: u64,
    event_type: &str,
    position: gpui::Point<Pixels>,
    data: Option<&serde_json::Value>,
) {
    emit_event_full(callback, id, event_type, |p: &mut EventPayload| {
        p.x = Some(f64::from(f32::from(position.x)));
        p.y = Some(f64::from(f32::from(position.y)));
        p.data = data.cloned();
    });
}

/// Wire the drag source, drop target and `dragOver` style of one element.
pub(crate) fn wire(
    mut el: Stateful<Div>,
    element: &RetainedElement,
    style: Option<&StyleDesc>,
    callback: &Option<EventCallback>,
) -> Stateful<Div> {
    let id = element.id;

    if is_draggable(element) {
        let data = Arc::new(
            element
                .custom_props
                .get("dragData")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        );
        let background = style
            .and_then(|s| s.background_color.as_ref())
            .and_then(|c| c.hex())
            .map(|hex| gpui::rgba(hex).into())
            .filter(|c: &Hsla| c.a > 0.0)
            .unwrap_or(gpui::hsla(0.0, 0.0, 0.5, 0.5));
        let radius = px(style.and_then(|s| s.border_radius).unwrap_or(0.0) as f32);
        let start_callback = listens(element, "dragStart").then(|| callback.clone());
        let end_callback = listens(element, "dragEnd").then(|| callback.clone());
        el = el.on_drag(SoloDrag { source: id, data }, move |drag, _offset, window, cx| {
            ACTIVE_SOURCE.with(|s| {
                *s.borrow_mut() = Some(ActiveSource { id: drag.source, end: end_callback.clone() })
            });
            INSIDE.with(|s| s.borrow_mut().clear());
            if let Some(callback) = &start_callback {
                emit_with_data(callback, drag.source, "dragStart", window.mouse_position(), Some(&drag.data));
            }
            let size = crate::automation::get_bounds(drag.source)
                .map(|b| gpui::size(px(b.width as f32), px(b.height as f32)))
                .unwrap_or_else(|| gpui::size(px(0.0), px(0.0)));
            cx.new(|_| DragPreview { size, background, radius })
        });
        let files = drag_files(element);
        if !files.is_empty() {
            el = el.external_drag_payload(move |_: &SoloDrag, _, _| file_payload(&files));
        }

        if listens(element, "dragEnd") {
            let callback = callback.clone();
            let end = Rc::new(move |event: &gpui::MouseUpEvent, cx: &mut gpui::App| {
                let is_source = ACTIVE_SOURCE.with(|s| s.borrow().as_ref().is_some_and(|source| source.id == id));
                if is_source && cx.has_active_drag() {
                    ACTIVE_SOURCE.with(|s| s.borrow_mut().take());
                    let callback = callback.clone();
                    let position = event.position;
                    // After this mouse-up's dispatch, so it follows `drop`, and
                    // after the targets' deferred `dragLeave`, so it is last.
                    cx.defer(move |cx| {
                        cx.defer(move |_| emit_with_data(&callback, id, "dragEnd", position, None));
                    });
                }
            });
            // GPUI splits a capture-phase mouse up by whether the element is
            // hovered; together these see the release wherever it happens.
            let end_out = end.clone();
            el = el
                .capture_any_mouse_up(move |event, _window, cx| end(event, cx))
                .on_mouse_up_out(gpui::MouseButton::Left, move |event, _window, cx| end_out(event, cx));
        }
    }

    if listens(element, "drop") {
        let callback = callback.clone();
        el = el.on_drop(move |drag: &SoloDrag, window, _cx| {
            emit_with_data(&callback, id, "drop", window.mouse_position(), Some(&drag.data));
        });
    }

    let over = listens(element, "dragOver");
    let leave = listens(element, "dragLeave");
    if over || leave {
        let move_callback = callback.clone();
        el = el.on_drag_move(move |event: &gpui::DragMoveEvent<SoloDrag>, _window, cx| {
            let position = event.event.position;
            if event.bounds.contains(&position) {
                INSIDE.with(|s| s.borrow_mut().insert(id));
                if over {
                    let drag = event.drag(cx);
                    emit_with_data(&move_callback, id, "dragOver", position, Some(&drag.data));
                }
            } else if INSIDE.with(|s| s.borrow_mut().remove(&id)) && leave {
                emit_with_data(&move_callback, id, "dragLeave", position, None);
            }
        });
        let end_callback = callback.clone();
        let end = Rc::new(move |event: &gpui::MouseUpEvent, cx: &mut gpui::App| {
            if cx.has_active_drag() && INSIDE.with(|s| s.borrow_mut().remove(&id)) && leave {
                let callback = end_callback.clone();
                let position = event.position;
                cx.defer(move |_| emit_with_data(&callback, id, "dragLeave", position, None));
            }
        });
        let end_out = end.clone();
        el = el
            .capture_any_mouse_up(move |event, _window, cx| end(event, cx))
            .on_mouse_up_out(gpui::MouseButton::Left, move |event, _window, cx| end_out(event, cx));
    }

    if let Some(drag_style) = style.and_then(|s| s.drag_over.as_deref()) {
        let refinement = crate::renderer::apply_styles(gpui::StyleRefinement::default(), drag_style);
        el = el.drag_over::<SoloDrag>(move |_, _, _, _| refinement.clone());
    }

    el
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_payload_skips_missing_files_and_marks_folders() {
        let folder = std::env::temp_dir().join(format!("solo-drag-files-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("a b 世界.txt");
        std::fs::write(&file, b"x").unwrap();

        let payload = file_payload(&[file.clone(), folder.join("missing"), folder.clone()]);
        let expected = FileDragPaths::new([(file, false), (folder.clone(), true)]);
        assert_eq!(payload, Some(ExternalDragPayload::Files(expected)));
        assert_eq!(file_payload(&[folder.join("missing")]), None);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
