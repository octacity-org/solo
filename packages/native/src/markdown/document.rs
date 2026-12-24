//! A parsed document and the element that draws it.
//!
//! The document is a column of units: its top-level blocks, and the items of
//! top-level lists when it is long. Each keeps what it was last measured and
//! shaped as, so a long document builds only the units in view, and an edit
//! measures only the units it changed. Heights are always measured, never
//! estimated.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

use gpui::{
    point, px, size, AnyElement, App, AvailableSpace, Bounds, LayoutId, Pixels, Style, WeakEntity,
    Window,
};

use super::parser::{parse, Block, BlockTree, Position};
use super::render::{has_images, render_block, render_list_item, MdCache, MdContext, LIST_GAP};
use crate::renderer::SoloView;

/// Documents with more blocks and list items than this build only the part in
/// view. Shorter ones are ordinary layout: any part of a frame can need them.
const LONG: usize = 64;

struct Unit {
    /// A top-level block; `item` is set when a list is split into its items.
    position: Position,
    /// Stable for as long as the unit is, for selection keys.
    key: u64,
    cache: MdCache,
    /// Unset until measured at the document's `width`.
    height: Option<Pixels>,
    /// Images change size when they load, so these are measured every frame.
    has_images: bool,
}

#[derive(Default)]
pub struct MdDocument {
    tree: BlockTree,
    units: Vec<Unit>,
    next_key: u64,
    /// The width `Unit::height` is for.
    width: Option<Pixels>,
    /// The anchor to scroll to in the next frame.
    target: Option<Position>,
}

impl MdDocument {
    pub fn tree(&self) -> &BlockTree {
        &self.tree
    }

    /// Parse `source`, keeping the units at both ends that it leaves as they
    /// were.
    pub fn set_source(&mut self, source: &str, base_dir: Option<&Path>) {
        let tree = parse(source);
        let positions = positions(&tree.blocks);
        let same = |old: &Unit, new: &Position| {
            part(&self.tree.blocks, old.position) == part(&tree.blocks, *new)
        };
        let mut old = std::mem::take(&mut self.units);
        let head = old.iter().zip(&positions).take_while(|(old, new)| same(old, new)).count();
        let tail = old[head..]
            .iter()
            .rev()
            .zip(positions[head..].iter().rev())
            .take_while(|(old, new)| same(old, new))
            .count();
        let mut kept_tail = old.split_off(old.len() - tail).into_iter();
        old.truncate(head);
        let mut kept_head = old.into_iter();
        for (ix, position) in positions.iter().enumerate() {
            let kept = if ix < head {
                kept_head.next()
            } else if ix >= positions.len() - tail {
                kept_tail.next()
            } else {
                None
            };
            let mut unit = kept.unwrap_or_else(|| {
                self.next_key += 1;
                Unit {
                    position: *position,
                    key: self.next_key,
                    cache: MdCache::default(),
                    height: None,
                    has_images: false,
                }
            });
            unit.position = *position;
            self.units.push(unit);
        }
        self.tree = tree;
        self.target = None;
        self.set_base_dir(base_dir);
    }

    pub fn set_base_dir(&mut self, base_dir: Option<&Path>) {
        for unit in &mut self.units {
            let has_images = match part(&self.tree.blocks, unit.position) {
                Part::Block(block) => has_images(block, base_dir),
                Part::Item { item, .. } => item.blocks.iter().any(|b| has_images(b, base_dir)),
            };
            if unit.has_images || has_images {
                unit.height = None;
            }
            unit.has_images = has_images;
        }
    }

    /// Forget everything the theme decides.
    pub fn theme_changed(&mut self) {
        for unit in &mut self.units {
            unit.cache = MdCache::default();
            unit.height = None;
        }
    }

    /// Scroll to the link target `#id` in the next frame. False when there
    /// is none.
    pub fn scroll_to(&mut self, id: &str) -> bool {
        let position = self.tree.anchor(id);
        self.target = position.or(self.target);
        position.is_some()
    }

    fn unit_of(&self, position: Position) -> Option<usize> {
        self.units.iter().position(|unit| {
            unit.position.block == position.block
                && (unit.position.item.is_none() || unit.position.item == position.item)
        })
    }

    /// The top of each unit, then the height of the document. Stops at one
    /// that is not measured.
    fn tops(&self, block_gap: f32) -> Vec<Pixels> {
        let mut tops = vec![px(0.0)];
        let mut top = px(0.0);
        for (ix, unit) in self.units.iter().enumerate() {
            let Some(height) = unit.height else { break };
            top += height;
            tops.push(top);
            if let Some(next) = self.units.get(ix + 1) {
                top += px(gap(next, block_gap));
                tops[ix + 1] = top;
            }
        }
        tops
    }

    /// How far below the top of the text `position` is drawn, once it was.
    pub fn top_of(&self, position: Position, block_gap: f32) -> Option<Pixels> {
        let unit = self.unit_of(position)?;
        self.units[..=unit].iter().all(|unit| unit.height.is_some()).then(|| {
            self.tops(block_gap)[unit]
        })
    }

    fn build(&mut self, ix: usize, ctx: &mut MdContext, window: &mut Window, cx: &mut App) -> AnyElement {
        let unit = &mut self.units[ix];
        let part = part(&self.tree.blocks, unit.position);
        ctx.with_unit(unit.key, &mut unit.cache, |ctx| match part {
            Part::Block(block) => render_block(block, ctx, window, cx),
            Part::Item { ordered_start, items, ix, .. } => {
                render_list_item(ordered_start, items, ix, ctx, window, cx)
            }
        })
    }

    /// Build unit `ix` and lay it out `width` wide.
    fn lay_out(
        &mut self,
        ix: usize,
        width: Pixels,
        ctx: &mut MdContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        use gpui::prelude::*;

        let unit = self.build(ix, ctx, window, cx);
        let mut element =
            gpui::div().w(width).flex().flex_col().child(unit).into_any_element();
        let available = size(AvailableSpace::Definite(width), AvailableSpace::MinContent);
        self.units[ix].height = Some(element.layout_as_root(available, window, cx).height);
        element
    }

    /// Lay out the units whose height is not known at `width`.
    fn measure(
        &mut self,
        width: Pixels,
        ctx: &mut MdContext,
        window: &mut Window,
        cx: &mut App,
    ) -> HashMap<usize, AnyElement> {
        let mut built = HashMap::new();
        for ix in 0..self.units.len() {
            if self.units[ix].height.is_none() || self.units[ix].has_images {
                let element = self.lay_out(ix, width, ctx, window, cx);
                built.insert(ix, element);
            }
        }
        built
    }
}

fn gap(unit: &Unit, block_gap: f32) -> f32 {
    match unit.position.item {
        Some(item) if item > 0 => LIST_GAP,
        _ => block_gap,
    }
}

/// What a unit draws.
#[derive(PartialEq)]
enum Part<'a> {
    Block(&'a Block),
    Item {
        ordered_start: Option<u64>,
        items: &'a [super::parser::ListItem],
        item: &'a super::parser::ListItem,
        ix: usize,
    },
}

fn part(blocks: &[Block], position: Position) -> Part<'_> {
    match (&blocks[position.block], position.item) {
        (Block::List { ordered_start, items }, Some(ix)) => Part::Item {
            ordered_start: *ordered_start,
            items,
            item: &items[ix],
            ix,
        },
        (block, _) => Part::Block(block),
    }
}

fn positions(blocks: &[Block]) -> Vec<Position> {
    let count: usize = blocks
        .iter()
        .map(|block| match block {
            Block::List { items, .. } => items.len(),
            _ => 1,
        })
        .sum();
    let mut out = Vec::new();
    for (block, contents) in blocks.iter().enumerate() {
        match contents {
            Block::List { items, .. } if count > LONG => {
                out.extend((0..items.len()).map(|item| Position { block, item: Some(item) }));
            }
            _ => out.push(Position { block, item: None }),
        }
    }
    out
}

/// Draws an `MdDocument`.
pub struct MdBody {
    pub document: Rc<RefCell<MdDocument>>,
    pub ctx: MdContext,
    pub view: WeakEntity<SoloView>,
}

pub enum BodyLayout {
    /// Every unit, laid out by GPUI in a column.
    All(Vec<(LayoutId, AnyElement)>),
    /// A box of the document's height, and the units measured for it.
    Visible(HashMap<usize, AnyElement>),
}

impl gpui::Element for MdBody {
    type RequestLayoutState = BodyLayout;
    type PrepaintState = Vec<AnyElement>;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, BodyLayout) {
        use gpui::prelude::*;

        let document = &mut *self.document.borrow_mut();
        let block_gap = self.ctx.theme.metrics.md_block_gap;
        let width = document.width.filter(|_| document.units.len() > LONG);
        if let Some(width) = width {
            let built = document.measure(width, &mut self.ctx, window, cx);
            let height = document.tops(block_gap)[document.units.len()];
            let id = window.request_measured_layout(Style::default(), move |known, available, _, _| {
                let room = match available.width {
                    AvailableSpace::Definite(room) => room,
                    AvailableSpace::MinContent => px(0.0),
                    AvailableSpace::MaxContent => width,
                };
                size(known.width.unwrap_or(room), height)
            });
            return (id, BodyLayout::Visible(built));
        }
        let mut units = Vec::with_capacity(document.units.len());
        for ix in 0..document.units.len() {
            let above = if ix == 0 { 0.0 } else { gap(&document.units[ix], block_gap) };
            let unit = document.build(ix, &mut self.ctx, window, cx);
            let mut unit =
                gpui::div().mt(px(above)).flex().flex_col().child(unit).into_any_element();
            units.push((unit.request_layout(window, cx), unit));
        }
        let style = Style {
            display: gpui::Display::Flex,
            flex_direction: gpui::FlexDirection::Column,
            ..Default::default()
        };
        let id = window.request_layout(style, units.iter().map(|(id, _)| *id), cx);
        (id, BodyLayout::All(units))
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut BodyLayout,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        let document = &mut *self.document.borrow_mut();
        let block_gap = self.ctx.theme.metrics.md_block_gap;
        let resized = document.width != Some(bounds.size.width);
        document.width = Some(bounds.size.width);
        let drawn = match layout {
            BodyLayout::All(units) => std::mem::take(units)
                .into_iter()
                .zip(&mut document.units)
                .map(|((id, mut element), unit)| {
                    unit.height = Some(window.layout_bounds(id).size.height);
                    element.prepaint(window, cx);
                    element
                })
                .collect(),
            BodyLayout::Visible(built) => {
                let mut built = std::mem::take(built);
                if resized {
                    // This frame draws at the new width in a box as tall as
                    // the old one; the next has the right box.
                    document.units.iter_mut().for_each(|unit| unit.height = None);
                    built = document.measure(bounds.size.width, &mut self.ctx, window, cx);
                    let view = self.view.clone();
                    window.defer(cx, move |_, cx| {
                        view.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
                let tops = document.tops(block_gap);
                let view = window.content_mask().bounds;
                // A drag selects through units that are out of view.
                let all = self.ctx.selection.lock().is_dragging();
                let mut drawn = Vec::new();
                for (ix, top) in tops[..document.units.len()].iter().enumerate() {
                    let top = bounds.top() + *top;
                    let bottom = top + document.units[ix].height.unwrap_or_default();
                    if !all && (bottom < view.top() || top > view.bottom()) {
                        continue;
                    }
                    let mut element = built.remove(&ix).unwrap_or_else(|| {
                        document.lay_out(ix, bounds.size.width, &mut self.ctx, window, cx)
                    });
                    element.prepaint_at(point(bounds.left(), top), window, cx);
                    drawn.push(element);
                }
                drawn
            }
        };
        let target = document.target.take();
        if let Some(top) = target.and_then(|target| document.top_of(target, block_gap)) {
            let (view, id) = (self.view.clone(), self.ctx.element_id);
            let y = bounds.top() + top;
            // The scroll container is laid out by the end of the frame.
            window.defer(cx, move |_, cx| {
                view.update(cx, |view, cx| {
                    view.scroll_ancestor_to(id, y);
                    cx.notify();
                })
                .ok();
            });
        }
        drawn
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut BodyLayout,
        drawn: &mut Vec<AnyElement>,
        window: &mut Window,
        cx: &mut App,
    ) {
        for element in drawn {
            element.paint(window, cx);
        }
    }
}
