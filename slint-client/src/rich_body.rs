use crate::{BodyBlock, PostLinks, Postroom};
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use slint::{ComponentHandle, ModelRc, StyledText, VecModel};
use url::Url;

pub(crate) fn format(body: &str) -> ModelRc<BodyBlock> {
    ModelRc::new(VecModel::from(blocks(body)))
}

fn blocks(body: &str) -> Vec<BodyBlock> {
    if !body.contains("```") && !body.contains("~~~") {
        return vec![prose(body)];
    }

    let mut blocks = Vec::new();
    let mut remaining = 0;
    let mut depth = 0;
    let mut events = Parser::new(body).into_offset_iter();
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) if depth == 0 => {
                let before = &body[remaining..range.start];
                if !before.trim().is_empty() {
                    blocks.push(prose(before));
                }
                let mut literal = String::new();
                for (event, range) in events.by_ref() {
                    match event {
                        Event::Text(text) => literal.push_str(&text),
                        Event::End(TagEnd::CodeBlock) => {
                            remaining = range.end;
                            break;
                        }
                        _ => {}
                    }
                }
                // The final line ending separates the content from the closing fence.
                let literal = literal.strip_suffix('\n').unwrap_or(&literal);
                blocks.push(BodyBlock {
                    text: StyledText::from_plain_text(literal),
                    source: literal.into(),
                    code: true,
                });
            }
            Event::Start(_) => depth += 1,
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
    if blocks.is_empty() || !body[remaining..].trim().is_empty() {
        blocks.push(prose(&body[remaining..]));
    }
    blocks
}

fn prose(source: &str) -> BodyBlock {
    // Slint accepts some HTML styling. Treat HTML as literal user text.
    let text = if source.contains('<')
        && Parser::new(source).any(|event| matches!(event, Event::Html(_) | Event::InlineHtml(_)))
    {
        StyledText::from_plain_text(source)
    } else {
        StyledText::from_markdown(source).unwrap_or_else(|_| StyledText::from_plain_text(source))
    };
    BodyBlock {
        text,
        source: source.into(),
        code: false,
    }
}

fn web_link(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

pub(crate) fn wire(ui: &Postroom) {
    let weak = ui.as_weak();
    ui.global::<PostLinks>().on_open(move |value| {
        let result = web_link(value.as_str())
            .ok_or("Only HTTP and HTTPS web links can be opened.")
            .and_then(|url| {
                webbrowser::open(url.as_str()).map_err(|_| "Could not open the default browser.")
            });
        if let Err(message) = result
            && let Some(ui) = weak.upgrade()
        {
            ui.set_error_text(message.into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_prose_and_preserves_fenced_code_literally() {
        let body = "Before **жирный** [web](https://example.org)\n\n````js\n    const x = `日本語`;\n    ```\n  <b>literal</b>\n\n````\n\nAfter *italic*";
        let blocks = blocks(body);
        assert_eq!(blocks.len(), 3);
        assert_eq!(
            blocks[0].text,
            StyledText::from_markdown("Before **жирный** [web](https://example.org)").unwrap()
        );
        let code = "    const x = `日本語`;\n    ```\n  <b>literal</b>\n";
        assert!(blocks[1].code);
        assert_eq!(blocks[1].source.as_str(), code);
        assert_eq!(blocks[1].text, StyledText::from_plain_text(code));
        assert_eq!(
            blocks[2].text,
            StyledText::from_markdown("After *italic*").unwrap()
        );
    }

    #[test]
    fn preserves_unsupported_syntax_and_inline_backticks_as_prose() {
        for body in [
            "<font size='200'>Hello</font>",
            "> Quote\n> ```\n> code\n> ```",
        ] {
            let block = &blocks(body)[0];
            assert!(!block.code);
            assert_eq!(block.text, StyledText::from_plain_text(body));
        }
        let blocks = blocks("Inline ````a `quoted` word````.\r\n\r\n~~~lang\r\n    x\r\n~~~");
        assert_eq!(blocks.len(), 2);
        assert!(!blocks[0].code);
        assert!(blocks[1].code);
        assert_eq!(blocks[1].source.as_str(), "    x");
    }

    #[test]
    fn opens_only_absolute_web_destinations_without_embedded_credentials() {
        assert!(web_link("https://example.org/team/path?q=one#two").is_some());
        for value in [
            "/relative",
            "file:///tmp/test",
            "custom:action",
            "https://user@example.org/",
        ] {
            assert!(web_link(value).is_none());
        }
    }
}
