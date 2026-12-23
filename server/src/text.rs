//! Turning bytes of unknown encoding into text. Older files — and names
//! inside old zip archives — are often Big5, GBK, Shift_JIS …, not UTF-8.

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::Encoding;

/// Decodes the content of a text file: by its byte-order mark, as UTF-8 if it
/// is valid (but for a damaged spot), else by the most plausible legacy
/// encoding. `cut` says that `bytes` is only the beginning, so its last
/// character may be incomplete.
pub fn decode(bytes: &[u8], cut: bool) -> String {
    if let Some((enc, bom)) = Encoding::for_bom(bytes) {
        return decode_as(enc, &bytes[bom..], cut);
    }
    let body = if cut { whole_utf8(bytes) } else { bytes };
    match std::str::from_utf8(body) {
        Ok(s) => s.to_string(),
        Err(_) if mostly_utf8(body) => String::from_utf8_lossy(body).into_owned(),
        Err(_) => decode_as(guess(bytes, !cut), bytes, cut),
    }
}

/// Decodes many short strings of one origin; the ones that are not UTF-8 are
/// judged together, since a single name is too short to tell encodings apart.
pub fn decode_names(names: Vec<Vec<u8>>) -> Vec<String> {
    let odd: Vec<&[u8]> = names
        .iter()
        .map(Vec::as_slice)
        .filter(|n| std::str::from_utf8(n).is_err())
        .collect();
    let enc = guess(&odd.join(&b'\n'), true);
    names
        .into_iter()
        .map(|n| match String::from_utf8(n) {
            Ok(s) => s,
            Err(e) => decode_as(enc, e.as_bytes(), false),
        })
        .collect()
}

fn guess(bytes: &[u8], last: bool) -> &'static Encoding {
    let mut d = EncodingDetector::new(Iso2022JpDetection::Deny);
    d.feed(bytes, last);
    d.guess(None, Utf8Detection::Deny)
}

fn decode_as(enc: &'static Encoding, bytes: &[u8], cut: bool) -> String {
    if !cut {
        return enc.decode_without_bom_handling(bytes).0.into_owned();
    }
    // Not telling the decoder that the input ends keeps it from reporting the
    // cut-off last character as broken.
    let mut d = enc.new_decoder_without_bom_handling();
    let mut out = String::with_capacity(d.max_utf8_buffer_length(bytes.len()).unwrap_or(0));
    let _ = d.decode_to_string(bytes, &mut out, false);
    out
}

/// `bytes` without an incomplete UTF-8 sequence at the end.
fn whole_utf8(bytes: &[u8]) -> &[u8] {
    let tail = bytes.utf8_chunks().last().map_or(&[][..], |c| c.invalid());
    match std::str::from_utf8(tail) {
        Err(e) if e.error_len().is_none() => &bytes[..bytes.len() - tail.len()],
        _ => bytes,
    }
}

/// Is this UTF-8 with a few broken bytes in it? In other encodings, next to
/// none of the characters beyond ASCII look like UTF-8.
fn mostly_utf8(bytes: &[u8]) -> bool {
    let (mut good, mut bad) = (0, 0);
    for chunk in bytes.utf8_chunks() {
        good += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        bad += usize::from(!chunk.invalid().is_empty());
    }
    good > 10 * bad
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZH_TW: &str = "繁體中文測試檔案內容，這是一段說明文字。";
    const ZH_CN: &str = "简体中文测试文件内容，这是一段说明文字。";
    const JA: &str = "これは日本語のテキストファイルです。説明を書いています。";

    #[test]
    fn legacy_encodings_are_recognized() {
        for (enc, text) in [
            (encoding_rs::BIG5, ZH_TW),
            (encoding_rs::GBK, ZH_CN),
            (encoding_rs::SHIFT_JIS, JA),
            (encoding_rs::EUC_JP, JA),
        ] {
            let (bytes, _, lossy) = enc.encode(text);
            assert!(!lossy);
            assert_eq!(decode(&bytes, false), text, "{}", enc.name());
        }
        assert_eq!(decode(ZH_TW.as_bytes(), false), ZH_TW);
        assert_eq!(decode(b"plain", false), "plain");
        assert_eq!(decode(b"", false), "");
    }

    #[test]
    fn byte_order_marks_decide() {
        let utf16le: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(ZH_TW.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode(&utf16le, false), ZH_TW);
        assert_eq!(decode("\u{feff}abc".as_bytes(), false), "abc");
    }

    #[test]
    fn a_cut_leaves_no_broken_character() {
        let long = ZH_TW.repeat(20);
        for enc in [encoding_rs::UTF_8, encoding_rs::BIG5] {
            let (bytes, _, _) = enc.encode(&long);
            for end in 200..206 {
                let got = decode(&bytes[..end], true);
                assert!(long.starts_with(&got), "{} {end}: {got}", enc.name());
                assert!(got.chars().count() > 60);
            }
        }
        // UTF-16 can be cut inside a unit, and between the two of one character.
        let long = "字😀".repeat(20);
        let utf16: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(long.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        for end in 90..102 {
            let got = decode(&utf16[..end], true);
            assert!(long.starts_with(&got), "{end}: {got}");
            assert!(got.chars().count() >= 28);
        }
    }

    #[test]
    fn a_broken_byte_does_not_garble_the_rest() {
        let long = ZH_TW.repeat(20);
        let mut bytes = long.clone().into_bytes();
        bytes.push(0xff);
        bytes.extend(long.as_bytes());
        assert_eq!(decode(&bytes, false), format!("{long}\u{fffd}{long}"));
        // Cut as well: no second broken character at the end.
        let want = format!("{long}\u{fffd}{long}");
        let got = decode(&bytes[..bytes.len() - 1], true);
        assert!(want.starts_with(&got) && got.len() > 2 * long.len() - 4);
        // Too little UTF-8 for that: "Ã©" by chance, in Western text.
        let western = "Déjà vu : le garçon a été très naïf à l'hôtel, Ã©";
        let (bytes, _, lossy) = encoding_rs::WINDOWS_1252.encode(western);
        assert!(!lossy);
        assert_eq!(decode(&bytes, false), western);
    }

    #[test]
    fn names_are_judged_together() {
        let names = ["說明文件.txt", "遊戲素材/角色立繪.png", "readme.txt"];
        let raw: Vec<Vec<u8>> = names
            .iter()
            .map(|n| encoding_rs::BIG5.encode(n).0.into_owned())
            .collect();
        assert_eq!(decode_names(raw), names);
    }
}
