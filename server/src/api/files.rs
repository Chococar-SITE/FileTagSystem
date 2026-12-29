use super::error::{ApiError, ApiResult};
use super::extract::{Json, Principal};
use super::AppState;
use crate::audit;
use crate::catalog;
use crate::disk::finished;
use crate::error::Error;
use crate::models::Action;
use crate::storage::{clean_rel, stat_permitted};
use crate::tags;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use filetag_shared::paths::normalize_dir;
use filetag_shared::{
    ApplyRequest, BatchTagRequest, EffectiveField, FileListing, FileRow, TagByPathRequest,
    TagByPathResponse,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::hash::Hash;

pub const MAX_BATCH: usize = 2000;

/// Values and fields that one batch may apply and remove, together. Each takes
/// a statement of its own over all targets, and nobody else can write (or sign
/// in) meanwhile. The web UI sends one at a time.
const MAX_CHANGES: usize = 50;

/// `list` without repeats. The last of them stays where it is: of the values
/// for a single-value field, the last one wins.
fn distinct<T: Copy + Eq + Hash>(list: &mut Vec<T>) {
    let mut seen = HashSet::new();
    list.reverse();
    list.retain(|x| seen.insert(*x));
    list.reverse();
}

#[derive(Deserialize)]
pub struct ListQuery {
    storage_id: i64,
    #[serde(default)]
    path: String,
}

/// Live listing + remembered rows + effective tags, all batched (§5.6, §5.9).
pub async fn list(
    State(state): State<AppState>,
    p: Principal,
    Query(q): Query<ListQuery>,
) -> ApiResult<axum::Json<FileListing>> {
    // Normalize BEFORE the permission check (see storage::clean_rel).
    let dir = normalize_dir(&clean_rel(&q.path)?);
    let sid = q.storage_id;
    let rules = state.resolver(&p, sid).await?;
    if !rules.can_see(&dir) {
        return Err(Error::forbidden().into());
    }
    let (at, found, rights, rules) = state
        .files(sid, move |prov| {
            let at = stat_permitted(prov, &dir, |fi| rules.can_see_item(fi))?;
            let mut found = prov.list_dir(&dir)?;
            finished();
            // Only what the caller may know about: a denied folder is not even named.
            found.retain(|e| rules.can_see_item(e));
            let rights: Vec<_> = found.iter().map(|e| rules.effective_item(e)).collect();
            Ok((at, found, rights, rules))
        })
        .await?;
    let listing = state
        .db
        .read(move |c| {
            let mut entries = catalog::describe(c, sid, found)?;
            // Folders merely on the way to something readable show their name only.
            let readable = entries.iter().zip(&rights).filter(|(_, may)| may.read);
            let paths: Vec<&str> = readable.map(|(e, _)| e.path.as_str()).collect();
            let mut chips = tags::effective_chips_batch(c, sid, &paths)?.into_iter();
            for (e, may) in entries.iter_mut().zip(rights) {
                // Tagging takes `read` too (see `Resolver::check_named`).
                e.can_tag = may.read && may.write_meta;
                if may.read {
                    e.tags = chips.next().unwrap_or_default();
                } else {
                    (e.id, e.thumbnail_path, e.modified_at_fs) = (None, None, None);
                }
            }
            Ok(FileListing {
                can: rules.effective_item(&at),
                path: at.path,
                entries,
            })
        })
        .await?;
    Ok(axum::Json(listing))
}

/// Loads a file row and checks `action` on it, and `read` as well (see
/// [`crate::perm::Resolver::check_named`]).
pub async fn file_for(
    state: &AppState,
    p: &Principal,
    id: i64,
    action: Action,
) -> ApiResult<FileRow> {
    let f = state.db.read(move |c| catalog::get_file(c, id)).await?;
    // By the rules for the row's path, whatever the disk says: `stat_for`
    // gives up on a name with a control character before it looks at them, and
    // the scanner keeps such names.
    let rules = state.resolver(p, f.storage_id).await?;
    if !rules.check_named(&f.path, action) {
        return Err(Error::forbidden().into());
    }
    match state.stat_for(p, f.storage_id, &f.path, action).await {
        // What is gone, or offline, is still remembered.
        Err(ApiError(Error::NotFound | Error::Conflict(_) | Error::PathEscape)) => Ok(f),
        found => found.map(|_| f),
    }
}

pub async fn get_file(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<FileRow>> {
    Ok(axum::Json(file_for(&state, &p, id, Action::Read).await?))
}

pub async fn fields(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<EffectiveField>>> {
    let f = file_for(&state, &p, id, Action::Read).await?;
    Ok(axum::Json(
        state
            .db
            .read(move |c| tags::effective_fields(c, f.storage_id, &f.path))
            .await?,
    ))
}

pub async fn apply(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<ApplyRequest>,
) -> ApiResult<StatusCode> {
    let f = file_for(&state, &p, id, Action::WriteMeta).await?;
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            tags::apply(c, f.id, Some(req.field_type_id), req.field_value_id)?;
            audit::log(c, Some(uid), audit::TAG_APPLY, Some("file"), Some(f.id),
                Some(json!({"field_type_id": req.field_type_id, "field_value_id": req.field_value_id})))?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct RemoveQuery {
    value_id: Option<i64>,
}

/// Removes one field from a file, or only `?value_id=` of a multi-value field.
pub async fn remove(
    State(state): State<AppState>,
    p: Principal,
    Path((id, ftid)): Path<(i64, i64)>,
    Query(q): Query<RemoveQuery>,
) -> ApiResult<StatusCode> {
    let f = file_for(&state, &p, id, Action::WriteMeta).await?;
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            match q.value_id {
                Some(v) => tags::remove_value(c, f.id, ftid, v)?,
                None => tags::remove_field(c, f.id, ftid)?,
            };
            audit::log(
                c,
                Some(uid),
                audit::TAG_REMOVE,
                Some("file"),
                Some(f.id),
                Some(json!({"field_type_id": ftid, "value_id": q.value_id})),
            )?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct PathQuery {
    #[serde(default)]
    path: String,
}

/// Effective tags for any path, indexed or not — inherited tags show up even
/// before an item has its own `files` row.
pub async fn tags_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Query(q): Query<PathQuery>,
) -> ApiResult<axum::Json<Vec<EffectiveField>>> {
    let path = state.stat_for(&p, sid, &q.path, Action::Read).await?.path;
    Ok(axum::Json(
        state
            .db
            .read(move |c| tags::effective_fields(c, sid, &path))
            .await?,
    ))
}

/// Tags a path, lazily materializing its row (§5.9).
pub async fn tag_by_path(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Json(req): Json<TagByPathRequest>,
) -> ApiResult<axum::Json<TagByPathResponse>> {
    let fi = state
        .stat_for(&p, sid, &req.path, Action::WriteMeta)
        .await?;
    let uid = p.user_id;
    let file_id = state
        .db
        .write_tx(move |c| {
            let id = tags::apply_by_path(c, sid, &fi, Some(req.field_type_id), req.field_value_id)?;
            audit::log(c, Some(uid), audit::TAG_APPLY, Some("file"), Some(id),
                Some(json!({"path": fi.path, "field_type_id": req.field_type_id, "field_value_id": req.field_value_id})))?;
            Ok(id)
        })
        .await?;
    Ok(axum::Json(TagByPathResponse { file_id }))
}

/// Batch apply/remove across many items in one transaction (§5.11).
pub async fn batch(
    State(state): State<AppState>,
    p: Principal,
    Json(mut req): Json<BatchTagRequest>,
) -> ApiResult<StatusCode> {
    if req.targets.is_empty() {
        return Err(Error::invalid("no targets").into());
    }
    if req.targets.len() > MAX_BATCH {
        return Err(Error::invalid(format!("at most {MAX_BATCH} targets per batch")).into());
    }
    distinct(&mut req.apply);
    distinct(&mut req.remove);
    distinct(&mut req.remove_values);
    let changes = req.apply.len() + req.remove.len() + req.remove_values.len();
    if changes == 0 {
        return Err(Error::invalid("nothing to do").into());
    }
    if changes > MAX_CHANGES {
        return Err(Error::invalid(format!("at most {MAX_CHANGES} changes per batch")).into());
    }
    // Per storage: load the rules once, check the names, look them up, and
    // check again what they resolved to (as in `AppState::stat_for`).
    let mut by_storage: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for t in &req.targets {
        by_storage
            .entry(t.storage_id)
            .or_default()
            .push(clean_rel(&t.path)?);
    }
    let mut infos = Vec::with_capacity(req.targets.len());
    for (sid, paths) in by_storage {
        let rules = state.resolver(&p, sid).await?;
        let may = |path: &str| rules.check_named(path, Action::WriteMeta);
        if !paths.iter().all(|p| may(p) || may(&normalize_dir(p))) {
            return Err(Error::forbidden().into());
        }
        let found = state
            .files(sid, move |prov| {
                paths
                    .iter()
                    .map(|p| {
                        let may = |fi: &_| rules.check_named_item(fi, Action::WriteMeta);
                        stat_permitted(prov, p, may).map_err(|e| match e {
                            Error::NotFound => Error::invalid("path not found"),
                            e => e,
                        })
                    })
                    .collect::<crate::error::Result<Vec<_>>>()
            })
            .await?;
        infos.extend(found.into_iter().map(|fi| tags::BatchOp {
            storage_id: sid,
            fi,
        }));
    }
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            let tx_detail = json!({"targets": infos.len(), "apply": req.apply.len(),
                "remove": req.remove.len(), "remove_values": req.remove_values.len()});
            let ids = tags::batch(c, &infos, &req.apply, &req.remove, &req.remove_values)?;
            audit::log(
                c,
                Some(uid),
                audit::TAG_BATCH,
                Some("file"),
                ids.first().copied(),
                Some(tx_detail),
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct ThumbReq {
    thumbnail_path: String,
}

/// Sets a folder's cover to one of the storage's files (by path).
pub async fn set_thumbnail(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<ThumbReq>,
) -> ApiResult<StatusCode> {
    let f = file_for(&state, &p, id, Action::WriteMeta).await?;
    // As in `storages::set_cover`. On a file nothing would show it, and its
    // row would count as one that holds something.
    if !f.is_dir || f.path.is_empty() {
        return Err(Error::invalid("covers are set on folders").into());
    }
    let sid = f.storage_id;
    // The cover must be a readable file in the same storage, never an arbitrary path.
    let fi = state
        .stat_for(&p, sid, &req.thumbnail_path, Action::Read)
        .await?;
    super::preview::check_cover(&state, sid, &fi).await?;
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            let thumb_id = catalog::materialize(c, sid, &fi)?;
            catalog::set_thumbnail(c, f.id, &format!("file:{thumb_id}"))?;
            audit::log(
                c,
                Some(uid),
                audit::COVER_SET,
                Some("file"),
                Some(f.id),
                Some(json!({"folder": f.path, "image": fi.path})),
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
