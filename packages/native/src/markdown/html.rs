//! The HTML that shows up in markdown files, reduced to the block tree.
//!
//! This is not an HTML renderer: tags markdown has an equivalent for become
//! that, every other tag is dropped and its text kept, and attributes besides
//! `href`, `src` and `alt` are ignored.

use super::parser::{autolink_runs, merge_runs, Block, InlineRun, InlineStyle};

#[derive(Debug, PartialEq)]
pub enum Token {
    Text(String),
    Open {
        name: String,
        attributes: Vec<(String, String)>,
    },
    Close(String),
}

/// Split `html` into text and tags. Comments, declarations and the contents
/// of `<script>` and `<style>` are left out.
pub fn tokens(html: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        text.push_str(&rest[..at]);
        rest = &rest[at..];
        let skipped = if rest.starts_with("<!--") {
            Some(rest.find("-->").map_or(rest.len(), |end| end + 3))
        } else if rest.starts_with("<!") || rest.starts_with("<?") {
            Some(rest.find('>').map_or(rest.len(), |end| end + 1))
        } else {
            None
        };
        if let Some(len) = skipped {
            rest = &rest[len..];
            continue;
        }
        let Some((tag, len)) = parse_tag(rest) else {
            text.push('<');
            rest = &rest[1..];
            continue;
        };
        rest = &rest[len..];
        if let Token::Open { name, .. } = &tag {
            if is_hidden(name) {
                let close = format!("</{name}");
                let end = rest.to_ascii_lowercase().find(&close).unwrap_or(rest.len());
                rest = &rest[end..];
            }
        }
        if !text.is_empty() {
            out.push(Token::Text(decode_entities(&std::mem::take(&mut text))));
        }
        out.push(tag);
    }
    text.push_str(rest);
    if !text.is_empty() {
        out.push(Token::Text(decode_entities(&text)));
    }
    out
}

/// The tag at the start of `html`, which starts with `<`, and its length.
fn parse_tag(html: &str) -> Option<(Token, usize)> {
    let closing = html[1..].starts_with('/');
    let start = if closing { 2 } else { 1 };
    let name_len = html[start..]
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .unwrap_or(html.len() - start);
    let name = html[start..start + name_len].to_ascii_lowercase();
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut attributes = Vec::new();
    let mut at = start + name_len;
    loop {
        at += html[at..].find(|c: char| !c.is_whitespace() && c != '/')?;
        if html[at..].starts_with('>') {
            at += 1;
            break;
        }
        let key_len = html[at..].find(|c: char| c.is_whitespace() || matches!(c, '=' | '>' | '/'))?;
        // A stray `=` is not a name.
        let key_len = key_len.max(1);
        let key = html[at..].get(..key_len)?.to_ascii_lowercase();
        at += key_len;
        let value_at = at + html[at..].find(|c: char| !c.is_whitespace())?;
        let mut value = "";
        if html[value_at..].starts_with('=') {
            at = value_at + 1;
            at += html[at..].find(|c: char| !c.is_whitespace())?;
            let quote = html[at..].chars().next().filter(|c| matches!(c, '"' | '\''));
            let len = match quote {
                Some(quote) => {
                    at += 1;
                    html[at..].find(quote)?
                }
                None => html[at..].find(|c: char| c.is_whitespace() || c == '>')?,
            };
            value = &html[at..at + len];
            at += len + usize::from(quote.is_some());
        }
        attributes.push((key, decode_entities(value)));
    }
    let tag = if closing { Token::Close(name) } else { Token::Open { name, attributes } };
    Some((tag, at))
}

fn is_hidden(name: &str) -> bool {
    matches!(name, "script" | "style")
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let entity = rest.find(';').filter(|end| *end <= 10).and_then(|end| {
            let decoded = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => '\u{a0}',
                "copy" => '©',
                "mdash" => '—',
                "ndash" => '–',
                "hellip" => '…',
                code => {
                    let code = code.strip_prefix('#')?;
                    let value = match code.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16),
                        None => code.parse(),
                    };
                    char::from_u32(value.ok()?)?
                }
            };
            Some((decoded, end + 1))
        });
        let (decoded, len) = entity.unwrap_or(('&', 1));
        out.push(decoded);
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

/// Inline runs being collected, with the HTML tags open around them.
#[derive(Default)]
pub struct Inline {
    pub runs: Vec<InlineRun>,
    pub style: InlineStyle,
    /// Open tags, each with the style outside it.
    open: Vec<(String, InlineStyle)>,
}

impl Inline {
    pub fn new(style: InlineStyle) -> Self {
        Self { style, ..Self::default() }
    }

    pub fn text(&mut self, text: &str) {
        if !text.is_empty() && !self.open.iter().any(|(name, _)| is_hidden(name)) {
            self.runs.push(InlineRun {
                text: text.to_string(),
                style: self.style.clone(),
            });
        }
    }

    /// An image, whose text is `alt`. The run is kept without one.
    pub fn image(&mut self, src: &str, alt: String) {
        let mut style = self.style.clone();
        style.link = Some(src.to_string());
        style.image = Some(src.to_string());
        self.runs.push(InlineRun { text: alt, style });
    }

    pub fn tag(&mut self, token: Token) {
        match token {
            Token::Text(text) => self.text(&text),
            Token::Close(name) => {
                if let Some(at) = self.open.iter().rposition(|(open, _)| *open == name) {
                    self.style = self.open.swap_remove(at).1;
                    self.open.truncate(at);
                }
            }
            Token::Open { name, mut attributes } => {
                let mut attribute = |key: &str| {
                    let found = attributes.iter_mut().find(|(name, _)| name == key)?;
                    Some(std::mem::take(&mut found.1))
                };
                let outside = self.style.clone();
                match name.as_str() {
                    "br" => return self.text("\n"),
                    "img" => {
                        if let Some(src) = attribute("src") {
                            self.image(&src, attribute("alt").unwrap_or_default());
                        }
                        return;
                    }
                    "b" | "strong" | "summary" => self.style.bold = true,
                    "i" | "em" | "cite" | "var" | "dfn" => self.style.italic = true,
                    "code" | "kbd" | "samp" | "tt" => self.style.code = true,
                    "s" | "del" | "strike" => self.style.strikethrough = true,
                    "a" => self.style.link = attribute("href").or(outside.link.clone()),
                    name if is_hidden(name) => {}
                    _ => return,
                }
                self.open.push((name, outside));
            }
        }
    }

    pub fn finish(self) -> Vec<InlineRun> {
        // Autolink AFTER merging: pulldown splits `Text` events at would-be
        // emphasis characters, so `…/Foo_(bar)` arrives as three events and a
        // per-event scan would truncate the URL at every underscore.
        autolink_runs(merge_runs(self.runs))
    }
}

/// The blocks of an HTML block.
pub fn blocks(html: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut inline = Inline::default();
    let mut heading = None;
    let mut code: Option<String> = None;
    for token in tokens(html) {
        let (name, opens) = match &token {
            Token::Text(text) => {
                match &mut code {
                    Some(code) => code.push_str(text),
                    None => push_collapsed(&mut inline, text),
                }
                continue;
            }
            Token::Open { name, .. } => (name.clone(), true),
            Token::Close(name) => (name.clone(), false),
        };
        if let Some(text) = &mut code {
            if name == "pre" && !opens {
                let text = text.trim_matches('\n').to_string();
                out.push(Block::CodeBlock { language: None, code: text });
                code = None;
            }
            continue;
        }
        if is_block(&name) {
            flush(&mut out, &mut inline, &mut heading);
        }
        match (name.as_str(), opens) {
            ("hr", true) => out.push(Block::Rule),
            ("pre", true) => code = Some(String::new()),
            ("li", true) => inline.text("• "),
            ("td" | "th", false) => push_collapsed(&mut inline, " "),
            (name, true) => {
                let level = name.strip_prefix('h').and_then(|level| level.parse().ok());
                heading = level.filter(|level| (1..=6).contains(level)).or(heading);
            }
            _ => {}
        }
        inline.tag(token);
    }
    if let Some(code) = code {
        let code = code.trim_matches('\n').to_string();
        out.push(Block::CodeBlock { language: None, code });
    }
    flush(&mut out, &mut inline, &mut heading);
    out
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "address" | "article" | "aside" | "blockquote" | "center" | "dd" | "details" | "div" | "dl"
            | "dt" | "figcaption" | "figure" | "footer" | "form" | "h1" | "h2" | "h3" | "h4" | "h5"
            | "h6" | "header" | "hr" | "li" | "main" | "nav" | "ol" | "p" | "pre" | "section"
            | "summary" | "table" | "tbody" | "tfoot" | "thead" | "tr" | "ul"
    )
}

/// Add `text` with each run of whitespace as one space, and none at the start
/// of a line.
fn push_collapsed(inline: &mut Inline, text: &str) {
    let mut collapsed = String::with_capacity(text.len());
    let last = inline.runs.last();
    let mut space = match last {
        Some(run) if run.style.image.is_some() => false,
        Some(run) => run.text.ends_with(char::is_whitespace),
        None => true,
    };
    for c in text.chars() {
        // A non-breaking space stays.
        let is_space = c.is_whitespace() && c != '\u{a0}';
        if !is_space {
            collapsed.push(c);
        } else if !space {
            collapsed.push(' ');
        }
        space = is_space;
    }
    inline.text(&collapsed);
}

fn flush(out: &mut Vec<Block>, inline: &mut Inline, heading: &mut Option<u8>) {
    let level = heading.take();
    let mut runs = std::mem::take(&mut inline.runs);
    while let Some(last) = runs.last_mut().filter(|run| run.style.image.is_none()) {
        last.text.truncate(last.text.trim_end().len());
        if !last.text.is_empty() {
            break;
        }
        runs.pop();
    }
    if runs.is_empty() {
        return;
    }
    let runs = autolink_runs(merge_runs(runs));
    out.push(match level {
        Some(level) => Block::Heading { level, runs },
        None => Block::Paragraph { runs },
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(block: &Block) -> String {
        match block {
            Block::Paragraph { runs } | Block::Heading { runs, .. } => {
                runs.iter().map(|run| run.text.as_str()).collect()
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn known_tags_become_blocks_and_styles() {
        let blocks = blocks(
            "<div align=\"center\">\n  <h1>Solo &amp; co</h1>\n  <p>A <b>bold</b>\n  <a href='https://x.dev'>link</a><br>next</p>\n</div>\n<hr/>\n<pre>a\n  b\n</pre>",
        );
        assert!(matches!(blocks[0], Block::Heading { level: 1, .. }));
        assert_eq!(text(&blocks[0]), "Solo & co");
        assert_eq!(text(&blocks[1]), "A bold link\nnext");
        let Block::Paragraph { runs } = &blocks[1] else { unreachable!() };
        assert!(runs.iter().any(|run| run.style.bold && run.text == "bold"));
        assert!(runs.iter().any(|run| run.style.link.as_deref() == Some("https://x.dev")));
        assert_eq!(blocks[2], Block::Rule);
        assert_eq!(blocks[3], Block::CodeBlock { language: None, code: "a\n  b".into() });
        assert_eq!(blocks.len(), 4);
    }

    #[test]
    fn unknown_tags_keep_their_text_and_hidden_ones_do_not() {
        let blocks = blocks(
            "<!-- note --><custom-tag x=1>kept</custom-tag><script>if (a < b) {}</script><style>p{}</style> 1 < 2",
        );
        assert_eq!(blocks.len(), 1);
        assert_eq!(text(&blocks[0]), "kept 1 < 2");
    }

    #[test]
    fn details_and_lists_show_their_contents() {
        let blocks = blocks("<details><summary>More</summary><ul><li>one</li><li>two</li></ul></details>");
        assert_eq!(blocks.iter().map(text).collect::<Vec<_>>(), ["More", "• one", "• two"]);
        assert!(matches!(&blocks[0], Block::Paragraph { runs } if runs[0].style.bold));
    }

    #[test]
    fn broken_html_is_not_lost() {
        assert_eq!(text(&blocks("a <b unfinished")[0]), "a <b unfinished");
        assert_eq!(text(&blocks("<p>a &unknown; & é</i></p>")[0]), "a &unknown; & é");
        assert!(tokens("<a =>").len() <= 1);
        assert!(tokens("<a é=\"ü\">x").len() == 2);
    }
}
