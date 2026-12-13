use crate::{BodyBlock, PostLinks, Postroom};
use i_slint_core::with_existing_context;
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use slint::{ComponentHandle, ModelRc, StyledText, VecModel, platform::Clipboard};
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
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) if depth == 0 => {
                let before = &body[remaining..range.start];
                if !before.trim().is_empty() {
                    blocks.push(prose(before));
                }
                let block_end = range.end;
                let copy_start = body[range.clone()]
                    .find('\n')
                    .map_or(block_end, |newline| range.start + newline + 1);
                let mut copy_end = copy_start;
                let mut literal = String::new();
                for (event, range) in events.by_ref() {
                    match event {
                        Event::Text(text) => {
                            literal.push_str(&text);
                            copy_end = copy_end.max(range.end);
                        }
                        Event::End(TagEnd::CodeBlock) => {
                            remaining = range.end;
                            break;
                        }
                        _ => {}
                    }
                }
                // Use original offsets for the clipboard. The displayed Markdown
                // literal can normalize line endings and remove fence indentation.
                if body[copy_end..block_end].trim().is_empty() {
                    copy_end = block_end;
                }
                // The final line ending separates the content from the closing fence.
                let literal = literal.strip_suffix('\n').unwrap_or(&literal);
                blocks.push(BodyBlock {
                    text: StyledText::from_plain_text(literal),
                    source: literal.into(),
                    code: true,
                    copy_source: body[copy_start..copy_end].into(),
                    language: info.split_whitespace().next().unwrap_or_default().into(),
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
        ..BodyBlock::default()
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
    ui.global::<PostLinks>()
        .on_copy_code(|code| copy_code(code.as_str()));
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

fn copy_code(code: &str) -> bool {
    !code.is_empty()
        && with_existing_context(|context| {
            let platform = context.platform();
            // Slint's clipboard write has no return status. Compare the
            // immediate readback without retaining the clipboard contents.
            platform.set_clipboard_text(code, Clipboard::DefaultClipboard);
            platform
                .clipboard_text(Clipboard::DefaultClipboard)
                .as_deref()
                == Some(code)
        })
        .unwrap_or(false)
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
        assert_eq!(blocks[1].language.as_str(), "js");
        assert_eq!(blocks[1].text, StyledText::from_plain_text(code));
        assert_eq!(
            blocks[2].text,
            StyledText::from_markdown("After *italic*").unwrap()
        );
    }

    #[test]
    fn fenced_copy_uses_exact_source_without_fences_or_info_string() {
        for (markdown, expected, language) in [
            (
                "Before\r\n\r\n  ~~~rust extra\r\n\t  日本語  \r\n  \r\n  ~~~ \r\n\r\nMore",
                "\t  日本語  \r\n  \r\n",
                "rust",
            ),
            (
                "````txt\n  ```\n  literal  \n````",
                "  ```\n  literal  \n",
                "txt",
            ),
            ("  ```\n  only line\n  ", "  only line\n  ", ""),
            ("```txt\n```", "", "txt"),
            ("```txt", "", "txt"),
        ] {
            let blocks = blocks(markdown);
            let code = blocks.iter().find(|block| block.code).unwrap();
            assert_eq!(code.copy_source.as_str(), expected);
            assert_eq!(code.language.as_str(), language);
            assert!(
                blocks
                    .iter()
                    .filter(|block| !block.code)
                    .all(|block| block.copy_source.is_empty())
            );
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered code block controls"]
    fn copy_code_button_uses_the_test_clipboard_and_reports_refusal() {
        use crate::{AppearanceSettings, PostRow};
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::{PointerEventButton, WindowEvent};
        use std::time::Duration;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        wire(&ui);
        ui.window().set_size(slint::PhysicalSize::new(720, 690));
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_signed_in(true);
        ui.set_selected_room("fixture-room".into());
        let body = "```rust\r\n\tlet 名前 = 1;  \r\n\r\n```\r\n";
        let code = "\tlet 名前 = 1;  \r\n\r\n";
        ui.set_posts(ModelRc::new(VecModel::from(vec![PostRow {
            id: "fixture-post".into(),
            author: "Fixture".into(),
            body: body.into(),
            formatted: format(body),
            ..PostRow::default()
        }])));
        let settle = || {
            for _ in 0..4 {
                mock_elapsed_time(Duration::from_millis(32));
            }
        };
        let button = || {
            ElementHandle::find_by_accessible_label(&ui, "Copy code")
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .expect("visible Copy code button")
        };
        let notice = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .any(|item| item.accessible_role() == Some(AccessibleRole::Text))
        };
        let appearance = ui.global::<AppearanceSettings>();
        for density in ["comfortable", "compact"] {
            for size in ["small", "default", "large"] {
                appearance.set_density(density.into());
                appearance.set_message_size(size.into());
                settle();
                assert!(button().size().height >= 24.0);
            }
        }
        button().mock_single_click(PointerEventButton::Left);
        settle();
        let clipboard = || {
            with_existing_context(|context| {
                context
                    .platform()
                    .clipboard_text(Clipboard::DefaultClipboard)
            })
            .unwrap()
        };
        assert_eq!(clipboard().as_deref(), Some(code));
        assert!(notice("Code copied"));

        ui.global::<PostLinks>().on_copy_code(move |payload| {
            assert_eq!(payload.as_str(), code);
            false
        });
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: "\n".into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: "\n".into() });
        settle();
        assert!(notice("Could not copy code"));
        assert_eq!(clipboard().as_deref(), Some(code));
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
