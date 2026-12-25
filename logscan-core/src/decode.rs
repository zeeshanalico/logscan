//! Turns the raw bytes of a log file into text.

/// UTF-16 without a byte order mark is looked for in this many bytes at the start of a file.
const HEAD_BYTES: usize = 1024;

/// Decode UTF-8, or UTF-16 if the bytes start with its byte order mark (BOM). Windows
/// PowerShell 5.1 writes UTF-16 for `>`. Without a BOM, it is UTF-16 if every other byte at the
/// start is zero, as it is for text that is mostly ASCII.
///
/// Logs sometimes contain invalid bytes; they are replaced instead of failing. The BOM is
/// dropped, so it can't become part of the first line.
///
/// A carriage return that no line feed follows becomes a line feed, so that it ends a line like
/// the other line breaks do. Some programs and old Macs write only that.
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
            _ => (Encoding::without_bom(start), 0),
        }
    }

    /// In UTF-16, every ASCII character has a zero byte, always on the same side. Text in UTF-8
    /// has none, and other files with zero bytes have them on both sides.
    fn without_bom(start: &[u8]) -> Self {
        let (pairs, _) = start[..start.len().min(HEAD_BYTES)].as_chunks::<2>();
        let zeros = |side: usize| pairs.iter().filter(|pair| pair[side] == 0).count();
        let (first, second) = (zeros(0), zeros(1));
        let is_utf16 = |zeros: usize, others: usize| {
            zeros >= 2 && zeros * 2 >= pairs.len() && others * 16 <= zeros
        };
        if is_utf16(second, first) {
            Encoding::Utf16Le
        } else if is_utf16(first, second) {
            Encoding::Utf16Be
        } else {
            Encoding::Utf8
        }
    }

    /// Decode a file without its BOM, or a part of it that starts and ends between two lines.
    pub fn decode(self, bytes: Vec<u8>) -> String {
        let text = match self {
            Encoding::Utf8 => String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            Encoding::Utf16Le => decode_utf16(&bytes, u16::from_le_bytes),
            Encoding::Utf16Be => decode_utf16(&bytes, u16::from_be_bytes),
        };
        end_lines(text)
    }

    /// Where the lines that end after `from` end, including their line breaks. The bytes must
    /// start between two characters.
    ///
    /// A carriage return ends a line unless a line feed follows it. At the end of the bytes that
    /// is not known yet, so it is no end there.
    pub fn line_ends(self, bytes: &[u8], from: usize) -> impl Iterator<Item = usize> + '_ {
        self.line_ends_of(bytes, from, false)
    }

    /// Like [`Encoding::line_ends`]. If the file `is_whole`, nothing follows a carriage return
    /// at its end, so that one ends a line too.
    pub fn line_ends_of(
        self,
        bytes: &[u8],
        from: usize,
        is_whole: bool,
    ) -> impl Iterator<Item = usize> + '_ {
        memchr::memchr2_iter(b'\n', b'\r', &bytes[from..]).filter_map(move |i| {
            let i = from + i;
            // In UTF-16, this byte can also be half of another character.
            let (end, line_feed): (usize, &[u8]) = match self {
                Encoding::Utf8 => (i + 1, b"\n"),
                Encoding::Utf16Le if i.is_multiple_of(2) && bytes.get(i + 1) == Some(&0) => {
                    (i + 2, b"\n\0")
                }
                Encoding::Utf16Be if !i.is_multiple_of(2) && bytes[i - 1] == 0 => (i + 1, b"\0\n"),
                Encoding::Utf16Le | Encoding::Utf16Be => return None,
            };
            let is_end = bytes[i] == b'\n'
                || match bytes.get(end..end + line_feed.len()) {
                    Some(next) => next != line_feed,
                    None => is_whole,
                };
            is_end.then_some(end)
        })
    }
}

/// Turn every carriage return that no line feed follows into a line feed.
fn end_lines(text: String) -> String {
    let bytes = text.as_bytes();
    let is_alone = |i: usize| bytes.get(i + 1) != Some(&b'\n');
    if !memchr::memchr_iter(b'\r', bytes).any(is_alone) {
        return text; // the usual case
    }
    let mut chars = text.chars().peekable();
    let mut out = String::with_capacity(text.len());
    while let Some(c) = chars.next() {
        let is_alone = c == '\r' && chars.peek() != Some(&'\n');
        out.push(if is_alone { '\n' } else { c });
    }
    out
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
    fn utf16_without_a_bom_is_decoded() {
        let units = || TEXT.encode_utf16();
        assert_eq!(decode(units().flat_map(u16::to_le_bytes).collect()), TEXT);
        assert_eq!(decode(units().flat_map(u16::to_be_bytes).collect()), TEXT);
    }

    #[test]
    fn a_few_zero_bytes_are_not_utf16() {
        for bytes in [
            &b"a\0b"[..],
            b"\0\0\0\0",
            b"SQLite format 3\0\x10\0\x01\x01\0\x40",
        ] {
            assert_eq!(Encoding::detect(bytes), (Encoding::Utf8, 0), "{bytes:?}");
        }
    }

    #[test]
    fn a_carriage_return_alone_ends_a_line() {
        let text = "a\rb\r\nc\r\rd\r";
        assert_eq!(decode(text.into()), "a\nb\r\nc\n\nd\n");
        let utf16 = |to_bytes: fn(u16) -> [u8; 2]| -> Vec<u8> {
            text.encode_utf16().flat_map(to_bytes).collect()
        };
        // The last one may be the first half of a line break, if more bytes follow.
        for (encoding, bytes, ends) in [
            (Encoding::Utf8, text.into(), vec![2, 5, 7, 8]),
            (
                Encoding::Utf16Le,
                utf16(u16::to_le_bytes),
                vec![4, 10, 14, 16],
            ),
            (
                Encoding::Utf16Be,
                utf16(u16::to_be_bytes),
                vec![4, 10, 14, 16],
            ),
        ] {
            let found: Vec<usize> = encoding.line_ends(&bytes, 0).collect();
            assert_eq!(found, ends, "{encoding:?}");
            assert_eq!(encoding.decode(bytes).lines().count(), ends.len() + 1);
        }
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
