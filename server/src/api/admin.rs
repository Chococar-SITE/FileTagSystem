//! Users, groups, permissions and audit (§6.3, §7.5, §8.8).

use super::error::ApiResult;
use super::extract::{Json, Principal};
use super::AppState;
use crate::audit;
use crate::auth;
use crate::catalog;
use crate::db::Connection;
use crate::error::Error;
use crate::models::{Action, Group, PermSet, Permission, PrincipalType, ResourceType};
use crate::perm::{self, At};
use crate::storage::{self, Linked, Provider};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use filetag_shared::{
    CreateUserRequest, GrantRequest, IdResponse, PermissionView, UpdateUserRequest, User,
};
use serde::Deserialize;
use serde_json::json;

pub(super) async fn sys_admin(state: &AppState, p: &Principal) -> ApiResult<()> {
    p.require_system(state, Action::Admin).await
}

pub async fn list_users(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<Vec<User>>> {
    sys_admin(&state, &p).await?;
    Ok(axum::Json(state.db.read(auth::list_users).await?))
}

pub async fn create_user(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<CreateUserRequest>,
) -> ApiResult<(StatusCode, axum::Json<IdResponse>)> {
    sys_admin(&state, &p).await?;
    p.require_fresh(&state).await?;
    auth::validate_username(&req.username)?;
    auth::validate_email(&req.email)?;
    let hash = hash_new_password(req.password.clone()).await?;
    let uid = p.user_id;
    let id = state
        .db
        .write_tx(move |c| {
            let id = auth::insert_user(c, &req.username, &req.email, &hash)?;
            audit::log(
                c,
                Some(uid),
                audit::USER_CREATE,
                Some("user"),
                Some(id),
                Some(json!({"username": req.username.trim()})),
            )?;
            Ok(id)
        })
        .await?;
    Ok((StatusCode::CREATED, axum::Json(IdResponse { id })))
}

/// Validates and hashes off the async runtime — and off the write lock, which
/// bcrypt would otherwise hold for a noticeable moment.
async fn hash_new_password(pw: String) -> ApiResult<String> {
    auth::validate_password(&pw)?;
    Ok(
        tokio::task::spawn_blocking(move || auth::hash_password(&pw))
            .await
            .map_err(Error::internal)??,
    )
}

/// Activate/deactivate, reset a password, and/or remove a lost second factor.
/// Each of these (except activating) ends the user's existing sessions, and the
/// resets remove all passkeys: whoever had the account may have added one, and
/// those of a lost phone are lost, or in the wrong hands.
pub async fn update_user(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<UpdateUserRequest>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    p.require_fresh(&state).await?;
    if req.is_active == Some(false) && id == p.user_id {
        return Err(Error::invalid("cannot deactivate yourself").into());
    }
    let hash = match &req.password {
        Some(pw) => Some(hash_new_password(pw.clone()).await?),
        None => None,
    };
    let uid = p.user_id;
    let reset = hash.is_some() || req.reset_2fa;
    let user = state
        .db
        .write_tx(move |c| {
            let user = auth::get_user(c, id)?;
            if let Some(active) = req.is_active {
                auth::set_active(c, id, active)?;
            }
            if let Some(h) = &hash {
                auth::set_password_hash(c, id, h)?;
            }
            if req.reset_2fa {
                auth::clear_twofa(c, id)?;
            }
            let passkeys = match reset {
                true => auth::clear_passkeys(c, id)?,
                false => 0,
            };
            if reset {
                perm::ensure_admin_remains(c)?;
            }
            if hash.is_some() || req.reset_2fa || req.is_active == Some(false) {
                auth::revoke_sessions(c, id)?;
            }
            audit::log(
                c,
                Some(uid),
                audit::USER_UPDATE,
                Some("user"),
                Some(id),
                Some(
                    json!({"is_active": req.is_active, "password_reset": hash.is_some(),
                    "2fa_reset": req.reset_2fa, "passkeys_removed": passkeys}),
                ),
            )?;
            Ok(user)
        })
        .await?;
    if reset {
        state.auth.unlock(id, &user.username);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_user(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    p.require_fresh(&state).await?;
    if id == p.user_id {
        return Err(Error::invalid("cannot delete yourself").into());
    }
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            let user = auth::get_user(c, id)?;
            auth::delete_user(c, id)?;
            audit::log(
                c,
                Some(uid),
                audit::USER_DELETE,
                Some("user"),
                Some(id),
                Some(json!({"username": user.username})),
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
    p.require_fresh(&state).await?;
    let me = p.user_id;
    let id = state
        .db
        .write_tx(move |c| {
            let id = auth::create_group(c, &req.name)?;
            audit::log(
                c,
                Some(me),
                audit::GROUP_CHANGE,
                Some("group"),
                Some(id),
                Some(json!({"created": req.name.trim()})),
            )?;
            Ok(id)
        })
        .await?;
    Ok((StatusCode::CREATED, axum::Json(IdResponse { id })))
}

pub async fn delete_group(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    p.require_fresh(&state).await?;
    let me = p.user_id;
    state
        .db
        .write_tx(move |c| {
            let sql = "SELECT name FROM groups WHERE id=?";
            let name: String = c.query_row(sql, [id], |r| r.get(0))?;
            auth::delete_group(c, id)?;
            audit::log(
                c,
                Some(me),
                audit::GROUP_CHANGE,
                Some("group"),
                Some(id),
                Some(json!({ "deleted": name })),
            )
        })
        .await?;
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
    p.require_fresh(&state).await?;
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            auth::add_member(c, gid, req.user_id)?;
            let user = auth::get_user(c, req.user_id)?;
            audit::log(
                c,
                Some(uid),
                audit::GROUP_CHANGE,
                Some("group"),
                Some(gid),
                Some(json!({"add_user": user.id, "username": user.username})),
            )?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove_member(
    State(state): State<AppState>,
    p: Principal,
    Path((gid, uid)): Path<(i64, i64)>,
) -> ApiResult<StatusCode> {
    sys_admin(&state, &p).await?;
    p.require_fresh(&state).await?;
    let me = p.user_id;
    state
        .db
        .write_tx(move |c| {
            let user = auth::get_user(c, uid)?;
            // Not in it: nothing has changed, and nothing is on record.
            if !auth::remove_member(c, gid, uid)? {
                return Ok(());
            }
            audit::log(
                c,
                Some(me),
                audit::GROUP_CHANGE,
                Some("group"),
                Some(gid),
                Some(json!({"remove_user": uid, "username": user.username})),
            )?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// What the audit log says about `rules`, each with the storage and path of its
/// item, if it has one. Ids alone would tell nobody whom and what they were
/// about.
pub(super) fn rule_details(
    c: &Connection,
    rules: &[Permission],
    place: impl Fn(&Permission) -> Option<(i64, String)>,
) -> Result<Vec<serde_json::Value>, Error> {
    let names = perm::principal_names(c, rules)?;
    let detail = |p: &Permission| {
        let mut detail = json!({"principal_type": p.principal_type, "principal_id": p.principal_id,
            "principal": names.get(&(p.principal_type, p.principal_id)),
            "grant": p.grant, "is_deny": p.is_deny});
        if let Some((sid, path)) = place(p) {
            detail["storage_id"] = sid.into();
            detail["path"] = path.into();
        }
        detail
    };
    Ok(rules.iter().map(detail).collect())
}

fn rule_detail(c: &Connection, p: &Permission) -> Result<Option<serde_json::Value>, Error> {
    let is_item = p.resource_type == ResourceType::File;
    let place = |p: &Permission| is_item.then(|| perm::resource_context(c, p).ok()).flatten();
    Ok(rule_details(c, std::slice::from_ref(p), place)?.pop())
}

/// The path of the item that the rule `p` is about, and where that really is
/// ([`crate::storage::FileInfo::real`] and `via`), as [`perm::grant`] and
/// [`perm::revoke`] need it. The disk is asked only if the answer matters to the caller.
async fn place_of(
    state: &AppState,
    caller: &Principal,
    p: Permission,
) -> ApiResult<Option<(String, Linked)>> {
    if p.resource_type != ResourceType::File {
        return Ok(None);
    }
    let caller = caller.clone();
    let known = state.db.read(move |c| {
        // What is wrong with it is reported later, along with the rest. Until
        // then it must not come into being: nobody would have looked it up.
        let Ok((sid, path)) = perm::resource_context(c, &p) else {
            return Ok((0, String::new(), false));
        };
        let rules = caller.rules(c, sid)?;
        let matters = rules.check(&path, Action::Admin) && !rules.system_admin();
        Ok((sid, path, matters))
    });
    let (sid, path, matters) = known.await?;
    if !matters {
        return Ok(Some((path, Linked::default())));
    }
    let find = move |prov: &dyn Provider| Ok((storage::real_place(prov, &path)?, path));
    let (real, path) = state.files(sid, find).await?;
    Ok(Some((path, real)))
}

fn found(place: &Option<(String, Linked)>) -> Option<At<'_>> {
    let (path, linked) = place.as_ref()?;
    Some(At {
        path,
        real: linked.real.as_deref(),
        via: &linked.via,
    })
}

/// Grants (or denies) on behalf of the caller with anti-escalation (§6.3.1).
/// An item given by its path must exist, and is remembered from then on.
pub async fn grant(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<GrantRequest>,
) -> ApiResult<(StatusCode, axum::Json<IdResponse>)> {
    if !req.grant.any() {
        return Err(Error::invalid("grant at least one action").into());
    }
    state.admin_gate(&p).await?;
    // Folder/file by path: look it up (normalizing the path) before the write lock.
    let target = match (req.resource_type, req.storage_id, &req.path) {
        (ResourceType::File, Some(sid), Some(raw)) => {
            Some((sid, state.stat_for(&p, sid, raw, Action::Admin).await?))
        }
        _ => None,
    };
    let mut rule = Permission {
        id: 0,
        principal_type: req.principal_type,
        principal_id: req.principal_id,
        resource_type: req.resource_type,
        resource_id: req.resource_id,
        grant: req.grant,
        is_deny: req.is_deny,
    };
    let place = match &target {
        Some((_, fi)) => {
            let (real, via) = (fi.real.clone(), fi.via.clone());
            Some((fi.path.clone(), Linked { real, via }))
        }
        None if rule.is_deny => None,
        None => place_of(&state, &p, rule.clone()).await?,
    };
    p.require_fresh(&state).await?;
    let (uid, groups) = (p.user_id, p.groups.clone());
    let id = state
        .db
        .write_tx(move |c| {
            let exists = match req.principal_type {
                PrincipalType::User => auth::get_user(c, req.principal_id).is_ok(),
                PrincipalType::Group => c
                    .query_row(
                        "SELECT 1 FROM groups WHERE id=?",
                        [req.principal_id],
                        |_| Ok(()),
                    )
                    .is_ok(),
            };
            if !exists {
                return Err(Error::invalid("unknown user or group"));
            }
            // Assigning a permission materializes the row (§5.9); a refused
            // grant rolls the materialization back with the transaction.
            if let Some((sid, fi)) = &target {
                rule.resource_id = Some(catalog::materialize(c, *sid, fi)?);
            }
            let id = perm::grant(c, uid, &groups, &rule, found(&place))?;
            audit::log(
                c,
                Some(uid),
                audit::PERM_GRANT,
                Some(rule.resource_type.as_str()),
                rule.resource_id,
                rule_detail(c, &rule)?,
            )?;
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
    state.admin_gate(&p).await?;
    let rule = state.db.read(move |c| perm::permission_target(c, id));
    let rule = rule.await?;
    let place = match rule.is_deny {
        true => place_of(&state, &p, rule).await?,
        false => None,
    };
    p.require_fresh(&state).await?;
    let (uid, groups) = (p.user_id, p.groups.clone());
    state
        .db
        .write_tx(move |c| {
            let removed = perm::revoke(c, uid, &groups, id, found(&place))?;
            audit::log(
                c,
                Some(uid),
                audit::PERM_REVOKE,
                Some(removed.resource_type.as_str()),
                removed.resource_id,
                rule_detail(c, &removed)?,
            )?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct PermListQuery {
    resource_type: Option<String>,
    resource_id: Option<i64>,
}

/// All permission rows with readable names (system admins).
pub async fn list_permissions(
    State(state): State<AppState>,
    p: Principal,
    Query(q): Query<PermListQuery>,
) -> ApiResult<axum::Json<Vec<PermissionView>>> {
    sys_admin(&state, &p).await?;
    let rt = match q.resource_type.as_deref() {
        None | Some("") => None,
        Some(s) => Some(ResourceType::parse(s).ok_or_else(|| Error::invalid("bad resource_type"))?),
    };
    Ok(axum::Json(
        state
            .db
            .read(move |c| perm::list_views(c, rt, q.resource_id))
            .await?,
    ))
}

pub async fn group_members(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<User>>> {
    sys_admin(&state, &p).await?;
    Ok(axum::Json(
        state.db.read(move |c| auth::group_members(c, id)).await?,
    ))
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
    /// For `file`: alternatively a storage + path (indexed or not).
    storage_id: Option<i64>,
    path: Option<String>,
}

/// Explains a user's effective permissions on a resource (§8.8).
pub async fn effective(
    State(state): State<AppState>,
    p: Principal,
    Query(q): Query<EffectiveQuery>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    sys_admin(&state, &p).await?;
    let on_disk = match (ResourceType::parse(&q.resource_type), q.storage_id) {
        (Some(ResourceType::File), Some(sid)) => {
            let raw = q.path.clone().unwrap_or_default();
            Some((sid, state.files(sid, move |prov| prov.stat(&raw)).await?))
        }
        _ => None,
    };
    let require_2fa = state.cfg.require_admin_2fa;
    let set: PermSet = state
        .db
        .read(move |c| {
            let who = Principal::load(c, q.user_id, require_2fa)?;
            if let Some((sid, fi)) = on_disk {
                return Ok(who.rules(c, sid)?.effective_item(&fi));
            }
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
            Ok(who.rules(c, sid)?.effective(&path))
        })
        .await?;
    Ok(axum::Json(json!({"effective": set})))
}

#[derive(Deserialize)]
pub struct AuditQuery {
    limit: Option<i64>,
    before: Option<i64>,
}

pub async fn audit(
    State(state): State<AppState>,
    p: Principal,
    Query(q): Query<AuditQuery>,
) -> ApiResult<axum::Json<Vec<audit::Entry>>> {
    sys_admin(&state, &p).await?;
    let limit = q.limit.unwrap_or(100);
    Ok(axum::Json(
        state
            .db
            .read(move |c| audit::list(c, limit, q.before))
            .await?,
    ))
}
