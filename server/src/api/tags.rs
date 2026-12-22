//! Vocabulary (field types / values / aliases) and search endpoints.
//! Reading the vocabulary needs only a login; changing it, and seeing how much
//! each value is used, needs system `manage` (§5.11).

use super::error::ApiResult;
use super::extract::{Json, Principal};
use super::AppState;
use crate::audit;
use crate::error::Error;
use crate::models::Action;
use crate::search;
use crate::tags;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use filetag_shared::{
    Alias, AliasRequest, CreateValueRequest, DryRun, Facet, FieldType, FieldTypeInput, FieldValue,
    MergeRequest, SearchQuery, SearchResponse, SearchResult, TreeNode, UpdateValueRequest, Usage,
    ValueHit,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;

async fn vocab_admin(state: &AppState, p: &Principal) -> ApiResult<()> {
    p.require_system(state, Action::Manage).await
}

#[derive(Deserialize, Default)]
pub struct DryRunQuery {
    #[serde(default)]
    dry_run: Option<String>,
}

impl DryRunQuery {
    fn on(&self) -> bool {
        matches!(self.dry_run.as_deref(), Some("1" | "true"))
    }
}

// ── field types ──────────────────────────────────────────────────────────────

pub async fn list_types(
    State(state): State<AppState>,
    _p: Principal,
) -> ApiResult<axum::Json<Vec<FieldType>>> {
    Ok(axum::Json(state.db.read(tags::list_field_types).await?))
}

pub async fn create_type(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<FieldTypeInput>,
) -> ApiResult<(StatusCode, axum::Json<FieldType>)> {
    vocab_admin(&state, &p).await?;
    let ft = state
        .db
        .write_tx(move |c| tags::create_field_type(c, &req))
        .await?;
    Ok((StatusCode::CREATED, axum::Json(ft)))
}

pub async fn update_type(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<FieldTypeInput>,
) -> ApiResult<axum::Json<FieldType>> {
    vocab_admin(&state, &p).await?;
    Ok(axum::Json(
        state
            .db
            .write_tx(move |c| tags::update_field_type(c, id, &req))
            .await?,
    ))
}

/// `?dry_run=1` returns what would be removed instead of deleting.
pub async fn delete_type(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Query(q): Query<DryRunQuery>,
) -> ApiResult<Response> {
    vocab_admin(&state, &p).await?;
    if q.on() {
        let d: DryRun = state
            .db
            .read(move |c| tags::field_type_influence(c, id))
            .await?;
        return Ok(axum::Json(d).into_response());
    }
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            let ft = tags::get_field_type(c, id)?;
            tags::delete_field_type(c, id)?;
            audit::log(
                c,
                Some(uid),
                audit::FIELD_TYPE_DELETE,
                Some("field_type"),
                Some(id),
                Some(json!({"name": ft.name})),
            )?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn root_values(
    State(state): State<AppState>,
    _p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<FieldValue>>> {
    Ok(axum::Json(
        state
            .db
            .read(move |c| tags::list_root_values(c, id))
            .await?,
    ))
}

pub async fn tree(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<TreeNode>>> {
    let counts = state.can_system(&p, Action::Manage).await;
    Ok(axum::Json(
        state
            .db
            .read(move |c| tags::value_tree(c, id, counts))
            .await?,
    ))
}

pub async fn unused(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<FieldValue>>> {
    vocab_admin(&state, &p).await?;
    Ok(axum::Json(
        state.db.read(move |c| tags::unused_values(c, id)).await?,
    ))
}

// ── values ───────────────────────────────────────────────────────────────────

pub async fn get_value(
    State(state): State<AppState>,
    _p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<ValueHit>> {
    let hit = state
        .db
        .read(move |c| {
            let v = tags::get_value(c, id)?;
            tags::enrich_hits(c, vec![v])?.pop().ok_or(Error::NotFound)
        })
        .await?;
    Ok(axum::Json(hit))
}

pub async fn children(
    State(state): State<AppState>,
    _p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<FieldValue>>> {
    Ok(axum::Json(
        state
            .db
            .read(move |c| tags::list_child_values(c, id))
            .await?,
    ))
}

pub async fn create_value(
    State(state): State<AppState>,
    p: Principal,
    Json(req): Json<CreateValueRequest>,
) -> ApiResult<(StatusCode, axum::Json<FieldValue>)> {
    vocab_admin(&state, &p).await?;
    let v = state
        .db
        .write_tx(move |c| tags::create_value(c, req.field_type_id, req.parent_id, &req.value))
        .await?;
    Ok((StatusCode::CREATED, axum::Json(v)))
}

pub async fn update_value(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<UpdateValueRequest>,
) -> ApiResult<axum::Json<FieldValue>> {
    vocab_admin(&state, &p).await?;
    let v = state
        .db
        .write_tx(move |c| {
            match &req.value {
                v if req.reparent => tags::move_value_as(c, id, req.parent_id, v.as_deref())?,
                Some(v) => tags::rename_value(c, id, v)?,
                None => {}
            }
            tags::get_value(c, id)
        })
        .await?;
    Ok(axum::Json(v))
}

pub async fn delete_value(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Query(q): Query<DryRunQuery>,
) -> ApiResult<Response> {
    vocab_admin(&state, &p).await?;
    if q.on() {
        let d: DryRun = state.db.read(move |c| tags::value_influence(c, id)).await?;
        return Ok(axum::Json(d).into_response());
    }
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            let v = tags::get_value(c, id)?;
            let d = tags::value_influence(c, id)?;
            tags::delete_value(c, id)?;
            audit::log(
                c,
                Some(uid),
                audit::VALUE_DELETE,
                Some("field_value"),
                Some(id),
                Some(json!({"value": v.value, "values": d.values, "files": d.files})),
            )?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
pub struct ValueSearchQuery {
    #[serde(default)]
    q: String,
    field_type_id: Option<i64>,
    limit: Option<i64>,
}

/// Text lookup over labels and aliases, across all fields unless narrowed.
pub async fn search_values(
    State(state): State<AppState>,
    _p: Principal,
    Query(q): Query<ValueSearchQuery>,
) -> ApiResult<axum::Json<Vec<ValueHit>>> {
    let limit = q.limit.unwrap_or(50);
    Ok(axum::Json(
        state
            .db
            .read(move |c| search::search_values(c, &q.q, q.field_type_id, limit))
            .await?,
    ))
}

pub async fn aliases(
    State(state): State<AppState>,
    _p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<Alias>>> {
    Ok(axum::Json(
        state.db.read(move |c| tags::list_aliases(c, id)).await?,
    ))
}

pub async fn add_alias(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<AliasRequest>,
) -> ApiResult<(StatusCode, axum::Json<Alias>)> {
    vocab_admin(&state, &p).await?;
    let a = state
        .db
        .write_tx(move |c| tags::add_alias(c, id, &req.alias))
        .await?;
    Ok((StatusCode::CREATED, axum::Json(a)))
}

pub async fn delete_alias(
    State(state): State<AppState>,
    p: Principal,
    Path((id, aid)): Path<(i64, i64)>,
) -> ApiResult<StatusCode> {
    vocab_admin(&state, &p).await?;
    state
        .db
        .write_tx(move |c| tags::delete_alias(c, id, aid))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn merge(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
    Json(req): Json<MergeRequest>,
) -> ApiResult<StatusCode> {
    vocab_admin(&state, &p).await?;
    let uid = p.user_id;
    state
        .db
        .write_tx(move |c| {
            tags::merge_value(c, id, req.target_id)?;
            audit::log(
                c,
                Some(uid),
                audit::VALUE_MERGE,
                Some("field_value"),
                Some(id),
                Some(json!({"into": req.target_id})),
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn usage(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Usage>> {
    vocab_admin(&state, &p).await?;
    Ok(axum::Json(
        state.db.read(move |c| tags::value_usage(c, id)).await?,
    ))
}

// ── search ───────────────────────────────────────────────────────────────────

/// How many hits in a row that the caller may not see one search request skips
/// at most (it then returns an empty page with a cursor to continue from).
const MAX_HIDDEN: i64 = 10_000;

/// The largest page `search::search` gives.
const LARGEST_PAGE: i64 = 500;

fn parse_search(pairs: &[(String, String)]) -> SearchQuery {
    SearchQuery::from_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

/// A search must be bounded by something readable: one storage, or system-wide.
/// Every hit is checked on its own, so a search may cover all storages; only a
/// storage in which the caller can see nothing is refused outright.
async fn search_scope(state: &AppState, p: &Principal, q: &SearchQuery) -> ApiResult<()> {
    match q.storage_id {
        Some(sid) if !state.resolver(p, sid).await?.can_see("") => Err(Error::forbidden().into()),
        _ => Ok(()),
    }
}

pub async fn search(
    State(state): State<AppState>,
    p: Principal,
    Query(pairs): Query<Vec<(String, String)>>,
) -> ApiResult<axum::Json<SearchResponse>> {
    let q = parse_search(&pairs);
    if q.filters.is_empty() {
        return Err(Error::invalid("at least one filter is required").into());
    }
    search_scope(&state, &p, &q).await?;
    let (uid, groups) = (p.user_id, p.groups.clone());
    let resp = state
        .db
        .read(move |c| {
            // Per-item read check: a storage-wide grant may still have denied subfolders.
            let mut resolvers: HashMap<i64, crate::perm::Resolver> = HashMap::new();
            let mut visible: Vec<search::Hit> = Vec::new();
            let limit = q.limit.filter(|l| (1..=LARGEST_PAGE).contains(l));
            let limit = limit.unwrap_or(50);
            let mut next = q.cursor.or(Some(0));
            // A page may consist entirely of items the caller cannot read (or
            // that an override excludes); go on until there is something to
            // show. Each page is a whole search, so the next ones are large.
            let (mut size, mut skipped) = (limit, 0);
            while let Some(cursor) = next.filter(|_| visible.is_empty() && skipped < MAX_HIDDEN) {
                let hits;
                (hits, next) =
                    search::search(c, q.storage_id, &q.filters, q.inherit, size, cursor)?;
                skipped += size;
                size = LARGEST_PAGE;
                for h in hits {
                    let r = match resolvers.entry(h.storage_id) {
                        std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                        std::collections::hash_map::Entry::Vacant(v) => {
                            v.insert(crate::perm::Resolver::load(c, uid, &groups, h.storage_id)?)
                        }
                    };
                    if !r.check(&h.path, Action::Read) {
                        continue;
                    }
                    if visible.len() as i64 == limit {
                        next = visible.last().map(|h| h.id);
                        break;
                    }
                    visible.push(h);
                }
            }
            let ids: Vec<i64> = visible.iter().map(|h| h.id).collect();
            let mut chips = tags::direct_chips(c, &ids)?;
            let results = visible
                .into_iter()
                .map(|h| SearchResult {
                    tags: chips.remove(&h.id).unwrap_or_default(),
                    id: h.id,
                    storage_id: h.storage_id,
                    path: h.path,
                    is_dir: h.is_dir,
                    thumbnail_path: h.thumbnail_path,
                    via: h.via,
                    missing: h.missing,
                })
                .collect();
            Ok(SearchResponse {
                results,
                next_cursor: next,
            })
        })
        .await?;
    Ok(axum::Json(resp))
}

/// Value counts among the current matches (or among all tagged items when no
/// filter is given) for drill-down.
pub async fn facets(
    State(state): State<AppState>,
    p: Principal,
    Query(pairs): Query<Vec<(String, String)>>,
) -> ApiResult<axum::Json<Vec<Facet>>> {
    let q = parse_search(&pairs);
    search_scope(&state, &p, &q).await?;
    let per_field = q.limit.unwrap_or(30).clamp(1, 200) as usize;
    let (uid, groups) = (p.user_id, p.groups.clone());
    let facets = state
        .db
        .read(move |c| {
            // Count only items the caller may read, so denied subfolders do
            // not leak through the numbers.
            let storages = match q.storage_id {
                Some(sid) => vec![sid],
                None => crate::catalog::list_storages(c)?
                    .iter()
                    .map(|s| s.id)
                    .collect(),
            };
            let mut resolvers = HashMap::new();
            for sid in storages {
                resolvers.insert(sid, crate::perm::Resolver::load(c, uid, &groups, sid)?);
            }
            let mut visible = |sid: i64, path: &str| -> bool {
                resolvers
                    .get(&sid)
                    .is_some_and(|r| r.check(path, Action::Read))
            };
            search::facets(
                c,
                q.storage_id,
                &q.filters,
                q.inherit,
                per_field,
                &mut visible,
            )
        })
        .await?;
    Ok(axum::Json(facets))
}
