//! Turning the game's service on with lines in its `user.cfg`, as the SDK
//! describes it.

const ENABLED: &str = "server.game.telemetry.enabled";
const PASSPHRASE: &str = "server.game.telemetry.passphrase";
/// The game only then lets a tool press something.
const ACTIONS: &str = "server.game.telemetry.trigger.actions.enabled";

/// A line's name and value, without quotes and comments.
fn setting(line: &str) -> Option<(&str, &str)> {
    let line = line.trim().trim_start_matches('\u{feff}');
    let (name, value) = line.split_once('=').filter(|_| !line.starts_with(['-', ';', '/']))?;
    Some((name.trim(), value.trim().trim_matches('"')))
}

/// The passphrase a `user.cfg` gives the game, when it also turns the service on.
pub fn passphrase_in(config: &str) -> Option<String> {
    let last = |wanted: &str| {
        let mut found = config.lines().filter_map(setting).filter(|(name, _)| name.eq_ignore_ascii_case(wanted));
        found.next_back().map(|(_, value)| value)
    };
    last(PASSPHRASE).filter(|value| !value.is_empty() && last(ENABLED) == Some("1")).map(Into::into)
}

/// Whether a `user.cfg` lets tools press something in the game.
pub fn allows_actions(config: &str) -> bool {
    let mut all = config.lines().filter_map(setting).filter(|(name, _)| name.eq_ignore_ascii_case(ACTIONS));
    all.next_back().is_some_and(|(_, value)| value == "1")
}

/// Before our own lines: what the player wrote about it stays above, and counts
/// again when ours are taken out.
const TELEMETRY: &str = "; SCToolBox: telemetry";
const TOUCH: &str = "; SCToolBox: actions";

/// The same file without what [`with_telemetry`] and [`with_actions`] added.
pub fn without_telemetry(config: &str) -> String {
    without(&without_actions(config), TELEMETRY, &[ENABLED, PASSPHRASE])
}

/// The same file without what [`with_actions`] added.
pub fn without_actions(config: &str) -> String {
    without(config, TOUCH, &[ACTIONS])
}

fn without(config: &str, mark: &str, names: &[&str]) -> String {
    let mut ours = false;
    let others = |line: &&str| {
        let marked = line.trim() == mark;
        ours = marked || ours && setting(line).is_some_and(|(name, _)| names.contains(&name));
        !ours
    };
    config.split_inclusive('\n').filter(others).collect()
}

/// The last line about a thing counts, so ours go to the end.
fn with(config: &str, mark: &str, values: &[(&str, &str)]) -> String {
    let names: Vec<_> = values.iter().map(|(name, _)| *name).collect();
    let mut text = without(config, mark, &names);
    let end = if text.contains("\r\n") || text.is_empty() { "\r\n" } else { "\n" };
    if !text.is_empty() && !text.ends_with('\n') {
        text += end;
    }
    let lines = values.iter().map(|(name, value)| format!("{name} = {value}"));
    std::iter::once(mark.to_owned()).chain(lines).for_each(|line| text.extend([&line, end]));
    text
}

/// The same file with the service turned on. All other lines stay as they are.
pub fn with_telemetry(config: &str, passphrase: &str) -> String {
    with(config, TELEMETRY, &[(ENABLED, "1"), (PASSPHRASE, passphrase)])
}

/// The same file, with which tools may press something in the game.
pub fn with_actions(config: &str) -> String {
    with(config, TOUCH, &[(ACTIONS, "1")])
}

/// Letters and digits nobody confuses, as many as no one guesses.
pub fn new_passphrase() -> Result<String, String> {
    const LETTERS: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz23456789X";
    let mut bytes = [0_u8; 24];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| char::from(LETTERS[usize::from(byte % 32)])).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_it_on_and_keeps_the_rest() {
        let before = "g_language = chinese_(simplified)\r\n; server.game.telemetry.enabled = 1\r\nSERVER.game.telemetry.enabled=0\r\nr_x = 1";
        assert_eq!(passphrase_in(before), None);
        let after = with_telemetry(before, "abc");
        let ours = "\r\n; SCToolBox: telemetry\r\n\
             server.game.telemetry.enabled = 1\r\nserver.game.telemetry.passphrase = abc\r\n";
        assert_eq!(after, format!("{before}{ours}"));
        assert_eq!(passphrase_in(&after).as_deref(), Some("abc"));
        assert_eq!(with_telemetry(&after, "abc"), after);
        assert_eq!(without_telemetry(&after), format!("{before}\r\n"));
        assert_eq!(
            passphrase_in("server.game.telemetry.passphrase = \"a b\"\nserver.game.telemetry.enabled = 1").as_deref(),
            Some("a b")
        );
        assert_eq!(passphrase_in("server.game.telemetry.passphrase = ab"), None);
    }

    #[test]
    fn what_the_player_set_up_is_back_after_it() {
        let own = format!("{ENABLED} = 1\n{PASSPHRASE} = own\n{ACTIONS} = 1\nr_x = 1\n");
        let ours = with_actions(&with_telemetry(&own, "abc"));
        assert_eq!(passphrase_in(&ours).as_deref(), Some("abc"));
        // Lines that came after ours are not ours.
        let more = format!("{ours}{PASSPHRASE} = later\nr_y = 2\n");
        assert_eq!(without_telemetry(&ours), own);
        assert_eq!(
            without_telemetry(&format!("{ours}r_y = 2\n{PASSPHRASE} = later\n")),
            format!("{own}r_y = 2\n{PASSPHRASE} = later\n")
        );
        assert!(passphrase_in(&more).is_some_and(|last| last == "later"));
        assert_eq!(without_telemetry(&own), own);
    }

    #[test]
    fn actions_have_a_line_of_their_own() {
        let before = with_telemetry("r_x = 1\n", "abc");
        assert!(!allows_actions(&before) && !before.contains("actions"));
        let after = with_actions(&before);
        assert_eq!(after, format!("{before}{TOUCH}\n{ACTIONS} = 1\n"));
        assert!(allows_actions(&after) && !allows_actions(&format!("{after}{ACTIONS} = 0")));
        assert_eq!(with_actions(&after), after);
        // Telemetry set up once more leaves it as it is.
        assert!(allows_actions(&with_telemetry(&after, "new")));
        assert_eq!(without_actions(&after), before);
        assert_eq!(without_telemetry(&after), "r_x = 1\n");
    }

    #[test]
    fn passphrases_differ_and_are_valid() {
        let (one, other) = (new_passphrase().unwrap(), new_passphrase().unwrap());
        assert_ne!(one, other);
        assert!(crate::is_passphrase(&one));
    }
}
