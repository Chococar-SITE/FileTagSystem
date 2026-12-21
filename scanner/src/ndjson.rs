use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// A single NDJSON record emitted for one file or directory.
#[derive(Debug, Serialize, Deserialize)]
pub struct FileRecord {
    /// Relative to scan root, forward slashes.
    /// Directories end with `/`; files do NOT.
    pub path: String,
    pub is_dir: bool,
    /// Byte size for files; null for directories (computed later by server).
    pub size_bytes: Option<u64>,
    /// RFC3339 UTC string, or null when unavailable.
    #[serde(with = "time::serde::rfc3339::option")]
    pub modified_at_fs: Option<OffsetDateTime>,
    /// RFC3339 UTC string, or null when unavailable (Linux birth time is null).
    #[serde(with = "time::serde::rfc3339::option")]
    pub created_at_fs: Option<OffsetDateTime>,
}

impl FileRecord {
    /// Serialize to a compact JSON line (no trailing newline included).
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("FileRecord serialization is infallible")
    }
}
