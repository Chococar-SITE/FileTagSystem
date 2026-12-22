//! Path conventions (§4.0): paths are relative to the storage root, use
//! forward slashes, and directories end with `/`.

/// The target path plus each ancestor directory (with trailing slash), nearest
/// first: `a/b/c.txt` → `["a/b/c.txt", "a/b/", "a/"]`.
pub fn ancestor_paths(path: &str) -> Vec<String> {
    if path.is_empty() {
        return Vec::new();
    }
    let mut out = vec![path.to_string()];
    let mut trimmed = path.trim_end_matches('/');
    while let Some(idx) = trimmed.rfind('/') {
        let dir = &trimmed[..=idx];
        if dir != path {
            out.push(dir.to_string());
        }
        trimmed = &trimmed[..idx];
    }
    out
}

/// `/1/3/5/` → `[1, 3, 5]` (root → leaf). Non-numeric segments are skipped.
pub fn parse_path_ids(p: &str) -> Vec<i64> {
    p.split('/').filter_map(|s| s.parse().ok()).collect()
}

/// Last path component without the trailing slash: `a/b/` → `b`.
pub fn file_name(path: &str) -> &str {
    let t = path.trim_end_matches('/');
    t.rsplit('/').next().unwrap_or(t)
}

/// Parent directory with trailing slash, or `""` for top-level items.
pub fn parent_dir(path: &str) -> String {
    let t = path.trim_end_matches('/');
    match t.rfind('/') {
        Some(i) => t[..=i].to_string(),
        None => String::new(),
    }
}

/// Normalizes a directory path: trims slashes and appends one (`""` stays `""`).
pub fn normalize_dir(p: &str) -> String {
    let t = p.trim_matches('/');
    if t.is_empty() {
        String::new()
    } else {
        format!("{t}/")
    }
}

/// Orders names the way people number things: `第2話` before `第10話`, and
/// without regard to case.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let digits = |s: &str| s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (mut x, mut y) = (a, b);
    while let (Some(c), Some(d)) = (x.chars().next(), y.chars().next()) {
        let (n, m) = (digits(x), digits(y));
        let (order, skip) = if n > 0 && m > 0 {
            let (p, q) = (
                x[..n].trim_start_matches('0'),
                y[..m].trim_start_matches('0'),
            );
            (p.len().cmp(&q.len()).then_with(|| p.cmp(q)), (n, m))
        } else {
            let order = c.to_lowercase().cmp(d.to_lowercase());
            (order, (c.len_utf8(), d.len_utf8()))
        };
        if order.is_ne() {
            return order;
        }
        (x, y) = (&x[skip.0..], &y[skip.1..]);
    }
    // One is the beginning of the other, or they differ in case or zeros only.
    x.len().cmp(&y.len()).then_with(|| a.cmp(b))
}

/// Human-readable byte size.
pub fn format_size(bytes: i64) -> String {
    const K: f64 = 1024.0;
    let b = bytes as f64;
    if b < K {
        format!("{bytes} B")
    } else if b < K * K {
        format!("{:.1} KB", b / K)
    } else if b < K * K * K {
        format!("{:.1} MB", b / K / K)
    } else {
        format!("{:.2} GB", b / K / K / K)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestors() {
        assert_eq!(ancestor_paths("a/b/c.txt"), vec!["a/b/c.txt", "a/b/", "a/"]);
        assert_eq!(ancestor_paths("a/b/"), vec!["a/b/", "a/"]);
        assert_eq!(ancestor_paths("x"), vec!["x"]);
        assert!(ancestor_paths("").is_empty());
    }

    #[test]
    fn ids() {
        assert_eq!(parse_path_ids("/1/3/5/"), vec![1, 3, 5]);
        assert!(parse_path_ids("/").is_empty());
    }

    #[test]
    fn names() {
        assert_eq!(file_name("a/b/"), "b");
        assert_eq!(file_name("a/b.txt"), "b.txt");
        assert_eq!(parent_dir("a/b/c.txt"), "a/b/");
        assert_eq!(parent_dir("a/"), "");
        assert_eq!(normalize_dir("/a/b"), "a/b/");
        assert_eq!(normalize_dir(""), "");
    }

    #[test]
    fn numbers_sort_by_value() {
        let mut v = vec![
            "第10話", "b", "第2話", "A", "a", "x1y10", "x1y9", "x01y9", "9", "010", "第2話b", "",
        ];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            v,
            [
                "", "9", "010", "A", "a", "b", "x01y9", "x1y9", "x1y10", "第2話", "第2話b",
                "第10話"
            ]
        );
        // Far more digits than any integer type holds.
        let (small, big) = ("1".repeat(40), "2".repeat(40));
        assert!(natural_cmp(&small, &big).is_lt());
        assert!(natural_cmp("a", "a").is_eq());
    }

    #[test]
    fn sizes() {
        assert_eq!(format_size(10), "10 B");
        assert_eq!(format_size(2048), "2.0 KB");
    }
}
