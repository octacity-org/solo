//! Block-level markdown parsing over pulldown-cmark.
//!
//! Ported from Comet (https://github.com/zeronsh/comet), MIT.
//! Original: `crates/ui/src/markdown/parser.rs`.
//!
//! pulldown-cmark emits a flat event stream. This turns it into a block tree
//! with pre-flattened inline runs, because the renderer needs one string plus a
//! run list per paragraph to hand to `gpui::StyledText`, not a nested AST.
//!
//! No incremental parsing here. Comet needs it because it streams LLM output
//! token by token; Solo renders whatever Solid hands it, and a full reparse of
//! a document is cheap next to laying it out.

use std::collections::HashMap;
use std::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag};

use super::html::{self, Inline};

/// Inline styling flags, threaded through nested emphasis and links.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InlineStyle {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strikethrough: bool,
    /// Destination URL when inside a link.
    pub link: Option<String>,
    /// The source of the image this run is the alt text of.
    pub image: Option<String>,
}

/// One run of identically-styled inline text.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineRun {
    pub text: String,
    pub style: InlineStyle,
}

/// A markdown block. Containers nest.
#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Paragraph {
        runs: Vec<InlineRun>,
    },
    Heading {
        level: u8,
        runs: Vec<InlineRun>,
    },
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    BlockQuote {
        children: Vec<Block>,
    },
    List {
        ordered_start: Option<u64>,
        items: Vec<ListItem>,
    },
    Table {
        header: Vec<Vec<InlineRun>>,
        rows: Vec<Vec<Vec<InlineRun>>>,
        /// Per-column GFM alignment. Unspecified renders as Left.
        align: Vec<TableAlign>,
    },
    Rule,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ListItem {
    /// Set for a task: `- [ ]` or `- [x]`.
    pub task: Option<Task>,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, Copy)]
pub struct Task {
    pub checked: bool,
    /// The byte offset of the marker's `[` in the source.
    pub marker: usize,
}

/// Where a task is does not change what it renders as, so an edit above it
/// leaves its block equal.
impl PartialEq for Task {
    fn eq(&self, other: &Self) -> bool {
        self.checked == other.checked
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TableAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// A top-level block, or one item of a top-level list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub block: usize,
    pub item: Option<usize>,
}

/// A heading, for navigation.
#[derive(Debug, Clone, PartialEq)]
pub struct Heading {
    /// The anchor GitHub gives it.
    pub id: String,
    pub level: u8,
    pub text: String,
    /// What it is in, which for a top-level one is itself.
    pub position: Position,
}

/// The parse result: top-level blocks in document order. Footnotes are a
/// numbered list at the end.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BlockTree {
    pub blocks: Vec<Block>,
    pub headings: Vec<Heading>,
    /// The labels of the footnotes in the last block.
    footnotes: Vec<String>,
}

impl BlockTree {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Where the link target `#id` is.
    pub fn anchor(&self, id: &str) -> Option<Position> {
        let heading = self.headings.iter().find(|heading| heading.id == id);
        heading.map(|heading| heading.position).or_else(|| {
            let label = id.strip_prefix(FOOTNOTE_ANCHOR)?;
            let item = self.footnotes.iter().position(|other| other == label)?;
            Some(Position { block: self.blocks.len() - 1, item: Some(item) })
        })
    }
}

const FOOTNOTE_ANCHOR: &str = "fn-";

fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
}

/// Parse a whole source into a [`BlockTree`].
pub fn parse(source: &str) -> BlockTree {
    let events: Vec<(Event, Range<usize>)> = Parser::new_ext(source, options())
        .into_offset_iter()
        .collect();
    // Numbered in the order they are first referred to.
    let mut footnote_numbers = HashMap::new();
    for (event, _) in &events {
        if let Event::FootnoteReference(label) = event {
            let next = footnote_numbers.len() + 1;
            footnote_numbers.entry(label.to_lowercase()).or_insert(next);
        }
    }
    let mut cur = Cursor {
        events: &events,
        ix: 0,
        task: None,
        footnote_numbers,
        footnotes: Vec::new(),
    };
    let mut blocks = Vec::new();
    while let Some((event, _)) = cur.peek() {
        match event {
            Event::Rule => {
                cur.bump();
                blocks.push(Block::Rule);
            }
            Event::Start(_) => blocks.extend(parse_started_block(&mut cur)),
            // Stray inline events at the top level should not happen; skip.
            _ => cur.bump(),
        }
    }
    let Cursor { footnote_numbers, mut footnotes, .. } = cur;
    footnotes.sort_by_key(|(label, _)| footnote_numbers.get(label).copied().unwrap_or(usize::MAX));
    let (footnotes, items): (Vec<String>, Vec<ListItem>) = footnotes.into_iter().unzip();
    if !items.is_empty() {
        blocks.push(Block::Rule);
        blocks.push(Block::List { ordered_start: Some(1), items });
    }
    BlockTree { headings: headings(&blocks), blocks, footnotes }
}

fn headings(blocks: &[Block]) -> Vec<Heading> {
    let mut out = Vec::new();
    let mut used = HashMap::new();
    for (block_ix, block) in blocks.iter().enumerate() {
        if let Block::List { items, .. } = block {
            for (item, contents) in items.iter().enumerate() {
                let position = Position { block: block_ix, item: Some(item) };
                collect_headings(&contents.blocks, position, &mut used, &mut out);
            }
        } else {
            let position = Position { block: block_ix, item: None };
            collect_headings(std::slice::from_ref(block), position, &mut used, &mut out);
        }
    }
    out
}

fn collect_headings(
    blocks: &[Block],
    position: Position,
    used: &mut HashMap<String, usize>,
    out: &mut Vec<Heading>,
) {
    for block in blocks {
        match block {
            Block::Heading { level, runs } => {
                let text: String = runs.iter().map(|run| run.text.as_str()).collect();
                let id = unique_slug(&text, used);
                out.push(Heading { id, level: *level, text, position });
            }
            Block::BlockQuote { children } => collect_headings(children, position, used, out),
            Block::List { items, .. } => {
                for item in items {
                    collect_headings(&item.blocks, position, used, out);
                }
            }
            _ => {}
        }
    }
}

/// The anchor GitHub gives a heading: lowercase, spaces as dashes, without
/// punctuation, and numbered when it repeats.
fn unique_slug(text: &str, used: &mut HashMap<String, usize>) -> String {
    let slug: String = text
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect();
    let mut unique = slug.clone();
    while used.contains_key(&unique) {
        let count = used.entry(slug.clone()).or_default();
        *count += 1;
        unique = format!("{slug}-{count}");
    }
    used.insert(unique.clone(), 0);
    unique
}

struct Cursor<'a, 'e> {
    events: &'a [(Event<'e>, Range<usize>)],
    ix: usize,
    /// The marker of the list item being parsed, once it is passed.
    task: Option<Task>,
    /// By lowercase label.
    footnote_numbers: HashMap<String, usize>,
    footnotes: Vec<(String, ListItem)>,
}

impl<'e> Cursor<'_, 'e> {
    fn peek(&self) -> Option<&(Event<'e>, Range<usize>)> {
        self.events.get(self.ix)
    }

    fn peek_event(&self) -> Option<&Event<'e>> {
        self.peek().map(|(e, _)| e)
    }

    fn bump(&mut self) {
        self.ix += 1;
    }

    fn next_event(&mut self) -> Option<Event<'e>> {
        let event = self.events.get(self.ix).map(|(e, _)| e.clone());
        if event.is_some() {
            self.ix += 1;
        }
        event
    }
}

fn is_block_tag(tag: &Tag) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::CodeBlock(_)
            | Tag::BlockQuote(_)
            | Tag::List(_)
            | Tag::Item
            | Tag::Table(_)
            | Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
    )
}

/// Consume a `Start(tag)` and everything through its matching `End`.
/// Unknown containers are transparent: their children splice in.
fn parse_started_block(cur: &mut Cursor) -> Vec<Block> {
    let Some(Event::Start(tag)) = cur.next_event() else {
        return Vec::new();
    };
    match tag {
        Tag::Paragraph => vec![Block::Paragraph {
            runs: parse_inline_container(cur, InlineStyle::default()),
        }],
        Tag::Heading { level, .. } => vec![Block::Heading {
            level: heading_level(level),
            runs: parse_inline_container(cur, InlineStyle::default()),
        }],
        Tag::CodeBlock(kind) => {
            let language = match kind {
                CodeBlockKind::Fenced(info) => {
                    let lang = info.split_whitespace().next().unwrap_or("");
                    (!lang.is_empty()).then(|| lang.to_string())
                }
                CodeBlockKind::Indented => None,
            };
            let mut code = String::new();
            loop {
                match cur.next_event() {
                    Some(Event::Text(t)) => code.push_str(&t),
                    Some(Event::End(_)) | None => break,
                    Some(_) => {}
                }
            }
            // Fenced blocks carry a trailing newline. Keeping it would render
            // a phantom final line, and the block's height is line-exact.
            if code.ends_with('\n') {
                code.pop();
            }
            vec![Block::CodeBlock { language, code }]
        }
        Tag::BlockQuote(_) => vec![Block::BlockQuote {
            children: parse_block_sequence(cur),
        }],
        Tag::List(ordered_start) => {
            let mut items = Vec::new();
            loop {
                match cur.peek_event() {
                    Some(Event::Start(Tag::Item)) => {
                        cur.bump();
                        let outer = cur.task.take();
                        let blocks = parse_block_sequence(cur);
                        let task = std::mem::replace(&mut cur.task, outer);
                        items.push(ListItem { task, blocks });
                    }
                    Some(Event::End(_)) | None => {
                        cur.bump();
                        break;
                    }
                    Some(_) => cur.bump(),
                }
            }
            vec![Block::List {
                ordered_start,
                items,
            }]
        }
        Tag::Table(align) => {
            let align = align
                .iter()
                .map(|a| match a {
                    Alignment::Center => TableAlign::Center,
                    Alignment::Right => TableAlign::Right,
                    Alignment::None | Alignment::Left => TableAlign::Left,
                })
                .collect();
            vec![parse_table(cur, align)]
        }
        Tag::HtmlBlock => {
            let mut text = String::new();
            loop {
                match cur.next_event() {
                    Some(Event::Html(t)) | Some(Event::Text(t)) => text.push_str(&t),
                    Some(Event::End(_)) | None => break,
                    Some(_) => {}
                }
            }
            html::blocks(&text)
        }
        Tag::FootnoteDefinition(label) => {
            let label = label.to_lowercase();
            let blocks = parse_block_sequence(cur);
            if !cur.footnotes.iter().any(|(other, _)| *other == label) {
                cur.footnotes.push((label, ListItem { task: None, blocks }));
            }
            Vec::new()
        }
        _ => parse_block_sequence(cur),
    }
}

/// Parse a block sequence until the container's `End`, which is consumed.
/// Bare inline events (tight list items) accumulate into an implicit paragraph.
fn parse_block_sequence(cur: &mut Cursor) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut inline_acc = Inline::default();
    while let Some(event) = cur.peek_event() {
        match event {
            Event::End(_) => {
                cur.bump();
                break;
            }
            Event::Start(tag) if is_block_tag(tag) => {
                flush_paragraph(&mut out, &mut inline_acc);
                out.extend(parse_started_block(cur));
            }
            Event::Rule => {
                flush_paragraph(&mut out, &mut inline_acc);
                cur.bump();
                out.push(Block::Rule);
            }
            _ => parse_inline_event(cur, &mut inline_acc),
        }
    }
    flush_paragraph(&mut out, &mut inline_acc);
    out
}

fn flush_paragraph(out: &mut Vec<Block>, acc: &mut Inline) {
    let inline = std::mem::take(acc);
    if !inline.runs.is_empty() {
        out.push(Block::Paragraph {
            runs: inline.finish(),
        });
    }
}

fn parse_table(cur: &mut Cursor, align: Vec<TableAlign>) -> Block {
    let mut header = Vec::new();
    let mut rows = Vec::new();
    loop {
        match cur.peek_event() {
            Some(Event::Start(Tag::TableHead)) => {
                cur.bump();
                header = parse_table_cells(cur);
            }
            Some(Event::Start(Tag::TableRow)) => {
                cur.bump();
                rows.push(parse_table_cells(cur));
            }
            Some(Event::End(_)) | None => {
                cur.bump();
                break;
            }
            Some(_) => cur.bump(),
        }
    }
    Block::Table {
        header,
        rows,
        align,
    }
}

fn parse_table_cells(cur: &mut Cursor) -> Vec<Vec<InlineRun>> {
    let mut cells = Vec::new();
    loop {
        match cur.peek_event() {
            Some(Event::Start(Tag::TableCell)) => {
                cur.bump();
                cells.push(parse_inline_container(cur, InlineStyle::default()));
            }
            Some(Event::End(_)) | None => {
                cur.bump();
                break;
            }
            Some(_) => cur.bump(),
        }
    }
    cells
}

/// Parse inline events until the container's `End`, which is consumed.
fn parse_inline_container(cur: &mut Cursor, style: InlineStyle) -> Vec<InlineRun> {
    let mut inline = Inline::new(style);
    while let Some(event) = cur.peek_event() {
        if matches!(event, Event::End(_)) {
            cur.bump();
            break;
        }
        parse_inline_event(cur, &mut inline);
    }
    inline.finish()
}

fn parse_inline_event(cur: &mut Cursor, inline: &mut Inline) {
    let at = cur.peek().map_or(0, |(_, range)| range.start);
    let Some(event) = cur.next_event() else {
        return;
    };
    match event {
        Event::Text(t) => inline.text(&t),
        Event::Code(t) => {
            let code = InlineStyle { code: true, ..inline.style.clone() };
            let outside = std::mem::replace(&mut inline.style, code);
            inline.text(&t);
            inline.style = outside;
        }
        Event::SoftBreak => inline.text(" "),
        Event::HardBreak => inline.text("\n"),
        Event::Html(t) | Event::InlineHtml(t) => {
            for token in html::tokens(&t) {
                inline.tag(token);
            }
        }
        Event::TaskListMarker(checked) => cur.task = Some(Task { checked, marker: at }),
        Event::FootnoteReference(label) => {
            let label = label.to_lowercase();
            let number = cur.footnote_numbers.get(&label).copied().unwrap_or_default();
            let link = Some(format!("#{FOOTNOTE_ANCHOR}{label}"));
            let link = InlineStyle { link, ..inline.style.clone() };
            let outside = std::mem::replace(&mut inline.style, link);
            inline.text(&format!("[{number}]"));
            inline.style = outside;
        }
        Event::Start(Tag::Image { dest_url, .. }) => {
            let alt = parse_inline_container(cur, InlineStyle::default());
            inline.image(&dest_url, alt.into_iter().map(|run| run.text).collect());
        }
        Event::Start(tag) => {
            let mut inner = inline.style.clone();
            match tag {
                Tag::Emphasis => inner.italic = true,
                Tag::Strong => inner.bold = true,
                Tag::Strikethrough => inner.strikethrough = true,
                Tag::Link { dest_url, .. } => inner.link = Some(dest_url.into_string()),
                _ => {}
            }
            let runs = parse_inline_container(cur, inner);
            inline.runs.extend(runs);
        }
        // `End` is consumed by the container loop; anything else is ignored.
        _ => {}
    }
}

/// Promote bare `http(s)://` URLs into link runs.
///
/// This is GFM's autolink extension, which pulldown-cmark has no option for.
/// Without it a pasted PR link renders as dead text. Runs already inside a link
/// or a code span pass through untouched, and the pass is idempotent.
pub(super) fn autolink_runs(runs: Vec<InlineRun>) -> Vec<InlineRun> {
    let mut out = Vec::with_capacity(runs.len());
    for run in runs {
        if run.style.link.is_some() || run.style.code {
            out.push(run);
        } else {
            push_text_autolinked(&mut out, &run.text, &run.style);
        }
    }
    out
}

fn push_text_autolinked(runs: &mut Vec<InlineRun>, text: &str, style: &InlineStyle) {
    let push = |runs: &mut Vec<InlineRun>, text: &str, style: InlineStyle| {
        if !text.is_empty() {
            runs.push(InlineRun {
                text: text.to_string(),
                style,
            });
        }
    };
    let mut rest = text;
    while let Some(at) = find_url_start(rest) {
        let from = &rest[at..];
        let scheme = if from.starts_with("https://") {
            "https://".len()
        } else {
            "http://".len()
        };
        let len = bare_url_len(from);
        if len <= scheme {
            // A scheme with nothing after it stays text, and must not be re-found.
            push(runs, &rest[..at + scheme], style.clone());
            rest = &from[scheme..];
            continue;
        }
        push(runs, &rest[..at], style.clone());
        let mut linked = style.clone();
        linked.link = Some(from[..len].to_string());
        push(runs, &from[..len], linked);
        rest = &from[len..];
    }
    push(runs, rest, style.clone());
}

/// First viable `http(s)://`, not glued to a preceding alphanumeric, per GFM's
/// boundary rule: `foohttps://x` stays text.
fn find_url_start(text: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(rel) = text[from..].find("http") {
        let at = from + rel;
        let after = &text[at..];
        let is_scheme = after.starts_with("http://") || after.starts_with("https://");
        let boundary = text[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        if is_scheme && boundary {
            return Some(at);
        }
        from = at + "http".len();
    }
    None
}

/// Byte length of the bare URL at the start of `text`: run to whitespace or a
/// delimiter that never appears in pasted URLs, then trim the trailing
/// punctuation GFM excludes. A closing paren only survives when an opener
/// inside the URL balances it, so `…/Foo_(bar))` keeps one and sheds one.
fn bare_url_len(text: &str) -> usize {
    let end = text
        .char_indices()
        .find(|(_, c)| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`'))
        .map_or(text.len(), |(i, _)| i);
    let mut url = &text[..end];
    while let Some(last) = url.chars().next_back() {
        let trim = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '*' | '_' | '~' => true,
            ')' => url.matches('(').count() < url.matches(')').count(),
            _ => false,
        };
        if !trim {
            break;
        }
        url = &url[..url.len() - last.len_utf8()];
    }
    url.len()
}

/// Merge adjacent identically-styled runs. Keeps run counts small and makes the
/// tree canonical, which is what lets equality tests be readable.
pub(super) fn merge_runs(runs: Vec<InlineRun>) -> Vec<InlineRun> {
    let mut out: Vec<InlineRun> = Vec::with_capacity(runs.len());
    for run in runs {
        match out.last_mut() {
            Some(last) if last.style == run.style && run.style.image.is_none() => last.text.push_str(&run.text),
            _ => out.push(run),
        }
    }
    out
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str) -> InlineRun {
        InlineRun {
            text: text.into(),
            style: InlineStyle::default(),
        }
    }

    fn flat(runs: &[InlineRun]) -> String {
        runs.iter().map(|r| r.text.as_str()).collect()
    }

    #[test]
    fn parses_headings_at_every_level() {
        let tree = parse("# One\n\n## Two\n\n###### Six");
        assert_eq!(tree.blocks.len(), 3);
        match &tree.blocks[0] {
            Block::Heading { level, runs } => {
                assert_eq!(*level, 1);
                assert_eq!(runs, &vec![plain("One")]);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(tree.blocks[2], Block::Heading { level: 6, .. }));
    }

    #[test]
    fn parses_inline_emphasis_and_code() {
        let tree = parse("**bold** *em* `code` ~~gone~~");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert!(runs.iter().any(|r| r.style.bold && r.text == "bold"));
        assert!(runs.iter().any(|r| r.style.italic && r.text == "em"));
        assert!(runs.iter().any(|r| r.style.code && r.text == "code"));
        assert!(runs
            .iter()
            .any(|r| r.style.strikethrough && r.text == "gone"));
    }

    #[test]
    fn parses_links_and_keeps_their_text() {
        let tree = parse("see [docs](https://example.com/x) now");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        let link = runs.iter().find(|r| r.style.link.is_some()).unwrap();
        assert_eq!(link.text, "docs");
        assert_eq!(link.style.link.as_deref(), Some("https://example.com/x"));
        assert_eq!(flat(runs), "see docs now");
    }

    #[test]
    fn autolinks_bare_urls() {
        let tree = parse("go to https://github.com/remorses/solo now");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        let link = runs.iter().find(|r| r.style.link.is_some()).unwrap();
        assert_eq!(link.text, "https://github.com/remorses/solo");
    }

    #[test]
    fn autolink_trims_trailing_punctuation_but_balances_parens() {
        let tree = parse("see https://x.dev/a_(b), ok");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        let link = runs.iter().find(|r| r.style.link.is_some()).unwrap();
        assert_eq!(link.text, "https://x.dev/a_(b)");
    }

    #[test]
    fn does_not_autolink_glued_schemes() {
        let tree = parse("foohttps://x.dev bar");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert!(runs.iter().all(|r| r.style.link.is_none()));
    }

    #[test]
    fn parses_fenced_code_with_a_language_and_no_trailing_newline() {
        let tree = parse("```ts\nconst a = 1\nconst b = 2\n```");
        match &tree.blocks[0] {
            Block::CodeBlock { language, code } => {
                assert_eq!(language.as_deref(), Some("ts"));
                assert_eq!(code, "const a = 1\nconst b = 2");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_unordered_and_ordered_lists() {
        let tree = parse("- a\n- b\n\n3. x\n4. y");
        match &tree.blocks[0] {
            Block::List {
                ordered_start,
                items,
            } => {
                assert_eq!(*ordered_start, None);
                assert_eq!(items.len(), 2);
            }
            other => panic!("{other:?}"),
        }
        match &tree.blocks[1] {
            Block::List { ordered_start, .. } => assert_eq!(*ordered_start, Some(3)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_nested_lists() {
        let tree = parse("- outer\n  - inner");
        let Block::List { items, .. } = &tree.blocks[0] else {
            panic!("expected a list");
        };
        assert!(items[0]
            .blocks
            .iter()
            .any(|block| matches!(block, Block::List { .. })));
    }

    #[test]
    fn parses_block_quotes_with_nested_blocks() {
        let tree = parse("> quoted\n>\n> - item");
        let Block::BlockQuote { children } = &tree.blocks[0] else {
            panic!("expected a block quote");
        };
        assert!(matches!(children[0], Block::Paragraph { .. }));
        assert!(matches!(children[1], Block::List { .. }));
    }

    #[test]
    fn parses_tables_with_alignment() {
        let tree = parse("| a | b |\n|:--|--:|\n| 1 | 2 |");
        match &tree.blocks[0] {
            Block::Table {
                header,
                rows,
                align,
            } => {
                assert_eq!(flat(&header[0]), "a");
                assert_eq!(flat(&rows[0][1]), "2");
                assert_eq!(align, &vec![TableAlign::Left, TableAlign::Right]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_horizontal_rules() {
        let tree = parse("a\n\n---\n\nb");
        assert!(matches!(tree.blocks[1], Block::Rule));
    }

    #[test]
    fn tasks_know_their_state_and_place_in_the_source() {
        let source = "é\n\n- [x] done\n  - [ ] inner\n  - plain\n- [ ] todo\n\n  more\n- none";
        let tree = parse(source);
        let Block::List { items, .. } = &tree.blocks[1] else {
            panic!("expected a list");
        };
        let checked: Vec<_> = items.iter().map(|item| item.task.map(|task| task.checked)).collect();
        assert_eq!(checked, [Some(true), Some(false), None]);
        for item in items.iter().filter_map(|item| item.task) {
            let marker = if item.checked { "[x]" } else { "[ ]" };
            assert!(source[item.marker..].starts_with(marker));
        }
        let Block::Paragraph { runs } = &items[0].blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(flat(runs), "done");
        let Block::List { items, .. } = &items[0].blocks[1] else {
            panic!("expected a list");
        };
        assert!(!items[0].task.unwrap().checked);
        assert_eq!(items[1].task, None);
    }

    #[test]
    fn an_edit_above_leaves_later_blocks_equal() {
        let list = "- [ ] a\n- [x] b";
        assert_eq!(parse(&format!("one\n\n{list}")).blocks[1], parse(&format!("longer\n\n{list}")).blocks[1]);
    }

    #[test]
    fn html_becomes_blocks_and_styles() {
        let tree = parse("<div>hi</div>\n\na <b>**bold** <i>both</i></b> plain<br>x <!-- no -->Vec<T>");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(flat(runs), "hi");
        let Block::Paragraph { runs } = &tree.blocks[1] else {
            panic!("expected a paragraph");
        };
        assert_eq!(flat(runs), "a bold both plain\nx Vec");
        assert!(runs.iter().any(|run| run.text == "both" && run.style.bold && run.style.italic));
        assert_eq!(runs.last().unwrap().style, InlineStyle::default());
    }

    #[test]
    fn headings_get_githubs_anchors() {
        let tree = parse("# Hello, World!\n\n## `code` & Über_x\n\n# Hello World\n\n> ### Hello World\n\n# Hello World-1");
        let found: Vec<_> = tree
            .headings
            .iter()
            .map(|heading| (heading.id.as_str(), heading.level, heading.position.block))
            .collect();
        assert_eq!(
            found,
            [
                ("hello-world", 1, 0),
                ("code--über_x", 2, 1),
                ("hello-world-1", 1, 2),
                ("hello-world-2", 3, 3),
                ("hello-world-1-1", 1, 4),
            ]
        );
        assert_eq!(tree.anchor("hello-world-1").unwrap().block, 2);
        assert_eq!(tree.anchor("nope"), None);
    }

    #[test]
    fn footnotes_are_numbered_by_reference_and_listed_last() {
        let tree = parse("a[^two] b[^One]\n\n[^one]: First\n[^two]: Second\n\nend");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(flat(runs), "a[1] b[2]");
        assert_eq!(runs[1].style.link.as_deref(), Some("#fn-two"));
        assert_eq!(tree.blocks[2], Block::Rule);
        let Block::List { ordered_start: Some(1), items } = &tree.blocks[3] else {
            panic!("expected the footnotes");
        };
        assert_eq!(items[0].blocks, [Block::Paragraph { runs: vec![plain("Second")] }]);
        assert_eq!(tree.anchor("fn-one"), Some(Position { block: 3, item: Some(1) }));
    }

    #[test]
    fn images_keep_their_source_even_without_alt_text() {
        let tree = parse("![](a.png)\n\n![A *cat*](cat.png)![B](b.png)");
        let images = |block: &Block| match block {
            Block::Paragraph { runs } => runs
                .iter()
                .map(|run| (run.text.clone(), run.style.image.clone().unwrap()))
                .collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        assert_eq!(images(&tree.blocks[0]), [("".into(), "a.png".into())]);
        assert_eq!(images(&tree.blocks[1]), [("A cat".into(), "cat.png".into()), ("B".into(), "b.png".into())]);
    }

    #[test]
    fn soft_breaks_become_spaces_and_hard_breaks_newlines() {
        let tree = parse("one\ntwo");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(flat(runs), "one two");

        let tree = parse("one  \ntwo");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(flat(runs), "one\ntwo");
    }

    #[test]
    fn adjacent_runs_of_the_same_style_merge() {
        let tree = parse("plain **a** **b**");
        let Block::Paragraph { runs } = &tree.blocks[0] else {
            panic!("expected a paragraph");
        };
        // "a" and "b" are separated by a plain space, so three runs, not five.
        assert_eq!(runs.len(), 4, "{runs:?}");
    }

    #[test]
    fn an_empty_document_has_no_blocks() {
        assert!(parse("").is_empty());
        assert!(parse("   \n\n  ").is_empty());
    }

    #[test]
    fn unclosed_fences_still_produce_a_code_block() {
        let tree = parse("```rust\nfn main() {}");
        assert!(matches!(tree.blocks[0], Block::CodeBlock { .. }));
    }
}
