//! The game's `system.cfg` and `USER.cfg`: `key=value` lines. Only the lines
//! about the language are touched.

use super::version::Language;

const LANGUAGES: &str = "sys_languages";
const TEXT: &str = "g_language";
const AUDIO: &str = "g_languageAudio";

fn setting(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    // Notepad may put a byte order mark before the first one.
    Some((key.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}'), value.trim().trim_matches('"')))
}

fn is(line: &str, keys: &[&str]) -> bool {
    setting(line).is_some_and(|(key, _)| keys.iter().any(|k| k.eq_ignore_ascii_case(key)))
}

/// The last one counts, as in the game.
fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().rev().filter(|line| is(line, &[key])).find_map(setting).map(|(_, value)| value)
}

/// Whether the game shows `language`.
pub(super) fn is_enabled(system: &str, language: Language) -> bool {
    let set = |key, wanted: &str| value(system, key).is_some_and(|v| v.eq_ignore_ascii_case(wanted));
    set(LANGUAGES, language.id()) && set(TEXT, language.id()) && set(AUDIO, "english")
}

/// Whether the game is set to another one than `language`.
pub(super) fn shows_other(system: &str, language: Language) -> bool {
    value(system, TEXT).is_some_and(|id| !id.eq_ignore_ascii_case(language.id()))
}

/// system.cfg with the language set, or back to the game's own.
pub(super) fn with_language(system: &str, language: Option<Language>) -> String {
    let mut text = without(system, &[LANGUAGES, TEXT, AUDIO]);
    if let Some(language) = language {
        let id = language.id();
        text.push_str(&format!("{LANGUAGES}={id}\n{TEXT}={id}\n{AUDIO}=english\n"));
    }
    text
}

/// USER.cfg goes over system.cfg: whether it asks for something else than
/// `language`.
pub(super) fn overrides(user: &str, language: Language) -> bool {
    let other = |key, wanted: &str| value(user, key).is_some_and(|v| !v.eq_ignore_ascii_case(wanted));
    other(TEXT, language.id()) || other(AUDIO, "english")
}

/// USER.cfg without its language.
pub(super) fn without_language(user: &str) -> String {
    without(user, &[TEXT, AUDIO])
}

fn without(text: &str, keys: &[&str]) -> String {
    text.lines().filter(|line| !is(line, keys)).flat_map(|line| [line, "\n"]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZH: Language = Language::Simplified;

    #[test]
    fn turning_it_on_and_off_leaves_the_rest_alone() {
        let before = "sys_spec = 4\r\nr_title = Star Citizen\n; g_language=english\n";
        let on = with_language(before, Some(ZH));
        assert!(is_enabled(&on, ZH));
        assert!(!is_enabled(&on, Language::Traditional));
        let kept = "sys_spec = 4\nr_title = Star Citizen\n; g_language=english\n";
        assert_eq!(
            on,
            format!(
                "{kept}sys_languages=chinese_(simplified)\ng_language=chinese_(simplified)\ng_languageAudio=english\n"
            )
        );
        assert_eq!(with_language(&on, Some(ZH)), on);
        assert_eq!(with_language(&on, None), kept);
    }

    #[test]
    fn another_language_and_audio_are_replaced() {
        let text = with_language("g_language=french\ng_languageAudio=french\nsys_languages=french", Some(ZH));
        assert!(is_enabled(&text, ZH));
        assert!(!text.contains("french"));
        // As the old app wrote it, with spaces and quotes.
        let spaced =
            "sys_languages = \"chinese_(simplified)\"\ng_language= chinese_(simplified)\ng_languageaudio=English";
        assert!(is_enabled(spaced, ZH));
        assert!(!is_enabled("", ZH));
        assert!(!is_enabled("g_language=chinese_(simplified)\n", ZH));
    }

    #[test]
    fn user_cfg_only_matters_when_it_disagrees() {
        assert!(!overrides("g_language = chinese_(simplified)\nr_width=1920", ZH));
        assert!(!overrides("r_width=1920\n", ZH));
        assert!(overrides("g_language=english", ZH));
        assert!(overrides("g_languageAudio=german", ZH));
        assert_eq!(without_language("a=1\n g_language=english\ng_languageAudio=x\nb=2\n"), "a=1\nb=2\n");
    }
}
