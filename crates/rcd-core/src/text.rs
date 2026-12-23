//! Text as it is found on real computers. Most files are UTF-8, but on Windows many are still in
//! the ANSI code page (Windows-1252 in the Americas and Western Europe) or in UTF-16, and some
//! programs print in the code page too. Read as UTF-8, every accent and curly quote of those
//! turns into `\u{fffd}`, for good.

use std::borrow::Cow;

use encoding_rs::WINDOWS_1252;

/// How much of a file is searched for NUL bytes, which text does not have.
const SNIFF: usize = 8192;

/// How a file was saved, to save it the same way after a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    /// With a byte order mark, without which it is not recognized.
    Utf16Le,
    Utf16Be,
    Windows1252,
}

/// The text of a file and its encoding; `None` if it is binary. A UTF-8 byte order mark stays
/// in the text (as `\u{feff}`), so saving it back keeps it.
pub fn decode(bytes: Vec<u8>) -> Option<(String, Encoding)> {
    let utf16 = |unit: fn([u8; 2]) -> u16| {
        let (pairs, rest) = (bytes[2..].chunks_exact(2), bytes.len() % 2);
        let units: Vec<u16> = pairs.map(|p| unit([p[0], p[1]])).collect();
        String::from_utf16(&units).ok().filter(|_| rest == 0)
    };
    if bytes.starts_with(&[0xff, 0xfe]) {
        return utf16(u16::from_le_bytes).map(|text| (text, Encoding::Utf16Le));
    }
    if bytes.starts_with(&[0xfe, 0xff]) {
        return utf16(u16::from_be_bytes).map(|text| (text, Encoding::Utf16Be));
    }
    if bytes[..bytes.len().min(SNIFF)].contains(&0) {
        return None;
    }
    Some(match String::from_utf8(bytes) {
        Ok(text) => (text, Encoding::Utf8),
        Err(e) => (ansi(e.as_bytes()).into_owned(), Encoding::Windows1252),
    })
}

/// `text` in `encoding`; `None` if it has characters the encoding lacks.
pub fn encode(text: &str, encoding: Encoding) -> Option<Vec<u8>> {
    let utf16 = |unit: fn(u16) -> [u8; 2]| std::iter::once(0xfeff).chain(text.encode_utf16()).flat_map(unit).collect();
    match encoding {
        Encoding::Utf8 => Some(text.as_bytes().to_vec()),
        Encoding::Utf16Le => Some(utf16(u16::to_le_bytes)),
        Encoding::Utf16Be => Some(utf16(u16::to_be_bytes)),
        Encoding::Windows1252 => {
            let (bytes, _, missing) = WINDOWS_1252.encode(text);
            (!missing).then(|| bytes.into_owned())
        }
    }
}

/// What programs printed. Each line on its own: one command can run programs that print UTF-8
/// and others that do not.
pub fn decode_output(bytes: &[u8]) -> String {
    bytes.split_inclusive(|&b| b == b'\n').map(decode_line).collect()
}

pub fn decode_line(line: &[u8]) -> Cow<'_, str> {
    std::str::from_utf8(line).map_or_else(|_| ansi(line), Cow::Borrowed)
}

/// Every byte is some character in Windows-1252, so this never fails and encodes back exactly.
fn ansi(bytes: &[u8]) -> Cow<'_, str> {
    WINDOWS_1252.decode_without_bom_handling(bytes).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_keep_their_text_and_encoding() {
        let text = "Ação — “fim”\r\n";
        for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be, Encoding::Windows1252] {
            let bytes = encode(text, encoding).unwrap();
            assert_eq!(decode(bytes).unwrap(), (text.to_string(), encoding));
        }
        assert_eq!(decode(b"a\xe7\xe3o \x97".to_vec()).unwrap().0, "ação —");
        assert_eq!(encode("日本", Encoding::Windows1252), None);
        let every: Vec<u8> = (1..=255).collect();
        let (all, encoding) = decode(every.clone()).unwrap();
        assert_eq!(encode(&all, encoding).unwrap(), every);
    }

    #[test]
    fn binaries_are_not_text() {
        assert_eq!(decode(b"MZ\x90\x00\x03".to_vec()), None);
        assert_eq!(decode(b"\xff\xfea".to_vec()), None);
        assert_eq!(decode(Vec::new()).unwrap().0, "");
    }

    #[test]
    fn output_may_mix_encodings() {
        assert_eq!(decode_output("olá\n".as_bytes()), "olá\n");
        assert_eq!(decode_output(b"ol\xc3\xa1\nol\xe1\nfim"), "olá\nolá\nfim");
    }
}
