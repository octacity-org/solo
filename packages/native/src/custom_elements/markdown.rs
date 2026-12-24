//! `<markdown>` — GitHub-flavoured markdown rendered natively and selectable.
//!
//! ```tsx
//! <markdown source={text} theme={{ accent: '#7c86ff' }} onLinkClick={(e) => {}} />
//! ```
//!
//! Every paragraph, heading, table cell and code line registers into the shared
//! selection registry in document order, so a drag can start in a heading and
//! end inside a fenced code block, and Cmd+C copies the whole span.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::SharedString;

use super::{CustomCallContext, CustomElement, CustomElementFactory, CustomRenderContext};
use crate::markdown::document::{MdBody, MdDocument};
use crate::markdown::parser::Task;
use crate::markdown::render::MdContext;
use crate::renderer::emit_event_full;
use crate::theme::Theme;

pub struct MarkdownFactory;

impl CustomElementFactory for MarkdownFactory {
    fn element_type(&self) -> &str {
        "markdown"
    }

    fn create(&self, _id: u64) -> Box<dyn CustomElement> {
        Box::new(MarkdownElement::default())
    }
}

#[derive(Default)]
pub struct MarkdownElement {
    source: Rc<str>,
    theme: Theme,
    theme_prop: serde_json::Value,
    /// Set to draw images from files; relative paths start here.
    base_dir: Option<PathBuf>,
    /// Shared with the frame's element, which measures it, and with link
    /// clicks, which scroll it.
    document: Rc<RefCell<MdDocument>>,
}

impl CustomElement for MarkdownElement {
    fn render(
        &mut self,
        ctx: CustomRenderContext,
        _window: &mut gpui::Window,
        cx: &mut gpui::Context<crate::renderer::SoloView>,
    ) -> gpui::AnyElement {
        use gpui::prelude::*;

        let theme = self.theme.clone();
        if self.document.borrow().tree().is_empty() {
            let mut empty = gpui::div();
            if let Some(style) = ctx.style {
                empty = crate::renderer::apply_styles(empty, style);
            }
            return empty.into_any_element();
        }

        // Link clicks are hit-tested per byte range inside the painted text, so
        // clicking prose emits nothing and clicking the second link emits the
        // second URL.
        let emits_link = ctx.events.contains("linkClick");
        let callback = ctx.event_callback.clone();
        let element_id = ctx.id;
        let document = self.document.clone();
        let on_link: Arc<dyn Fn(&str)> = Arc::new(move |url: &str| {
            if let Some(anchor) = url.strip_prefix('#') {
                let anchor = super::img::percent_decode(anchor);
                let anchor = String::from_utf8_lossy(&anchor).to_lowercase();
                document.borrow_mut().scroll_to(&anchor);
            }
            if emits_link {
                let url = url.to_string();
                emit_event_full(&callback, element_id, "linkClick", |p| {
                    p.value = Some(url);
                });
            }
        });
        let on_task = ctx.events.contains("taskToggle").then(|| {
            let callback = ctx.event_callback.clone();
            let source = self.source.clone();
            Rc::new(move |task: Task| {
                let position = source[..task.marker].encode_utf16().count();
                emit_event_full(&callback, element_id, "taskToggle", |p| {
                    p.data = Some(serde_json::json!({
                        "position": position,
                        "checked": !task.checked,
                    }));
                });
            }) as Rc<dyn Fn(Task)>
        });

        let body = MdBody {
            document: self.document.clone(),
            ctx: MdContext::new(
                ctx.id,
                ctx.selection.clone(),
                ctx.selectable,
                ctx.selection_wash,
                theme.clone(),
                on_link,
                on_task,
                self.base_dir.clone(),
            ),
            view: cx.entity().downgrade(),
        };

        let mut container = gpui::div()
            .id(SharedString::from(format!("__solo_markdown_{}", ctx.id)))
            .relative()
            .flex()
            .flex_col()
            .text_color(theme.text)
            .font_family(theme.font_sans.clone())
            .text_size(gpui::px(theme.metrics.md_text_size))
            .line_height(gpui::px(theme.metrics.md_line_height))
            .child(crate::automation::bounds_tracker(ctx.id))
            .child(body);

        container = super::code::wire_standard_events(container, &ctx);
        if let Some(style) = ctx.style {
            container = crate::renderer::apply_styles(container, style);
        }
        container.into_any_element()
    }

    fn set_prop(&mut self, key: &str, value: serde_json::Value) {
        match key {
            "source" => {
                let source = value.as_str().unwrap_or("");
                if *source != *self.source {
                    self.source = source.into();
                    self.document.borrow_mut().set_source(source, self.base_dir.as_deref());
                }
            }
            "theme" => {
                if value != self.theme_prop {
                    self.theme = Theme::from_prop(Some(&value));
                    self.theme_prop = value;
                    self.document.borrow_mut().theme_changed();
                }
            }
            "baseDir" => {
                let base_dir = value.as_str().map(PathBuf::from);
                if base_dir != self.base_dir {
                    self.base_dir = base_dir;
                    self.document.borrow_mut().set_base_dir(self.base_dir.as_deref());
                }
            }
            _ => {}
        }
    }

    fn supported_props(&self) -> &[&str] {
        &["source", "theme", "baseDir"]
    }

    fn get_prop(&self, key: &str) -> Option<serde_json::Value> {
        match key {
            "source" => Some(serde_json::Value::from(&*self.source)),
            _ => None,
        }
    }

    fn supported_events(&self) -> &[&str] {
        &["linkClick", "taskToggle", "click", "mouseEnter", "mouseLeave"]
    }

    fn destroy(&mut self) {
        *self.document.borrow_mut() = MdDocument::default();
    }

    fn call(
        &mut self,
        _ctx: CustomCallContext,
        method: &str,
        args: serde_json::Value,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<crate::renderer::SoloView>,
    ) -> Result<serde_json::Value, String> {
        let mut document = self.document.borrow_mut();
        match method {
            "headings" => {
                let gap = self.theme.metrics.md_block_gap;
                let headings = document.tree().headings.iter().map(|heading| {
                    let y = document.top_of(heading.position, gap).map(f32::from);
                    serde_json::json!({
                        "id": heading.id,
                        "level": heading.level,
                        "text": heading.text,
                        "y": y,
                    })
                });
                Ok(headings.collect())
            }
            "scrollToHeading" => {
                let id = args["id"].as_str().ok_or("scrollToHeading: id must be a string")?;
                Ok(document.scroll_to(id).into())
            }
            _ => Err(format!("<markdown> has no method {method:?}")),
        }
    }
}
