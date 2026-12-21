use super::error::ApiResult;
use super::extract::{Json, Principal};
use super::AppState;
use crate::audit;
use crate::catalog;
use crate::error::Error;
use crate::models::Action;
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

const MAX_BATCH: usize = 2000;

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
    let dir = normalize_dir(&crate::storage::clean_rel(&q.path)?);
    p.require(&state, q.storage_id, &dir, Action::Read).await?;
    let sid = q.storage_id;
    let listing = state
        .db
        .read(move |c| {
            let mut entries = catalog::list_children(c, sid, &dir)?;
            let paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
            let mut chips = tags::effective_chips_batch(c, sid, &paths)?;
            for e in &mut entries {
                e.tags = chips.remove(&e.path).unwrap_or_default();
            }
            Ok(FileListing { path: dir, entries })
        })
        .await?;
    Ok(axum::Json(listing))
}

/// Loads a file row and checks `action` on it.
pub async fn file_for(
    state: &AppState,
    p: &Principal,
    id: i64,
    action: Action,
) -> ApiResult<FileRow> {
    let f = state.db.read(move |c| catalog::get_file(c, id)).await?;
    p.require(state, f.storage_id, &f.path, action).await?;
    Ok(f)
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
        .write(move |c| {
            let tx = c.transaction()?;
            tags::apply(&tx, f.id, Some(req.field_type_id), req.field_value_id)?;
            audit::log(&tx, Some(uid), audit::TAG_APPLY, Some("file"), Some(f.id),
                Some(json!({"field_type_id": req.field_type_id, "field_value_id": req.field_value_id})))?;
            tx.commit()?;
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
        .write(move |c| {
            let tx = c.transaction()?;
            match q.value_id {
                Some(v) => tags::remove_value(&tx, f.id, ftid, v)?,
                None => tags::remove_field(&tx, f.id, ftid)?,
            };
            audit::log(
                &tx,
                Some(uid),
                audit::TAG_REMOVE,
                Some("file"),
                Some(f.id),
                Some(json!({"field_type_id": ftid, "value_id": q.value_id})),
            )?;
            tx.commit()?;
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
    let path = state
        .db
        .read({
            let raw = q.path.clone();
            move |c| Ok(catalog::provider(c, sid)?.stat(&raw)?.path)
        })
        .await?;
    p.require(&state, sid, &path, Action::Read).await?;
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
    let raw = req.path.clone();
    let fi = state
        .db
        .read(move |c| catalog::provider(c, sid)?.stat(&raw))
        .await?;
    p.require(&state, sid, &fi.path, Action::WriteMeta).await?;
    let uid = p.user_id;
    let file_id = state
        .db
        .write(move |c| {
            let tx = c.transaction()?;
            let id = tags::apply_by_path(&tx, sid, &fi, Some(req.field_type_id), req.field_value_id)?;
            audit::log(&tx, Some(uid), audit::TAG_APPLY, Some("file"), Some(id),
                Some(json!({"path": fi.path, "field_type_id": req.field_type_id, "field_value_id": req.field_value_id})))?;
            tx.commit()?;
            Ok(id)
        })
        .await?;
    Ok(axum::Json(TagByPathResponse { file_id }))
}

/// Batch apply/remove across many items in one transaction (§5.11).
pub async fn batch(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<BatchTagRequest>,
) -> ApiResult<StatusCode> {
    if req.targets.is_empty() {
        return Err(Error::invalid("no targets").into());
    }
    if req.targets.len() > MAX_BATCH {
        return Err(Error::invalid(format!("at most {MAX_BATCH} targets per batch")).into());
    }
    if req.apply.is_empty() && req.remove.is_empty() && req.remove_values.is_empty() {
        return Err(Error::invalid("nothing to do").into());
    }
    let targets = req.targets.clone();
    let infos = state
        .db
        .read(move |c| {
            let mut out = Vec::with_capacity(targets.len());
            for t in targets {
                let fi =
                    catalog::provider(c, t.storage_id)?
                        .stat(&t.path)
                        .map_err(|e| match e {
                            Error::NotFound => Error::invalid("path not found"),
                            e => e,
                        })?;
                out.push(tags::BatchOp {
                    storage_id: t.storage_id,
                    fi,
                });
            }
            Ok(out)
        })
        .await?;
    for op in &infos {
        p.require(&state, op.storage_id, &op.fi.path, Action::WriteMeta)
            .await?;
    }
    let uid = p.user_id;
    state
        .db
        .write(move |c| {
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

/// Sets a folder's cover image to one of the storage's files (by path).
pub async fn set_thumbnail(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<ThumbReq>,
) -> ApiResult<StatusCode> {
    let f = file_for(&state, &p, id, Action::WriteMeta).await?;
    let sid = f.storage_id;
    let raw = req.thumbnail_path;
    // The cover must be a readable file in the same storage, never an arbitrary path.
    let fi = state
        .db
        .read(move |c| catalog::provider(c, sid)?.stat(&raw))
        .await?;
    if fi.is_dir {
        return Err(Error::invalid("thumbnail must be a file").into());
    }
    p.require(&state, sid, &fi.path, Action::Read).await?;
    state
        .db
        .write(move |c| {
            let tx = c.transaction()?;
            let thumb_id = catalog::materialize(&tx, sid, &fi)?;
            catalog::set_thumbnail(&tx, f.id, &format!("file:{thumb_id}"))?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
