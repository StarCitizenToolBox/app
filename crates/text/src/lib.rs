//! Texts of files that are written back.

/// Where the bytes that are no UTF-8 go in [`decode_all`]'s text: the end of the
/// last private plane, which no file has.
const ODD: u32 = 0x10_FF00;

/// The text of a file that is written back, with nothing lost: in a player's own
/// settings there may be notes in GBK. Only [`encode_all`] makes the file again.
pub fn decode_all(bytes: &[u8]) -> String {
    let odd = |byte: &u8| char::from_u32(ODD + u32::from(*byte)).unwrap_or(char::REPLACEMENT_CHARACTER);
    bytes.utf8_chunks().flat_map(|part| part.valid().chars().chain(part.invalid().iter().map(odd))).collect()
}

pub fn encode_all(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len());
    for letter in text.chars() {
        match u8::try_from(u32::from(letter).wrapping_sub(ODD)) {
            Ok(odd) => bytes.push(odd),
            Err(_) => bytes.extend(letter.encode_utf8(&mut [0; 4]).bytes()),
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_no_utf8_comes_back_as_it_was() {
        let all: Vec<u8> = (0..=255).collect();
        let notes = b"\xEF\xBB\xBFr_width = 1\r\n; \xBB\xAD\xD6\xCA \xE7\x94\xBB\n";
        for bytes in [&all[..], notes, "; 画质\n".as_bytes(), b""] {
            assert_eq!(encode_all(&decode_all(bytes)), bytes);
        }
        assert!(decode_all(notes).contains("\n; ") && decode_all(notes).ends_with(" 画\n"));
    }
}
