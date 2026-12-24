//! `BlockTree` to gpui elements.
//!
//! Ported from Comet (https://github.com/zeronsh/comet), MIT.
//! Original: `crates/ui/src/markdown/render.rs`.
//!
//! Numbers drive layout (font sizes, line heights, paddings are all constants
//! here); colours are paint. Code blocks render per line so their height is
//! exactly `lines × line_height`, and syntax highlighting arrives as recoloured
//! `TextRun`s on the identical font, so layout never changes.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    div, font, px, AnyElement, App, BorderStyle, FontStyle, FontWeight, Hsla, SharedString, TextRun,
    UnderlineStyle, Window,
};

use super::parser::{Block, InlineRun, ListItem, TableAlign, Task};
use crate::syntax::cache::highlight_cached;
use crate::text::{range_rects, runs::runs_for_spans, SharedSelection};
use crate::theme::{Metrics, Theme};

// ── Metrics ──────────────────────────────────────────────────────────
//
// Everything that decides layout lives in `Theme::metrics`, so a design tweak
// is a Solid prop change and not a native rebuild. Only the hairline and the
// inline-code wash overhang stay fixed: they are paint geometry, and neither
// can move a glyph.

/// Hairline between table rows.
const TABLE_DIVIDER: f32 = 1.0;

/// Per-column geometry resolved from measured max-content widths.
pub struct TableColumns {
    /// Max-content width per column, padding included.
    pub naturals: Vec<f32>,
    /// `min(natural, TABLE_MIN_COLUMN_WIDTH)` per column.
    pub minimums: Vec<f32>,
    /// Sum of the minimums: the width below which the table stops shrinking.
    pub min_table_width: f32,
}

/// Resolve column geometry from measured content widths (padding added here).
pub fn table_columns(content_widths: &[f32], m: &Metrics) -> TableColumns {
    let naturals: Vec<f32> = content_widths
        .iter()
        .map(|w| w.max(m.md_table_min_column_content) + 2.0 * m.md_table_cell_padding)
        .collect();
    let minimums: Vec<f32> = naturals
        .iter()
        .map(|n| n.min(m.md_table_min_column_width))
        .collect();
    let min_table_width = minimums.iter().sum();
    TableColumns {
        naturals,
        minimums,
        min_table_width,
    }
}
/// Inline-code wash overhang: x extends past the glyphs, y insets from the line
/// box. Paint only, so neither can move a glyph.
const INLINE_CODE_PAD_X: f32 = 2.0;
const INLINE_CODE_INSET_Y: f32 = 2.0;

// ── Flattened inline text ────────────────────────────────────────────

/// Inline runs flattened into one string plus gpui `TextRun`s, with the byte
/// ranges of clickable links and inline-code spans.
///
/// Inline code needs its own ranges because `TextRun::background_color` can only
/// paint a square box; the rounded pill is a canvas underlay.
pub struct FlatText {
    pub text: SharedString,
    pub runs: Vec<TextRun>,
    pub links: Vec<(Range<usize>, String)>,
    pub code_ranges: Vec<Range<usize>>,
}

/// Flatten inline runs into shaped-text inputs. Pure given a theme.
pub fn flatten_runs(runs: &[InlineRun], theme: &Theme, base_weight: FontWeight) -> FlatText {
    let mut text = String::new();
    let mut out: Vec<TextRun> = Vec::with_capacity(runs.len());
    let mut links: Vec<(Range<usize>, String)> = Vec::new();
    let mut code_ranges: Vec<Range<usize>> = Vec::new();

    for run in runs {
        if run.text.is_empty() {
            continue;
        }
        let start = text.len();
        text.push_str(&run.text);

        let mut f = if run.style.code {
            font(theme.font_mono.clone())
        } else {
            font(theme.font_sans.clone())
        };
        f.weight = if run.style.bold && base_weight.0 < FontWeight::SEMIBOLD.0 {
            FontWeight::SEMIBOLD
        } else {
            base_weight
        };
        f.style = if run.style.italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        };

        if run.style.code {
            // Merge adjacent code runs into one wash box, like links below.
            match code_ranges.last_mut() {
                Some(range) if range.end == start => range.end = text.len(),
                _ => code_ranges.push(start..text.len()),
            }
        }
        if let Some(url) = &run.style.link {
            match links.last_mut() {
                Some((range, last_url)) if range.end == start && last_url == url => {
                    range.end = text.len();
                }
                _ => links.push((start..text.len(), url.clone())),
            }
        }

        out.push(TextRun {
            len: run.text.len(),
            font: f,
            // Inline code reads violet; links stay the monochrome foreground
            // with an underline, because accent is reserved for actions.
            color: if run.style.code {
                theme.code_text
            } else {
                theme.text
            },
            background_color: None,
            underline: run.style.link.is_some().then_some(UnderlineStyle {
                color: Some(theme.text_muted),
                thickness: px(1.0),
                wavy: false,
            }),
            strikethrough: run.style.strikethrough.then_some(gpui::StrikethroughStyle {
                thickness: px(1.0),
                color: Some(theme.text_muted),
            }),
        });
    }

    FlatText {
        text: text.into(),
        runs: out,
        links,
        code_ranges,
    }
}

// ── Frame cache ──────────────────────────────────────────────────────

/// Results that change only with the document or theme, kept across frames:
/// flattened text, highlighted code lines and measured tables. Each unit of
/// the document has its own. Entries are found by position, in the order the
/// unit renders its blocks in.
#[derive(Default)]
pub struct MdCache {
    flats: Vec<Rc<FlatText>>,
    code_blocks: Vec<Rc<Vec<(SharedString, Vec<TextRun>)>>>,
    tables: Vec<Rc<TableLayout>>,
    cursors: [usize; 3],
}

/// The entry at `*cursor`, built on first use, then advance the cursor.
fn cached<T>(entries: &mut Vec<Rc<T>>, cursor: &mut usize, build: impl FnOnce() -> T) -> Rc<T> {
    if *cursor == entries.len() {
        entries.push(Rc::new(build()));
    }
    *cursor += 1;
    entries[*cursor - 1].clone()
}

/// A table's flattened cells and column geometry.
struct TableLayout {
    flats: Vec<Vec<Option<FlatText>>>,
    geo: TableColumns,
}

// ── Render context ───────────────────────────────────────────────────

/// Everything block rendering needs. Carries a mutable counter so each painted
/// text run gets a distinct selection key.
pub struct MdContext {
    pub element_id: u64,
    pub selection: SharedSelection,
    pub selectable: bool,
    pub selection_wash: Hsla,
    pub theme: Theme,
    /// Called with the URL of the link under a click. Hit testing happens per
    /// byte range inside the painted text, not per block.
    pub on_link: Arc<dyn Fn(&str)>,
    /// Called with a task whose checkbox is clicked. Without it checkboxes
    /// only show their state.
    pub on_task: Option<Rc<dyn Fn(Task)>>,
    /// Where relative image paths start. Without it images are links.
    pub base_dir: Option<PathBuf>,
    /// The unit being rendered, its text runs so far and its cache.
    unit: u64,
    next_sub: usize,
    cache: MdCache,
}

impl MdContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        element_id: u64,
        selection: SharedSelection,
        selectable: bool,
        selection_wash: Hsla,
        theme: Theme,
        on_link: Arc<dyn Fn(&str)>,
        on_task: Option<Rc<dyn Fn(Task)>>,
        base_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            element_id,
            selection,
            selectable,
            selection_wash,
            theme,
            on_link,
            on_task,
            base_dir,
            unit: 0,
            next_sub: 0,
            cache: MdCache::default(),
        }
    }

    /// Render a part of the document whose selection keys start with `unit`
    /// and whose results are kept in `cache`.
    pub fn with_unit<T>(
        &mut self,
        unit: u64,
        cache: &mut MdCache,
        render: impl FnOnce(&mut Self) -> T,
    ) -> T {
        (self.unit, self.next_sub) = (unit, 0);
        std::mem::swap(&mut self.cache, cache);
        self.cache.cursors = [0; 3];
        let result = render(self);
        std::mem::swap(&mut self.cache, cache);
        result
    }

    /// A key no other run of the document has, the same in every frame.
    fn take_key(&mut self) -> Arc<str> {
        let sub = self.next_sub;
        self.next_sub += 1;
        format!("{}:{}.{sub}", self.element_id, self.unit).into()
    }
}

// ── Blocks ───────────────────────────────────────────────────────────

/// `window` is threaded through so tables can shape their cells to measure
/// max-content widths, the same resolution CSS performs, and `cx` to load
/// images.
pub fn render_block(
    block: &Block,
    ctx: &mut MdContext,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    use gpui::prelude::*;

    let theme = ctx.theme.clone();
    let m = &theme.metrics;
    match block {
        Block::Paragraph { runs } => {
            let text = (m.md_text_size, m.md_line_height, FontWeight::NORMAL);
            text_and_images(runs, text, ctx, window, cx)
        }
        Block::Heading { level, runs } => {
            let (size, line) = m.heading(*level);
            text_and_images(runs, (size, line, FontWeight::SEMIBOLD), ctx, window, cx)
        }
        Block::CodeBlock { language, code } => render_code_block(language.as_deref(), code, ctx),
        Block::BlockQuote { children } => div()
            // Accent-tinted quote: an indigo rail with a whisper of the same
            // hue behind it.
            .border_l_2()
            .border_color(opacity(theme.accent, 0.6))
            .bg(opacity(theme.accent, 0.05))
            .rounded_tr(px(6.0))
            .rounded_br(px(6.0))
            .pl(px(12.0))
            .pr(px(10.0))
            .py(px(6.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .text_color(theme.text_muted)
            .children(
                children
                    .iter()
                    .map(|child| render_block(child, ctx, window, cx))
                    .collect::<Vec<_>>(),
            )
            .into_any_element(),
        Block::List {
            ordered_start,
            items,
        } => {
            let items: Vec<AnyElement> = (0..items.len())
                .map(|item| render_list_item(*ordered_start, items, item, ctx, window, cx))
                .collect();
            div()
                .flex()
                .flex_col()
                .gap(px(LIST_GAP))
                .children(items)
                .into_any_element()
        }
        Block::Table {
            header,
            rows,
            align,
        } => render_table(header, rows, align, ctx, window),
        Block::Rule => div()
            .h(px(1.0))
            .w_full()
            .bg(theme.border)
            .into_any_element(),
    }
}

/// The space between the items of a list.
pub const LIST_GAP: f32 = 4.0;

pub fn render_list_item(
    ordered_start: Option<u64>,
    items: &[ListItem],
    item_ix: usize,
    ctx: &mut MdContext,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    use gpui::prelude::*;

    let theme = ctx.theme.clone();
    let m = &theme.metrics;
    let item = &items[item_ix];
    // Ordered numbers are accent-tinted text; unordered markers are a real
    // 5px disc, because the glyph "•" reads too small at 14px.
    let marker = match (item.task, ordered_start) {
        (Some(task), _) => render_checkbox(task, ctx),
        (None, Some(start)) => div()
            .flex_none()
            .min_w(px(18.0))
            .text_size(px(m.md_text_size))
            .line_height(px(m.md_line_height))
            .text_color(opacity(theme.accent, 0.85))
            .child(crate::text::chrome_text(
                SharedString::from(format!("{}.", start + item_ix as u64)),
                None,
            ))
            .into_any_element(),
        (None, None) => div()
            .flex_none()
            .min_w(px(18.0))
            // Centre the disc on the first text line's cap band.
            .h(px(m.md_line_height))
            .flex()
            .items_center()
            .child(
                div()
                    .ml(px(1.0))
                    .w(px(5.0))
                    .h(px(5.0))
                    .rounded_full()
                    .bg(opacity(theme.accent, 0.85)),
            )
            .into_any_element(),
    };
    let children: Vec<AnyElement> = item
        .blocks
        .iter()
        .map(|child| render_block(child, ctx, window, cx))
        .collect();
    div()
        .flex()
        .flex_row()
        .gap(px(8.0))
        .child(marker)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .children(children),
        )
        .into_any_element()
}

fn render_checkbox(task: Task, ctx: &mut MdContext) -> AnyElement {
    use gpui::prelude::*;

    let theme = ctx.theme.clone();
    let m = &theme.metrics;
    let mut check = div()
        .w(px(14.0))
        .h(px(14.0))
        .rounded(px(4.0))
        .border_1()
        .flex()
        .items_center()
        .justify_center();
    check = if task.checked {
        check
            .border_color(theme.accent)
            .bg(theme.accent)
            .text_color(theme.bg)
            .text_size(px(10.0))
            .line_height(px(12.0))
            .child(crate::text::chrome_text("✓".into(), None))
    } else {
        check.border_color(theme.text_muted)
    };
    let mut marker = div()
        .id(SharedString::from(format!("__solo_md_task_{}", ctx.take_key())))
        .flex_none()
        .min_w(px(18.0))
        .h(px(m.md_line_height))
        .flex()
        .items_center()
        .child(check);
    if let Some(on_task) = ctx.on_task.clone() {
        marker = marker.cursor_pointer().on_click(move |_, _, _| on_task(task));
    }
    marker.into_any_element()
}

/// Whether `block` draws an image from a file, whose size comes with it.
pub fn has_images(block: &Block, base_dir: Option<&Path>) -> bool {
    let Some(base) = base_dir else {
        return false;
    };
    match block {
        Block::Paragraph { runs } | Block::Heading { runs, .. } => {
            runs.iter().any(|run| image_path(run, base).is_some())
        }
        Block::BlockQuote { children } => children.iter().any(|b| has_images(b, base_dir)),
        Block::List { items, .. } => {
            items.iter().flat_map(|item| &item.blocks).any(|b| has_images(b, base_dir))
        }
        Block::CodeBlock { .. } | Block::Table { .. } | Block::Rule => false,
    }
}

/// The file `run` shows, or `None` for text and for images from elsewhere.
fn image_path(run: &InlineRun, base: &Path) -> Option<PathBuf> {
    let source = run.style.image.as_deref()?;
    let path = match source.strip_prefix("file://") {
        // `file:///C:/a.png` is `C:/a.png`.
        Some(path) if cfg!(windows) => path.trim_start_matches('/'),
        Some(path) => path,
        None if source.contains("://") || source.starts_with("data:") => return None,
        None => source,
    };
    let path = String::from_utf8(crate::custom_elements::img::percent_decode(path)).ok()?;
    (!path.is_empty()).then(|| base.join(path))
}

/// Inline runs, with each image from a file on a line of its own between the
/// text before and after it.
fn text_and_images(
    runs: &[InlineRun],
    (size, line_height, weight): (f32, f32, FontWeight),
    ctx: &mut MdContext,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    use gpui::prelude::*;

    let base = ctx.base_dir.clone();
    let path = |run: &InlineRun| image_path(run, base.as_deref()?);
    if !runs.iter().any(|run| path(run).is_some()) {
        return text_element(runs, size, line_height, weight, ctx);
    }
    let mut children = Vec::new();
    let mut start = 0;
    for at in 0..=runs.len() {
        let image = runs.get(at).and_then(&path);
        if at < runs.len() && image.is_none() {
            continue;
        }
        let text = &runs[start..at];
        if text.iter().any(|run| !run.text.trim().is_empty()) {
            children.push(text_element(text, size, line_height, weight, ctx));
        }
        if let Some(path) = image {
            children.push(render_image(path, &runs[at].text, ctx, window, cx));
        }
        start = at + 1;
    }
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .children(children)
        .into_any_element()
}

fn render_image(
    path: PathBuf,
    alt: &str,
    ctx: &mut MdContext,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    use gpui::prelude::*;

    let resource = gpui::Resource::Path(path.clone().into());
    match window.use_asset::<gpui::ImgResourceLoader>(&resource, cx) {
        Some(Ok(_)) => {
            let id = SharedString::from(format!("__solo_md_image_{}", ctx.take_key()));
            FittedImage {
                natural: gpui::img(path.clone()).into_any_element(),
                image: gpui::img(path).id(id).size_full().into_any_element(),
            }
            .into_any_element()
        }
        Some(Err(_)) => {
            let alt = if alt.is_empty() { "Image not found" } else { alt };
            div()
                .text_size(px(ctx.theme.metrics.md_text_size))
                .line_height(px(ctx.theme.metrics.md_line_height))
                .text_color(ctx.theme.text_muted)
                .child(crate::text::chrome_text(alt.to_string().into(), None))
                .into_any_element()
        }
        // Loading; the view repaints when it is done.
        None => gpui::Empty.into_any_element(),
    }
}

/// An image at its own size, or as wide as there is room for.
struct FittedImage {
    /// Only laid out: GPUI does not tell an image's size otherwise.
    natural: AnyElement,
    image: AnyElement,
}

impl gpui::Element for FittedImage {
    type RequestLayoutState = ();
    type PrepaintState = ();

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
    ) -> (gpui::LayoutId, ()) {
        use gpui::AvailableSpace;

        let unbounded = gpui::size(AvailableSpace::MaxContent, AvailableSpace::MaxContent);
        let natural = self.natural.layout_as_root(unbounded, window, cx);
        let style = gpui::Style {
            align_self: Some(gpui::AlignItems::FlexStart),
            ..Default::default()
        };
        let id = window.request_measured_layout(style, move |known, available, _, _| {
            let room = known.width.unwrap_or(match available.width {
                AvailableSpace::Definite(width) => width,
                AvailableSpace::MinContent => px(0.0),
                AvailableSpace::MaxContent => natural.width,
            });
            let width = room.min(natural.width);
            gpui::size(width, natural.height * (width / natural.width.max(px(1.0))))
        });
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: gpui::Bounds<gpui::Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.image.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: gpui::Bounds<gpui::Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.image.paint(window, cx);
    }
}

fn text_element(
    runs: &[InlineRun],
    size: f32,
    line_height: f32,
    weight: FontWeight,
    ctx: &mut MdContext,
) -> AnyElement {
    use gpui::prelude::*;

    let [cursor, _, _] = &mut ctx.cache.cursors;
    let flat = cached(&mut ctx.cache.flats, cursor, || {
        flatten_runs(runs, &ctx.theme, weight)
    });
    let inner = flat_text_element(&flat, ctx);
    div()
        .text_size(px(size))
        .line_height(px(line_height))
        .child(inner)
        .into_any_element()
}

/// Selectable text with the inline-code wash painted underneath.
fn flat_text_element(flat: &FlatText, ctx: &mut MdContext) -> AnyElement {
    let key = ctx.take_key();
    let code_ranges = flat.code_ranges.clone();
    let wash = ctx.theme.code_wash;
    let radius = ctx.theme.metrics.md_inline_code_radius;
    let extra: Option<Box<dyn Fn(&gpui::TextLayout, &mut gpui::Window)>> = if code_ranges.is_empty()
    {
        None
    } else {
        Some(Box::new(move |layout, window| {
            for range in &code_ranges {
                for rect in range_rects(layout, range, INLINE_CODE_PAD_X, INLINE_CODE_INSET_Y) {
                    window.paint_quad(gpui::quad(
                        rect,
                        px(radius),
                        wash,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::default(),
                    ));
                }
            }
        }))
    };

    // Selection and link interaction are independent: a toolbar can reasonably
    // set `userSelect: "none"` and still want its links clickable, so this
    // routes through `chrome_text` for the glyphs but keeps the link listener.
    crate::text::selectable_text(crate::text::SelectableText {
        extra_wash: extra,
        links: flat.links.clone(),
        on_link: Some(ctx.on_link.clone()),
        selectable: ctx.selectable,
        ..crate::text::SelectableText::new(
            flat.text.clone(),
            Some(flat.runs.clone()),
            key,
            ctx.selection.clone(),
            ctx.selection_wash,
        )
    })
}

fn render_code_block(language: Option<&str>, code: &str, ctx: &mut MdContext) -> AnyElement {
    use gpui::prelude::*;

    let theme = ctx.theme.clone();
    let m = &theme.metrics;
    let [_, cursor, _] = &mut ctx.cache.cursors;
    let lines = cached(&mut ctx.cache.code_blocks, cursor, || {
        let mono = font(theme.font_mono.clone());
        let highlight = highlight_cached(code, None, language);
        code.split('\n')
            .enumerate()
            .map(|(line_ix, line)| {
                let spans: Vec<(Range<usize>, Hsla)> = highlight
                    .as_ref()
                    .and_then(|doc: &Arc<_>| doc.lines.get(line_ix))
                    .map(|spans| {
                        spans
                            .iter()
                            .map(|span| (span.range.clone(), theme.syntax.color(span.kind)))
                            .collect()
                    })
                    .unwrap_or_default();
                let runs = runs_for_spans(line, &spans, &mono, theme.text);
                (SharedString::from(line.to_string()), runs)
            })
            .collect()
    });

    let mut body = div()
        .px(px(m.code_padding_x))
        .py(px(m.code_padding_y))
        .font_family(theme.font_mono.clone())
        .text_size(px(m.code_text_size))
        .line_height(px(m.code_line_height))
        .whitespace_nowrap()
        .flex()
        .flex_col();

    for (line, runs) in lines.iter() {
        let key = ctx.take_key();
        let text: AnyElement = if ctx.selectable {
            crate::text::selectable_text(crate::text::SelectableText::new(
                line.clone(),
                Some(runs.clone()),
                key,
                ctx.selection.clone(),
                ctx.selection_wash,
            ))
        } else {
            crate::text::chrome_text(line.clone(), Some(runs.clone()))
        };
        body = body.child(div().h(px(m.code_line_height)).flex_none().child(text));
    }

    let mut block = div()
        .rounded(px(m.code_radius))
        .bg(ink(&theme, 0.035))
        .border_1()
        .border_color(theme.border)
        .overflow_hidden();

    if let Some(language) = language {
        block = block.child(
            div()
                .px(px(m.code_padding_x))
                .py(px(m.code_header_padding_y))
                .border_b_1()
                .border_color(theme.border)
                .bg(ink(&theme, 0.02))
                .text_size(px(m.code_header_text_size))
                .text_color(theme.text_muted)
                .child(crate::text::chrome_text(
                    SharedString::from(language.to_string()),
                    None,
                )),
        );
    }

    block.child(body).into_any_element()
}

/// A GFM table with the frameless "flat hairline" chrome Comet uses: 1px rules
/// under the header and between rows, no outer box, no header fill, no rounding.
///
/// Column widths resolve the way the CSS does: each cell is
/// `flex: <max-content> <max-content> 0` with `min-width: min(max-content, 96px)`,
/// so widths are content-proportional with a readable per-column floor. Naturals
/// come from shaping each cell unwrapped; gpui's line-layout cache makes repeat
/// frames cheap. When even the floors no longer fit, the rows overflow and the
/// table scrolls horizontally instead of crushing every column.
fn render_table(
    header: &[Vec<InlineRun>],
    rows: &[Vec<Vec<InlineRun>>],
    align: &[TableAlign],
    ctx: &mut MdContext,
    window: &Window,
) -> AnyElement {
    use gpui::prelude::*;

    let theme = ctx.theme.clone();
    let m = &theme.metrics;
    let all: Vec<&[Vec<InlineRun>]> = std::iter::once(header)
        .filter(|h| !h.is_empty())
        .map(|h| h as &[Vec<InlineRun>])
        .chain(rows.iter().map(|r| r.as_slice()))
        .collect();
    let cols = all.iter().map(|r| r.len()).max().unwrap_or(0);
    if cols == 0 {
        return gpui::Empty.into_any_element();
    }
    let has_header = !header.is_empty();
    // Consume a sub-key up front: a table whose cells are all empty renders no
    // text and would otherwise share a scroll id with the next such table.
    let table_key = ctx.take_key();
    let hairline = hairline(&theme, 0.10);

    // Flatten every cell and take per-column max-content widths, once per
    // document and theme.
    let [_, _, cursor] = &mut ctx.cache.cursors;
    let layout = cached(&mut ctx.cache.tables, cursor, || {
        let text_system = window.text_system();
        let mut flats: Vec<Vec<Option<FlatText>>> = Vec::with_capacity(all.len());
        let mut content = vec![0.0f32; cols];
        for (row_ix, row) in all.iter().enumerate() {
            let weight = if has_header && row_ix == 0 {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            };
            let mut out: Vec<Option<FlatText>> = Vec::with_capacity(cols);
            for (col, natural) in content.iter_mut().enumerate() {
                let Some(runs) = row.get(col) else {
                    out.push(None);
                    continue;
                };
                let flat = flatten_runs(runs, &theme, weight);
                if !flat.text.is_empty() {
                    // Cells are single-line; guard anyway, and keep the byte count
                    // identical so the runs still cover the text exactly.
                    let line: SharedString = if flat.text.contains('\n') {
                        flat.text.replace('\n', " ").into()
                    } else {
                        flat.text.clone()
                    };
                    let width = f32::from(
                        text_system
                            .shape_line(line, px(m.md_text_size), &flat.runs, None)
                            .width(),
                    );
                    if width > *natural {
                        *natural = width;
                    }
                }
                out.push(Some(flat));
            }
            flats.push(out);
        }
        TableLayout {
            geo: table_columns(&content, m),
            flats,
        }
    });
    let geo = &layout.geo;

    let mut inner = div()
        .flex()
        .flex_col()
        .w_full()
        .min_w(px(geo.min_table_width));
    for (row_ix, row) in layout.flats.iter().enumerate() {
        if row_ix > 0 {
            inner = inner.child(div().flex_none().h(px(TABLE_DIVIDER)).w_full().bg(hairline));
        }
        let mut row_el = div().flex().flex_row();
        for (col, cell_flat) in row.iter().enumerate() {
            let mut cell = div()
                .flex_grow(geo.naturals[col])
                .flex_shrink(geo.naturals[col])
                .flex_basis(px(0.0))
                .min_w(px(geo.minimums[col]))
                .p(px(m.md_table_cell_padding))
                .text_size(px(m.md_text_size))
                .line_height(px(m.md_line_height));
            cell = match align.get(col).copied().unwrap_or_default() {
                TableAlign::Left => cell,
                TableAlign::Center => cell.text_center(),
                TableAlign::Right => cell.text_right(),
            };
            if let Some(flat) = cell_flat {
                if !flat.text.is_empty() {
                    cell = cell.child(flat_text_element(flat, ctx));
                }
            }
            row_el = row_el.child(cell);
        }
        inner = inner.child(row_el);
    }

    // The horizontal scroller: when the floors exceed the viewport the inner
    // block keeps `min_table_width` and this viewport scrolls it.
    div()
        .id(SharedString::from(format!(
            "__solo_md_table_{table_key}"
        )))
        .w_full()
        .flex()
        .min_w_0()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .child(inner.flex_none())
        .into_any_element()
}

// ── Colour helpers ───────────────────────────────────────────────────

fn opacity(mut color: Hsla, alpha: f32) -> Hsla {
    color.a *= alpha;
    color
}

fn ink(theme: &Theme, alpha: f32) -> Hsla {
    let lightness = if theme.bg.l < 0.5 { 1.0 } else { 0.0 };
    gpui::hsla(0.0, 0.0, lightness, alpha)
}

fn hairline(theme: &Theme, alpha: f32) -> Hsla {
    ink(theme, alpha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::parser::InlineStyle;

    fn run(text: &str, style: InlineStyle) -> InlineRun {
        InlineRun {
            text: text.into(),
            style,
        }
    }

    #[test]
    fn runs_cover_the_flattened_text_exactly() {
        let theme = Theme::dark();
        let flat = flatten_runs(
            &[
                run("go ", InlineStyle::default()),
                run(
                    "here",
                    InlineStyle {
                        link: Some("https://x.dev".into()),
                        ..Default::default()
                    },
                ),
                run(
                    " now",
                    InlineStyle {
                        bold: true,
                        ..Default::default()
                    },
                ),
            ],
            &theme,
            FontWeight::NORMAL,
        );
        assert_eq!(flat.text, "go here now");
        assert_eq!(
            flat.runs.iter().map(|r| r.len).sum::<usize>(),
            flat.text.len()
        );
        assert_eq!(flat.links, vec![(3..7, "https://x.dev".to_string())]);
        // Links stay monochrome with an underline, never accent-tinted.
        assert_eq!(flat.runs[1].color, theme.text);
        assert!(flat.runs[1].underline.is_some());
        assert_eq!(flat.runs[2].font.weight, FontWeight::SEMIBOLD);
    }

    #[test]
    fn adjacent_inline_code_merges_into_one_wash() {
        let theme = Theme::dark();
        let code = |text: &str| {
            run(
                text,
                InlineStyle {
                    code: true,
                    ..Default::default()
                },
            )
        };
        let flat = flatten_runs(
            &[
                run("use ", InlineStyle::default()),
                code("foo"),
                code("()"),
                run(" and ", InlineStyle::default()),
                code("bar"),
            ],
            &theme,
            FontWeight::NORMAL,
        );
        assert_eq!(flat.code_ranges, vec![4..9, 14..17]);
        assert_eq!(flat.runs[1].color, theme.code_text);
        // The pill is a rounded canvas quad, so the run carries no background.
        assert_eq!(flat.runs[1].background_color, None);
    }

    #[test]
    fn heading_sizes_follow_the_metrics_override() {
        let mut m = Metrics::default();
        m.md_heading_sizes = [40.0, 30.0, 20.0, 10.0];
        assert_eq!(m.heading(1).0, 40.0);
        assert_eq!(m.heading(3).0, 20.0);
        // h4 through h6 all collapse onto the last tier.
        assert_eq!(m.heading(4).0, 10.0);
        assert_eq!(m.heading(6).0, 10.0);
    }

    #[test]
    fn only_images_from_files_have_a_path() {
        let path = |source: &str| {
            let style = InlineStyle { image: Some(source.into()), ..Default::default() };
            image_path(&run("alt", style), Path::new("/notes"))
        };
        assert_eq!(path("a%20b.png"), Some("/notes/a b.png".into()));
        assert_eq!(path("../c.png"), Some("/notes/../c.png".into()));
        assert_eq!(path("https://x.dev/a.png"), None);
        assert_eq!(path("data:image/png;base64,AA"), None);
        #[cfg(unix)]
        {
            assert_eq!(path("/abs/d.png"), Some("/abs/d.png".into()));
            assert_eq!(path("file:///abs/d.png"), Some("/abs/d.png".into()));
        }
        assert_eq!(image_path(&run("text", InlineStyle::default()), Path::new("/")), None);
    }

    #[test]
    fn empty_runs_are_skipped() {
        let flat = flatten_runs(
            &[
                run("", InlineStyle::default()),
                run("x", InlineStyle::default()),
            ],
            &Theme::dark(),
            FontWeight::NORMAL,
        );
        assert_eq!(flat.runs.len(), 1);
    }

    #[test]
    fn headings_step_down_toward_body_size() {
        let m = Metrics::default();
        let (h1, _) = m.heading(1);
        let (h2, _) = m.heading(2);
        let (h6, _) = m.heading(6);
        assert!(h1 > h2 && h2 > h6);
        assert_eq!(h6, m.md_text_size);
    }
}
