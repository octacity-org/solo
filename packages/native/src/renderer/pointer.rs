//! Pointer input for `<div>`: clicks, mouse events, hover and active styles,
//! the cursor, focus on click, `pointerCapture` and trackpad pinches.
//!
//! GPUI hit-tests the hitbox each element inserts in prepaint, before its
//! children's. A filled child blocks the hitboxes inserted before its own
//! (`block_mouse_except_scroll`), its ancestors' included, so a GPUI div gets
//! no hover or click over a filled child. [`PointerTarget`] wraps the div and
//! inserts a second hitbox *after* the whole subtree. The hit test meets it
//! before anything inside the element, so it is hovered wherever the pointer
//! is over the element, unless something painted over the element from
//! outside its subtree blocks it.
//!
//! A native view on macOS (`<webview>`) gets the mouse only while its own hitbox
//! is the topmost one, so the second hitbox leaves out the native views in the
//! subtree: over a page, the pointer is the page's.
//!
//! Every listener runs for the whole window and checks that hitbox. Bubble
//! listeners run in reverse paint order, innermost first; each mouse event
//! type goes to the first element that listens for it, as `drop` does.
//! Hover, `mouseEnter`/`mouseLeave`, active styles and the cursor apply to
//! every element under the pointer.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, DispatchPhase, Div, ElementId, FocusHandle, Hitbox, HitboxBehavior,
    IntoElement, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent, PinchEvent,
    Pixels, Point, Refineable, Stateful, StyleRefinement, Styled, Window,
};

use super::{emit_event_full, mouse_button_to_u32, point_to_xy, touch_phase_name, EventCallback};

thread_local! {
    /// The mouse event types already delivered during the current dispatch.
    /// Each type's capture phase clears its bits.
    static CLAIMED: Cell<u8> = const { Cell::new(0) };
    /// The element holding `pointerCapture`: it gets every mouse move and
    /// the left-button release wherever the pointer is, and no other element
    /// gets them until the release.
    static CAPTURED: Cell<Option<u64>> = const { Cell::new(None) };
}

thread_local! {
    /// Where native views are in the frame being laid out, in prepaint order.
    static NATIVE_VIEWS: RefCell<Vec<Bounds<Pixels>>> = const { RefCell::new(Vec::new()) };
}

/// Forget the previous frame's native views.
pub(crate) fn begin_frame() {
    NATIVE_VIEWS.with_borrow_mut(Vec::clear);
}

/// Fills its parent, and records that a native view takes the mouse there.
#[cfg(target_os = "macos")]
pub(crate) fn native_view_tracker() -> impl IntoElement {
    gpui::canvas(
        |bounds, window, _| {
            let visible = bounds.intersect(&window.content_mask().bounds);
            if !visible.is_empty() {
                NATIVE_VIEWS.with_borrow_mut(|views| views.push(visible));
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

/// What is left of `area` without `holes`, as rectangles that don't overlap.
fn without(area: Bounds<Pixels>, holes: &[Bounds<Pixels>]) -> Vec<Bounds<Pixels>> {
    let mut parts = vec![area];
    for hole in holes {
        parts = parts
            .into_iter()
            .flat_map(|part| {
                let cut = part.intersect(hole);
                if cut.is_empty() {
                    return vec![part];
                }
                let rect = |left, top, right, bottom| {
                    Bounds::from_corners(gpui::point(left, top), gpui::point(right, bottom))
                };
                vec![
                    rect(part.left(), part.top(), part.right(), cut.top()),
                    rect(part.left(), cut.bottom(), part.right(), part.bottom()),
                    rect(part.left(), cut.top(), cut.left(), cut.bottom()),
                    rect(cut.right(), cut.top(), part.right(), cut.bottom()),
                ]
            })
            .filter(|part| !part.is_empty())
            .collect();
    }
    parts
}

/// The area a [`PointerTarget`] listens in: one hitbox, or several around the
/// native views inside it.
#[derive(Clone)]
pub(crate) struct Area(Rc<[Hitbox]>);

impl Area {
    fn is_hovered(&self, window: &Window) -> bool {
        self.0.iter().any(|hitbox| hitbox.is_hovered(window))
    }

    /// As `is_hovered`, but also true after a key press, when GPUI counts
    /// nothing as hovered until the mouse moves.
    fn is_under(&self, position: Point<Pixels>, window: &Window) -> bool {
        self.0.iter().any(|hitbox| hitbox.is_hovered_at(position, window))
    }
}

const DOWN: u8 = 1;
const UP: u8 = 2;
const MOVE: u8 = 4;
const CLICK: u8 = 8;
const CAPTURE: u8 = 16;
const PINCH: u8 = 32;

/// Claim event type `bit` for this dispatch. Only the first claimant, the
/// innermost listening element, gets true.
fn claim(bit: u8) -> bool {
    let claimed = CLAIMED.get();
    CLAIMED.set(claimed | bit);
    claimed & bit == 0
}

fn release(bits: u8) {
    CLAIMED.set(CLAIMED.get() & !bits);
}

/// What a div does with the pointer, read from its props and styles.
pub(crate) struct PointerSpec {
    pub id: u64,
    pub callback: Option<EventCallback>,
    pub click: bool,
    pub down: bool,
    pub up: bool,
    pub moves: bool,
    pub enter: bool,
    pub leave: bool,
    pub pinch: bool,
    pub capture: bool,
    pub cursor: bool,
    pub hover: Option<StyleRefinement>,
    pub active: Option<StyleRefinement>,
    pub focus: Option<FocusHandle>,
}

impl PointerSpec {
    fn tracks_hover(&self) -> bool {
        self.enter || self.leave || self.hover.is_some()
    }

    /// Whether the div needs a [`PointerTarget`] at all.
    pub fn is_needed(&self) -> bool {
        self.click
            || self.down
            || self.up
            || self.moves
            || self.capture
            || self.pinch
            || self.cursor
            || self.tracks_hover()
            || self.active.is_some()
            || self.focus.is_some()
    }
}

/// Per-element state kept across frames.
#[derive(Clone, Default)]
struct PointerState {
    hovered: Rc<Cell<bool>>,
    active: Rc<Cell<bool>>,
    /// The left button went down on this element, which listens for clicks.
    pending_click: Rc<Cell<bool>>,
}

pub(crate) struct PointerTarget {
    spec: Rc<PointerSpec>,
    /// The div's own style, before hover and active refine it.
    base: Option<StyleRefinement>,
    inner: AnyElement,
    state: PointerState,
}

pub(crate) fn wrap(mut div: Stateful<Div>, spec: PointerSpec) -> AnyElement {
    let base = (spec.hover.is_some() || spec.active.is_some()).then(|| div.style().clone());
    PointerTarget {
        spec: Rc::new(spec),
        base,
        inner: div.into_any_element(),
        state: PointerState::default(),
    }
    .into_any_element()
}

impl PointerTarget {
    fn div(&mut self) -> &mut Stateful<Div> {
        self.inner
            .downcast_mut::<Stateful<Div>>()
            .expect("PointerTarget wraps a div")
    }

    /// Reset the div's style to its base, then refine it for the pointer.
    fn restyle(&mut self, hovered: bool, active: bool) {
        let Some(base) = self.base.clone() else { return };
        let spec = self.spec.clone();
        let style = self.div().style();
        *style = base;
        if let Some(hover) = spec.hover.as_ref().filter(|_| hovered) {
            style.refine(hover);
        }
        if let Some(active_style) = spec.active.as_ref().filter(|_| active) {
            style.refine(active_style);
        }
    }

    fn listen(&self, hitbox: &Area, window: &mut Window) {
        let view = window.current_view();
        let spec = &self.spec;

        {
            let spec = spec.clone();
            let state = self.state.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    release(DOWN | CLICK | CAPTURE);
                    if event.button == MouseButton::Left {
                        CAPTURED.set(None);
                        // A release skipped while another element held the
                        // capture leaves this set.
                        state.pending_click.set(false);
                    }
                    return;
                }
                if !hitbox.is_hovered(window) {
                    return;
                }
                let tracked = matches!(
                    event.button,
                    MouseButton::Left | MouseButton::Middle | MouseButton::Right
                );
                if spec.down && tracked && claim(DOWN) {
                    emit_event_full(&spec.callback, spec.id, "mouseDown", |p| {
                        let (x, y) = point_to_xy(event.position);
                        p.x = Some(x);
                        p.y = Some(y);
                        p.button = Some(mouse_button_to_u32(event.button));
                        p.click_count = Some(event.click_count as u32);
                        p.modifiers = Some(event.modifiers.into());
                    });
                }
                if event.button == MouseButton::Left {
                    if spec.click && claim(CLICK) {
                        state.pending_click.set(true);
                    }
                    if spec.capture && claim(CAPTURE) {
                        CAPTURED.set(Some(spec.id));
                    }
                    if spec.active.is_some() {
                        state.active.set(true);
                        cx.notify(view);
                    }
                }
                // As GPUI's own focus-on-click, which a focusable descendant
                // has already run if it was hit.
                if let Some(focus) = spec.focus.as_ref() {
                    if !window.default_prevented() {
                        window.focus(focus, cx);
                        window.prevent_default();
                    }
                }
            });
        }

        if spec.up || spec.click || spec.capture || spec.active.is_some() {
            let spec = spec.clone();
            let state = self.state.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                let left = event.button == MouseButton::Left;
                if phase == DispatchPhase::Capture {
                    release(UP);
                    if state.active.replace(false) {
                        cx.notify(view);
                    }
                    // A click needs the release over the element, and no
                    // drag in between.
                    if left && (!hitbox.is_hovered(window) || cx.has_active_drag()) {
                        state.pending_click.set(false);
                    }
                    return;
                }
                let captured = CAPTURED.get();
                if left && captured == Some(spec.id) {
                    CAPTURED.set(None);
                    if claim(UP) && spec.up {
                        emit_up(&spec, event);
                    }
                } else if left && captured.is_some() {
                    return;
                } else if spec.up && hitbox.is_hovered(window) && claim(UP) {
                    emit_up(&spec, event);
                }
                if left && state.pending_click.replace(false) {
                    emit_event_full(&spec.callback, spec.id, "click", |p| {
                        let (x, y) = point_to_xy(event.position);
                        p.x = Some(x);
                        p.y = Some(y);
                        p.modifiers = Some(event.modifiers.into());
                        p.click_count = Some(event.click_count as u32);
                        p.is_right_click = Some(false);
                    });
                }
            });
        }

        if spec.moves || spec.capture || spec.tracks_hover() {
            let spec = spec.clone();
            let state = self.state.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    release(MOVE);
                    // A move without the button ends a capture whose release
                    // never arrived, e.g. because its element went away.
                    if CAPTURED.get().is_some() && event.pressed_button != Some(MouseButton::Left) {
                        CAPTURED.set(None);
                    }
                    if spec.tracks_hover() {
                        let hovered = hitbox.is_hovered(window) && !cx.has_active_drag();
                        if state.hovered.replace(hovered) != hovered {
                            emit_hover(&spec, hovered);
                            if spec.hover.is_some() {
                                cx.notify(view);
                            }
                        }
                    }
                    return;
                }
                if !spec.moves {
                    return;
                }
                let deliver = match CAPTURED.get() {
                    Some(captured) => captured == spec.id && claim(MOVE),
                    None => hitbox.is_hovered(window) && claim(MOVE),
                };
                if deliver {
                    emit_event_full(&spec.callback, spec.id, "mouseMove", |p| {
                        let (x, y) = point_to_xy(event.position);
                        p.x = Some(x);
                        p.y = Some(y);
                        p.modifiers = Some(event.modifiers.into());
                        p.pressed_button = event.pressed_button.map(mouse_button_to_u32);
                    });
                }
            });
        }

        if spec.pinch {
            let spec = spec.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |event: &PinchEvent, phase, window, _cx| {
                if phase == DispatchPhase::Capture {
                    release(PINCH);
                    return;
                }
                if hitbox.is_under(event.position, window) && claim(PINCH) {
                    emit_event_full(&spec.callback, spec.id, "pinch", |p| {
                        let (x, y) = point_to_xy(event.position);
                        p.x = Some(x);
                        p.y = Some(y);
                        p.scale_delta = Some(f64::from(event.delta));
                        p.touch_phase = Some(touch_phase_name(event.phase));
                        p.modifiers = Some(event.modifiers.into());
                    });
                }
            });
        }

        if spec.tracks_hover() {
            let spec = spec.clone();
            let state = self.state.clone();
            // The pointer can leave the window without a final move.
            window.on_mouse_event(move |_: &MouseExitEvent, phase, _window, cx| {
                if phase == DispatchPhase::Bubble && state.hovered.replace(false) {
                    emit_hover(&spec, false);
                    if spec.hover.is_some() {
                        cx.notify(view);
                    }
                }
            });
        }
    }
}

fn emit_up(spec: &PointerSpec, event: &MouseUpEvent) {
    emit_event_full(&spec.callback, spec.id, "mouseUp", |p| {
        let (x, y) = point_to_xy(event.position);
        p.x = Some(x);
        p.y = Some(y);
        p.button = Some(mouse_button_to_u32(event.button));
        p.click_count = Some(event.click_count as u32);
        p.modifiers = Some(event.modifiers.into());
    });
}

fn emit_hover(spec: &PointerSpec, hovered: bool) {
    if hovered && spec.enter {
        emit_event_full(&spec.callback, spec.id, "mouseEnter", |p| p.hovered = Some(true));
    } else if !hovered && spec.leave {
        emit_event_full(&spec.callback, spec.id, "mouseLeave", |p| p.hovered = Some(false));
    }
}

impl gpui::Element for PointerTarget {
    type RequestLayoutState = ();
    type PrepaintState = Option<Area>;

    /// None, so the div keeps the element path it has without the wrapper.
    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (gpui::LayoutId, ()) {
        let key = ElementId::NamedInteger(gpui::SharedString::new_static("__solo_pointer"), self.spec.id);
        self.state = window.with_global_id(key, |global_id, window| {
            window.with_element_state::<PointerState, _>(global_id, |state, _| {
                let state = state.unwrap_or_default();
                (state.clone(), state)
            })
        });
        // Layout sees the hover of the last pointer event; paint corrects
        // it from this frame's hit test, as GPUI's own hover styles do.
        self.restyle(self.state.hovered.get(), self.state.active.get());
        (self.inner.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Area> {
        let views_before = NATIVE_VIEWS.with_borrow(Vec::len);
        self.inner.prepaint(window, cx);
        let parts = NATIVE_VIEWS.with_borrow(|views| without(bounds, &views[views_before..]));
        Some(Area(
            parts
                .into_iter()
                .map(|part| window.insert_hitbox(part, HitboxBehavior::Normal))
                .collect(),
        ))
    }

    fn paint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        hitbox: &mut Option<Area>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(hitbox) = hitbox.as_ref() {
            if self.spec.tracks_hover() {
                let hovered = hitbox.is_hovered(window) && !cx.has_active_drag();
                if self.state.hovered.replace(hovered) != hovered {
                    emit_hover(&self.spec, hovered);
                }
            }
            self.restyle(self.state.hovered.get(), self.state.active.get());
            // Registered before the subtree paints, so a descendant's own
            // cursor wins where it is hovered.
            if let Some(cursor) = self.div().style().mouse_cursor {
                for part in hitbox.0.iter() {
                    window.set_cursor_style(cursor, part);
                }
            }
            self.listen(hitbox, window);
        }
        self.inner.paint(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f32, y: f32, width: f32, height: f32) -> Bounds<Pixels> {
        Bounds::new(
            gpui::point(gpui::px(x), gpui::px(y)),
            gpui::size(gpui::px(width), gpui::px(height)),
        )
    }

    #[test]
    fn an_area_leaves_out_the_native_views_in_it() {
        let area = rect(0., 0., 100., 100.);
        assert_eq!(without(area, &[]), vec![area]);
        assert_eq!(without(area, &[rect(200., 0., 10., 10.)]), vec![area]);
        assert_eq!(without(area, &[rect(-10., -10., 200., 200.)]), vec![]);
        assert_eq!(
            without(area, &[rect(0., 40., 100., 100.)]),
            vec![rect(0., 0., 100., 40.)]
        );

        let holes = [rect(20., 20., 30., 30.), rect(40., 40., 30., 30.)];
        let parts = without(area, &holes);
        for x in 0..100 {
            for y in 0..100 {
                let point = gpui::point(gpui::px(x as f32 + 0.5), gpui::px(y as f32 + 0.5));
                let covering = parts.iter().filter(|part| part.contains(&point)).count();
                let in_hole = holes.iter().any(|hole| hole.contains(&point));
                assert_eq!(covering, usize::from(!in_hole), "{point:?}");
            }
        }
    }
}
