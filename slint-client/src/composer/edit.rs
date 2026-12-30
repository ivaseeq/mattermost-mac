use crate::{ComposerEdit, ComposerToken};

fn name_char(ch: char, marker: &str) -> bool {
    ch.is_alphanumeric()
        || matches!(ch, '_' | '-')
        || (marker == "@" && ch == '.')
        || (marker == ":" && ch == '+')
}

pub(super) fn token(text: &str, cursor: i32, anchor: i32) -> Option<ComposerToken> {
    if cursor != anchor {
        return None;
    }
    let cursor = usize::try_from(cursor).ok()?;
    let before = text.get(..cursor)?;
    let (start, trigger) = before
        .char_indices()
        .rev()
        .find(|(_, ch)| !ch.is_alphanumeric() && !matches!(ch, '.' | '-' | '_' | '+'))?;
    let marker = match trigger {
        '@' => "@",
        '~' => "~",
        ':' => ":",
        _ => return None,
    };
    let query = &text[start + 1..cursor];
    if query.len() > 100
        || !query.chars().all(|ch| name_char(ch, marker))
        || before[..start]
            .chars()
            .next_back()
            .is_some_and(|ch| !ch.is_whitespace() && !"([{«“‘\"'".contains(ch))
    {
        return None;
    }
    let after = &text[cursor..];
    let suffix_len = after
        .chars()
        .take_while(|&ch| name_char(ch, marker))
        .map(char::len_utf8)
        .sum::<usize>();
    let suffix = after[..suffix_len].trim_end_matches('.');
    let mut end = cursor + suffix.len();
    if marker == ":" && text[end..].starts_with(':') {
        end += 1;
    }
    Some(ComposerToken {
        marker: marker.into(),
        query: query.into(),
        start: start.try_into().ok()?,
        end: end.try_into().ok()?,
    })
}

pub(super) fn completion(
    text: &str,
    token: ComposerToken,
    value: &str,
    picker: bool,
) -> Option<ComposerEdit> {
    if value.is_empty() {
        return None;
    }
    let range = selection(text, token.start, token.end)?;
    let mut replacement = value.to_owned();
    if !picker && (range.end == text.len() || text[range.end..].starts_with(' ')) {
        replacement.push(' ');
    }
    let cursor = range.start + replacement.len();
    // Step past an existing space while preserving the rest of the paragraph.
    let end = if replacement.ends_with(' ') && text[range.end..].starts_with(' ') {
        range.end + 1
    } else {
        range.end
    };
    patch(range.start, end, replacement, cursor, cursor)
}

pub(super) fn format(text: &str, caret: i32, anchor: i32, action: &str) -> Option<ComposerEdit> {
    let range = selection(text, caret, anchor)?;
    let (start, end) = (range.start, range.end);
    let selected = &text[range];
    let (prefix, suffix) = match action {
        "bold" => ("**", "**"),
        "italic" => ("*", "*"),
        "strike" => ("~~", "~~"),
        "inline-code" if selected.contains('\n') => {
            return format(text, caret, anchor, "code-block");
        }
        "inline-code" => {
            let delimiter = code_delimiter(selected, 1);
            let pad = if selected.starts_with('`')
                || selected.ends_with('`')
                || selected.starts_with(' ')
                    && selected.ends_with(' ')
                    && !selected.trim().is_empty()
            {
                " "
            } else {
                ""
            };
            let body_start = start + delimiter.len() + pad.len();
            return patch(
                start,
                end,
                format!("{delimiter}{pad}{selected}{pad}{delimiter}"),
                body_start,
                body_start + selected.len(),
            );
        }
        "link" => {
            let replacement = format!("[{selected}](https://)");
            let (a, b) = if selected.is_empty() {
                (start + 1, start + 1)
            } else {
                (start + selected.len() + 3, start + replacement.len() - 1)
            };
            return patch(start, end, replacement, a, b);
        }
        "quote" | "bullet" | "numbered" => {
            let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
            let prefix = match action {
                "quote" => "> ",
                "bullet" => "- ",
                _ => "1. ",
            };
            let lines = &text[line_start..end];
            let mut replacement = String::new();
            for (index, line) in lines.split_inclusive('\n').enumerate() {
                if action == "numbered" {
                    replacement.push_str(&format!("{}. ", index + 1));
                } else {
                    replacement.push_str(prefix);
                }
                replacement.push_str(line);
            }
            if replacement.is_empty() {
                replacement.push_str(prefix);
            }
            let new_end = line_start + replacement.len();
            let new_start = if start == end {
                new_end
            } else {
                start + prefix.len()
            };
            return patch(line_start, end, replacement, new_start, new_end);
        }
        "code-block" => {
            let leading = if start == 0 || text[..start].ends_with('\n') {
                ""
            } else {
                "\n"
            };
            let trailing = if end == text.len() || text[end..].starts_with('\n') {
                ""
            } else {
                "\n"
            };
            let fence = code_delimiter(selected, 3);
            let separator = if selected.ends_with('\n') { "" } else { "\n" };
            let replacement = format!("{leading}{fence}\n{selected}{separator}{fence}{trailing}");
            let body_start = start + leading.len() + fence.len() + 1;
            return patch(
                start,
                end,
                replacement,
                body_start,
                body_start + selected.len(),
            );
        }
        _ => return None,
    };
    // Delimiters next to whitespace cannot open/close emphasis in Markdown.
    let body = selected.trim();
    let start = start + selected.len() - selected.trim_start().len();
    let end = start + body.len();
    patch(
        start,
        end,
        format!("{prefix}{body}{suffix}"),
        start + prefix.len(),
        end + prefix.len(),
    )
}

fn code_delimiter(text: &str, minimum: usize) -> String {
    let backticks = text.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(minimum.max(backticks + 1))
}

fn selection(text: &str, a: i32, b: i32) -> Option<std::ops::Range<usize>> {
    let range = usize::try_from(a.min(b)).ok()?..usize::try_from(a.max(b)).ok()?;
    text.get(range.clone())?;
    Some(range)
}

fn patch(
    start: usize,
    end: usize,
    replacement: String,
    anchor: usize,
    cursor: usize,
) -> Option<ComposerEdit> {
    Some(ComposerEdit {
        start: start.try_into().ok()?,
        end: end.try_into().ok()?,
        replacement: replacement.into(),
        anchor: anchor.try_into().ok()?,
        cursor: cursor.try_into().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(text: &str, edit: &ComposerEdit) -> String {
        format!(
            "{}{}{}",
            &text[..edit.start as usize],
            edit.replacement,
            &text[edit.end as usize..]
        )
    }

    #[test]
    fn replaces_at_utf8_caret_without_touching_adjacent_text() {
        let text = "👋 Привет (@alex.old.), hi @other";
        let caret = text.find(".old").unwrap() as i32;
        let found = token(text, caret, caret).unwrap();
        assert_eq!(found.query, "alex");
        let edit = completion(text, found, "@alex.new", false).unwrap();
        assert_eq!(apply(text, &edit), "👋 Привет (@alex.new.), hi @other");
        assert_eq!(edit.cursor as usize, "👋 Привет (@alex.new".len());
        assert!(token(text, 1, 1).is_none());
        assert!(token(text, caret, caret + 1).is_none());
    }

    #[test]
    fn skips_address_url_and_strikethrough_and_accepts_emoji_suffix() {
        for text in ["a@somewhere", "https://host/~abc", "~~abc", "12:30", ":+1:"] {
            assert!(
                token(text, text.len() as i32, text.len() as i32).is_none(),
                "{text}"
            );
        }
        let text = "A :roc: B";
        let found = token(text, 6, 6).unwrap();
        let edit = completion(text, found, "🚀", false).unwrap();
        assert_eq!(apply(text, &edit), "A 🚀 B");
        assert_eq!(edit.cursor as usize, "A 🚀 ".len());
    }

    #[test]
    fn formats_reversed_and_multiline_selections_in_place() {
        let text = "Hi 🧑‍💻!";
        let edit = format(text, 3, (text.len() - 1) as i32, "bold").unwrap();
        assert_eq!(apply(text, &edit), "Hi **🧑‍💻**!");
        assert_eq!(edit.anchor, 5);
        assert_eq!(edit.cursor as usize, "Hi **🧑‍💻".len());
        let edit = format("one\ntwo\nthree", 8, 0, "numbered").unwrap();
        assert_eq!(apply("one\ntwo\nthree", &edit), "1. one\n2. two\nthree");
        let edit = format("", 0, 0, "link").unwrap();
        assert_eq!(apply("", &edit), "[](https://)");
        assert_eq!(edit.cursor, 1);
    }
}
