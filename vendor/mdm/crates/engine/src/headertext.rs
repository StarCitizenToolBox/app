//! Text that came from outside (a browser, a site, a person, a saved list) as a header's value.

use reqwest::header::{HeaderValue, InvalidHeaderValue};

/// `text` as a header's value, its UTF-8 bytes as they are: browsers and sites use letters beyond
/// ASCII in cookies, addresses and names, and a server expects back what it sent. A control
/// character (a line break, which would start another header) is refused; a tab isn't.
///
/// `HeaderValue::from_str`, `try_from` and `parse` refuse those letters from http 1.6.0 on: they
/// are for values MDM writes itself (a range, a date).
pub fn header_value(text: &str) -> Result<HeaderValue, InvalidHeaderValue> {
    HeaderValue::from_bytes(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character but the control ones, alone and among others: kept byte for byte.
    #[test]
    fn every_character_but_control_ones_is_kept() {
        for c in (0..=0x2fff)
            .chain(0x1f300..=0x1f6ff)
            .filter_map(char::from_u32)
        {
            let text = format!("a{c}b");
            let made = header_value(&text);
            if c != '\t' && c.is_ascii_control() {
                assert!(made.is_err(), "{c:?} is refused");
            } else {
                let made = made.unwrap_or_else(|e| panic!("{c:?}: {e}"));
                assert_eq!(made.as_bytes(), text.as_bytes(), "{c:?}");
            }
        }
    }
}
