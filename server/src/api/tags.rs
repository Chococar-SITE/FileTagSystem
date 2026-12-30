//! Vocabulary (field types / values / aliases) and search endpoints.
//! Reading the vocabulary needs only a login; changing it, and seeing how much
//! each value is used, needs system `manage` (§5.11).

use super::error::ApiResult;
use super::extract::{Json, Principal};
use super::AppState;
use crate::audit;
use crate::db::Connection;
use crate::error::{Error, Result};
use crate::models::Action;
use crate::search;
use crate::tags;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use filetag_shared::{
    Alias, AliasRequest, CreateValueRequest, DryRun, Facets, FieldType, FieldTypeInput, FieldValue,
    MergeRequest, SearchQuery, SearchResponse, SearchResult, TreeNode, UpdateValueRequest, Usage,
    ValueHit,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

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
        let d: DryRun = searching(&state, &p, move |c| tags::field_type_influence(c, id)).await?;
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
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<FieldValue>>> {
    Ok(axum::Json(
        listing(&state, &p, move |c| tags::list_root_values(c, id)).await?,
    ))
}

pub async fn tree(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<TreeNode>>> {
    let counts = state.can_system(&p, Action::Manage).await;
    let tree = move |c: &Connection| tags::value_tree(c, id, counts);
    // Counting goes through all that is tagged.
    Ok(axum::Json(match counts {
        true => searching(&state, &p, tree).await?,
        false => listing(&state, &p, tree).await?,
    }))
}

pub async fn unused(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<FieldValue>>> {
    vocab_admin(&state, &p).await?;
    Ok(axum::Json(
        searching(&state, &p, move |c| tags::unused_values(c, id)).await?,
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
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<Vec<FieldValue>>> {
    Ok(axum::Json(
        listing(&state, &p, move |c| tags::list_child_values(c, id)).await?,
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
        let d: DryRun = searching(&state, &p, move |c| tags::value_influence(c, id)).await?;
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
                Some(json!({"value": v.value, "values": d.values, "files": d.files, "rules": d.rules})),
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
    p: Principal,
    Query(q): Query<ValueSearchQuery>,
) -> ApiResult<axum::Json<Vec<ValueHit>>> {
    let limit = q.limit.unwrap_or(50);
    Ok(axum::Json(
        listing(&state, &p, move |c| {
            search::search_values(c, &q.q, q.field_type_id, limit)
        })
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
            let (from, into) = (tags::get_value(c, id)?, tags::get_value(c, req.target_id)?);
            let field = tags::get_field_type(c, from.field_type_id)?;
            // Two of the same name are told apart by what they are below.
            let crumbs = tags::breadcrumbs(c, [&*from.path, &*into.path])?;
            let name = |path: &String| crumbs.get(path).map(|names| names.join(" / "));
            tags::merge_value(c, id, req.target_id)?;
            audit::log(
                c,
                Some(uid),
                audit::VALUE_MERGE,
                Some("field_value"),
                Some(id),
                Some(json!({"field": field.name, "value": name(&from.path),
                    "into": into.id, "into_value": name(&into.path)})),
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
        searching(&state, &p, move |c| tags::value_usage(c, id)).await?,
    ))
}

// ── search ───────────────────────────────────────────────────────────────────

/// Conditions one search may have. Each takes about as long as a search with
/// that one alone, and the planning of the database is on top.
const MAX_FILTERS: usize = 20;

fn parse_search(pairs: &[(String, String)]) -> Result<SearchQuery> {
    let q = SearchQuery::from_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    if q.filters.len() > MAX_FILTERS {
        return Err(Error::invalid(format!("at most {MAX_FILTERS} filters")));
    }
    // Each word may cost a look at every file.
    let most = SearchQuery::MAX_NAME;
    if q.name.chars().count() > most {
        let what = format!("search for a name of at most {most} characters");
        return Err(Error::invalid(what));
    }
    Ok(q)
}

/// Searches at one time, for everybody and for one user. Each reads much of
/// the database on one of its few connections, whatever the caller may see;
/// one connection is left for everything else, like telling who sent a request.
const AT_ONCE: usize = crate::db::READERS - 1;
const PER_USER: usize = 2;
/// The same for lists (see [`listing`]). They may use what the searches leave,
/// but none keeps it for long.
const LISTS_AT_ONCE: usize = 2;
const LISTS_PER_USER: usize = 1;
/// How long one waits for its turn before the caller is told to come back, and
/// how long it may take then: what PostgreSQL gives one statement.
const PATIENCE: Duration = Duration::from_secs(10);
const TIME: Duration = Duration::from_secs(60);

/// What is running of one kind.
#[derive(Clone)]
pub struct Turns {
    all: Arc<Semaphore>,
    /// Of each user, held first: nobody has to wait for all that one user
    /// asked for.
    users: Arc<Mutex<HashMap<i64, Weak<Semaphore>>>>,
    per_user: usize,
}

impl Turns {
    fn new(at_once: usize, per_user: usize) -> Self {
        Turns {
            all: Arc::new(Semaphore::new(at_once)),
            users: Arc::default(),
            per_user,
        }
    }

    pub fn for_searches() -> Self {
        Turns::new(AT_ONCE, PER_USER)
    }

    pub fn for_lists() -> Self {
        Turns::new(LISTS_AT_ONCE, LISTS_PER_USER)
    }

    /// Waits for a turn of `user`'s, which lasts until the result is dropped.
    async fn turn(&self, user: i64) -> Result<[OwnedSemaphorePermit; 2]> {
        let own = {
            let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
            users.retain(|_, s| s.strong_count() > 0);
            let known = users.get(&user).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let new = Arc::new(Semaphore::new(self.per_user));
                users.insert(user, Arc::downgrade(&new));
                new
            })
        };
        let turn = async {
            let own = own.acquire_owned().await.map_err(Error::internal)?;
            let all = self.all.clone().acquire_owned().await;
            Ok([own, all.map_err(Error::internal)?])
        };
        timeout(PATIENCE, turn).await.unwrap_or(Err(Error::Busy))
    }

    /// Reads for `p` when it is its turn. It keeps the turn until it has ended,
    /// also if the caller has gone: the database goes on reading.
    async fn read<T, F>(&self, state: &AppState, p: &Principal, f: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let turn = self.turn(p.user_id).await?;
        let read = move |c: &Connection| {
            let _turn = turn;
            f(c)
        };
        Ok(state.db.read_within(TIME, read).await?)
    }
}

/// Runs a search of `p`, or something else that goes through much of what is
/// known about files, as soon as it is its turn.
pub(super) async fn searching<T, F>(state: &AppState, p: &Principal, f: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T> + Send + 'static,
{
    state.searches.read(state, p, f).await
}

/// The same for what takes less than a second or so, but longer the more there
/// is: the vocabulary, a folder. It does not wait for searches: people see
/// these on every page.
pub(super) async fn listing<T, F>(state: &AppState, p: &Principal, f: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T> + Send + 'static,
{
    state.lists.read(state, p, f).await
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

/// Which items may the caller read? Asked for every single one: there may be
/// denied folders in a readable storage, and numbers must not give them away.
fn readable(
    c: &Connection,
    p: &Principal,
    storage: Option<i64>,
) -> Result<impl FnMut(i64, &str) -> bool> {
    let storages = match storage {
        Some(sid) => vec![sid],
        None => crate::catalog::list_storages(c)?
            .iter()
            .map(|s| s.id)
            .collect(),
    };
    let mut rules = HashMap::new();
    for sid in storages {
        rules.insert(sid, p.rules(c, sid)?);
    }
    Ok(move |sid: i64, path: &str| rules.get(&sid).is_some_and(|r| r.check(path, Action::Read)))
}

pub async fn search(
    State(state): State<AppState>,
    p: Principal,
    Query(pairs): Query<Vec<(String, String)>>,
) -> ApiResult<axum::Json<SearchResponse>> {
    let q = parse_search(&pairs)?;
    if q.is_empty() {
        return Err(Error::invalid("at least one filter is required").into());
    }
    search_scope(&state, &p, &q).await?;
    let who = p.clone();
    let resp = searching(&state, &who, move |c| {
        let (hits, next) = search::search(c, &q, &mut readable(c, &p, q.storage_id)?)?;
        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        let mut chips = tags::direct_chips(c, &ids)?;
        let results = hits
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
) -> ApiResult<axum::Json<Facets>> {
    let q = parse_search(&pairs)?;
    search_scope(&state, &p, &q).await?;
    let per_field = q.limit.unwrap_or(30).clamp(1, 200) as usize;
    let who = p.clone();
    let facets = searching(&state, &who, move |c| {
        search::facets(c, &q, per_field, &mut readable(c, &p, q.storage_id)?)
    })
    .await?;
    Ok(axum::Json(facets))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn searches_take_turns() {
        let searches = Turns::for_searches();
        let busy = |r: Result<_>| assert!(matches!(r, Err(Error::Busy)));
        let mut first: Vec<_> = Vec::new();
        for _ in 0..PER_USER {
            first.push(searches.turn(1).await.unwrap());
        }
        // One more of the same user waits, and is refused in the end, ...
        let start = tokio::time::Instant::now();
        busy(searches.turn(1).await);
        assert_eq!(start.elapsed(), PATIENCE);
        // ... but not that of another, until one connection is left.
        let mut others = Vec::new();
        for user in 2..=AT_ONCE - PER_USER + 1 {
            others.push(searches.turn(user as i64).await.unwrap());
        }
        busy(searches.turn(100).await);
        // Whoever waits is next when one has ended.
        let waiting = tokio::spawn({
            let searches = searches.clone();
            async move { searches.turn(1).await.map(drop) }
        });
        tokio::time::sleep(PATIENCE / 2).await;
        assert!(!waiting.is_finished());
        first.pop();
        waiting.await.unwrap().unwrap();
        // Nothing is kept of those who are done.
        drop((first, others));
        let _last = searches.turn(100).await.unwrap();
        assert_eq!(searches.users.lock().unwrap().len(), 1);
    }

    /// Whoever may read one folder can ask for most of these, as often as they
    /// like.
    #[tokio::test]
    async fn what_reads_much_takes_turns() {
        use axum::body::Body;
        use axum::extract::connect_info::MockConnectInfo;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib");
        std::fs::create_dir(&lib).unwrap();
        let db = crate::db::open_for_test(dir.path());
        let key = crate::crypto::generate_key();
        let keys = crate::crypto::KeyRing::new(&key, &[]).unwrap();
        let cfg = crate::config::Config::for_tests(dir.path());
        let state = AppState::new(cfg, db.clone(), keys, &key).unwrap();
        let pass = crate::auth::test_password();
        state.bootstrap("admin", "", &pass).unwrap();
        let set_up = |c: &mut Connection| {
            let ann = crate::auth::insert_user(c, "ann", "", "")?;
            crate::catalog::create_storage(c, "s", "local", &lib.to_string_lossy())?;
            c.execute(
                "INSERT INTO permissions(principal_type, principal_id, resource_type, resource_id,
                   can_read, is_deny) VALUES ('user', ?, 'storage', 1, TRUE, FALSE)",
                [ann],
            )?;
            c.execute_batch(
                "INSERT INTO field_types(name) VALUES ('f');
                 INSERT INTO field_values(field_type_id, value, path) VALUES (1, 'v', '/1/');",
            )?;
            Ok(ann)
        };
        let (admin, ann) = (1, db.write_sync(set_up).unwrap());

        let addr = MockConnectInfo(std::net::SocketAddr::from(([10, 0, 0, 1], 5555)));
        let app = super::super::router(state.clone()).layer(addr);
        for (turns, user, asked) in [
            (
                &state.searches,
                admin,
                &[
                    "GET /storages/1/missing",
                    "POST /storages/1/missing/forget",
                    "DELETE /storages/1?dry_run=1",
                    "GET /field-types/1/tree",
                    "GET /field-types/1/unused",
                    "DELETE /field-types/1?dry_run=1",
                    "DELETE /field-values/1?dry_run=1",
                    "GET /field-values/1/usage",
                ][..],
            ),
            (&state.searches, ann, &["GET /storages/1/missing"]),
            (
                &state.lists,
                ann,
                &[
                    "GET /storages/1/missing?count=1",
                    "GET /files?storage_id=1",
                    "GET /field-types/1/tree",
                    "GET /field-types/1/values",
                    "GET /field-values/1/children",
                    "GET /field-values/search?q=v",
                ],
            ),
        ] {
            let proof = crate::auth::Proof::Password;
            let (access, _) = state.auth.issue_tokens(user, 0, proof).await.unwrap();
            for what in asked {
                let (method, url) = what.split_once(' ').unwrap();
                let request = axum::http::Request::builder()
                    .method(method)
                    .uri(format!("/api{url}"))
                    .header("host", "localhost")
                    .header("origin", "http://localhost")
                    .header("content-type", "application/json")
                    .header("cookie", format!("ft_access={access}"))
                    .body(Body::from(
                        r#"{"ids": [], "all_unused": true, "dry_run": true}"#,
                    ));
                let mut taken = Vec::new();
                for _ in 0..turns.per_user {
                    taken.push(turns.turn(user).await.unwrap());
                }
                let mut asking = std::pin::pin!(app.clone().oneshot(request.unwrap()));
                let early = timeout(Duration::from_millis(200), &mut asking).await;
                assert!(early.is_err(), "{what} does not wait for its turn");
                drop(taken);
                assert_eq!(asking.await.unwrap().status(), 200, "{what}");
            }
        }
    }
}
