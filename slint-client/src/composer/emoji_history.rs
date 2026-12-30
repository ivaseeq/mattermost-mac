use super::{LIMIT, emoji_choice, standard_emoji};
use crate::ComposerChoice;
use local_state::RECENT_EMOJI_LIMIT;
use unicode_segmentation::UnicodeSegmentation;

/// Keep only standard Unicode graphemes from the confirmed payload. Shortcodes
/// and newer edits to the same draft are outside this input.
pub(crate) fn delivered(text: &str) -> Vec<&'static str> {
    let mut recent = Vec::new();
    for glyph in text
        .graphemes(true)
        .rev()
        .filter_map(emojis::get)
        .map(emojis::Emoji::as_str)
    {
        if !recent.contains(&glyph) {
            recent.push(glyph);
            if recent.len() == RECENT_EMOJI_LIMIT {
                break;
            }
        }
    }
    recent
}

pub(crate) fn acknowledged_reaction(
    name: &str,
    added: bool,
    succeeded: bool,
) -> Option<&'static str> {
    if !added || !succeeded {
        return None;
    }
    // These are the built-ins already exposed by the reaction picker. Never
    // turn a user-entered custom name into an entry in the composer.
    match name {
        "+1" | "thumbsup" => Some("👍"),
        "heart" => Some("❤️"),
        "tada" => Some("🎉"),
        "eyes" => Some("👀"),
        "white_check_mark" => Some("✅"),
        _ => None,
    }
}

pub(super) fn picker(recent: &[String]) -> (Vec<ComposerChoice>, i32) {
    let mut choices = Vec::new();
    let mut glyphs = Vec::new();
    for emoji in recent.iter().filter_map(|glyph| emojis::get(glyph)) {
        if !glyphs.contains(&emoji.as_str()) {
            glyphs.push(emoji.as_str());
            choices.push(emoji_choice(emoji, emoji.shortcode()));
            if choices.len() == LIMIT {
                break;
            }
        }
    }
    let recent_count = choices.len() as i32;
    let slots = LIMIT - choices.len();
    choices.extend(
        standard_emoji("")
            .into_iter()
            .filter(|choice| !glyphs.contains(&choice.value.as_str()))
            .take(slots),
    );
    (choices, recent_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_delivery_uses_whole_standard_graphemes_once_and_no_shortcodes() {
        let body = "👍 🤷🏽‍♀️ :hidden-custom: 👍 👩‍💻 🚀 1️⃣";
        assert_eq!(delivered(body), ["1️⃣", "🚀", "👩‍💻", "👍", "🤷🏽‍♀️"]);
        assert!(delivered(":heart: \u{200d} plain").is_empty());
        assert_eq!(delivered("👍 👎 🎉 👀 ❤️ 🦀 🚀").len(), RECENT_EMOJI_LIMIT);
    }

    #[test]
    fn failed_removals_and_custom_names_never_count_as_reuse() {
        assert_eq!(acknowledged_reaction("heart", true, true), Some("❤️"));
        assert_eq!(acknowledged_reaction("thumbsup", true, true), Some("👍"));
        assert_eq!(acknowledged_reaction("heart", false, true), None);
        assert_eq!(acknowledged_reaction("heart", true, false), None);
        assert_eq!(acknowledged_reaction("hidden-custom", true, true), None);
    }

    #[test]
    fn composer_recents_precede_defaults_without_duplicate_glyphs() {
        let (choices, count) = picker(&["🚀".into(), "👍".into(), "👍".into(), ":hidden:".into()]);
        let glyphs: Vec<_> = choices.iter().map(|choice| choice.value.as_str()).collect();
        assert_eq!(count, 2);
        assert_eq!(&glyphs[..2], ["🚀", "👍"]);
        assert_eq!(glyphs.len(), LIMIT);
        assert_eq!(glyphs.iter().filter(|&&glyph| glyph == "👍").count(), 1);
    }
}
