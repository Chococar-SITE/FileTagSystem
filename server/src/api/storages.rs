use super::error::{ApiError, ApiResult};
use super::extract::{Json, Principal, Whole};
use super::tags::{listing, searching};
use super::AppState;
use crate::audit;
use crate::catalog;
use crate::db::Connection;
use crate::error::Error;
use crate::ingest;
use crate::models::{Action, Permission};
use crate::perm::{self, At, Resolver};
use crate::relink;
use crate::storage::{self, smb};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use filetag_shared::{
    CountResponse, CoverRequest, ForgetRequest, MissingList, RelinkRequest, ScanRequest,
    ScanStatus, SmbSettings, Storage, StorageImpact, StorageInput,
};
use serde::Deserialize;
use serde_json::json;

pub async fn list(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<Vec<Storage>>> {
    let system = p.require_system(&state, Action::Manage).await.is_ok();
    let all = state.db.read(catalog::list_storages).await?;
    let mut visible = Vec::with_capacity(all.len());
    for mut st in all {
        if state.resolver(&p, st.id).await?.can_see("") {
            // Where it lives on the server concerns only those who manage it.
            if !state.can(&p, st.id, "", Action::Manage).await {
                st.root_path.clear();
            }
            if system && st.kind == "smb" {
                let id = st.id;
                let source = state.db.read(move |c| catalog::get_source(c, id)).await?;
                st.smb = source.smb.map(|s| s.settings);
            }
            visible.push(st);
        }
    }
    Ok(axum::Json(visible))
}

/// The caller's rules for a storage in which they can see anything at all.
async fn require_visible(state: &AppState, p: &Principal, id: i64) -> ApiResult<Resolver> {
    let rules = state.resolver(p, id).await?;
    if rules.can_see("") {
        Ok(rules)
    } else {
        Err(Error::forbidden().into())
    }
}

/// The root must be an existing directory on the server.
async fn check_root(root: &str) -> ApiResult<String> {
    let root = root.trim().to_string();
    if root.is_empty() {
        return Err(Error::invalid("root_path is required").into());
    }
    let path = std::path::PathBuf::from(&root);
    if !path.is_absolute() {
        return Err(Error::invalid("root_path must be an absolute path").into());
    }
    // Off the runtime's threads: asking a dead network mount may take minutes.
    let is_dir = tokio::fs::metadata(path).await.is_ok_and(|m| m.is_dir());
    if !is_dir {
        return Err(Error::invalid("root_path is not an existing folder on the server").into());
    }
    Ok(root)
}

/// The settings of an SMB storage as they are to be kept, after trying them.
/// Without a `password` it stays that of `old`, but only for the same account on
/// the same NAS: whoever may change the settings must not learn it by having it
/// sent to a machine of their own.
async fn check_share(
    state: &AppState,
    settings: &SmbSettings,
    password: Option<&str>,
    old: Option<smb::Stored>,
) -> ApiResult<smb::Stored> {
    let settings = smb::clean_settings(settings)?;
    let same_account = |old: &SmbSettings| {
        let old = SmbSettings {
            share: settings.share.clone(),
            folder: settings.folder.clone(),
            ..old.clone()
        };
        old == settings
    };
    let password = match (password.filter(|p| !p.is_empty()), old) {
        (Some(new), _) if new.len() <= 1024 => state.shares.encrypt(new)?,
        (None, Some(old)) if same_account(&old.settings) => old.password,
        _ => return Err(Error::invalid("enter the password of the NAS account").into()),
    };
    let stored = smb::Stored { settings, password };
    let place = state.shares.unsaved(&stored)?;
    let disk = state.disks.at(&smb::shown(&stored.settings));
    disk.run(move || place.open()?.stat("")).await?;
    Ok(stored)
}

pub async fn create(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<StorageInput>,
) -> ApiResult<(StatusCode, axum::Json<Storage>)> {
    p.require_system(&state, Action::Manage).await?;
    p.require_fresh(&state).await?;
    let kind = req
        .kind
        .clone()
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| "local".into());
    if !matches!(kind.as_str(), "local" | "smb") {
        return Err(Error::invalid("unsupported storage type").into());
    }
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| Error::invalid("name is required"))?
        .to_string();
    let scan = catalog::validate_scan_settings(&req.scan.clone().unwrap_or_default())?;
    let (root, share) = if kind == "smb" {
        let settings = req.smb.unwrap_or_default();
        let share = check_share(&state, &settings, req.password.as_deref(), None).await?;
        (smb::shown(&share.settings), Some(share))
    } else {
        let root = check_root(req.root_path.as_deref().unwrap_or("")).await?;
        (root, None)
    };
    let uid = p.user_id;
    let st = state
        .db
        .write_tx(move |c| {
            let id = catalog::create_storage(c, &name, &kind, &root)?;
            catalog::set_scan_settings(c, id, &scan)?;
            if let Some(share) = &share {
                catalog::set_share(c, id, share)?;
            }
            audit::log(
                c,
                Some(uid),
                audit::STORAGE_CREATE,
                Some("storage"),
                Some(id),
                Some(json!({"name": name, "root": root})),
            )?;
            catalog::get_storage(c, id)
        })
        .await?;
    Ok((StatusCode::CREATED, axum::Json(st)))
}

/// Gate for moving a storage's root. The root decides which part of the
/// SERVER's disk is exposed, so — like creating a storage — it takes system
/// `manage`; rights on one storage must not reach beyond it.
async fn require_root_change(state: &AppState, p: &Principal, id: i64) -> ApiResult<()> {
    p.require_system(state, Action::Manage).await?;
    if state.jobs.is_running(id) {
        return Err(Error::conflict("a scan is running; cancel it first").into());
    }
    Ok(())
}

/// Partial update (name, root, scan settings). Moving the root keeps every
/// relative path — and so every tag (§5.8); run a scan afterwards to verify.
pub async fn update(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<StorageInput>,
) -> ApiResult<axum::Json<Storage>> {
    p.require(&state, id, "", Action::Manage).await?;
    p.require_fresh(&state).await?;
    let name = match req.name.as_deref().map(str::trim) {
        Some("") => return Err(Error::invalid("name is required").into()),
        n => n.map(str::to_string),
    };
    let read = move |c: &_| Ok((catalog::get_storage(c, id)?, catalog::get_source(c, id)?));
    let (current, source) = state.db.read(read).await?;
    let mut share = None;
    if let Some(settings) = &req.smb {
        // Nobody else may find out by trying what they are.
        p.require_system(&state, Action::Manage).await?;
        let old = source.smb.ok_or_else(not_smb)?;
        // As with the root below: the form sends them along unchanged.
        let new_password = req.password.as_deref().is_some_and(|p| !p.is_empty());
        if new_password || smb::clean_settings(settings)? != old.settings {
            require_root_change(&state, &p, id).await?;
            share = Some(check_share(&state, settings, req.password.as_deref(), Some(old)).await?);
        }
    }
    // The settings form sends the root along unchanged; only a move is gated.
    let root = match req.root_path.as_deref().map(str::trim) {
        Some(r) if r != current.root_path => {
            require_root_change(&state, &p, id).await?;
            require_local(&current)?;
            Some(check_root(r).await?)
        }
        _ => None,
    };
    let scan = req
        .scan
        .as_ref()
        .map(catalog::validate_scan_settings)
        .transpose()?;
    let uid = p.user_id;
    let moved = root.is_some() || share.is_some();
    let st = state
        .db
        .write_tx(move |c| {
            catalog::update_storage(c, id, name.as_deref(), root.as_deref())?;
            if let Some(share) = &share {
                catalog::set_share(c, id, share)?;
            }
            let root = root.or(share.map(|s| smb::shown(&s.settings)));
            if let Some(s) = &scan {
                catalog::set_scan_settings(c, id, s)?;
            }
            audit::log(
                c,
                Some(uid),
                audit::STORAGE_UPDATE,
                Some("storage"),
                Some(id),
                Some(json!({"name": name, "root": root, "scan": scan.is_some()})),
            )?;
            catalog::get_storage(c, id)
        })
        .await?;
    if moved {
        // One cancelled while it waits for the old disk is not in the way.
        state.jobs.forget(id);
    }
    Ok(axum::Json(st))
}

fn not_smb() -> Error {
    Error::invalid("the type of a storage cannot be changed")
}

fn require_local(st: &Storage) -> ApiResult<()> {
    match st.kind.as_str() {
        "local" => Ok(()),
        _ => Err(not_smb().into()),
    }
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
    require_root_change(&state, &p, id).await?;
    p.require_fresh(&state).await?;
    require_local(&state.db.read(move |c| catalog::get_storage(c, id)).await?)?;
    let root = check_root(&req.root_path).await?;
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            catalog::update_storage(c, id, None, Some(&root))?;
            audit::log(
                c,
                Some(uid),
                audit::STORAGE_UPDATE,
                Some("storage"),
                Some(id),
                Some(json!({ "root": root })),
            )
        })
        .await?;
    state.jobs.forget(id);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
pub struct DryRunQuery {
    dry_run: Option<String>,
}

/// Deletes a storage with everything remembered about it (tags, covers,
/// permissions). `?dry_run=1` reports what would go.
pub async fn remove(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Query(q): Query<DryRunQuery>,
) -> ApiResult<Response> {
    p.require(&state, id, "", Action::Admin).await?;
    if matches!(q.dry_run.as_deref(), Some("1" | "true")) {
        let impact: StorageImpact =
            searching(&state, &p, move |c| catalog::storage_impact(c, id)).await?;
        return Ok(axum::Json(impact).into_response());
    }
    p.require_fresh(&state).await?;
    if state.jobs.is_running(id) {
        return Err(Error::conflict("a scan is running; cancel it first").into());
    }
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            let st = catalog::get_storage(c, id)?;
            catalog::delete_storage(c, id)?;
            audit::log(
                c,
                Some(uid),
                audit::STORAGE_DELETE,
                Some("storage"),
                Some(id),
                Some(json!({"name": st.name})),
            )
        })
        .await?;
    // SQLite may give the id to the next storage, which was never scanned.
    state.jobs.forget(id);
    state.shares.forget(id);
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Starts a background scan of the storage, or of one folder with
/// `{"path": "A/B/"}` (needs `manage` there). Also used as "verify" after a
/// root move.
pub async fn scan(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Whole(body): Whole,
) -> ApiResult<(StatusCode, axum::Json<ScanStatus>)> {
    let req: ScanRequest = if body.iter().all(u8::is_ascii_whitespace) {
        ScanRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|_| Error::invalid("invalid request body"))?
    };
    let raw = req.path.unwrap_or_default();
    let fi = state.stat_for(&p, id, &raw, Action::Manage).await?;
    if !fi.is_dir && !fi.path.is_empty() {
        return Err(Error::invalid("only folders can be scanned").into());
    }
    if fi.real.is_some() {
        return Err(Error::invalid(ingest::BEHIND_LINK).into());
    }
    let (place, _) = state.place(id).await?;
    let st = state.db.read(move |c| catalog::get_storage(c, id)).await?;
    state
        .jobs
        .start(state.db.clone(), id, place, fi.path, st.scan)?;
    Ok((StatusCode::ACCEPTED, axum::Json(state.jobs.status(id))))
}

pub async fn status(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<ScanStatus>> {
    let rules = require_visible(&state, &p, id).await?;
    let mut st = state.jobs.status(id);
    let may = |action| rules.check(&st.path, action);
    if !(may(Action::Read) || may(Action::Manage)) {
        // Just that a scan is, or was, running: to be on the way to something
        // they may read, as the root always is, does not entitle to a count.
        st = ScanStatus {
            state: st.state,
            phase: st.phase,
            ..Default::default()
        };
    }
    Ok(axum::Json(st))
}

/// Takes `manage` on the folder being scanned, as starting the scan did.
pub async fn cancel(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let path = state.jobs.status(id).path;
    p.require(&state, id, &path, Action::Manage).await?;
    if !state.jobs.cancel(id) {
        return Err(Error::invalid("no scan running").into());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct MissingQuery {
    count: Option<String>,
}

/// Items the last scans could not find, most important first (§5.8), as far
/// as the caller may read them. `?count=1` returns just the total.
pub async fn missing(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Query(q): Query<MissingQuery>,
) -> ApiResult<axum::Json<MissingList>> {
    let rules = require_visible(&state, &p, id).await?;
    let count_only = matches!(q.count.as_deref(), Some("1" | "true"));
    let missing = move |c: &Connection| {
        let visible = |path: &str| rules.check(path, Action::Read);
        let mut list = relink::missing_items(c, id, &visible, count_only)?;
        list.can_manage = rules.check("", Action::Manage);
        Ok(list)
    };
    // To see where they went, it goes through the whole storage.
    Ok(axum::Json(match count_only {
        true => listing(&state, &p, missing).await?,
        false => searching(&state, &p, missing).await?,
    }))
}

/// May the caller forget the missing row at `path`? Only one that the list of
/// missing items shows them: what they may not read is not theirs to clear away.
fn listed(rules: &Resolver, path: &str) -> bool {
    rules.check(path, Action::Read) && rules.check(path, Action::Manage)
}

/// Forgets missing rows (selected ids, also with what is below them, and/or
/// every one carrying nothing), or just counts them. Takes `read` and `manage`
/// for each row; dropping an item's permission rules takes the right to revoke
/// them.
pub async fn forget_missing(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<ForgetRequest>,
) -> ApiResult<axum::Json<CountResponse>> {
    p.require(&state, id, "", Action::Manage).await?;
    let rules = state.resolver(&p, id).await?;
    let admin = state.admin_gate(&p).await.is_ok();
    let uid = p.user_id;
    if req.below {
        // What is below was not looked at one by one, so a folder that came
        // back since the last scan must not lose all of it.
        let ids = req.ids.clone();
        let named = state
            .db
            .read(move |c| relink::missing_paths(c, id, &ids))
            .await?;
        if !named.values().all(|p| listed(&rules, p)) {
            return Err(Error::forbidden().into());
        }
        state
            .files(id, move |prov| ingest::confirm_gone(prov, named))
            .await?;
    }
    let dry_run = req.dry_run;
    if !dry_run {
        p.require_fresh(&state).await?;
    }
    let targets = move |c: &Connection| {
        let see = |path: &str| rules.check(path, Action::Read);
        let manage = |path: &str| listed(&rules, path);
        // It is gone, so where a symlink led is not known.
        let may = |rule: &Permission, path: &str| {
            let (real, via) = (None, &[][..]);
            admin && rules.may_drop(rule, At { path, real, via })
        };
        let below: Option<&dyn Fn(&str) -> bool> = if req.below { Some(&see) } else { None };
        relink::forgettable(c, id, &req.ids, req.all_unused, below, &manage, &may)
    };
    let count = if dry_run {
        searching(&state, &p, move |c| Ok(targets(c)?.len())).await?
    } else {
        state
            .db
            .write_tx(move |c| {
                let gone = targets(c)?;
                let detail = forgotten(c, id, &gone)?;
                relink::forget(c, &gone)?;
                audit::log(
                    c,
                    Some(uid),
                    audit::FILE_FORGET,
                    Some("storage"),
                    Some(id),
                    Some(detail),
                )?;
                Ok(gone.len())
            })
            .await?
    };
    Ok(axum::Json(CountResponse {
        count: count as i64,
    }))
}

/// What the audit log says about the missing rows `gone`, which are about to be
/// deleted along with their permission rules.
fn forgotten(c: &Connection, sid: i64, gone: &[i64]) -> Result<serde_json::Value, Error> {
    let by_id = relink::missing_paths(c, sid, gone)?;
    let path = |rule: &Permission| rule.resource_id.and_then(|id| by_id.get(&id));
    let mut paths: Vec<&String> = by_id.values().collect();
    paths.sort_unstable();
    let mut detail = json!({
        "count": gone.len(),
        "paths": audit::first(paths.into_iter().take(10).map(|p| json!(p))),
    });
    let mut rules = perm::list_files(c, gone)?;
    if !rules.is_empty() {
        detail["rule_count"] = rules.len().into();
        rules.sort_by_key(|r| (path(r), r.id));
        let place = |rule: &Permission| Some((sid, path(rule)?.clone()));
        detail["rules"] = audit::first(super::admin::rule_details(c, &rules, place)?).into();
    }
    Ok(detail)
}

/// May the caller move what is remembered at `path`, or move something there?
/// It takes `read` and `manage`, in a folder everywhere: the rows keep their
/// names and tags, and show up wherever they are taken.
fn movable(rules: &Resolver, path: &str) -> bool {
    let both = |path: &str| rules.check(path, Action::Read) && rules.check(path, Action::Manage);
    rules.throughout(path, both)
}

/// Relinks a remembered item to its new path; a relinked folder is rescanned,
/// unless it is behind a link.
/// Takes `read` and `manage` on both places (see [`movable`]), and for each
/// permission rule that moves along the right to revoke it in the one and grant
/// it in the other: otherwise a manager could take a deny off one folder or put
/// a grant on another.
pub async fn relink_file(
    State(state): State<AppState>,
    p: Principal,
    Path(fid): Path<i64>,
    Json(req): Json<RelinkRequest>,
) -> ApiResult<axum::Json<CountResponse>> {
    let f = state.db.read(move |c| catalog::get_file(c, fid)).await?;
    let sid = f.storage_id;
    p.require(&state, sid, "", Action::Manage).await?;
    let rules = state.resolver(&p, sid).await?;
    if !movable(&rules, &f.path) {
        return Err(Error::forbidden().into());
    }
    let target = state.stat_for(&p, sid, &req.path, Action::Manage).await?;
    if !movable(&rules, &target.path) {
        return Err(Error::forbidden().into());
    }
    p.require_fresh(&state).await?;
    let admin = state.admin_gate(&p).await.is_ok();
    let uid = p.user_id;
    let (to, from) = (target.path.clone(), f.path.clone());
    // Where the item really is, if it is still there. Only matters to whom it
    // could stop: a system administrator may move every rule, and whoever
    // administers neither the item nor anything in it none.
    let none = rules.throughout(&f.path, |path| !rules.check(path, Action::Admin));
    let real_from = if admin && !rules.system_admin() && !none {
        let find = move |prov: &dyn storage::Provider| storage::real_place(prov, &f.path);
        state.files(sid, find).await?
    } else {
        storage::Linked::default()
    };
    let (is_dir, linked) = (target.is_dir, target.real.is_some());
    // Also to its end if nobody waits for the answer any more: the items would
    // stay listed as missing.
    let moved = tokio::spawn(async move {
        let count = state
            .db
            .write_tx(move |c| {
                let may = |rule: &Permission, old: &str, new: &str| {
                    // Of what is below the item, the same part is below its
                    // real place. An item that has moved since is another one.
                    let Some(below) = old.strip_prefix(&from) else {
                        return false;
                    };
                    let real = |top: &Option<String>| Some(format!("{}{below}", top.as_ref()?));
                    let (real_old, real_new) = (real(&real_from.real), real(&target.real));
                    let at = |path, real, via| At { path, real, via };
                    let old = at(old, real_old.as_deref(), &real_from.via);
                    admin && rules.may_move(rule, old, at(new, real_new.as_deref(), &target.via))
                };
                // Asked again: the item may have been moved meanwhile.
                let takes = |old: &str, new: &str| movable(&rules, old) && movable(&rules, new);
                let n = relink::relink(c, fid, &target, &takes, &may)? as i64;
                audit::log(
                    c,
                    Some(uid),
                    audit::FILE_RELINK,
                    Some("file"),
                    Some(fid),
                    Some(json!({"from": from, "to": target.path})),
                )?;
                Ok(n)
            })
            .await?;
        if is_dir {
            // The scan may take long, or not start.
            if let Err(ApiError(e)) = find_missing(&state, sid, to.clone()).await {
                tracing::warn!("checking the relinked folder: {e}");
            }
        }
        if is_dir && !linked && !state.jobs.is_running(sid) {
            let st = state.db.read(move |c| catalog::get_storage(c, sid)).await?;
            if let Ok((place, _)) = state.place(sid).await {
                let _ = state.jobs.start(state.db.clone(), sid, place, to, st.scan);
            }
        }
        ApiResult::Ok(count)
    });
    let count = moved
        .await
        .map_err(|e| Error::Internal(format!("relink: {e}")))??;
    Ok(axum::Json(CountResponse { count }))
}

/// Looks for the missing items of the folder `dir`; those that are there are no
/// longer missing.
async fn find_missing(state: &AppState, sid: i64, dir: String) -> ApiResult<()> {
    let below = dir.clone();
    let rows = state
        .db
        .read(move |c| ingest::missing_in(c, sid, &below))
        .await?;
    let found = state
        .files(sid, move |prov| ingest::found(prov, rows))
        .await?;
    state
        .db
        .write_tx(move |c| ingest::correct(c, ingest::missing_in(c, sid, &dir)?, &found))
        .await?;
    Ok(())
}

/// Sets or clears a folder's cover.
pub async fn set_cover(
    State(state): State<AppState>,
    p: Principal,
    Path(sid): Path<i64>,
    Json(req): Json<CoverRequest>,
) -> ApiResult<StatusCode> {
    let folder = state
        .stat_for(&p, sid, &req.folder, Action::WriteMeta)
        .await?;
    let image = match &req.image {
        Some(i) => Some(state.stat_for(&p, sid, i, Action::Read).await?),
        None => None,
    };
    if !folder.is_dir || folder.path.is_empty() {
        return Err(Error::invalid("covers are set on folders").into());
    }
    if let Some(img) = &image {
        super::preview::check_cover(&state, sid, img).await?;
    }
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            relink::set_cover(c, sid, &folder, image.as_ref())?;
            audit::log(
                c,
                Some(uid),
                audit::COVER_SET,
                Some("storage"),
                Some(sid),
                Some(
                    json!({"folder": folder.path, "image": image.as_ref().map(|i| i.path.clone())}),
                ),
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
