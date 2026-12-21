//! File scanner for the File Tag Management System (§3).
//!
//! The scanner never touches the database: it only produces [`ndjson::FileRecord`]s,
//! either as NDJSON on stdout (the `filetag-scanner` CLI) or in-process via
//! [`scan::scan_records`], which the server ingests as the sole SQLite writer (§7.1).

pub mod config;
pub mod ndjson;
pub mod scan;
#[cfg(windows)]
pub mod windows;
