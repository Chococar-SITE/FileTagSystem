//! Online preview (§9): type detection, Range streaming, text excerpts, zip
//! listing and thumbnails. All content is treated as untrusted (§9.5).

use super::error::{ApiError, ApiResult};
use super::extract::Principal;
use super::files::file_for;
use super::AppState;
use crate::catalog;
use crate::crypto::{new_private_file, private_dir};
use crate::disk::{answers, finished, Disk, Held};
use crate::error::{Error, Result};
use crate::models::Action;
use crate::perm::Resolver;
use crate::storage::{open_permitted, Content, FileInfo, Place, Provider, Remote};
use crate::thumbnail;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use filetag_shared::paths::file_name;
use filetag_shared::{ArchiveEntry, ArchiveListing, PreviewInfo, Transcode};
use futures_util::stream::{poll_fn, StreamExt};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_util::io::ReaderStream;

const THUMB_MAX_DIM: u32 = 256;
const THUMB_INPUT_LIMIT: u64 = 50 << 20;
/// For the thumbnail of a video or a PDF. Then there is an icon: a browser has
/// few connections, and needs them for more than pictures. Longer than a disk
/// has to answer: that it does not is what the viewer should hear.
const MEDIA_WAIT: Duration = Duration::from_secs(crate::disk::PATIENCE.as_secs() + 5);
/// A disk that takes this long to open a file, just after it has done so, has
/// not been answering.
const STALL: Duration = Duration::from_secs(1);
const ARCHIVE_MAX_ENTRIES: usize = 10_000;
/// Bytes of a zip's index read before giving up. Every entry is kept in
/// memory, so a crafted archive that is nothing but index would exhaust it.
const ARCHIVE_INDEX_LIMIT: u64 = 16 << 20;
/// Extra fields in such an index: one of 4 bytes takes many times that in
/// memory. An ordinary archive, with two or three for each file, reaches the
/// limit above first.
const ARCHIVE_MAX_FIELDS: usize = 500_000;
/// Characters of one name that are listed, and bytes that all of them may take
/// in the answer: it stays in memory until the viewer has taken it.
const ARCHIVE_NAME_LIMIT: usize = 1000;
const ARCHIVE_NAMES_LIMIT: usize = 2 << 20;

/// Fails reads once `left` bytes have been handed out.
struct Metered<R> {
    inner: R,
    left: Rc<Cell<u64>>,
}

impl<R: Read> Read for Metered<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        answers();
        match self.left.get().checked_sub(n as u64) {
            Some(rest) if rest > 0 => {
                self.left.set(rest);
                Ok(n)
            }
            _ => {
                self.left.set(0);
                Err(std::io::Error::other("archive index too large"))
            }
        }
    }
}

impl<R: Seek> Seek for Metered<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Refuses the end record of a zip64 archive if it claims a larger index than
/// we would read, and sets `left` to 0. The zip crate reserves memory for whatever that
/// record claims, before it reads on, and a program that cannot get the memory
/// it asks for ends at once. The same for too many extra fields.
struct Plausible<R> {
    inner: R,
    left: Rc<Cell<u64>>,
    /// The lengths of the name, the extra fields and the comment that follow
    /// the header just read, until each of them has been read.
    parts: [u16; 3],
    fields: usize,
}

impl<R> Plausible<R> {
    fn too_large(&self) -> std::io::Result<()> {
        self.left.set(0);
        Err(std::io::Error::other("archive index too large"))
    }
}

/// How many extra fields there are in `part`: each is a kind, a length, and
/// that many bytes.
fn count_fields(mut part: &[u8]) -> usize {
    let mut n = 0;
    while let [_, _, a, b, rest @ ..] = part {
        n += 1;
        part = rest
            .get(usize::from(u16::from_le_bytes([*a, *b]))..)
            .unwrap_or_default();
    }
    n
}

impl<R: Read> Read for Plausible<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }

    /// The crate reads each record in one go, and each part that follows it.
    fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        self.inner.read_exact(buf)?;
        let number = |at: usize| {
            let bytes = buf.get(at..at + 8)?;
            Some(u64::from_le_bytes(bytes.try_into().ok()?))
        };
        if let (true, Some(length), Some(entries)) =
            (buf.starts_with(b"PK\x06\x06"), number(4), number(32))
        {
            // No entry takes less than 46 bytes.
            if length.max(entries.saturating_mul(46)) > ARCHIVE_INDEX_LIMIT {
                return self.too_large();
            }
        }
        if let Some(part) = self.parts.iter().position(|length| *length > 0) {
            self.parts[part] = 0;
            if part == 1 {
                self.fields += count_fields(buf);
            }
        } else if buf.len() == 46 && buf.starts_with(b"PK\x01\x02") {
            self.parts = [28, 30, 32].map(|at| u16::from_le_bytes([buf[at], buf[at + 1]]));
        }
        if self.fields > ARCHIVE_MAX_FIELDS {
            return self.too_large();
        }
        Ok(())
    }
}

impl<R: Seek> Seek for Plausible<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        // It starts anew, maybe after a header that was cut off.
        self.parts = [0; 3];
        self.inner.seek(pos)
    }
}

pub struct Kind {
    pub kind: &'static str,
    pub mime: &'static str,
    pub streamable: bool,
}

pub fn kind_for(path: &str) -> Kind {
    // `README` counts as its own extension.
    let name = file_name(path).to_ascii_lowercase();
    let ext = name.rsplit_once('.').map_or(name.as_str(), |(_, e)| e);
    let (kind, mime, streamable) = match ext {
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
        // Hardly any browser plays these: see `video_by_path`.
        "mkv" => ("video", "video/x-matroska", true),
        "ogv" | "ogm" => ("video", "video/ogg", true),
        "avi" | "divx" => ("video", "video/x-msvideo", true),
        "flv" | "f4v" => ("video", "video/x-flv", true),
        "wmv" | "asf" => ("video", "video/x-ms-wmv", true),
        "mpg" | "mpeg" | "m2v" | "vob" => ("video", "video/mpeg", true),
        "m2ts" | "mts" => ("video", "video/mp2t", true),
        "3gp" | "3g2" => ("video", "video/3gpp", true),
        "rm" | "rmvb" => ("video", "application/vnd.rn-realmedia", true),
        "mp3" => ("audio", "audio/mpeg", true),
        "aac" => ("audio", "audio/aac", true),
        "m4a" => ("audio", "audio/mp4", true),
        "ogg" => ("audio", "audio/ogg", true),
        "opus" => ("audio", "audio/opus", true),
        "wav" => ("audio", "audio/wav", true),
        "flac" => ("audio", "audio/flac", true),
        "txt" | "text" | "md" | "markdown" | "rst" | "tex" | "csv" | "tsv" | "log" | "nfo"
        | "diz" | "json" | "jsonl" | "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf"
        | "properties" | "reg" | "xml" | "html" | "htm" | "svg" | "css" | "scss" | "less"
        | "srt" | "ass" | "ssa" | "vtt" | "lrc" | "cue" | "m3u" | "m3u8" | "pls" | "opml"
        | "go" | "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "vue" | "rs" | "py" | "c" | "h"
        | "cc" | "cpp" | "hpp" | "cs" | "java" | "kt" | "swift" | "rb" | "php" | "pl" | "lua"
        | "r" | "sql" | "sh" | "bat" | "cmd" | "ps1" | "gd" | "shader" | "glsl" | "hlsl"
        | "diff" | "patch" | "sha256" | "md5" | "sfv" | "url" | "readme" | "license"
        | "changelog" | "makefile" | "dockerfile" => ("text", "text/plain; charset=utf-8", false),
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

/// [`kind_for`], with a look at the content of a `.ts`: that is TypeScript, or a
/// recorded video (MPEG-TS), whose packets of 188 bytes all begin with a `G`.
fn kind_in(path: &str, file: &mut Content) -> Kind {
    let mut head = Vec::new();
    if is_ts(path) && file.take(377).read_to_end(&mut head).is_ok() {
        let packet_at = |i: usize| head.get(i) == Some(&b'G');
        if packet_at(0) && packet_at(188) && packet_at(376) {
            return kind_for("a.m2ts");
        }
    }
    kind_for(path)
}

fn is_ts(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".ts")
}

/// Does the caller already have the version `etag`?
fn is_known(headers: &HeaderMap, etag: &str) -> bool {
    let known = headers.get(header::IF_NONE_MATCH);
    known.and_then(|v| v.to_str().ok()).is_some_and(|known| {
        known
            .split(',')
            .map(|t| t.trim().trim_start_matches("W/"))
            .any(|t| t == etag || t == "*")
    })
}

/// `how` (`inline` or `attachment`) with the name to save under. The plain form
/// is for old clients: headers are ASCII, so everything else is replaced there —
/// as is whatever could end the quoted text. The other form carries the real
/// name.
pub fn content_disposition(how: &str, name: &str) -> String {
    let plain: String = name
        .chars()
        .map(|c| match c {
            '"' | '\\' | '%' => '_',
            ' '..='~' => c,
            _ => '_',
        })
        .collect();
    let full = filetag_shared::enc(name);
    format!("{how}; filename=\"{plain}\"; filename*=UTF-8''{full}")
}

#[derive(Deserialize)]
pub struct PathQuery {
    #[serde(default)]
    path: String,
}

/// Resolves `?path=` in a storage to a normalized file path and checks `read`.
async fn target(state: &AppState, p: &Principal, sid: i64, raw: &str) -> ApiResult<(i64, String)> {
    let fi = state.stat_for(p, sid, raw, Action::Read).await?;
    if fi.is_dir {
        return Err(Error::IsDir.into());
    }
    Ok((sid, fi.path))
}

async fn by_id(state: &AppState, p: &Principal, id: i64) -> ApiResult<(i64, String)> {
    let f = file_for(state, p, id, Action::Read).await?;
    Ok((f.storage_id, f.path))
}

async fn info_at(
    state: &AppState,
    p: &Principal,
    (sid, path): (i64, String),
) -> ApiResult<axum::Json<PreviewInfo>> {
    let p2 = path.clone();
    let rules = state.resolver(p, sid).await?;
    let (size, k, local) = state
        .files(sid, move |prov| {
            let may = |fi: &_| rules.check_item(fi, Action::Read);
            // Also tells whether the server itself may read it.
            let (mut file, fi) = open_permitted(prov, &p2, may)?;
            let kind = kind_in(&p2, &mut file);
            Ok((fi.size, kind, matches!(file, Content::Local(_))))
        })
        .await?;
    let transcode = if k.kind != "video" || state.transcoder().await.is_none() {
        Transcode::Unavailable
    } else if !local {
        Transcode::Remote
    } else if state
        .stat_for(p, sid, &path, Action::Transcode)
        .await
        .is_ok()
    {
        Transcode::Allowed
    } else {
        Transcode::Denied
    };
    Ok(axum::Json(PreviewInfo {
        kind: k.kind.into(),
        mime: k.mime.into(),
        size,
        streamable: k.streamable,
        archive_supported: path.to_ascii_lowercase().ends_with(".zip"),
        transcode,
    }))
}

pub async fn info(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<PreviewInfo>> {
    let t = by_id(&state, &p, id).await?;
    info_at(&state, &p, t).await
}

pub async fn info_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
) -> ApiResult<axum::Json<PreviewInfo>> {
    let t = target(&state, &p, sid, &q.path).await?;
    info_at(&state, &p, t).await
}

#[derive(Debug, PartialEq, Eq)]
enum Range {
    /// No usable range: send everything. A header that is malformed, or asks
    /// for several ranges, is to be ignored (RFC 9110 §14.2), not refused.
    Whole,
    Part(u64, u64),
    /// Well-formed, but beyond the end.
    Unsatisfiable,
}

/// Parses a single `bytes=a-b` range against `len`.
fn parse_range(h: &str, len: u64) -> Range {
    let parse = || -> Option<(Option<u64>, Option<u64>)> {
        let (a, b) = h.trim().strip_prefix("bytes=")?.split_once('-')?;
        let num = |s: &str| match s.trim() {
            "" => Some(None),
            s => s.parse::<u64>().ok().map(Some),
        };
        Some((num(a)?, num(b)?))
    };
    match parse() {
        Some((Some(s), Some(e))) if s > e => Range::Whole,
        Some((Some(s), _)) if s >= len => Range::Unsatisfiable,
        Some((Some(s), e)) => Range::Part(s, e.unwrap_or(u64::MAX).min(len - 1)),
        Some((None, Some(n))) if n == 0 || len == 0 => Range::Unsatisfiable,
        Some((None, Some(n))) => Range::Part(len.saturating_sub(n), len - 1),
        _ => Range::Whole,
    }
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
    raw_at(&state, &p, t, &headers).await
}

pub async fn raw_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let t = target(&state, &p, sid, &q.path).await?;
    raw_at(&state, &p, t, &headers).await
}

async fn raw_at(
    state: &AppState,
    p: &Principal,
    (sid, fpath): (i64, String),
    headers: &HeaderMap,
) -> ApiResult<Response> {
    let path = fpath.clone();
    let rules = state.resolver(p, sid).await?;
    let (link, opened) = state
        .files(sid, move |prov| {
            Ok(match prov.link(&path)? {
                Some(url) => (Some(url), None),
                None => {
                    let may = |fi: &_| rules.check_item(fi, Action::Read);
                    let (mut file, fi) = open_permitted(prov, &path, may)?;
                    let kind = kind_in(&path, &mut file);
                    (None, Some((file, fi, kind)))
                }
            })
        })
        .await?;
    if let Some(url) = link {
        return Ok(axum::response::Redirect::to(&url).into_response());
    }
    let (mut file, fi, k) = opened.ok_or_else(|| Error::internal("no file"))?;
    let len = fi.size.max(0) as u64;
    let etag = fi
        .modified
        .map(|m| format!("\"{:x}-{:x}\"", fi.size, m.unix_timestamp_nanos()));

    let mut res = Response::builder()
        .header(header::CONTENT_TYPE, k.mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_DISPOSITION,
            content_disposition("inline", file_name(&fpath)),
        )
        .header(header::CACHE_CONTROL, "private, no-cache")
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
        );
    if let Some(etag) = &etag {
        res = res.header(header::ETAG, etag);
        if is_known(headers, etag) {
            // With the headers above: they replace those the browser has kept.
            let res = res.status(StatusCode::NOT_MODIFIED).body(Body::empty());
            return Ok(res.map_err(Error::internal)?);
        }
    }

    // The rest of another version would not fit what the caller has.
    let same = headers
        .get(header::IF_RANGE)
        .is_none_or(|v| etag.is_some_and(|e| v.as_bytes() == e.as_bytes()));
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let range = range.filter(|_| same);
    let (status, start, end) = match range.map_or(Range::Whole, |r| parse_range(r, len)) {
        Range::Whole => (StatusCode::OK, 0, len.saturating_sub(1)),
        Range::Part(s, e) => (StatusCode::PARTIAL_CONTENT, s, e),
        Range::Unsatisfiable => {
            let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            res.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{len}")).map_err(Error::internal)?,
            );
            return Ok(res);
        }
    };
    let count = if len == 0 { 0 } else { end - start + 1 };
    file.seek(SeekFrom::Start(start))?;
    // Each piece is a trip to another thread; by default they have only 4 KiB.
    let piece = count.clamp(1, 256 << 10) as usize;
    let body = match file {
        Content::Local(file) => {
            let mut data = file.map(|file| {
                let file = tokio::fs::File::from_std(file).take_async(count);
                ReaderStream::with_capacity(file, piece)
            });
            Body::from_stream(poll_fn(move |cx| data.poll_next_unpin(cx)))
        }
        Content::Remote(file) => {
            let (_, disk) = state.place(sid).await?;
            Body::from_stream(pieces(disk, file, count, piece))
        }
    };

    let mut res = res
        .status(status)
        .header(header::CONTENT_LENGTH, count)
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

/// The next `left` bytes of a file on another machine.
fn pieces(
    disk: Arc<Disk>,
    file: Box<dyn Remote>,
    left: u64,
    piece: usize,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> {
    futures_util::stream::try_unfold((disk, file, left), move |(disk, file, left)| async move {
        if left == 0 {
            return Ok(None);
        }
        let mut file = file;
        let read = disk.run(move || {
            let mut buf = vec![0; left.min(piece as u64) as usize];
            let n = file.read(&mut buf)?;
            if n == 0 {
                return Err(Error::internal("the file ended early"));
            }
            buf.truncate(n);
            Ok((Bytes::from(buf), file, left - n as u64))
        });
        let (bytes, file, left) = read.await.map_err(std::io::Error::other)?;
        Ok(Some((bytes, (disk, file, left))))
    })
}

#[derive(Deserialize)]
pub struct VideoQuery {
    #[serde(default)]
    path: String,
    /// Seconds into the video.
    #[serde(default)]
    start: f64,
    /// Tells the caller's players apart: each has one conversion at a time.
    #[serde(default)]
    player: String,
}

/// A video converted by the server's GPU while it is sent, for browsers that
/// cannot play the file itself (§9.9). Takes `transcode` besides `read`.
/// `X-Duration` is the length of the whole video.
pub async fn video_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<VideoQuery>,
) -> ApiResult<Response> {
    let (sid, path) = target(&state, &p, sid, &q.path).await?;
    let may = state.stat_for(&p, sid, &path, Action::Transcode).await;
    if may.is_err() {
        return Err(Error::Forbidden("you may not have videos converted".into()).into());
    }
    let cannot = || Error::invalid("this video cannot be converted");
    if !(q.start.is_finite() && q.start >= 0.0) || q.player.len() > 64 {
        return Err(cannot().into());
    }
    let Some(transcoder) = state.transcoder().await else {
        return Err(Error::conflict("this server cannot convert videos").into());
    };
    let rules = state.resolver(&p, sid).await?;
    let (file, on_disk) = state
        .files(sid, move |prov| {
            let may = |fi: &_| {
                rules.check_item(fi, Action::Read) && rules.check_item(fi, Action::Transcode)
            };
            let (mut file, _) = open_permitted(prov, &path, may)?;
            if kind_in(&path, &mut file).kind != "video" {
                return Err(cannot());
            }
            // ffmpeg gets an open file, and must be able to jump about in it.
            let Content::Local(file) = file else {
                return Err(Error::invalid("videos on this storage cannot be converted"));
            };
            Ok((file, on_disk(prov, &path)?))
        })
        .await?;
    let player = (p.user_id, q.player);
    let video = transcoder.start(file, on_disk, q.start, player).await?;
    let mut res = Response::builder()
        .header(header::CONTENT_TYPE, video.mime)
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        )
        // nginx would take in the whole video at once, however slowly it is
        // watched, and keep the GPU busy with that.
        .header("x-accel-buffering", "no");
    if let Some(d) = video.duration {
        res = res.header("x-duration", format!("{d:.3}"));
    }
    Ok(res.body(video.body).map_err(Error::internal)?)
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
    text_at(&state, &p, t).await
}

pub async fn text_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let t = target(&state, &p, sid, &q.path).await?;
    text_at(&state, &p, t).await
}

async fn text_at(
    state: &AppState,
    p: &Principal,
    (sid, path): (i64, String),
) -> ApiResult<axum::Json<serde_json::Value>> {
    let cap = state.cfg.text_preview_cap;
    let rules = state.resolver(p, sid).await?;
    let (text, truncated) = state
        .files(sid, move |prov| {
            let (file, fi) = open_permitted(prov, &path, |fi| rules.check_item(fi, Action::Read))?;
            let mut buf = Vec::new();
            file.take(cap).read_to_end(&mut buf)?;
            let cut = fi.size as u64 > cap;
            Ok((crate::text::decode(&buf, cut), cut))
        })
        .await?;
    Ok(axum::Json(
        serde_json::json!({"text": text, "truncated": truncated}),
    ))
}

/// Lists a zip's central directory without extracting (§9.3). Names are
/// normalized for display (zip-slip neutral); their number and length are capped.
pub async fn archive(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<ArchiveListing>> {
    let t = by_id(&state, &p, id).await?;
    archive_at(&state, &p, t).await
}

pub async fn archive_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
) -> ApiResult<axum::Json<ArchiveListing>> {
    let t = target(&state, &p, sid, &q.path).await?;
    archive_at(&state, &p, t).await
}

async fn archive_at(
    state: &AppState,
    p: &Principal,
    (sid, path): (i64, String),
) -> ApiResult<axum::Json<ArchiveListing>> {
    if !path.to_ascii_lowercase().ends_with(".zip") {
        return Err(Error::invalid("archive listing supports zip only").into());
    }
    let rules = state.resolver(p, sid).await?;
    let (_, disk) = state.place(sid).await?;
    let listing = disk.listing().await?;
    let (entries, total) = state
        .files(sid, move |prov| {
            // Held until the work is done, also if the viewer has gone.
            let _listing = listing;
            let (file, _) = open_permitted(prov, &path, |fi| rules.check_item(fi, Action::Read))?;
            let left = Rc::new(Cell::new(ARCHIVE_INDEX_LIMIT));
            let reader = Plausible {
                inner: std::io::BufReader::new(Metered {
                    inner: file,
                    left: left.clone(),
                }),
                left: left.clone(),
                parts: [0; 3],
                fields: 0,
            };
            let zip = zip::ZipArchive::new(reader).map_err(|_| {
                Error::invalid(if left.get() == 0 {
                    "archive too large to list"
                } else {
                    "invalid zip"
                })
            })?;
            let (mut out, mut names) = (Vec::new(), Vec::new());
            for i in 0..zip.len().min(ARCHIVE_MAX_ENTRIES) {
                let Ok(e) = zip.by_index_data(i) else {
                    continue;
                };
                names.push(e.name_raw().to_vec());
                out.push(ArchiveEntry {
                    name: String::new(),
                    size: e.size(),
                    compressed: e.compressed_size(),
                    is_dir: e.is_dir(),
                });
            }
            let total = zip.len();
            drop(zip);
            finished();
            let mut room = ARCHIVE_NAMES_LIMIT;
            let mut listed = 0;
            // Cut only now: half a character would make a name look like one
            // in an older encoding.
            for (e, name) in out.iter_mut().zip(crate::text::decode_names(names)) {
                e.name = shown(&name);
                // JSON writes a control character as `\u0001`.
                let control = e.name.bytes().filter(u8::is_ascii_control).count();
                let Some(rest) = room.checked_sub(e.name.len() + 5 * control) else {
                    break;
                };
                room = rest;
                listed += 1;
            }
            out.truncate(listed);
            Ok((out, total))
        })
        .await?;
    Ok(axum::Json(ArchiveListing { entries, total }))
}

/// The name of an entry as it is listed: no way out of the archive, and no
/// longer than anybody reads.
fn shown(name: &str) -> String {
    let mut out = String::new();
    let parts = name.split(['/', '\\']);
    for part in parts.filter(|s| !matches!(*s, "" | "." | "..")) {
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(part);
    }
    if let Some((end, _)) = out.char_indices().nth(ARCHIVE_NAME_LIMIT) {
        out.truncate(end);
        out.push('…');
        out.shrink_to_fit();
    }
    out
}

// ── thumbnails (§9.8) ────────────────────────────────────────────────────────

pub async fn thumbnail(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let f = file_for(&state, &p, id, Action::Read).await?;
    thumb_for(&state, &p, f.storage_id, &f.path, &headers).await
}

/// Thumbnail for any path (indexed or not). Folders use their chosen cover,
/// else the first picture directly inside (§5.7).
pub async fn thumbnail_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    thumb_for(&state, &p, sid, &q.path, &headers).await
}

async fn thumb_for(
    state: &AppState,
    p: &Principal,
    sid: i64,
    raw_path: &str,
    headers: &HeaderMap,
) -> ApiResult<Response> {
    let fi = state.stat_for(p, sid, raw_path, Action::Read).await?;
    let source: FileInfo = if fi.is_dir {
        let dir = fi.path.clone();
        // The chosen cover, else the first picture in the folder that the
        // caller may see, else the first PDF or video.
        let d2 = dir.clone();
        let chosen: Option<String> = state
            .db
            .read(move |c| {
                let id = catalog::get_file_by_path(c, sid, &d2)?
                    .and_then(|row| row.thumbnail_path)
                    .and_then(|t| t.strip_prefix("file:")?.parse::<i64>().ok());
                Ok(id
                    .and_then(|id| catalog::get_file(c, id).ok())
                    .filter(|cover| cover.storage_id == sid)
                    .map(|cover| cover.path))
            })
            .await?;
        let rules = state.resolver(p, sid).await?;
        let cover = state
            .files(sid, move |prov| {
                if let Some(fi) = chosen
                    // One that has no thumbnail is as good as none.
                    .filter(|p| thumb_rank(p).is_some())
                    .and_then(|p| prov.stat(&p).ok())
                    .filter(|fi| rules.check_item(fi, Action::Read))
                {
                    return Ok(Some(fi));
                }
                let visible = |e: &FileInfo| !e.is_dir && rules.check_item(e, Action::Read);
                let items = prov.list_dir(&dir)?.into_iter();
                Ok(items
                    .filter_map(|e| Some((thumb_rank(&e.path)?, e)))
                    .filter(|(_, e)| visible(e))
                    .min_by_key(|(rank, _)| *rank)
                    .map(|(_, e)| e))
            })
            .await?;
        let cover = cover.ok_or(Error::NotFound)?;
        state.stat_for(p, sid, &cover.path, Action::Read).await?
    } else {
        fi
    };
    let Some(rank) = thumb_rank(&source.path) else {
        return Err(ApiError(Error::NotFound));
    };
    // Cache key covers path + mtime + size, so edits invalidate naturally;
    // and a version, for changes in how thumbnails are made. The path is where
    // the picture really is: a link may be replaced by something else. What
    // makes the thumbnail depends on the name of the link, though.
    let key = hex::encode(Sha256::digest(format!(
        "2\0{sid}\0{}\0{:?}\0{}\0{rank}",
        source.real.as_ref().unwrap_or(&source.path),
        source.modified,
        source.size
    )));
    // What the browser asks with whether its copy is still good. Not the key
    // itself: who is shown a link is not told where it leads, and with that
    // could try names at home until they give the same.
    let etag = etag_of(&state.etag_key, &key);
    if is_known(headers, &etag) {
        return Ok((StatusCode::NOT_MODIFIED, thumb_headers(etag)).into_response());
    }
    let cache = state
        .cfg
        .data_dir
        .join("thumbnails")
        .join(&key[..2])
        .join(key);
    if let Ok(data) = tokio::fs::read(&cache).await {
        let data = kept(data)?;
        // Refresh the entry's age so eviction is least-recently-used.
        let c2 = cache.clone();
        tokio::task::spawn_blocking(move || {
            if let Ok(f) = std::fs::File::options().write(true).open(&c2) {
                let _ = f.set_modified(SystemTime::now());
            }
        });
        return Ok(thumb_response(etag, data));
    }
    let rules = state.resolver(p, sid).await?;
    let (place, disk) = state.place(sid).await?;
    if rank != PICTURE {
        // Other programs only take files on this machine.
        if !matches!(place, Place::Local(_)) {
            return Err(ApiError(Error::NotFound));
        }
        let share = state.media_share(p.user_id, sid);
        let thumb = media_thumb(state, disk, share, sid, source, rules, cache);
        let thumb = timeout(MEDIA_WAIT, thumb).await;
        return Ok(thumb_response(etag, thumb.map_err(|_| Error::NotFound)??));
    }
    let size = (source.size.max(0) as u64).min(THUMB_INPUT_LIMIT);
    let picture = disk.picture(size).await?;
    let (buf, same, picture) = state
        .files(sid, move |prov| {
            let may = |fi: &_| rules.check_item(fi, Action::Read);
            let (file, fi) = open_permitted(prov, &source.path, may)?;
            let mut buf = Vec::with_capacity(size as usize);
            let mut file = file.take(size);
            while file.by_ref().take(1 << 20).read_to_end(&mut buf)? > 0 {
                answers();
            }
            Ok((buf, fi == source, picture))
        })
        .await?;
    // Not before: a disk that hangs must not hold up the pictures of others.
    let slot = state.thumb_slots.clone().acquire_owned().await;
    let slot = slot.map_err(Error::internal)?;
    let (itself, runtime) = (state.cfg.itself.clone(), Handle::current());
    let wait = state.picture_wait;
    let thumb = tokio::task::spawn_blocking(move || {
        // Held until the work is done, also if the viewer has gone.
        let _held = slot;
        // Somebody may have asked for the same one meanwhile.
        if let Ok(data) = std::fs::read(&cache) {
            return kept(data);
        }
        let thumb = draw(itself.as_deref(), &disk, &runtime, picture, buf, wait);
        let Some(thumb) = thumb.transpose() else {
            // Tried again soon, but not whenever somebody opens the folder:
            // until then the program had the place of another picture, and
            // of the memory for them what this one may take.
            let other = same.then(|| keep_for_now(&cache)).flatten();
            return other.ok_or(Error::NotAnswering);
        };
        finish(thumb, &cache, same)
    })
    .await
    .map_err(Error::internal)??;
    Ok(thumb_response(etag, thumb))
}

/// The thumbnail of the picture `data`, which is in memory by `leave`. Another
/// copy of the program, `itself`, makes it of a picture whose decoder may take
/// any amount of memory (see [`thumbnail::apart`]), and may `wait` for it:
/// `None` if it has not made one by then. Without such a copy there is no
/// thumbnail of those, as with PDFs.
fn draw(
    itself: Option<&std::path::Path>,
    disk: &Arc<Disk>,
    runtime: &Handle,
    leave: crate::disk::Taken,
    data: Vec<u8>,
    wait: Duration,
) -> Result<Option<Vec<u8>>> {
    let Some(bytes) = thumbnail::apart(&data) else {
        return thumbnail::generate(&data, THUMB_MAX_DIM).map(Some);
    };
    let itself = itself.ok_or(Error::NotFound)?;
    let place = Arc::new(disk.drawing(leave)?);
    let lent = thumbnail::lend(bytes).ok_or_else(|| Error::invalid("too large"))?;
    let made = crate::pdf::thumbnail(itself, data, THUMB_MAX_DIM, lent, place, wait);
    runtime.block_on(made)
}

/// A key for [`etag_of`], separated from the JWT signing key it comes from.
pub(super) fn etag_key(jwt_key: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"filetag thumbnail etag v1\0");
    h.update(jwt_key);
    h.finalize().into()
}

/// The ETag of the thumbnail that the cache keeps as `name`.
fn etag_of(key: &[u8; 32], name: &str) -> String {
    let mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    let tag = mac.chain_update(name).finalize().into_bytes();
    format!("\"{}\"", hex::encode(tag))
}

/// The thumbnail of a video or a PDF. Another program makes a picture of it.
async fn media_thumb(
    state: &AppState,
    disk: Arc<Disk>,
    share: Arc<Semaphore>,
    sid: i64,
    source: FileInfo,
    rules: Resolver,
    cache: std::path::PathBuf,
) -> ApiResult<Vec<u8>> {
    let share = share.acquire_owned().await.map_err(Error::internal)?;
    let program = Arc::new(disk.program().await?);
    let source = Arc::new((source, rules));
    // Before there is a place for the program: a disk that hangs must not take
    // it from others.
    let mut opened = open_for_program(state, sid, &source).await?;
    let slot = state.media_slots.clone().acquire_owned().await;
    let slot = slot.map_err(Error::internal)?;
    if cfg!(not(unix)) {
        // There the program opens it again, by its path. That may lead
        // elsewhere since.
        opened = open_for_program(state, sid, &source).await?;
    }
    let (file, is_current, on_disk, _) = opened;
    // Somebody may have asked for the same one meanwhile.
    if let Ok(data) = tokio::fs::read(&cache).await {
        return Ok(kept(data)?);
    }
    let state = state.clone();
    // A task: finished, and the places held, also if the viewer has gone.
    let made = tokio::spawn(async move {
        let _share = share;
        let picture = if thumb_rank(&source.0.path) == Some(PDF) {
            let itself = state.cfg.itself.as_ref().ok_or(Error::NotFound)?;
            crate::pdf::first_page(itself, file, source.0.size, program).await
        } else {
            crate::transcode::frame(&state.cfg.ffmpeg, file, &on_disk, program).await
        };
        drop(slot);
        if matches!(picture, Err(Error::Invalid(_))) {
            // Or was it the disk that failed the program, or kept it waiting?
            let (.., took) = open_for_program(&state, sid, &source).await?;
            if took > STALL {
                return Err(Error::NotAnswering.into());
            }
        }
        let work = move || {
            let thumb = picture.and_then(|p| thumbnail::generate(&p, THUMB_MAX_DIM));
            finish(thumb, &cache, is_current)
        };
        let thumb = tokio::task::spawn_blocking(work).await;
        Ok(thumb.map_err(Error::internal)??)
    });
    made.await.map_err(Error::internal)?
}

/// Opens a file for another program; also tells whether it is still the same,
/// where it is on systems where a program cannot be given an opened file, and
/// how long the disk took. Reads from it, too: a disk that has been asleep
/// starts now, not in the time the program has.
async fn open_for_program(
    state: &AppState,
    sid: i64,
    source: &Arc<(FileInfo, Resolver)>,
) -> ApiResult<(Held<File>, bool, std::path::PathBuf, Duration)> {
    let source = source.clone();
    let open = move |prov: &dyn Provider| {
        let (source, rules) = &*source;
        let may = |fi: &_| rules.check_item(fi, Action::Read);
        let start = Instant::now();
        let (file, fi) = open_permitted(prov, &source.path, may)?;
        let Content::Local(mut file) = file else {
            return Err(Error::NotFound);
        };
        file.by_ref().take(1).read_to_end(&mut Vec::new())?;
        file.rewind()?;
        let on_disk = on_disk(prov, &source.path)?;
        Ok((file, fi == *source, on_disk, start.elapsed()))
    };
    state.files(sid, open).await
}

/// Where ffmpeg finds a file, on systems where it cannot be given the opened
/// one.
fn on_disk(prov: &dyn Provider, path: &str) -> Result<std::path::PathBuf> {
    if cfg!(unix) {
        Ok(Default::default())
    } else {
        prov.local_path(path)?.ok_or(Error::NotFound)
    }
}

/// Keeps the thumbnail `thumb` if that `is_current`. If there cannot be one,
/// it keeps an empty file: finding out again each time somebody opens the
/// folder would cost most for the worst files. Somebody else who asked at the
/// same time may have been luckier: then it is theirs that stays, and is shown.
fn finish(thumb: Result<Vec<u8>>, cache: &std::path::Path, is_current: bool) -> Result<Vec<u8>> {
    // Not of another file that has taken its place just now.
    let thumb = match thumb {
        Err(Error::Invalid(_)) if is_current => keep_none(cache, None).unwrap_or_default(),
        Err(Error::Invalid(_)) => Vec::new(),
        thumb => {
            let thumb = thumb?;
            if is_current {
                keep(cache, &thumb);
            }
            thumb
        }
    };
    kept(thumb)
}

/// What [`finish`] kept.
fn kept(thumb: Vec<u8>) -> Result<Vec<u8>> {
    if thumb.is_empty() {
        return Err(Error::NotFound);
    }
    Ok(thumb)
}

/// Puts a thumbnail in the cache, all of it at once: another request may be
/// about to read it. Without a cache (a full disk, say) things only take longer.
/// Only the server's account can read there: a thumbnail shows what is in a
/// file, to whoever may read that or not.
fn keep(cache: &std::path::Path, thumb: &[u8]) {
    use std::io::Write;
    let part = cache.with_extension(crate::crypto::random_hex(8));
    let write = || {
        folders(cache)?;
        new_private_file(&part)?.write_all(thumb)?;
        std::fs::rename(&part, cache)
    };
    if write().is_err() {
        let _ = std::fs::remove_file(&part);
    }
}

/// Makes the folder `thumbnails`, and the one in it that `cache` is in.
fn folders(cache: &std::path::Path) -> std::io::Result<()> {
    let dirs: Vec<_> = cache.ancestors().skip(1).take(2).collect();
    dirs.into_iter().rev().try_for_each(private_dir)
}

/// Keeps that there is no thumbnail, as an empty file from the time `since`,
/// or now. Only if nothing is there yet, which the system sees to: a thumbnail
/// that somebody has kept meanwhile stays, and is returned.
fn keep_none(cache: &std::path::Path, since: Option<SystemTime>) -> Option<Vec<u8>> {
    match folders(cache).and_then(|()| new_private_file(cache)) {
        Ok(none) => {
            if let Some(since) = since {
                let _ = none.set_modified(since);
            }
            None
        }
        Err(_) => std::fs::read(cache).ok().filter(|t| !t.is_empty()),
    }
}

/// Keeps that there is no thumbnail, as [`finish`] does, but only until the
/// cache is tidied next (`maintenance::evict_thumbnails`): as an empty file
/// that is older than any it keeps.
fn keep_for_now(cache: &std::path::Path) -> Option<Vec<u8>> {
    keep_none(
        cache,
        SystemTime::now().checked_sub(2 * thumbnail::NONE_FOR),
    )
}

const PICTURE: u8 = 0;
const PDF: u8 = 1;
const VIDEO: u8 = 2;

/// Which files have thumbnails, and in which order a folder prefers them.
/// Pictures are there to be looked at, and videos take ffmpeg. Not AVIF, which
/// only browsers can decode.
fn thumb_rank(path: &str) -> Option<u8> {
    let k = kind_for(path);
    match k.kind {
        "image" if k.mime != "image/avif" => Some(PICTURE),
        "pdf" => Some(PDF),
        "video" => Some(VIDEO),
        _ => None,
    }
}

/// Refuses what there is no picture of. As in [`thumb_for`], other programs
/// draw only files on this machine: on a NAS, only pictures can be covers.
pub async fn check_cover(state: &AppState, sid: i64, fi: &FileInfo) -> ApiResult<()> {
    let why = match thumb_rank(&fi.path).filter(|_| !fi.is_dir) {
        Some(PICTURE) => return Ok(()),
        Some(_) => {
            if matches!(state.place(sid).await?.0, Place::Local(_)) {
                return Ok(());
            }
            "on a NAS the cover must be a picture"
        }
        None => "the cover must be a picture (not AVIF), a PDF or a video",
    };
    Err(Error::invalid(why).into())
}

fn thumb_response(etag: String, data: Vec<u8>) -> Response {
    let mime = [(header::CONTENT_TYPE, thumbnail::mime(&data))];
    (thumb_headers(etag), mime, data).into_response()
}

/// Kept by the browser, but not shown again without asking.
fn thumb_headers(etag: String) -> [(HeaderName, String); 2] {
    [
        (header::ETAG, etag),
        (header::CACHE_CONTROL, "private, no-cache".into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        use Range::{Part, Unsatisfiable, Whole};
        for (h, want) in [
            ("bytes=0-9", Part(0, 9)),
            ("bytes=90-", Part(90, 99)),
            ("bytes=-10", Part(90, 99)),
            ("bytes=-500", Part(0, 99)),
            ("bytes=50-500", Part(50, 99)),
            ("bytes=100-", Unsatisfiable),
            ("bytes=-0", Unsatisfiable),
            // ignored, not refused
            ("bytes=5-1", Whole),
            ("bytes=0-1,4-5", Whole),
            ("bytes=-", Whole),
            ("items=0-1", Whole),
        ] {
            assert_eq!(parse_range(h, 100), want, "{h}");
        }
        assert_eq!(parse_range("bytes=0-", 0), Unsatisfiable);
    }

    /// What is kept while a thumbnail was being made stays, unless there is
    /// something better.
    #[test]
    fn only_a_thumbnail_replaces_what_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("thumbnails/ab/abc");
        let failed = || Err(Error::invalid("unsupported image"));
        let age = || std::fs::metadata(&cache).unwrap().modified().unwrap();
        // That there is none, for an hour or a day, and then a thumbnail.
        assert_eq!(keep_for_now(&cache), None);
        assert!(age().elapsed().unwrap() > thumbnail::NONE_FOR);
        assert!(matches!(
            finish(failed(), &cache, true),
            Err(Error::NotFound)
        ));
        assert_eq!(std::fs::read(&cache).unwrap(), b"");
        assert_eq!(finish(Ok(vec![1, 2]), &cache, true).unwrap(), [1, 2]);
        let made = age();
        // Then one that fails, or is not made in time.
        assert_eq!(finish(failed(), &cache, true).unwrap(), [1, 2]);
        assert_eq!(keep_for_now(&cache), Some(vec![1, 2]));
        assert_eq!((std::fs::read(&cache).unwrap(), age()), (vec![1, 2], made));
        // Not that of a file which has been replaced since.
        assert!(finish(failed(), &cache, false).is_err());
        // Nothing else is left there.
        assert_eq!(
            std::fs::read_dir(cache.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn metered_reads_stop_at_the_limit() {
        let left = Rc::new(Cell::new(10));
        let mut m = Metered {
            inner: std::io::repeat(1),
            left: left.clone(),
        };
        let mut buf = [0u8; 6];
        assert_eq!(m.read(&mut buf).unwrap(), 6);
        assert!(m.read(&mut buf).is_err());
        assert_eq!(left.get(), 0);
    }

    #[test]
    fn kinds_and_names() {
        assert_eq!(kind_for("a/B.JPG").kind, "image");
        assert_eq!(kind_for("x.html").mime, "text/plain; charset=utf-8");
        assert_eq!(kind_for("x.svg").kind, "text");
        assert_eq!(kind_for("noext").kind, "unknown");
        assert_eq!(kind_for("v1.2/README").kind, "text");
        assert_eq!(kind_for("v1.mp4/data").kind, "unknown");
        assert_eq!(
            content_disposition("inline", "第 1\"話\r\n\\.txt"),
            "inline; filename=\"_ 1_____.txt\"; \
             filename*=UTF-8''%E7%AC%AC%201%22%E8%A9%B1%0D%0A%5C.txt"
        );
    }
}
