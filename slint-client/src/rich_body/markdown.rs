use super::web_link;
use crate::BodyBlock;
use i_slint_core::styled_text::get_raw_text;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use slint::StyledText;
use std::ops::Range;

const MAX_RICH_BYTES: usize = 64 * 1024;
const MAX_BLOCKS: usize = 128;
const MAX_DEPTH: usize = 16;
const OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS);

pub(super) fn blocks(body: &str) -> Vec<BodyBlock> {
    // Each block becomes a UI delegate. Keep the whole source selectable
    // when it exceeds the limits of the richer presentation.
    if body.len() > MAX_RICH_BYTES {
        return vec![literal(body)];
    }
    match native_prose(body) {
        Presentation::Plain => vec![literal(body)],
        Presentation::Native(text) => vec![BodyBlock {
            source: get_raw_text(&text).as_ref().into(),
            text,
            ..BodyBlock::default()
        }],
        Presentation::Project => project(body).unwrap_or_else(|| vec![literal(body)]),
    }
}

enum Presentation {
    Plain,
    Native(StyledText),
    Project,
}

fn native_prose(body: &str) -> Presentation {
    let mut lists = 0;
    let mut rows = 0;
    // Keep a single selectable Slint item for ordinary prose and tight lists.
    // Loose lists and mixed blocks need the markup projection below.
    for event in Parser::new_ext(body, OPTIONS) {
        match event {
            Event::Start(Tag::List(_)) => lists += 1,
            Event::End(TagEnd::List(_)) => lists -= 1,
            Event::Start(Tag::Paragraph) if lists != 0 => return Presentation::Project,
            Event::Start(Tag::Paragraph | Tag::Item) => rows += 1,
            Event::Start(Tag::BlockQuote(_) | Tag::CodeBlock(_) | Tag::Table(_))
            | Event::Html(_)
            | Event::InlineHtml(_) => return Presentation::Project,
            Event::Start(Tag::Link { dest_url, .. }) if web_link(&dest_url).is_none() => {
                return Presentation::Project;
            }
            _ => {}
        }
        if rows >= MAX_BLOCKS || lists > MAX_DEPTH {
            return Presentation::Plain;
        }
    }
    StyledText::from_markdown(body).map_or(Presentation::Project, Presentation::Native)
}

fn project(body: &str) -> Option<Vec<BodyBlock>> {
    let mut events = Parser::new_ext(body, OPTIONS).into_offset_iter();
    let mut output = Projection::default();
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(Tag::BlockQuote(_)) => {
                output.flush(false);
                output.quotes += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                output.flush(false);
                output.quotes -= 1;
            }
            Event::Start(Tag::List(first)) => {
                output.flush(true);
                output.lists.push(first);
            }
            Event::End(TagEnd::List(_)) => {
                output.flush(false);
                output.lists.pop();
            }
            Event::Start(Tag::Item) => {
                output.flush(false);
                let level = output.lists.len();
                let number = output.lists.last_mut()?;
                output.marker = if let Some(number) = number {
                    let marker = format!("{number}.");
                    *number = number.saturating_add(1);
                    marker
                } else {
                    ["•", "◦", "▪"][level.saturating_sub(1) % 3].into()
                };
            }
            Event::End(TagEnd::Item) => output.flush(true),
            Event::Start(Tag::Paragraph | Tag::HtmlBlock | Tag::Heading { .. }) => {
                output.flush(false);
            }
            Event::End(TagEnd::Paragraph | TagEnd::HtmlBlock | TagEnd::Heading(_)) => {
                output.flush(false);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                output.flush(true);
                let top_level = output.quotes == 0 && output.lists.is_empty();
                let code = code_block(body, &mut events, range, kind, top_level);
                output.push(code);
            }
            Event::Start(Tag::Table(_)) => {
                output.flush(true);
                // Keep all cells, separators and escaped pipes, including
                // extra cells the parser would omit from its table events.
                output.push(literal(body[range].trim_end_matches(['\r', '\n'])));
                for (event, _) in events.by_ref() {
                    if event == Event::End(TagEnd::Table) {
                        break;
                    }
                }
            }
            Event::Rule => {
                output.flush(true);
                output.push(literal(&body[range]));
            }
            Event::Start(Tag::Image { .. }) => {
                output.inline.literal(&body[range]);
                for (event, _) in events.by_ref() {
                    if event == Event::End(TagEnd::Image) {
                        break;
                    }
                }
            }
            Event::Text(text) | Event::InlineHtml(text) | Event::Html(text) => {
                output.inline.literal(&text);
            }
            Event::SoftBreak => output.inline.literal(" "),
            Event::HardBreak => output.inline.literal("\n"),
            Event::Code(code) => output.inline.code(&code),
            Event::Start(Tag::Strong) | Event::End(TagEnd::Strong) => {
                output.inline.markup.push_str("**");
            }
            Event::Start(Tag::Emphasis) | Event::End(TagEnd::Emphasis) => {
                output.inline.markup.push('*');
            }
            Event::Start(Tag::Strikethrough) | Event::End(TagEnd::Strikethrough) => {
                output.inline.markup.push_str("~~");
            }
            Event::Start(Tag::Link { dest_url, .. }) => output.inline.start_link(&dest_url),
            Event::End(TagEnd::Link) => output.inline.end_link(),
            Event::TaskListMarker(checked) => {
                output.inline.literal(if checked { "[x] " } else { "[ ] " });
            }
            // Preserve source if a parser option introduces an unhandled event.
            _ => return None,
        }
        if output.blocks.len() >= MAX_BLOCKS || output.quotes + output.lists.len() > MAX_DEPTH {
            return None;
        }
    }
    output.flush(true);
    (!output.blocks.is_empty()).then_some(output.blocks)
}

#[derive(Default)]
struct Projection {
    blocks: Vec<BodyBlock>,
    inline: Inline,
    lists: Vec<Option<u64>>,
    quotes: usize,
    marker: String,
}

impl Projection {
    fn flush(&mut self, emit_empty_item: bool) {
        if self.inline.plain.is_empty() && (!emit_empty_item || self.marker.is_empty()) {
            self.inline = Inline::default();
            return;
        }
        let mut line = std::mem::take(&mut self.inline);
        if !self.marker.is_empty() {
            let mut prefixed = Inline::default();
            prefixed.literal(&std::mem::take(&mut self.marker));
            if !line.plain.is_empty() {
                prefixed.literal(" ");
            }
            prefixed.plain.push_str(&line.plain);
            prefixed.markup.push_str(&line.markup);
            line = prefixed;
        }
        let text = StyledText::from_markdown(&line.markup)
            .ok()
            .filter(|styled| get_raw_text(styled) == line.plain)
            .unwrap_or_else(|| StyledText::from_plain_text(&line.plain));
        self.push(BodyBlock {
            text,
            source: line.plain.into(),
            ..BodyBlock::default()
        });
    }

    fn push(&mut self, mut block: BodyBlock) {
        block.list_depth = self.lists.len().saturating_sub(1) as i32;
        block.quote_depth = self.quotes as i32;
        self.blocks.push(block);
    }
}

#[derive(Default)]
struct Inline {
    plain: String,
    markup: String,
    link: Option<String>,
}

impl Inline {
    fn literal(&mut self, text: &str) {
        self.plain.push_str(text);
        for ch in text.chars() {
            if ch == '\n' {
                self.markup.push_str("\\\n");
            } else {
                if ch.is_ascii_punctuation() {
                    self.markup.push('\\');
                }
                self.markup.push(ch);
            }
        }
    }

    fn code(&mut self, code: &str) {
        self.plain.push_str(code);
        let count = code
            .split(|ch| ch != '\x60')
            .map(str::len)
            .max()
            .unwrap_or(0)
            + 1;
        let delimiter = "\x60".repeat(count);
        self.markup.push_str(&delimiter);
        self.markup.push(' ');
        self.markup.push_str(code);
        self.markup.push(' ');
        self.markup.push_str(&delimiter);
    }

    fn start_link(&mut self, destination: &str) {
        self.link = (web_link(destination).is_some()
            && !destination.contains(['<', '>', '\\', '\u{e541}'])
            && !destination.chars().any(char::is_whitespace))
        .then(|| destination.to_owned());
        if self.link.is_some() {
            self.markup.push('[');
        }
    }

    fn end_link(&mut self) {
        if let Some(url) = self.link.take() {
            self.markup.push_str("](<");
            self.markup.push_str(url.as_str());
            self.markup.push_str(">)");
        }
    }
}

fn literal(text: &str) -> BodyBlock {
    BodyBlock {
        text: StyledText::from_plain_text(text),
        source: text.into(),
        ..BodyBlock::default()
    }
}

fn code_block<'a>(
    body: &str,
    events: &mut impl Iterator<Item = (Event<'a>, Range<usize>)>,
    range: Range<usize>,
    kind: CodeBlockKind<'_>,
    top_level: bool,
) -> BodyBlock {
    let mut display = String::new();
    let mut copy = String::new();
    let copy_start = body[range.clone()]
        .find('\n')
        .map_or(range.end, |newline| range.start + newline + 1);
    let mut copy_end = copy_start;
    let exact_slice = top_level && matches!(kind, CodeBlockKind::Fenced(_));
    for (event, source) in events.by_ref() {
        match event {
            Event::Text(text) => {
                display.push_str(&text);
                if exact_slice {
                    copy_end = copy_end.max(source.end);
                } else {
                    // The parser omits the CR byte from its separate LF event.
                    // Restore it without reintroducing the list/quote prefix.
                    if text.as_ref() == "\n"
                        && source
                            .start
                            .checked_sub(1)
                            .is_some_and(|prev| body.as_bytes()[prev] == b'\r')
                    {
                        copy.push('\r');
                    }
                    copy.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => break,
            _ => {}
        }
    }
    if exact_slice {
        if body[copy_end..range.end].trim().is_empty() {
            copy_end = range.end;
        }
        copy.push_str(&body[copy_start..copy_end]);
    }
    let language = match kind {
        CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or_default().into(),
        CodeBlockKind::Indented => Default::default(),
    };
    BodyBlock {
        code: true,
        language,
        copy_source: copy.into(),
        ..literal(display.strip_suffix('\n').unwrap_or(&display))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loose_lists_keep_their_number_across_nested_items_and_quotes() {
        let body = concat!(
            "3. First **bold**\n",
            "\n",
            "   Continued.\n",
            "\n",
            "   - Nested item\n",
            "\n",
            "   > Quoted **text**\n",
            "\n",
            "8. Next\n",
        );
        let result = blocks(body);
        let rows: Vec<_> = result
            .iter()
            .map(|block| (block.source.as_str(), block.list_depth, block.quote_depth))
            .collect();
        assert_eq!(
            rows,
            [
                ("3. First bold", 0, 0),
                ("Continued.", 0, 0),
                ("◦ Nested item", 1, 0),
                ("Quoted text", 0, 1),
                ("4. Next", 0, 0),
            ]
        );
        assert_eq!(
            result[0].text,
            StyledText::from_markdown("3\\. First **bold**").unwrap(),
        );
    }

    #[test]
    fn nested_quotes_and_indented_code_keep_literal_copy_bytes() {
        let body = concat!(
            "> **Quoted heading**\r\n",
            ">\r\n",
            "> > ~~~rust\r\n",
            "> > \tlet 日本語 = 1;  \r\n",
            "> > \r\n",
            "> > ~~~\r\n",
            "\r\n",
            "    x  \r\n",
            "     y\r\n",
        );
        let result = blocks(body);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].quote_depth, 1);
        assert_eq!(result[0].source.as_str(), "Quoted heading");
        assert_eq!(result[1].quote_depth, 2);
        assert!(result[1].code);
        assert_eq!(
            result[1].copy_source.as_str(),
            "\tlet 日本語 = 1;  \r\n\r\n"
        );
        assert_eq!(result[1].source.as_str(), "\tlet 日本語 = 1;  \n");
        assert_eq!(result[1].language.as_str(), "rust");
        assert!(result[2].code);
        assert_eq!(result[2].copy_source.as_str(), "x  \r\n y\r\n");
        assert_eq!(result[2].source.as_str(), "x  \n y");
    }

    #[test]
    fn wide_table_fallback_keeps_the_entire_literal_source() {
        let table = "| Name | Data |\n| :--- | ---: |\n| a\\|b | [file](file:///tmp/a) | Extra |";
        let result = blocks(&format!("> Note\n\n{table}\n\nAfter **table**"));
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].quote_depth, 1);
        assert_eq!(result[1].text, StyledText::from_plain_text(table));
        assert_eq!(result[2].source.as_str(), "After table");
    }

    #[test]
    fn unsafe_links_cannot_be_activated_and_html_is_visible() {
        let body = "> <u>shown</u> [file](file:///tmp/a) [login](https://user@example.org)";
        let result = blocks(body);
        assert_eq!(result[0].quote_depth, 1);
        assert_eq!(
            result[0].text,
            StyledText::from_plain_text("<u>shown</u> file login")
        );
    }

    #[test]
    fn large_or_deep_input_is_one_literal_selection_without_truncation() {
        for body in [
            "例".repeat(MAX_RICH_BYTES),
            "> row\n\n".repeat(MAX_BLOCKS + 4),
            format!("{}treasure", "> ".repeat(MAX_DEPTH + 1)),
        ] {
            let result = blocks(&body);
            assert_eq!(result.len(), 1);
            assert_eq!(result[0].source.as_str(), body);
        }
    }
}
