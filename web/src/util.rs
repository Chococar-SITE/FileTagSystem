//! Pure helpers (no browser APIs), unit-tested on the host.

use filetag_shared::{EffectiveField, SearchFilter, SearchQuery, TagChip};

/// Percent-encodes a query component (RFC 3986 unreserved chars kept).
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Decodes `%XX` and `+` in a query component.
pub fn dec(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(
                    std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"),
                    16,
                ) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses `a=1&b=2` (leading `?` allowed) into decoded pairs.
pub fn parse_qs(qs: &str) -> Vec<(String, String)> {
    qs.trim_start_matches('?')
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (dec(k), dec(v)),
            None => (dec(kv), String::new()),
        })
        .collect()
}

pub fn build_qs(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn search_query_from(qs: &str) -> SearchQuery {
    let pairs = parse_qs(qs);
    SearchQuery::from_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

/// URL of the search page filtered to one value (chips link here, §5.6).
pub fn search_href(field_type_id: i64, value_id: i64) -> String {
    let q = SearchQuery {
        filters: vec![SearchFilter {
            field_type_id,
            field_value_id: value_id,
            strict: false,
        }],
        ..Default::default()
    };
    format!("/search?{}", build_qs(&q.to_pairs()))
}

/// URL of the browser at a directory of a storage.
pub fn browse_href(storage_id: i64, dir: &str) -> String {
    format!("/browser?s={storage_id}&p={}", enc(dir))
}

/// "手機遊戲 / 明日方舟" — falls back to the value when no breadcrumb.
pub fn crumb_label(breadcrumb: &[String], value: &str) -> String {
    if breadcrumb.is_empty() {
        value.to_string()
    } else {
        breadcrumb.join(" / ")
    }
}

/// Groups effective fields by field type, keeping the server's order.
pub fn group_fields(fields: &[EffectiveField]) -> Vec<(i64, String, Vec<EffectiveField>)> {
    let mut out: Vec<(i64, String, Vec<EffectiveField>)> = Vec::new();
    for f in fields {
        match out.iter_mut().find(|(id, _, _)| *id == f.field_type_id) {
            Some((_, _, v)) => v.push(f.clone()),
            None => out.push((f.field_type_id, f.field_type_name.clone(), vec![f.clone()])),
        }
    }
    out
}

/// Distinct chips across many items (for batch removal), sorted by label.
pub fn union_chips<'a>(lists: impl IntoIterator<Item = &'a Vec<TagChip>>) -> Vec<TagChip> {
    let mut out: Vec<TagChip> = Vec::new();
    for l in lists {
        for c in l.iter().filter(|c| !c.inherited) {
            if !out.iter().any(|o| o.value_id == c.value_id) {
                out.push(c.clone());
            }
        }
    }
    out.sort_by(|a, b| (a.field_type_id, &a.breadcrumb).cmp(&(b.field_type_id, &b.breadcrumb)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let s = "作品/明日方舟 & co=1+%";
        assert_eq!(dec(&enc(s)), s);
        assert_eq!(dec("a+b%2Fc%"), "a b/c%");
        assert_eq!(enc("a b"), "a%20b");
    }

    #[test]
    fn qs_round_trip_for_search() {
        let href = search_href(3, 9);
        let q = search_query_from(href.trim_start_matches("/search"));
        assert_eq!(
            q.filters,
            vec![SearchFilter {
                field_type_id: 3,
                field_value_id: 9,
                strict: false
            }]
        );
        let pairs = parse_qs("?s=1&p=A%2FB%2F&flag");
        assert_eq!(pairs[1], ("p".to_string(), "A/B/".to_string()));
        assert_eq!(pairs[2], ("flag".to_string(), String::new()));
    }

    #[test]
    fn labels_and_grouping() {
        assert_eq!(crumb_label(&["a".into(), "b".into()], "b"), "a / b");
        assert_eq!(crumb_label(&[], "x"), "x");
        let f = |ft: i64, v: i64| EffectiveField {
            field_type_id: ft,
            field_type_name: format!("t{ft}"),
            value_id: v,
            value: v.to_string(),
            source_path: String::new(),
            inherited: false,
            breadcrumb: vec![],
        };
        let g = group_fields(&[f(1, 1), f(2, 2), f(1, 3)]);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].2.len(), 2);
    }
}
