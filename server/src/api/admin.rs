//! Users, groups, permissions and audit (§6.3, §7.5, §8.8).

use super::error::ApiResult;
use super::extract::{Json, Principal};
use super::AppState;
use crate::audit;
use crate::auth;
use crate::catalog;
use crate::error::Error;
use crate::models::{Action, Group, PermSet, Permission, ResourceType};
use crate::perm;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use filetag_shared::{IdResponse, User};
use serde::Deserialize;
use serde_json::json;

async fn sys_admin(state: &AppState, p: &Principal) -> ApiResult<()> {
    p.require_system(state, Action::Admin).await
}

pub async fn list_users(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<Vec<User>>> {
    sys_admin(&state, &p).await?;
    Ok(axum::Json(state.db.read(auth::list_users).await?))
}

#[derive(Deserialize)]
pub struct CreateUserReq {
    username: String,
    #[serde(default)]
    email: String,
    password: String,
}

pub async fn create_user(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<CreateUserReq>,
) -> ApiResult<(StatusCode, axum::Json<IdResponse>)> {
    sys_admin(&state, &p).await?;
    let uid = p.user_id;
    let id = tokio::task::spawn_blocking({
        let db = state.db.clone();
        move || {
            db.write_sync(|c| {
                let tx = c.transaction()?;
                let id = auth::create_user(&tx, &req.username, &req.email, &req.password)?;
                audit::log(
                    &tx,
                    Some(uid),
                    audit::USER_CREATE,
                    Some("user"),
                    Some(id),
                    None,
                )?;
                tx.commit()?;
                Ok(id)
            })
        }
    })
    .await
    .map_err(Error::internal)??;
    Ok((StatusCode::CREATED, axum::Json(IdResponse { id })))
}

#[derive(Deserialize)]
pub struct UpdateUserReq {
    is_active: Option<bool>,
}

pub async fn update_user(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<UpdateUserReq>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    if let Some(active) = req.is_active {
        if id == p.user_id && !active {
            return Err(Error::invalid("cannot deactivate yourself").into());
        }
        state
            .db
            .write(move |c| auth::set_active(c, id, active))
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_user(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    if id == p.user_id {
        return Err(Error::invalid("cannot delete yourself").into());
    }
    let uid = p.user_id;
    state
        .db
        .write(move |c| {
            auth::delete_user(c, id)?;
            audit::log(
                c,
                Some(uid),
                audit::USER_DELETE,
                Some("user"),
                Some(id),
                None,
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_groups(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<Vec<Group>>> {
    sys_admin(&state, &p).await?;
    Ok(axum::Json(state.db.read(auth::list_groups).await?))
}

#[derive(Deserialize)]
pub struct NameReq {
    name: String,
}

pub async fn create_group(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<NameReq>,
) -> ApiResult<(StatusCode, axum::Json<IdResponse>)> {
    sys_admin(&state, &p).await?;
    let id = state
        .db
        .write(move |c| auth::create_group(c, &req.name))
        .await?;
    Ok((StatusCode::CREATED, axum::Json(IdResponse { id })))
}

pub async fn delete_group(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    state.db.write(move |c| auth::delete_group(c, id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct MemberReq {
    user_id: i64,
}

pub async fn add_member(
    State(state): State<AppState>,
    p: Principal,
    Path(gid): Path<i64>,
    Json(req): Json<MemberReq>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    state
        .db
        .write(move |c| auth::add_member(c, gid, req.user_id))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove_member(
    State(state): State<AppState>,
    p: Principal,
    Path((gid, uid)): Path<(i64, i64)>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    state
        .db
        .write(move |c| auth::remove_member(c, gid, uid))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Grants (or denies) on behalf of the caller with anti-escalation (§6.3.1).
/// Granting on a file materializes nothing: the target must already exist.
pub async fn grant(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<Permission>,
) -> ApiResult<(StatusCode, axum::Json<IdResponse>)> {
    if !req.grant.any() {
        return Err(Error::invalid("grant at least one action").into());
    }
    let (uid, groups) = (p.user_id, p.groups.clone());
    let id = state
        .db
        .write(move |c| {
            let tx = c.transaction()?;
            let id = perm::grant(&tx, uid, &groups, &req)?;
            audit::log(
                &tx,
                Some(uid),
                audit::PERM_GRANT,
                Some(req.resource_type.as_str()),
                req.resource_id,
                Some(
                    json!({"principal_type": req.principal_type, "principal_id": req.principal_id,
                            "grant": req.grant, "is_deny": req.is_deny}),
                ),
            )?;
            tx.commit()?;
            Ok(id)
        })
        .await?;
    Ok((StatusCode::CREATED, axum::Json(IdResponse { id })))
}

/// Revokes; the caller needs `admin` on the permission's resource.
pub async fn revoke(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let (uid, groups) = (p.user_id, p.groups.clone());
    state
        .db
        .write(move |c| {
            let tx = c.transaction()?;
            let removed = perm::revoke(&tx, uid, &groups, id)?;
            audit::log(
                &tx,
                Some(uid),
                audit::PERM_REVOKE,
                Some(removed.resource_type.as_str()),
                removed.resource_id,
                Some(json!({"permission_id": id})),
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn storage_permissions(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<Permission>>> {
    p.require(&state, id, "", Action::Admin).await?;
    Ok(axum::Json(
        state
            .db
            .read(move |c| perm::list_resource(c, ResourceType::Storage, Some(id)))
            .await?,
    ))
}

#[derive(Deserialize)]
pub struct EffectiveQuery {
    user_id: i64,
    resource_type: String,
    resource_id: Option<i64>,
}

/// Explains a user's effective permissions on a resource (§8.8).
pub async fn effective(
    State(state): State<AppState>,
    p: Principal,
    Query(q): Query<EffectiveQuery>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    sys_admin(&state, &p).await?;
    let set: PermSet = state
        .db
        .read(move |c| {
            let (sid, path) = match ResourceType::parse(&q.resource_type) {
                Some(ResourceType::System) => (0, String::new()),
                Some(ResourceType::Storage) => (q.resource_id.unwrap_or(0), String::new()),
                Some(ResourceType::File) => {
                    let f = catalog::get_file(
                        c,
                        q.resource_id
                            .ok_or_else(|| Error::invalid("resource_id required"))?,
                    )?;
                    (f.storage_id, f.path)
                }
                None => return Err(Error::invalid("bad resource_type")),
            };
            let groups = auth::user_group_ids(c, q.user_id)?;
            perm::resolve_effective(c, q.user_id, &groups, sid, &path)
        })
        .await?;
    Ok(axum::Json(json!({"effective": set})))
}

#[derive(Deserialize)]
pub struct AuditQuery {
    limit: Option<i64>,
}

pub async fn audit(
    State(state): State<AppState>,
    p: Principal,
    Query(q): Query<AuditQuery>,
) -> ApiResult<axum::Json<Vec<audit::Entry>>> {
    sys_admin(&state, &p).await?;
    let limit = q.limit.unwrap_or(100);
    Ok(axum::Json(
        state.db.read(move |c| audit::list(c, limit)).await?,
    ))
}
