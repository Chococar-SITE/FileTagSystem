//! What outlives a change of database: a new server asks for one in the web UI
//! (§2.4), and an administrator can move everything to another one, both
//! without a restart. Requests go to whatever is in charge at the moment.

use super::error::{error_response, ApiResult};
use super::extract::{Json, Principal};
use super::middleware::{self, Front};
use super::{router, web, AppState};
use crate::config::Config;
use crate::crypto::{self, KeyRing};
use crate::database::{self, Place};
use crate::db::transfer::Progress;
use crate::db::Db;
use crate::error::{Error, Result};
use crate::ingest::Jobs;
use crate::{audit, auth};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use filetag_shared::{
    DatabaseCheck, DatabaseChoice, DatabaseStatus, MoveRequest, MoveStatus, SetupRequest,
    SETUP_REQUIRED,
};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::Sha256;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;
use tokio::task::{spawn_blocking, JoinHandle};
use tower::ServiceExt;

pub struct Site {
    cfg: Config,
    keys: KeyRing,
    jwt_key: Vec<u8>,
    now: RwLock<Now>,
    moving: Mutex<Option<MoveStatus>>,
}

/// What is in charge.
struct Now {
    app: Router,
    /// `None` until the server has been set up, like the rest.
    place: Option<Place>,
    db: Option<Db>,
    jobs: Option<Jobs>,
    upkeep: Option<JoinHandle<()>>,
}

impl Site {
    pub fn new(cfg: Config, keys: KeyRing, jwt_key: Vec<u8>) -> Arc<Self> {
        Arc::new(Site {
            cfg,
            keys,
            jwt_key,
            now: RwLock::new(Now {
                app: Router::new(),
                place: None,
                db: None,
                jobs: None,
                upkeep: None,
            }),
            moving: Mutex::new(None),
        })
    }

    /// Passes each request on to what is in charge when it comes in.
    pub fn router(self: &Arc<Self>) -> Router {
        let site = self.clone();
        Router::new().fallback(move |req: Request| {
            let app = site.now().app.clone();
            async move { app.oneshot(req).await }
        })
    }

    fn now(&self) -> std::sync::RwLockReadGuard<'_, Now> {
        self.now.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The server on `db`, not in charge yet.
    pub fn state(self: &Arc<Self>, db: Db) -> Result<AppState> {
        let mut state = AppState::new(self.cfg.clone(), db, self.keys.clone(), &self.jwt_key)?;
        state.site = Some(self.clone());
        Ok(state)
    }

    /// Puts a server in charge, in place of the one before.
    pub fn run(&self, state: AppState, place: Place) {
        let (db, jobs, cfg) = (state.db.clone(), state.jobs.clone(), state.cfg.clone());
        let shares = state.shares.clone();
        let upkeep = tokio::spawn(crate::maintenance::run(db, jobs, shares, cfg));
        // Tries the GPU now, not when the first video is opened.
        let warm = state.clone();
        tokio::spawn(async move { warm.transcoder().await.is_some() });
        let next = Now {
            db: Some(state.db.clone()),
            jobs: Some(state.jobs.clone()),
            app: router(state),
            place: Some(place),
            upkeep: Some(upkeep),
        };
        let mut now = self.now.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(old) = std::mem::replace(&mut *now, next).upkeep {
            old.abort();
        }
    }

    /// The server is about to end: has what runs in the background give up.
    pub fn wind_down(&self) {
        let now = self.now();
        if let Some(upkeep) = &now.upkeep {
            upkeep.abort();
        }
        if let Some(jobs) = &now.jobs {
            jobs.cancel_all();
        }
    }

    /// The last thing before the end: leaves an SQLite database as one file
    /// that can be copied by itself.
    pub async fn close(&self) {
        let Some(db) = self.now().db.clone() else {
            return;
        };
        let work = spawn_blocking(move || db.checkpoint());
        match tokio::time::timeout(Duration::from_secs(2), work).await {
            Ok(Ok(Ok(true))) => {}
            _ => tracing::warn!(
                "the database is still busy: its latest changes are in the -wal file beside it"
            ),
        }
    }

    fn moving(&self) -> std::sync::MutexGuard<'_, Option<MoveStatus>> {
        self.moving.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// ── the first start ──────────────────────────────────────────────────────────

#[derive(Clone)]
struct Setup {
    site: Arc<Site>,
    code: Arc<String>,
    /// Held while setting up, and true once that is done.
    done: Arc<tokio::sync::Mutex<bool>>,
}

impl Site {
    /// Has the web UI ask for a database and the first account. Returns the
    /// code that proves that whoever answers can read the server's log.
    pub fn ask(self: &Arc<Self>) -> String {
        let code = crypto::random_hex(16);
        let setup = Setup {
            site: self.clone(),
            code: Arc::new(code.clone()),
            done: Arc::default(),
        };
        let api = Router::new()
            .route("/setup", post(set_up))
            .route("/setup/check", post(check_for_setup))
            // As for signing in, with room for a certificate.
            .layer(DefaultBodyLimit::max(64 << 10))
            .route("/health", get(super::health))
            .fallback(|| async { error_response(StatusCode::SERVICE_UNAVAILABLE, SETUP_REQUIRED) });
        let app = web::attach(Router::new().nest("/api", api), &self.cfg.web_dist);
        let front = Front::new(Arc::new(self.cfg.clone()));
        self.now.write().unwrap_or_else(PoisonError::into_inner).app =
            middleware::global(app, front).with_state(setup);
        code
    }
}

impl Setup {
    fn authorize(&self, code: &str) -> Result<()> {
        // Compared through a MAC, so that the time it takes says nothing.
        let mac = |s: &str| {
            let mut m = Hmac::<Sha256>::new_from_slice(&self.site.jwt_key).expect("any key length");
            m.update(s.as_bytes());
            m
        };
        let given = mac(code.trim()).finalize().into_bytes();
        mac(&self.code)
            .verify_slice(&given)
            .map_err(|_| Error::Forbidden("wrong setup code".into()))
    }
}

/// `POST /api/setup/check`: like [`check`], for the first start.
async fn check_for_setup(
    State(setup): State<Setup>,
    Json(req): Json<SetupRequest>,
) -> ApiResult<axum::Json<DatabaseCheck>> {
    setup.authorize(&req.code)?;
    run_check(req.database).await
}

async fn run_check(choice: DatabaseChoice) -> ApiResult<axum::Json<DatabaseCheck>> {
    let found = spawn_blocking(move || database::check(&choice))
        .await
        .map_err(Error::internal)??;
    Ok(axum::Json(found))
}

/// `POST /api/setup`
async fn set_up(
    State(setup): State<Setup>,
    Json(req): Json<SetupRequest>,
) -> ApiResult<StatusCode> {
    setup.authorize(&req.code)?;
    let mut done = setup.done.clone().lock_owned().await;
    if *done {
        return Err(Error::conflict("this server has been set up already").into());
    }
    let site = setup.site;
    let runtime = tokio::runtime::Handle::current();
    spawn_blocking(move || -> Result<()> {
        // Before anything is made: it is easy to get wrong.
        if let Some(a) = &req.admin {
            auth::validate_username(&a.username)?;
            auth::validate_email(&a.email)?;
            auth::validate_password(&a.password)?;
        }
        let prepared = database::prepare(&req.database)?;
        let start = || {
            let db = prepared.open(&site.cfg, None, |_| ())?;
            let state = site.state(db)?;
            let made = match &req.admin {
                Some(a) => state.bootstrap(&a.username, &a.email, &a.password)?,
                None => false,
            };
            if !made && state.db.read_sync(auth::count_users)? == 0 {
                return Err(Error::invalid("the first account is missing"));
            }
            prepared.save(&site.cfg, &site.keys)?;
            let _in = runtime.enter();
            site.run(state, prepared.place(&site.cfg)?);
            Ok(())
        };
        if let Err(e) = start() {
            prepared.undo();
            return Err(e);
        }
        *done = true;
        tracing::info!("the server has been set up");
        Ok(())
    })
    .await
    .map_err(Error::internal)??;
    Ok(StatusCode::NO_CONTENT)
}

// ── moving to another database ───────────────────────────────────────────────

fn site(state: &AppState) -> Result<&Arc<Site>> {
    state.site.as_ref().ok_or(Error::NotFound)
}

/// `GET /api/database`
pub async fn status(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<DatabaseStatus>> {
    super::admin::sys_admin(&state, &p).await?;
    let site = site(&state)?;
    // First: once a move is over, the new database is in charge.
    let moving = site.moving().clone();
    let now = site.now();
    let (place, encrypted) = now
        .place
        .as_ref()
        .map(database::describe)
        .unwrap_or_default();
    Ok(axum::Json(DatabaseStatus {
        postgres: matches!(now.place, Some(Place::Postgres(_))),
        place,
        encrypted,
        fixed: !site.cfg.database_url.is_empty(),
        moving,
    }))
}

/// `POST /api/database/check`: can this database be moved to?
pub async fn check(
    State(state): State<AppState>,
    p: Principal,
    Json(choice): Json<DatabaseChoice>,
) -> ApiResult<axum::Json<DatabaseCheck>> {
    super::admin::sys_admin(&state, &p).await?;
    run_check(choice).await
}

/// `POST /api/database/move`: starts moving; [`status`] tells how it goes.
pub async fn start_move(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    p: Principal,
    headers: HeaderMap,
    Json(req): Json<MoveRequest>,
) -> ApiResult<StatusCode> {
    super::admin::sys_admin(&state, &p).await?;
    p.require_fresh(&state).await?;
    let site = site(&state)?.clone();
    if !site.cfg.database_url.is_empty() {
        return Err(Error::conflict("the database is set with DATABASE_URL").into());
    }
    if matches!(req.database, DatabaseChoice::Sqlite) && !state.db.is_postgres() {
        return Err(Error::conflict("that is the database in use").into());
    }
    // Otherwise the passkey, above, was in its place.
    if !p.in_force {
        let ip = middleware::client_ip(&state.cfg, &headers, Some(peer));
        state
            .auth
            .confirm_password(p.user_id, &req.password, &ip)
            .await?;
    }
    if state.jobs.any_running() {
        return Err(Error::conflict("a scan is running; cancel it first").into());
    }
    {
        let mut moving = site.moving();
        if moving.as_ref().is_some_and(|m| m.running) {
            return Err(Error::conflict("the database is being moved already").into());
        }
        *moving = Some(MoveStatus {
            running: true,
            ..Default::default()
        });
    }
    let runtime = tokio::runtime::Handle::current();
    spawn_blocking(move || {
        // Also after a panic: "running" would never end.
        let work = std::panic::AssertUnwindSafe(|| {
            let _in = runtime.enter();
            site.move_to(&state, &req.database, p.user_id)
        });
        let result = std::panic::catch_unwind(work)
            .unwrap_or_else(|_| Err(Error::internal("moving the database panicked")));
        let mut moving = site.moving();
        let status = moving.get_or_insert_default();
        status.running = false;
        status.error = result.err().map(|e| {
            tracing::error!("moving the database: {e}");
            match e {
                Error::Invalid(m) | Error::Conflict(m) => m,
                _ => "internal error".into(),
            }
        });
    });
    Ok(StatusCode::ACCEPTED)
}

impl Site {
    fn move_to(self: &Arc<Self>, old: &AppState, to: &DatabaseChoice, by: i64) -> Result<()> {
        let step = |p: Progress| {
            if let Some(m) = self.moving().as_mut() {
                (m.done, m.total) = (p.done, p.total);
            }
        };
        let before = self.now().place.as_ref().map(database::describe);
        // Now, not when nothing can be written any more.
        if database::check(to)?.users > 0 {
            return Err(Error::conflict("the new database already has data in it"));
        }
        let prepared = database::prepare(to)?;
        let moved = old.db.replace_with(|from| {
            let state = self.state(prepared.open(&self.cfg, Some(from), step)?)?;
            let place = prepared.place(&self.cfg)?;
            let detail = json!({
                "from": before.unwrap_or_default().0,
                "to": database::describe(&place).0,
            });
            state.db.write_tx_sync(|c| {
                audit::log(c, Some(by), audit::DATABASE_MOVE, None, None, Some(detail))
            })?;
            prepared.save(&self.cfg, &self.keys)?;
            Ok((state, place))
        });
        match moved {
            Ok((state, place)) => {
                tracing::info!("now using the database {}", database::describe(&place).0);
                self.run(state, place);
                Ok(())
            }
            Err(e) => {
                prepared.undo();
                Err(e)
            }
        }
    }
}
