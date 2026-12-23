//! Turns the raw bytes of a log file into text.

/// Decode UTF-8, or UTF-16 if the bytes start with its byte order mark (BOM). Windows
/// PowerShell 5.1 writes UTF-16 for `>`.
///
/// Logs sometimes contain invalid bytes; they are replaced instead of failing. The BOM is
/// dropped, so it can't become part of the first line.
pub fn decode(mut bytes: Vec<u8>) -> String {
    let (encoding, bom) = Encoding::detect(&bytes);
    bytes.drain(..bom);
    encoding.decode(bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl Encoding {
    /// Look at the start of a file. Also returns the length of its BOM.
    pub fn detect(start: &[u8]) -> (Self, usize) {
        match start {
            [0xff, 0xfe, ..] => (Encoding::Utf16Le, 2),
            [0xfe, 0xff, ..] => (Encoding::Utf16Be, 2),
            [0xef, 0xbb, 0xbf, ..] => (Encoding::Utf8, 3),
            _ => (Encoding::Utf8, 0),
        }
    }

    /// Decode a file without its BOM, or a part of it that starts and ends between two lines.
    pub fn decode(self, bytes: Vec<u8>) -> String {
        match self {
            Encoding::Utf8 => String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            Encoding::Utf16Le => decode_utf16(&bytes, u16::from_le_bytes),
            Encoding::Utf16Be => decode_utf16(&bytes, u16::from_be_bytes),
        }
    }

    /// Where the lines that end after `from` end, including their line breaks. The bytes must
    /// start between two characters.
    pub fn line_ends(self, bytes: &[u8], from: usize) -> impl Iterator<Item = usize> + '_ {
        memchr::memchr_iter(b'\n', &bytes[from..]).filter_map(move |i| {
            let i = from + i;
            // In UTF-16, this byte can also be half of another character.
            match self {
                Encoding::Utf8 => Some(i + 1),
                Encoding::Utf16Le => {
                    (i.is_multiple_of(2) && bytes.get(i + 1) == Some(&0)).then_some(i + 2)
                }
                Encoding::Utf16Be => (!i.is_multiple_of(2) && bytes[i - 1] == 0).then_some(i + 1),
            }
        })
    }
}

fn decode_utf16(bytes: &[u8], to_unit: fn([u8; 2]) -> u16) -> String {
    let (pairs, cut_off) = bytes.as_chunks();
    // Exact for ASCII, which is most of a typical log.
    let mut text = String::with_capacity(bytes.len() / 2 + 3);
    text.extend(
        char::decode_utf16(pairs.iter().map(|&pair| to_unit(pair)))
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
    );
    if !cut_off.is_empty() {
        text.push(char::REPLACEMENT_CHARACTER);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "INFO héllo 日本 🦀\r\nFATAL worker panic\r\n";

    #[test]
    fn utf16_with_a_bom_is_decoded() {
        let units = || std::iter::once(0xfeff).chain(TEXT.encode_utf16());
        assert_eq!(decode(units().flat_map(u16::to_le_bytes).collect()), TEXT);
        assert_eq!(decode(units().flat_map(u16::to_be_bytes).collect()), TEXT);
    }

    #[test]
    fn utf8_is_kept_without_its_bom() {
        assert_eq!(decode(TEXT.into()), TEXT);
        assert_eq!(decode(format!("\u{feff}{TEXT}").into()), TEXT);
        assert_eq!(decode(Vec::new()), "");
    }

    #[test]
    fn invalid_bytes_are_replaced() {
        assert_eq!(decode(b"a\xffb".to_vec()), "a\u{fffd}b");
        // Half of a surrogate pair, then a file cut off in the middle of a character.
        assert_eq!(
            decode(b"\xff\xfea\0\x00\xd8b\0c".to_vec()),
            "a\u{fffd}b\u{fffd}"
        );
    }
}
