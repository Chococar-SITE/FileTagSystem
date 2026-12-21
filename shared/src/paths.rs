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
    fn sizes() {
        assert_eq!(format_size(10), "10 B");
        assert_eq!(format_size(2048), "2.0 KB");
    }
}
