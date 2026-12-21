use super::error::ApiResult;
use super::extract::{Json, Principal};
use super::AppState;
use crate::audit;
use crate::catalog;
use crate::error::Error;
use crate::models::Action;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use filetag_shared::{FileRow, ScanStatus, Storage};
use serde::Deserialize;

pub async fn list(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<Vec<Storage>>> {
    let all = state.db.read(catalog::list_storages).await?;
    let mut visible = Vec::with_capacity(all.len());
    for st in all {
        if state.can(&p, st.id, "", Action::Read).await {
            visible.push(st);
        }
    }
    Ok(axum::Json(visible))
}

#[derive(Deserialize)]
pub struct CreateReq {
    name: String,
    #[serde(default, rename = "type")]
    kind: String,
    root_path: String,
}

pub async fn create(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<CreateReq>,
) -> ApiResult<(StatusCode, axum::Json<Storage>)> {
    p.require_system(&state, Action::Manage).await?;
    let kind = if req.kind.is_empty() {
        "local".to_string()
    } else {
        req.kind
    };
    if kind != "local" {
        return Err(Error::invalid("unsupported storage type").into());
    }
    if req.name.trim().is_empty() || req.root_path.trim().is_empty() {
        return Err(Error::invalid("name and root_path are required").into());
    }
    let st = state
        .db
        .write(move |c| {
            let id = catalog::create_storage(c, req.name.trim(), &kind, req.root_path.trim())?;
            catalog::get_storage(c, id)
        })
        .await?;
    Ok((StatusCode::CREATED, axum::Json(st)))
}

#[derive(Deserialize)]
pub struct UpdateReq {
    name: Option<String>,
    root_path: Option<String>,
}

pub async fn update(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<UpdateReq>,
) -> ApiResult<axum::Json<Storage>> {
    p.require(&state, id, "", Action::Manage).await?;
    let st = state
        .db
        .write(move |c| {
            catalog::update_storage(c, id, req.name.as_deref(), req.root_path.as_deref())?;
            catalog::get_storage(c, id)
        })
        .await?;
    Ok(axum::Json(st))
}

#[derive(Deserialize)]
pub struct RootReq {
    root_path: String,
}

/// Moves the library root; relative paths (and so all tags) are kept (§5.8).
pub async fn set_root(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<RootReq>,
) -> ApiResult<StatusCode> {
    p.require(&state, id, "", Action::Manage).await?;
    if req.root_path.trim().is_empty() {
        return Err(Error::invalid("root_path required").into());
    }
    state
        .db
        .write(move |c| catalog::update_storage(c, id, None, Some(req.root_path.trim())))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    p.require(&state, id, "", Action::Admin).await?;
    let uid = p.user_id;
    state
        .db
        .write(move |c| {
            catalog::delete_storage(c, id)?;
            audit::log(
                c,
                Some(uid),
                audit::STORAGE_DELETE,
                Some("storage"),
                Some(id),
                None,
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Starts a background scan (also used as "verify" after a root move).
pub async fn scan(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<(StatusCode, axum::Json<serde_json::Value>)> {
    p.require(&state, id, "", Action::Manage).await?;
    let st = state.db.read(move |c| catalog::get_storage(c, id)).await?;
    state
        .jobs
        .start(state.db.clone(), id, st.root_path.into())?;
    Ok((
        StatusCode::ACCEPTED,
        axum::Json(serde_json::json!({"job_id": id})),
    ))
}

pub async fn status(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<ScanStatus>> {
    p.require(&state, id, "", Action::Read).await?;
    Ok(axum::Json(state.jobs.status(id)))
}

pub async fn cancel(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    p.require(&state, id, "", Action::Manage).await?;
    if !state.jobs.cancel(id) {
        return Err(Error::invalid("no scan running").into());
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn missing(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<FileRow>>> {
    p.require(&state, id, "", Action::Read).await?;
    Ok(axum::Json(
        state.db.read(move |c| catalog::list_missing(c, id)).await?,
    ))
}
