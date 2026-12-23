//! Turns the raw bytes of a log file into text.

/// Decode UTF-8, or UTF-16 if the bytes start with its byte order mark (BOM). Windows
/// PowerShell 5.1 writes UTF-16 for `>`.
///
/// Logs sometimes contain invalid bytes; they are replaced instead of failing. The BOM is
/// dropped, so it can't become part of the first line.
pub fn decode(mut bytes: Vec<u8>) -> String {
    if let Some(rest) = bytes.strip_prefix(b"\xff\xfe") {
        return decode_utf16(rest, u16::from_le_bytes);
    }
    if let Some(rest) = bytes.strip_prefix(b"\xfe\xff") {
        return decode_utf16(rest, u16::from_be_bytes);
    }
    if bytes.starts_with(b"\xef\xbb\xbf") {
        bytes.drain(..3);
    }
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn decode_utf16(bytes: &[u8], to_unit: fn([u8; 2]) -> u16) -> String {
    let pairs = bytes.chunks_exact(2);
    let cut_off = !pairs.remainder().is_empty();
    // Exact for ASCII, which is most of a typical log.
    let mut text = String::with_capacity(bytes.len() / 2 + 3);
    text.extend(
        char::decode_utf16(pairs.map(|p| to_unit([p[0], p[1]])))
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
    );
    if cut_off {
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
