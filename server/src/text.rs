//! Turning bytes of unknown encoding into text. Older files — and names
//! inside old zip archives — are often Big5, GBK, Shift_JIS …, not UTF-8.

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::Encoding;

/// Decodes the content of a text file: by its byte-order mark, as UTF-8 if it
/// is valid, else by the most plausible legacy encoding. `cut` says that
/// `bytes` is only the beginning, so its last character may be incomplete.
pub fn decode(bytes: &[u8], cut: bool) -> String {
    if let Some((enc, bom)) = Encoding::for_bom(bytes) {
        let body = &bytes[bom..];
        // Half a UTF-16 unit at the cut would show up as a stray character.
        let body = if cut && enc != encoding_rs::UTF_8 {
            &body[..body.len() / 2 * 2]
        } else if cut {
            whole_utf8(body)
        } else {
            body
        };
        return enc.decode_without_bom_handling(body).0.into_owned();
    }
    let body = if cut { whole_utf8(bytes) } else { bytes };
    match std::str::from_utf8(body) {
        Ok(s) => s.to_string(),
        Err(_) => decode_as(guess(bytes, !cut), bytes, cut),
    }
}

/// Decodes many short strings of one origin; the ones that are not UTF-8 are
/// judged together, since a single name is too short to tell encodings apart.
pub fn decode_names(names: &[Vec<u8>]) -> Vec<String> {
    let odd: Vec<&[u8]> = names
        .iter()
        .map(Vec::as_slice)
        .filter(|n| std::str::from_utf8(n).is_err())
        .collect();
    let enc = guess(&odd.join(&b'\n'), true);
    names
        .iter()
        .map(|n| match std::str::from_utf8(n) {
            Ok(s) => s.to_string(),
            Err(_) => decode_as(enc, n, false),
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
    match std::str::from_utf8(bytes) {
        Err(e) if e.error_len().is_none() => &bytes[..e.valid_up_to()],
        _ => bytes,
    }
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
        let utf16: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(long.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert!(long.starts_with(&decode(&utf16[..101], true)));
    }

    #[test]
    fn names_are_judged_together() {
        let names = ["說明文件.txt", "遊戲素材/角色立繪.png", "readme.txt"];
        let raw: Vec<Vec<u8>> = names
            .iter()
            .map(|n| encoding_rs::BIG5.encode(n).0.into_owned())
            .collect();
        assert_eq!(decode_names(&raw), names);
    }
}
