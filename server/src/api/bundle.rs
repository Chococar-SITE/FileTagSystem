//! Downloading a folder, or several items of one, as a ZIP (§9.10). Asking for
//! it is one request, whose errors the page can show; it answers with the
//! address of the archive, for an ordinary download by the browser.

use super::error::ApiResult;
use super::extract::{Json, Principal};
use super::files::MAX_BATCH;
use super::preview::content_disposition;
use super::AppState;
use crate::auth::Claims;
use crate::bundle::pack;
use crate::catalog;
use crate::disk::look;
use crate::error::{Error, Result};
use crate::storage::{clean_rel, stat_permitted, FileInfo};
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, Method};
use axum::response::Response;
use filetag_shared::paths::{file_name, normalize_dir, parent_dir};
use filetag_shared::{Storage, ZipReady, ZipRequest};
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use time::UtcOffset;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Archives at one time, for everybody and for one user. Each has a thread.
const AT_ONCE: usize = 4;
const PER_USER: usize = 2;
/// The browser asks for the archive at once, or never.
const PICK_UP: Duration = Duration::from_secs(60);
/// A reader who takes no data for this long is gone, or has forgotten it.
const IDLE: Duration = Duration::from_secs(600);
/// How long somebody goes on getting files after losing the right to them.
const TRUST: Duration = Duration::from_secs(5);
const PIECE: usize = 256 << 10;

/// The archives being made, and those about to be.
#[derive(Clone, Default)]
pub struct Bundles {
    /// Whose they are.
    places: Arc<Mutex<Vec<i64>>>,
    waiting: Arc<Mutex<HashMap<String, Job>>>,
}

/// One of the places, until dropped.
struct Place(i64, Arc<Mutex<Vec<i64>>>);

impl Drop for Place {
    fn drop(&mut self) {
        let mut places = self.1.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = places.iter().position(|user| *user == self.0) {
            places.swap_remove(i);
        }
    }
}

struct Job {
    place: Place,
    storage: Storage,
    /// Of the archive.
    name: String,
    items: Vec<FileInfo>,
    offset: UtcOffset,
}

impl Bundles {
    fn place(&self, user: i64) -> Result<Place> {
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        if places.iter().filter(|u| **u == user).count() >= PER_USER {
            return Err(Error::conflict(
                "your other ZIP downloads are still running",
            ));
        }
        if places.len() >= AT_ONCE {
            return Err(Error::conflict(
                "the server is sending as many ZIP downloads as it can, try later",
            ));
        }
        places.push(user);
        Ok(Place(user, self.places.clone()))
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, HashMap<String, Job>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Checks the items, takes a place and answers with the archive's address.
pub async fn prepare(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Json(req): Json<ZipRequest>,
) -> ApiResult<axum::Json<ZipReady>> {
    if req.paths.len() > MAX_BATCH {
        return Err(Error::invalid(format!("at most {MAX_BATCH} targets per batch")).into());
    }
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for raw in &req.paths {
        let path = clean_rel(raw)?;
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    let first = paths
        .first()
        .ok_or_else(|| Error::invalid("no targets"))?
        .clone();
    let folder = parent_dir(&first);
    // Or their names in the archive could be the same.
    let beside = |p: &String| !p.is_empty() && parent_dir(p) == folder;
    if paths.len() > 1 && !paths.iter().all(beside) {
        return Err(Error::invalid("the items must be in one folder").into());
    }
    // As in a listing: also a folder on the way to something readable.
    let rules = state.resolver(&p, sid).await?;
    let may = |path: &String| rules.can_see(path) || rules.can_see(&normalize_dir(path));
    if !paths.iter().all(may) {
        return Err(Error::forbidden().into());
    }
    let place = state.bundles.place(p.user_id)?;
    let items = state
        .files(sid, move |prov| {
            let look = |path: &String| {
                stat_permitted(prov, path, |fi| rules.can_see_item(fi)).map_err(|e| match e {
                    Error::NotFound => Error::invalid("path not found"),
                    e => e,
                })
            };
            paths.iter().map(look).collect::<Result<Vec<_>>>()
        })
        .await?;
    let storage = state.db.read(move |c| catalog::get_storage(c, sid)).await?;
    let name = match file_name(if items.len() > 1 { &folder } else { &first }) {
        "" => &storage.name,
        name => name,
    };
    let job = Job {
        place,
        name: format!("{name}.zip"),
        storage,
        items,
        offset: UtcOffset::from_whole_seconds(req.utc_offset.clamp(-1439, 1439) * 60)
            .map_err(Error::internal)?,
    };
    let id = crate::crypto::random_hex(16);
    let url = format!("/api/zip/{id}");
    state.bundles.waiting().insert(id.clone(), job);
    let bundles = state.bundles.clone();
    tokio::spawn(async move {
        tokio::time::sleep(PICK_UP).await;
        let _late = bundles.waiting().remove(&id);
    });
    Ok(axum::Json(ZipReady { url }))
}

/// Sends the archive while it is made. It has no length to announce, and
/// anything that ends it early breaks the connection: the browser then says
/// that the download failed.
pub async fn send(
    State(state): State<AppState>,
    p: Principal,
    claims: Claims,
    method: Method,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let job = match state.bundles.waiting().entry(id) {
        Entry::Occupied(e) if e.get().place.0 != p.user_id => return Err(Error::NotFound.into()),
        // HEAD comes here too. Whoever only looks has not had the one download.
        Entry::Occupied(e) if method == Method::HEAD => {
            let res = announced(&e.get().name).body(Body::empty());
            return Ok(res.map_err(Error::internal)?);
        }
        Entry::Occupied(e) => e.remove(),
        Entry::Vacant(_) => return Err(Error::NotFound.into()),
    };
    // If this is another storage by now, `load` below will tell.
    let (at, disk) = state.place(job.storage.id).await?;
    let res = announced(&job.name);
    let (tx, mut rx) = mpsc::channel(2);
    let out = Pipe {
        tx: tx.clone(),
        buf: Vec::new(),
        runtime: Handle::current(),
    };
    tokio::spawn(async move {
        let (db, require_2fa) = (state.db.clone(), state.cfg.require_admin_2fa);
        let (sid, storage) = (job.storage.id, job.storage);
        // Not `state.files`: a reader may take hours, and none of the places
        // for all that others do on this disk.
        let made = disk.run_beside(move || {
            let prov = look(|| at.open())?;
            let load = || -> Result<_> {
                // One that was moved away from hears of no change any more.
                db.must_be_open()?;
                let rules = db.read_sync(|c| {
                    let rules = Principal::signed_in(c, &claims, require_2fa)?.rules(c, sid)?;
                    // The denials go with a storage, and another may get its
                    // number. Looked up last: then the rules were still its own.
                    let now = catalog::get_storage(c, sid)?;
                    if now.root_path != storage.root_path || now.created_at != storage.created_at {
                        return Err(Error::NotFound);
                    }
                    Ok(rules)
                })?;
                Ok((Instant::now(), Rc::new(rules)))
            };
            let known = RefCell::new(load()?);
            let rules = || {
                let mut known = known.borrow_mut();
                if known.0.elapsed() > TRUST {
                    *known = load()?;
                }
                Ok(known.1.clone())
            };
            pack(
                prov.as_ref(),
                job.items,
                &storage.name,
                job.offset,
                rules,
                out,
            )
        });
        let made = made.await;
        // Also if its thread hangs: nobody can begin another on that disk.
        drop(job.place);
        if let Err(e) = made {
            if !tx.is_closed() {
                tracing::warn!("a ZIP download was broken off: {e}");
            }
            let _ = tx.send(Err(io::Error::other("broken off"))).await;
        }
    });
    let body = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
    let res = res.body(Body::from_stream(body));
    Ok(res.map_err(Error::internal)?)
}

/// What an archive called `name` is sent with.
fn announced(name: &str) -> axum::http::response::Builder {
    let name = content_disposition("attachment", name);
    Response::builder()
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_DISPOSITION, name)
}

/// From the thread that makes the archive to the one that sends it. Fails as
/// soon as nobody is reading any more.
struct Pipe {
    tx: mpsc::Sender<io::Result<Bytes>>,
    buf: Vec<u8>,
    runtime: Handle,
}

impl Write for Pipe {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.tx.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        // In pieces also what comes at once, like the archive's index.
        let data = &data[..data.len().min(PIECE)];
        self.buf.extend_from_slice(data);
        if self.buf.len() >= PIECE {
            self.flush()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let piece = Bytes::from(std::mem::take(&mut self.buf));
        // Within the runtime, as the timer needs it.
        let sent = async { timeout(IDLE, self.tx.send(Ok(piece))).await };
        match self.runtime.block_on(sent) {
            Ok(sent) => sent.map_err(|_| io::ErrorKind::BrokenPipe.into()),
            Err(_) => Err(io::Error::other("nobody takes the data")),
        }
    }
}
