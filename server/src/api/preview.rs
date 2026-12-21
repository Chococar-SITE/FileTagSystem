//! Online preview (§9): type detection, Range streaming, text excerpts, zip
//! listing and thumbnails. All content is treated as untrusted (§9.5).

use super::error::{ApiError, ApiResult};
use super::extract::Principal;
use super::files::file_for;
use super::AppState;
use crate::catalog;
use crate::error::Error;
use crate::models::Action;
use crate::storage::FileInfo;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use filetag_shared::paths::file_name;
use filetag_shared::{ArchiveEntry, ArchiveListing, PreviewInfo};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use tokio_util::io::ReaderStream;

const THUMB_MAX_DIM: u32 = 256;
const THUMB_INPUT_LIMIT: u64 = 50 << 20;
const ARCHIVE_MAX_ENTRIES: usize = 10_000;
const ARCHIVE_MAX_SIZE: i64 = 2 << 30;

pub struct Kind {
    pub kind: &'static str,
    pub mime: &'static str,
    pub streamable: bool,
}

pub fn kind_for(path: &str) -> Kind {
    let ext = path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let (kind, mime, streamable) = match ext.as_str() {
        "jpg" | "jpeg" => ("image", "image/jpeg", false),
        "png" => ("image", "image/png", false),
        "gif" => ("image", "image/gif", false),
        "webp" => ("image", "image/webp", false),
        "avif" => ("image", "image/avif", false),
        "bmp" => ("image", "image/bmp", false),
        "mp4" => ("video", "video/mp4", true),
        "webm" => ("video", "video/webm", true),
        "mov" => ("video", "video/quicktime", true),
        "m4v" => ("video", "video/x-m4v", true),
        "mp3" => ("audio", "audio/mpeg", true),
        "aac" => ("audio", "audio/aac", true),
        "m4a" => ("audio", "audio/mp4", true),
        "ogg" => ("audio", "audio/ogg", true),
        "opus" => ("audio", "audio/opus", true),
        "wav" => ("audio", "audio/wav", true),
        "flac" => ("audio", "audio/flac", true),
        "txt" | "md" | "csv" | "log" | "json" | "yaml" | "yml" | "toml" | "ini" | "go" | "js"
        | "ts" | "rs" | "py" | "c" | "h" | "cpp" | "java" | "sh" | "srt" | "ass" | "html"
        | "htm" | "svg" | "xml" | "css" => ("text", "text/plain; charset=utf-8", false),
        "docx" => (
            "office",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            false,
        ),
        "xlsx" => (
            "office",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            false,
        ),
        "pptx" => (
            "office",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            false,
        ),
        "odt" => ("office", "application/vnd.oasis.opendocument.text", false),
        "ods" => (
            "office",
            "application/vnd.oasis.opendocument.spreadsheet",
            false,
        ),
        "odp" => (
            "office",
            "application/vnd.oasis.opendocument.presentation",
            false,
        ),
        "pdf" => ("pdf", "application/pdf", false),
        "zip" => ("archive", "application/zip", false),
        "7z" => ("archive", "application/x-7z-compressed", false),
        "rar" => ("archive", "application/vnd.rar", false),
        "tar" => ("archive", "application/x-tar", false),
        "gz" | "tgz" => ("archive", "application/gzip", false),
        _ => ("unknown", "application/octet-stream", false),
    };
    Kind {
        kind,
        mime,
        streamable,
    }
}

/// Strips characters that could break out of a Content-Disposition header.
pub fn sanitize_filename(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '"' | '\\') && !c.is_control())
        .collect()
}

#[derive(Deserialize)]
pub struct PathQuery {
    #[serde(default)]
    path: String,
}

/// Resolves `?path=` in a storage to a normalized file path and checks `read`.
async fn target(state: &AppState, p: &Principal, sid: i64, raw: &str) -> ApiResult<(i64, String)> {
    let raw = raw.to_string();
    let fi = state
        .db
        .read(move |c| catalog::provider(c, sid)?.stat(&raw))
        .await?;
    if fi.is_dir {
        return Err(Error::IsDir.into());
    }
    p.require(state, sid, &fi.path, Action::Read).await?;
    Ok((sid, fi.path))
}

async fn by_id(state: &AppState, p: &Principal, id: i64) -> ApiResult<(i64, String)> {
    let f = file_for(state, p, id, Action::Read).await?;
    Ok((f.storage_id, f.path))
}

async fn info_at(
    state: &AppState,
    (sid, path): (i64, String),
) -> ApiResult<axum::Json<PreviewInfo>> {
    let p2 = path.clone();
    let size = state
        .db
        .read(move |c| Ok(catalog::provider(c, sid)?.stat(&p2)?.size))
        .await?;
    let k = kind_for(&path);
    Ok(axum::Json(PreviewInfo {
        kind: k.kind.into(),
        mime: k.mime.into(),
        size,
        streamable: k.streamable,
        truncated: false,
        archive_supported: path.to_ascii_lowercase().ends_with(".zip"),
    }))
}

pub async fn info(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<PreviewInfo>> {
    let t = by_id(&state, &p, id).await?;
    info_at(&state, t).await
}

pub async fn info_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
) -> ApiResult<axum::Json<PreviewInfo>> {
    let t = target(&state, &p, sid, &q.path).await?;
    info_at(&state, t).await
}

/// Parses a single `bytes=a-b` range against `len`.
fn parse_range(h: &str, len: u64) -> Option<(u64, u64)> {
    let spec = h.strip_prefix("bytes=")?;
    if spec.contains(',') || len == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", suffix) => {
            let n: u64 = suffix.parse().ok()?;
            if n == 0 {
                return None;
            }
            (len.saturating_sub(n), len - 1)
        }
        (s, "") => (s.parse().ok()?, len - 1),
        (s, e) => (s.parse().ok()?, e.parse::<u64>().ok()?.min(len - 1)),
    };
    (start <= end && start < len).then_some((start, end))
}

/// Streams the bytes with single-range support (§9.4) and untrusted-content
/// headers: script-capable types are served as text/plain, under a sandbox CSP.
pub async fn raw(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let t = by_id(&state, &p, id).await?;
    raw_at(&state, t, &headers).await
}

pub async fn raw_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let t = target(&state, &p, sid, &q.path).await?;
    raw_at(&state, t, &headers).await
}

async fn raw_at(
    state: &AppState,
    (sid, fpath): (i64, String),
    headers: &HeaderMap,
) -> ApiResult<Response> {
    let path = fpath.clone();
    let (link, opened) = state
        .db
        .read(move |c| {
            let prov = catalog::provider(c, sid)?;
            Ok(match prov.link(&path)? {
                Some(url) => (Some(url), None),
                None => (None, Some(prov.open(&path)?)),
            })
        })
        .await?;
    if let Some(url) = link {
        return Ok(axum::response::Redirect::to(&url).into_response());
    }
    let (mut file, fi) = opened.ok_or_else(|| Error::internal("no file"))?;
    let len = fi.size.max(0) as u64;
    let k = kind_for(&fpath);
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let (status, start, end) = match range {
        None => (StatusCode::OK, 0, len.saturating_sub(1)),
        Some(r) => match parse_range(r, len) {
            Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
            None => {
                let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                res.headers_mut().insert(
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes */{len}")).map_err(Error::internal)?,
                );
                return Ok(res);
            }
        },
    };
    let count = if len == 0 { 0 } else { end - start + 1 };
    file.seek(SeekFrom::Start(start))?;
    let body = Body::from_stream(ReaderStream::new(
        tokio::fs::File::from_std(file).take_async(count),
    ));

    let mut res = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, k.mime)
        .header(header::CONTENT_LENGTH, count)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_DISPOSITION,
            format!("inline; filename=\"{}\"", sanitize_filename(file_name(&fpath))),
        )
        .header(header::CACHE_CONTROL, "private, max-age=300")
        // Frameable only by our own UI (preview drawer); PDFs need the browser
        // viewer, so the sandbox applies to everything else.
        .header("x-frame-options", "SAMEORIGIN")
        .header(
            header::CONTENT_SECURITY_POLICY,
            if k.kind == "pdf" {
                "default-src 'none'; frame-ancestors 'self'"
            } else {
                "default-src 'none'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'; sandbox; frame-ancestors 'self'"
            },
        )
        .body(body)
        .map_err(Error::internal)?;
    if status == StatusCode::PARTIAL_CONTENT {
        res.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{len}"))
                .map_err(Error::internal)?,
        );
    }
    Ok(res)
}

trait TakeAsync {
    fn take_async(self, n: u64) -> tokio::io::Take<tokio::fs::File>;
}
impl TakeAsync for tokio::fs::File {
    fn take_async(self, n: u64) -> tokio::io::Take<tokio::fs::File> {
        tokio::io::AsyncReadExt::take(self, n)
    }
}

/// The first `TEXT_PREVIEW_CAP` bytes as (lossy) UTF-8 — rendered by the UI as
/// a plain text node, never as HTML.
pub async fn text(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let t = by_id(&state, &p, id).await?;
    text_at(&state, t).await
}

pub async fn text_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let t = target(&state, &p, sid, &q.path).await?;
    text_at(&state, t).await
}

async fn text_at(
    state: &AppState,
    (sid, path): (i64, String),
) -> ApiResult<axum::Json<serde_json::Value>> {
    let cap = state.cfg.text_preview_cap;
    let (text, truncated) = state
        .db
        .read(move |c| {
            let (file, fi) = catalog::provider(c, sid)?.open(&path)?;
            let mut buf = Vec::new();
            file.take(cap).read_to_end(&mut buf)?;
            Ok((
                String::from_utf8_lossy(&buf).into_owned(),
                fi.size as u64 > cap,
            ))
        })
        .await?;
    Ok(axum::Json(
        serde_json::json!({"text": text, "truncated": truncated}),
    ))
}

/// Lists a zip's central directory without extracting (§9.3). Names are
/// normalized for display (zip-slip neutral); the entry count is capped.
pub async fn archive(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<ArchiveListing>> {
    let t = by_id(&state, &p, id).await?;
    archive_at(&state, t).await
}

pub async fn archive_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
) -> ApiResult<axum::Json<ArchiveListing>> {
    let t = target(&state, &p, sid, &q.path).await?;
    archive_at(&state, t).await
}

async fn archive_at(
    state: &AppState,
    (sid, path): (i64, String),
) -> ApiResult<axum::Json<ArchiveListing>> {
    if !path.to_ascii_lowercase().ends_with(".zip") {
        return Err(Error::invalid("archive listing supports zip only").into());
    }
    let entries = state
        .db
        .read(move |c| {
            let (file, fi) = catalog::provider(c, sid)?.open(&path)?;
            if fi.size > ARCHIVE_MAX_SIZE {
                return Err(Error::invalid("archive too large to list"));
            }
            let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file))
                .map_err(|_| Error::invalid("invalid zip"))?;
            let mut out = Vec::new();
            for i in 0..zip.len().min(ARCHIVE_MAX_ENTRIES) {
                let Ok(e) = zip.by_index_raw(i) else { continue };
                let raw = String::from_utf8_lossy(e.name_raw()).replace('\\', "/");
                let name = raw
                    .split('/')
                    .filter(|s| !s.is_empty() && *s != "." && *s != "..")
                    .collect::<Vec<_>>()
                    .join("/");
                out.push(ArchiveEntry {
                    name,
                    size: e.size(),
                    compressed: e.compressed_size(),
                    is_dir: e.is_dir(),
                });
            }
            Ok(out)
        })
        .await?;
    Ok(axum::Json(ArchiveListing { entries }))
}

// ── thumbnails (§9.8) ────────────────────────────────────────────────────────

pub async fn thumbnail(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let f = file_for(&state, &p, id, Action::Read).await?;
    thumb_for(&state, &p, f.storage_id, &f.path).await
}

/// Thumbnail for any path (indexed or not). Folders use their chosen cover,
/// else the first image directly inside (§5.7).
pub async fn thumbnail_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
) -> ApiResult<Response> {
    thumb_for(&state, &p, sid, &q.path).await
}

async fn thumb_for(
    state: &AppState,
    p: &Principal,
    sid: i64,
    raw_path: &str,
) -> ApiResult<Response> {
    let raw = raw_path.to_string();
    let fi = state
        .db
        .read(move |c| catalog::provider(c, sid)?.stat(&raw))
        .await?;
    p.require(state, sid, &fi.path, Action::Read).await?;
    let source: FileInfo = if fi.is_dir {
        let dir = fi.path.clone();
        let cover = state
            .db
            .read(move |c| {
                let prov = catalog::provider(c, sid)?;
                if let Some(row) = catalog::get_file_by_path(c, sid, &dir)? {
                    if let Some(id) = row
                        .thumbnail_path
                        .as_deref()
                        .and_then(|t| t.strip_prefix("file:"))
                        .and_then(|s| s.parse::<i64>().ok())
                    {
                        if let Ok(cover) = catalog::get_file(c, id) {
                            if cover.storage_id == sid {
                                if let Ok(fi) = prov.stat(&cover.path) {
                                    return Ok(Some(fi));
                                }
                            }
                        }
                    }
                }
                Ok(prov
                    .list_dir(&dir)?
                    .into_iter()
                    .find(|e| !e.is_dir && kind_for(&e.path).kind == "image"))
            })
            .await?;
        let cover = cover.ok_or(Error::NotFound)?;
        p.require(state, sid, &cover.path, Action::Read).await?;
        cover
    } else {
        fi
    };
    if kind_for(&source.path).kind != "image" {
        return Err(ApiError(Error::NotFound));
    }
    // Cache key covers path + mtime + size, so edits invalidate naturally.
    let key = hex::encode(Sha256::digest(format!(
        "{sid}\0{}\0{:?}\0{}",
        source.path, source.modified, source.size
    )));
    let cache = state
        .cfg
        .data_dir
        .join("thumbnails")
        .join(&key[..2])
        .join(format!("{key}.png"));
    if let Ok(data) = tokio::fs::read(&cache).await {
        // Refresh the entry's age so eviction is least-recently-used.
        let c2 = cache.clone();
        tokio::task::spawn_blocking(move || {
            if let Ok(f) = std::fs::File::options().write(true).open(&c2) {
                let _ = f.set_modified(std::time::SystemTime::now());
            }
        });
        return Ok(png(data));
    }
    let _slot = state.thumb_slots.acquire().await.map_err(Error::internal)?;
    let spath = source.path.clone();
    let data = state
        .db
        .read(move |c| {
            let (file, _) = catalog::provider(c, sid)?.open(&spath)?;
            let mut buf = Vec::new();
            file.take(THUMB_INPUT_LIMIT).read_to_end(&mut buf)?;
            Ok(buf)
        })
        .await?;
    let thumb =
        tokio::task::spawn_blocking(move || crate::thumbnail::generate(&data, THUMB_MAX_DIM))
            .await
            .map_err(Error::internal)?
            .map_err(|_| Error::NotFound)?;
    if let Some(dir) = cache.parent() {
        if tokio::fs::create_dir_all(dir).await.is_ok() {
            let _ = tokio::fs::write(&cache, &thumb).await;
        }
    }
    Ok(png(thumb))
}

fn png(data: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "private, max-age=86400"),
        ],
        data,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_range("bytes=90-", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=50-500", 100), Some((50, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=5-1", 100), None);
        assert_eq!(parse_range("bytes=0-1,4-5", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }

    #[test]
    fn kinds_and_names() {
        assert_eq!(kind_for("a/B.JPG").kind, "image");
        assert_eq!(kind_for("x.html").mime, "text/plain; charset=utf-8");
        assert_eq!(kind_for("x.svg").kind, "text");
        assert_eq!(kind_for("noext").kind, "unknown");
        assert_eq!(sanitize_filename("a\"b\r\nc\\d.txt"), "abcd.txt");
    }
}
