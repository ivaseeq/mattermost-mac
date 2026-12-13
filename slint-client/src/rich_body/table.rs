use super::markdown::{Inline, literal};
use crate::{BodyBlock, MarkdownTableCell, MarkdownTableRow};
use pulldown_cmark::{Alignment, Event, Tag, TagEnd};
use slint::{ModelRc, StyledText, VecModel};
use std::ops::Range;

const MAX_SOURCE_BYTES: usize = 8 * 1024;
const MAX_COLUMNS: usize = 8;
const MAX_ROWS: usize = 24;
const MAX_CELLS: usize = 144;
const MAX_WORD_CHARS: usize = 24;

type TableEvent<'a> = (Event<'a>, Range<usize>);

pub(super) fn block<'a>(
    body: &str,
    range: Range<usize>,
    alignments: &[Alignment],
    events: &mut impl Iterator<Item = TableEvent<'a>>,
) -> BodyBlock {
    let source = body[range].trim_end_matches(['\r', '\n']);
    let mut inside = events.take_while(|(event, _)| *event != Event::End(TagEnd::Table));
    let structured =
        if source.len() <= MAX_SOURCE_BYTES && (1..=MAX_COLUMNS).contains(&alignments.len()) {
            grid(body, source, alignments, &mut inside)
        } else {
            None
        };
    // If a row fell back, consume the rest of this table before resuming prose.
    inside.for_each(drop);
    structured.unwrap_or_else(|| literal(source))
}

fn grid<'a>(
    body: &str,
    source: &str,
    alignments: &[Alignment],
    events: &mut impl Iterator<Item = TableEvent<'a>>,
) -> Option<BodyBlock> {
    let mut rows = Vec::new();
    let mut text = String::new();
    let mut longest_word = 0;
    while let Some((event, range)) = events.next() {
        let end = match event {
            Event::Start(Tag::TableHead) if rows.is_empty() => TagEnd::TableHead,
            Event::Start(Tag::TableRow) if !rows.is_empty() => TagEnd::TableRow,
            _ => return None,
        };
        if rows.len() == MAX_ROWS || (rows.len() + 1) * alignments.len() > MAX_CELLS {
            return None;
        }
        let cells = read_row(body, range, end, alignments, events)?;
        longest_word = longest_word.max(
            cells
                .iter()
                .flat_map(|cell| cell.source.as_str().split_whitespace())
                .map(|word| word.chars().count())
                .max()
                .unwrap_or(0),
        );
        if longest_word > MAX_WORD_CHARS {
            return None;
        }
        append_copy_row(&mut text, &cells);
        if rows.is_empty() {
            for alignment in alignments {
                text.push_str(match alignment {
                    Alignment::Left => "| :--- ",
                    Alignment::Center => "| :---: ",
                    Alignment::Right => "| ---: ",
                    Alignment::None => "| --- ",
                });
            }
            text.push_str("|\n");
        }
        rows.push(MarkdownTableRow {
            cells: ModelRc::new(VecModel::from(cells)),
        });
    }
    if rows.is_empty() {
        return None;
    }
    Some(BodyBlock {
        table_rows: ModelRc::new(VecModel::from(rows)),
        table_word_chars: longest_word as i32,
        text: StyledText::from_plain_text(text.trim_end_matches('\n')),
        source: source.into(),
        ..BodyBlock::default()
    })
}

fn read_row<'a>(
    body: &str,
    range: Range<usize>,
    end: TagEnd,
    alignments: &[Alignment],
    events: &mut impl Iterator<Item = TableEvent<'a>>,
) -> Option<Vec<MarkdownTableCell>> {
    let mut cells = Vec::with_capacity(alignments.len());
    let mut last_cell_end = range.start;
    for alignment in alignments {
        let (Event::Start(Tag::TableCell), cell_range) = events.next()? else {
            return None;
        };
        last_cell_end = cell_range.end;
        let cell = read_cell(events)?;
        cells.push(MarkdownTableCell {
            text: cell.styled(),
            source: cell.plain.into(),
            alignment: match alignment {
                Alignment::Center => 1,
                Alignment::Right => 2,
                Alignment::None | Alignment::Left => 0,
            },
        });
    }
    if events.next()?.0 != Event::End(end) {
        return None;
    }
    // Pulldown keeps the full row range but stops emitting cells once it
    // reaches the header's width. A single closing pipe is optional.
    match body.get(last_cell_end..range.end)?.trim() {
        "" | "|" => Some(cells),
        _ => None,
    }
}

fn read_cell<'a>(events: &mut impl Iterator<Item = TableEvent<'a>>) -> Option<Inline> {
    let mut cell = Inline::default();
    for (event, _) in events {
        if event == Event::End(TagEnd::TableCell) {
            return (!cell.plain.contains(['\n', '\r'])).then_some(cell);
        }
        cell.append(event)?;
    }
    None
}

fn append_copy_row(text: &mut String, cells: &[MarkdownTableCell]) {
    for cell in cells {
        text.push_str("| ");
        for ch in cell.source.chars() {
            if matches!(ch, '\\' | '|') {
                text.push('\\');
            }
            text.push(ch);
        }
        text.push(' ');
    }
    text.push_str("|\n");
}

#[cfg(test)]
mod tests {
    use crate::rich_body::{format, plain_text};
    use slint::{Model, StyledText};

    #[test]
    fn markdown_table_keeps_alignment_styles_escaped_pipes_and_only_safe_links() {
        let source = concat!(
            "| **Имя** | Центр | Right |\n",
            "| :--- | :---: | ---: |\n",
            "| a\\|b | \x60λ\\|z\x60 | [公開](https://example.org/x) |\n",
            "| *عربي* | <u>标签</u> | [local](file:///tmp/a) |",
        );
        let model = format(source);
        let table = model.row_data(0).unwrap();
        assert_eq!(table.source, source);
        assert_eq!(table.table_rows.row_count(), 3);
        let header = table.table_rows.row_data(0).unwrap().cells;
        assert_eq!(
            header.iter().map(|cell| cell.alignment).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(
            header.row_data(0).unwrap().text,
            StyledText::from_markdown("**Имя**").unwrap()
        );
        let data = table.table_rows.row_data(1).unwrap().cells;
        assert_eq!(data.row_data(0).unwrap().source, "a|b");
        assert_eq!(
            data.row_data(1).unwrap().text,
            StyledText::from_markdown("\x60λ|z\x60").unwrap()
        );
        assert_eq!(
            data.row_data(2).unwrap().text,
            StyledText::from_markdown("[公開](https://example.org/x)").unwrap()
        );
        let data = table.table_rows.row_data(2).unwrap().cells;
        assert_eq!(
            data.row_data(1).unwrap().text,
            StyledText::from_plain_text("<u>标签</u>")
        );
        assert_eq!(
            data.row_data(2).unwrap().text,
            StyledText::from_plain_text("local")
        );
        assert_eq!(
            plain_text(&model).as_str(),
            concat!(
                "| Имя | Центр | Right |\n",
                "| :--- | :---: | ---: |\n",
                "| a\\|b | λ\\|z | 公開 |\n",
                "| عربي | <u>标签</u> | local |",
            )
        );
    }

    #[test]
    fn markdown_table_fallback_does_not_drop_extra_cells_or_truncate_large_inputs() {
        for source in [
            "| A | B |\n| --- | --- |\n| first | second | excess |".to_owned(),
            "| A | B |\n| --- | --- |\n| first | second ||".to_owned(),
            format!(
                "| A | B |\n| --- | --- |\n{}",
                "| first | second |\n".repeat(super::MAX_ROWS)
            ),
            format!(
                "| A | B |\n| --- | --- |\n| {} | second |",
                "x".repeat(super::MAX_WORD_CHARS + 1)
            ),
        ] {
            let model = format(&source);
            let table = model.row_data(0).unwrap();
            assert_eq!(table.table_rows.row_count(), 0, "{source}");
            assert_eq!(plain_text(&model).as_str(), source.trim_end_matches('\n'));
        }
    }

    #[test]
    fn markdown_table_pads_short_rows_and_leaves_fenced_copy_unchanged() {
        let body = "| A | B |\n| --- | --- |\n| one |\n\n~~~rust\r\n\t let α = 1;  \r\n~~~";
        let blocks = format(body);
        let table = blocks.row_data(0).unwrap();
        let cells = table.table_rows.row_data(1).unwrap().cells;
        assert_eq!(cells.row_count(), 2);
        assert_eq!(cells.row_data(0).unwrap().source, "one");
        assert!(cells.row_data(1).unwrap().source.is_empty());
        let code = blocks.row_data(1).unwrap();
        assert!(code.code);
        assert_eq!(code.copy_source, "\t let α = 1;  \r\n");
        assert_eq!(code.table_rows.row_count(), 0);
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered table controls"]
    fn markdown_table_fits_or_scrolls_without_widening_the_post() {
        use crate::{AppearanceSettings, PostLinks, PostRow, Postroom};
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use i_slint_core::with_existing_context;
        use slint::{
            ComponentHandle, ModelRc, SharedString, VecModel,
            platform::{Clipboard, Key, PointerEventButton, WindowEvent},
        };
        use std::{cell::RefCell, rc::Rc, time::Duration};

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let body = concat!(
            "| Name | Value | Third | Four | Five | Last |\n",
            "| :---: | --- | --- | --- | --- | ---: |\n",
            "| [公開](https://example.org/x) | слово | λ | عربي | 5 | 尾 |",
        );
        for (width, reply) in [(1320, false), (640, true), (1180, true)] {
            let ui = Postroom::new().unwrap();
            let appearance = ui.global::<AppearanceSettings>();
            appearance.set_theme(if reply { "dark" } else { "light" }.into());
            appearance.set_message_size("large".into());
            ui.window().set_size(slint::PhysicalSize::new(width, 700));
            ui.show().unwrap();
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            ui.set_signed_in(true);
            ui.set_selected_room("fixture-room".into());
            let post = PostRow {
                id: "fixture-post".into(),
                author: "Fixture author".into(),
                body: body.into(),
                formatted: format(body),
                ..Default::default()
            };
            let posts = ModelRc::new(VecModel::from(vec![post]));
            if reply {
                ui.set_thread_root("fixture-parent".into());
                ui.set_replies(posts);
            } else {
                ui.set_posts(posts);
            }
            let opened = Rc::new(RefCell::new(Vec::new()));
            let observed = opened.clone();
            ui.global::<PostLinks>()
                .on_open(move |url| observed.borrow_mut().push(url));

            let settle = || {
                for _ in 0..6 {
                    mock_elapsed_time(Duration::from_millis(35));
                }
            };
            let item = |label: &str| {
                ElementHandle::find_by_accessible_label(&ui, label)
                    .next()
                    .unwrap_or_else(|| panic!("missing {label} at width {width}"))
            };
            let down =
                |text: SharedString| ui.window().dispatch_event(WindowEvent::KeyPressed { text });
            let up = |text: SharedString| {
                ui.window()
                    .dispatch_event(WindowEvent::KeyReleased { text })
            };
            let press = |text: SharedString| {
                down(text.clone());
                up(text);
                settle();
            };
            settle();

            let table = item("Markdown table");
            assert_eq!(table.accessible_role(), Some(AccessibleRole::Table));
            let right = table.absolute_position().x + table.size().width;
            assert!(right <= width as f32 + 1.);
            let first = item("Name");
            let start = first.absolute_position().x;
            let last_fits = || {
                ElementHandle::find_by_accessible_label(&ui, "Last")
                    .any(|cell| cell.absolute_position().x + cell.size().width <= right + 1.)
            };
            if reply {
                assert!(
                    !last_fits(),
                    "table should overflow in the thread at {width}"
                );
            } else {
                assert!(last_fits());
            }

            item("公開").mock_single_click(PointerEventButton::Left);
            settle();
            assert_eq!(opened.borrow().as_slice(), ["https://example.org/x"]);

            item("Name").mock_single_click(PointerEventButton::Left);
            down(Key::Control.into());
            press("a".into());
            press("c".into());
            up(Key::Control.into());
            let copied = with_existing_context(|context| {
                context
                    .platform()
                    .clipboard_text(Clipboard::DefaultClipboard)
            })
            .unwrap();
            assert_eq!(copied.as_deref(), Some("Name"));

            if reply {
                // The testing backend excludes fully clipped cells from AX
                // queries. Keep the initial header handle during the scroll.
                for _ in 0..32 {
                    press(Key::Tab.into());
                    if i_slint_core::window::WindowInner::from_pub(ui.window())
                        .focus_item
                        .borrow()
                        .upgrade()
                        .and_then(|item| {
                            item.accessible_string_property(
                                i_slint_core::accessibility::AccessibleStringProperty::Label,
                            )
                        })
                        .is_some_and(|label| label == "Markdown table")
                    {
                        break;
                    }
                }
                press(Key::RightArrow.into());
                assert!(first.absolute_position().x < start, "Right at {width}");
                press(Key::End.into());
                assert!(last_fits(), "End at {width}");
                press(Key::Home.into());
                assert!((item("Name").absolute_position().x - start).abs() <= 1.);
                assert!(!last_fits());
            }
        }
    }
}
