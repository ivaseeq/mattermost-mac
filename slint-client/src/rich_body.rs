use crate::{PostLinks, Postroom};
use slint::{ComponentHandle, StyledText};
use url::Url;

/// Slint supports a subset of CommonMark. Preserve the original text if it can't
/// represent a post, including markup that could override the user's text style.
pub(crate) fn format(body: &str) -> StyledText {
    if body.contains('<') {
        return StyledText::from_plain_text(body);
    }
    StyledText::from_markdown(body).unwrap_or_else(|_| StyledText::from_plain_text(body))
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
    fn keeps_unsupported_content_readable() {
        let code = "```rust\nfn main() {}\n```";
        assert_eq!(format(code), StyledText::from_plain_text(code));
        let html = "<font size='200'>Hello</font>";
        assert_eq!(format(html), StyledText::from_plain_text(html));
        assert_ne!(
            format("**Hello**"),
            StyledText::from_plain_text("**Hello**")
        );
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
