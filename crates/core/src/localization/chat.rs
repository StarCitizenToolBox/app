//! Text for the game's chat, which takes no input method. The community's has
//! a key in global.ini for each character: `@IH` is shown as `你` to everybody
//! who has it installed.

use std::collections::HashMap;
use unicode_segmentation::UnicodeSegmentation;

/// How the chat is told that codes follow.
const PREFIX: &str = "[zh] ";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Encoded {
    /// To be pasted into the chat; empty when there is nothing to send.
    pub text: String,
    /// Characters without a code, each once. They are spaces in `text`.
    pub unsupported: Vec<String>,
}

/// `codes` is by character, from
/// [`Installation::input_method_codes`](super::Installation::input_method_codes).
pub fn encode(text: &str, codes: &HashMap<String, String>) -> Encoded {
    let (mut out, mut unsupported) = (String::new(), Vec::new());
    // A code goes on until the next space or `@`: what follows one is set
    // apart, and so is the first code after plain text.
    let mut apart = false;
    for c in text.graphemes(true) {
        if c.chars().all(|c| c.is_ascii_graphic()) {
            if apart {
                out.push(' ');
            }
            out.push_str(c);
            apart = false;
            continue;
        }
        match codes.get(c.trim()).filter(|_| !c.is_ascii()) {
            Some(code) => {
                out.push_str(if apart { "@" } else { " @" });
                out.push_str(code);
            }
            None => {
                out.push(' ');
                if !c.trim().is_empty() && !unsupported.iter().any(|other| other == c) {
                    unsupported.push(c.to_owned());
                }
            }
        }
        apart = true;
    }
    let text = if out.trim().is_empty() { String::new() } else { format!("{PREFIX}{out}") };
    Encoded { text, unsupported }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(text: &str) -> Encoded {
        let codes = [("你", "IH"), ("好", "E8"), ("，", "1P8"), ("。", "1P9")];
        encode(text, &codes.map(|(c, code)| (c.to_owned(), code.to_owned())).into())
    }

    /// The same as the Flutter app makes of them: see
    /// `test/input_method_encoder_test.dart` in the branch `legacy`.
    #[test]
    fn characters_become_codes() {
        for (text, chat) in [
            ("你好", "[zh]  @IH@E8"),
            ("hi你好", "[zh] hi @IH@E8"),
            ("你好hi", "[zh]  @IH@E8 hi"),
            ("你好!", "[zh]  @IH@E8 !"),
            ("你好，好。", "[zh]  @IH@E8@1P8@E8@1P9"),
            ("o7", "[zh] o7"),
            ("go to", "[zh] go  to"),
            ("你\r\n好", "[zh]  @IH @E8"),
        ] {
            assert_eq!(encoded(text), Encoded { text: chat.into(), unsupported: vec![] }, "{text}");
        }
    }

    #[test]
    fn what_has_no_code_is_a_space_and_told() {
        let Encoded { text, unsupported } = encoded("你😀好·😀");
        assert_eq!((text.as_str(), unsupported), ("[zh]  @IH @E8  ", vec!["😀".to_owned(), "·".to_owned()]));
        // One character to the player, five to the computer.
        let Encoded { text, unsupported } = encoded("好👨‍👩‍👧好");
        assert_eq!((text.as_str(), unsupported), ("[zh]  @E8 @E8", vec!["👨‍👩‍👧".to_owned()]));
    }

    #[test]
    fn nothing_to_send_is_empty() {
        for text in ["", "   ", "\n", "　"] {
            assert_eq!(encoded(text), Encoded::default(), "{text:?}");
        }
        assert_eq!(encoded("😀").text, "");
    }
}
