//! HTTP REST API (§8). Every handler is permission-aware (§6.3); errors reach
//! clients as generic messages (§7.2).

mod admin;
mod auth;
mod bundle;
mod error;
mod extract;
mod files;
mod middleware;
mod passkeys;
mod preview;
mod rules;
mod site;
mod storages;
mod tags;
mod web;

pub use error::{ApiError, ApiResult};
pub use extract::Principal;
pub use site::Site;

use crate::auth::{policy, AdminNeeds, Auth, OAuthProvider};
use crate::config::Config;
use crate::crypto::KeyRing;
use crate::db::Db;
use crate::disk::{Disk, Disks};
use crate::error::{Error, Result};
use crate::ingest::Jobs;
use crate::models::{Action, PermSet, Permission, PrincipalType, ResourceType};
use crate::storage::{stat_permitted, FileInfo, Place, Provider, Shares};
use crate::transcode::Transcoder;
use axum::extract::DefaultBodyLimit;
use axum::routing::{delete, get, post, put};
use axum::Router;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// Thumbnails of videos and PDFs made at the same time.
const MEDIA_SLOTS: usize = 2;
/// By user and storage.
type MediaShares = HashMap<(i64, i64), Weak<tokio::sync::Semaphore>>;

/// Shared application state.
#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub db: Db,
    pub auth: Arc<Auth>,
    pub jobs: Jobs,
    pub shares: Arc<Shares>,
    /// The program around this state, except in tests.
    site: Option<Arc<Site>>,
    /// Caps concurrent thumbnail decodes: each may allocate a few hundred MiB
    /// (pixel-limited), so unbounded parallelism is a memory-exhaustion lever.
    pub thumb_slots: Arc<tokio::sync::Semaphore>,
    /// The same for thumbnails of videos and PDFs, each made by a program of
    /// its own, which may take seconds.
    pub media_slots: Arc<tokio::sync::Semaphore>,
    /// As many for each user in each storage, held first: nobody has to wait
    /// for all that one user asked for.
    media_shares: Arc<Mutex<MediaShares>>,
    /// How long another copy of this program may take to make the thumbnail
    /// of a picture (see [`crate::pdf::thumbnail`]).
    pub picture_wait: std::time::Duration,
    /// Caps concurrent work on each storage. File calls may hang (a dead network
    /// mount); without a cap they would use up the threads the database needs.
    pub disks: Arc<Disks>,
    /// ZIP downloads.
    bundles: bundle::Bundles,
    /// Going through everything known for a tagging rule: one at a time.
    rule_slot: Arc<tokio::sync::Semaphore>,
    /// Searches, and what else reads as much; they have turns.
    searches: tags::Turns,
    /// Lists that are quick, but longer the more there is.
    lists: tags::Turns,
    /// See [`preview::etag_key`].
    etag_key: [u8; 32],
    /// See [`AppState::transcoder`].
    transcoder: Arc<tokio::sync::OnceCell<Option<Transcoder>>>,
}

impl AppState {
    pub fn new(cfg: Config, db: Db, keys: KeyRing, jwt_key: &[u8]) -> Result<Self> {
        let shares = Arc::new(Shares::new(keys.clone()));
        let mut auth = Auth::new(
            db.clone(),
            keys,
            jwt_key,
            cfg.access_ttl,
            cfg.refresh_ttl,
            cfg.login_max_fails,
            cfg.login_lockout,
        )?;
        auth.oauth_allow_signup = cfg.oauth_allow_signup;
        if cfg.github.configured() {
            auth.register_oauth(
                "github",
                OAuthProvider {
                    kind: "github".into(),
                    client_id: cfg.github.client_id.clone(),
                    client_secret: cfg.github.client_secret.clone(),
                    auth_url: "https://github.com/login/oauth/authorize".into(),
                    token_url: "https://github.com/login/oauth/access_token".into(),
                    user_url: "https://api.github.com/user".into(),
                    emails_url: Some("https://api.github.com/user/emails".into()),
                    redirect_url: cfg.github.redirect_url.clone(),
                    scopes: vec!["read:user".into(), "user:email".into()],
                },
            );
        }
        if cfg.google.configured() {
            auth.register_oauth(
                "google",
                OAuthProvider {
                    kind: "google".into(),
                    client_id: cfg.google.client_id.clone(),
                    client_secret: cfg.google.client_secret.clone(),
                    auth_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
                    token_url: "https://oauth2.googleapis.com/token".into(),
                    user_url: "https://openidconnect.googleapis.com/v1/userinfo".into(),
                    emails_url: None,
                    redirect_url: cfg.google.redirect_url.clone(),
                    scopes: vec!["openid".into(), "email".into(), "profile".into()],
                },
            );
        }
        Ok(AppState {
            site: None,
            jobs: Jobs::new(cfg.require_admin_2fa, cfg.scan_max_items),
            cfg: Arc::new(cfg),
            db,
            auth: Arc::new(auth),
            shares,
            thumb_slots: Arc::new(tokio::sync::Semaphore::new(
                std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 4)),
            )),
            media_slots: Arc::new(tokio::sync::Semaphore::new(MEDIA_SLOTS)),
            media_shares: Arc::default(),
            picture_wait: crate::pdf::PICTURE_WAIT,
            disks: Arc::new(Disks::new(crate::disk::PATIENCE)),
            bundles: Default::default(),
            rule_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            searches: tags::Turns::for_searches(),
            lists: tags::Turns::for_lists(),
            etag_key: preview::etag_key(jwt_key),
            transcoder: Arc::default(),
        })
    }

    /// Where storage `sid` is, and the disk that is.
    pub async fn place(&self, sid: i64) -> ApiResult<(Place, Arc<Disk>)> {
        let source = self.db.read(move |c| crate::catalog::get_source(c, sid));
        let source = source.await?;
        let disk = self.disks.at(&source.root_path);
        Ok((self.shares.place(sid, &source)?, disk))
    }

    /// Runs file work on storage `sid` on a blocking thread, holding no
    /// database connection (see [`Place::open`]). Fails while the disk of that
    /// storage hangs (see [`crate::disk`]).
    pub async fn files<T, F>(&self, sid: i64, f: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&dyn Provider) -> Result<T> + Send + 'static,
    {
        let (place, disk) = self.place(sid).await?;
        Ok(disk.run(move || f(place.open()?.as_ref())).await?)
    }

    /// See [`AppState::media_shares`].
    fn media_share(&self, user: i64, sid: i64) -> Arc<tokio::sync::Semaphore> {
        let shares = self.media_shares.lock();
        let mut shares = shares.unwrap_or_else(PoisonError::into_inner);
        shares.retain(|_, s| s.strong_count() > 0);
        let known = shares.get(&(user, sid)).and_then(Weak::upgrade);
        known.unwrap_or_else(|| {
            let new = Arc::new(tokio::sync::Semaphore::new(MEDIA_SLOTS));
            shares.insert((user, sid), Arc::downgrade(&new));
            new
        })
    }

    /// What converts videos on this machine, if anything can. The first call
    /// tries the hardware, which takes a few seconds.
    pub async fn transcoder(&self) -> Option<&Transcoder> {
        self.transcoder
            .get_or_init(|| Transcoder::detect(&self.cfg))
            .await
            .as_ref()
    }

    /// The caller's rules for one storage, for checking many paths.
    pub async fn resolver(&self, p: &Principal, sid: i64) -> ApiResult<crate::perm::Resolver> {
        let p = p.clone();
        Ok(self.db.read(move |c| p.rules(c, sid)).await?)
    }

    /// Looks up a caller-supplied path, requiring `action` on it, and `read`
    /// too (see [`crate::perm::Resolver::check_named`]). The rights are checked
    /// before the disk is touched, so that someone who may not see a folder
    /// cannot probe which names exist in it — and again on the item found (see
    /// [`crate::perm::Resolver::check_item`]).
    pub async fn stat_for(
        &self,
        p: &Principal,
        sid: i64,
        raw: &str,
        action: Action,
    ) -> ApiResult<FileInfo> {
        let path = crate::storage::clean_rel(raw)?;
        let rules = self.resolver(p, sid).await?;
        let as_dir = filetag_shared::paths::normalize_dir(&path);
        if !rules.check_named(&path, action) && !rules.check_named(&as_dir, action) {
            return Err(Error::forbidden().into());
        }
        self.files(sid, move |prov| {
            stat_permitted(prov, &path, |fi| rules.check_named_item(fi, action))
        })
        .await
    }

    /// May `p` perform `action` on (storage, path)? Errors count as "no".
    pub async fn can(&self, p: &Principal, storage_id: i64, path: &str, action: Action) -> bool {
        match self.resolver(p, storage_id).await {
            Ok(rules) => rules.check(path, action),
            Err(ApiError(e)) => {
                tracing::warn!("permission resolve failed: {e}");
                false
            }
        }
    }

    pub async fn can_system(&self, p: &Principal, action: Action) -> bool {
        self.can(p, 0, "", action).await
    }

    /// Refuses admin-only writes that check rights inside the store layer
    /// (granting / revoking permissions) when the caller's `admin` does not count.
    pub async fn admin_gate(&self, p: &Principal) -> ApiResult<()> {
        let p = p.clone();
        let needs = self
            .db
            .read(move |c| p.admin_needs(|| crate::perm::is_system_admin(c, p.user_id)))
            .await?;
        let why = match needs {
            None => return Ok(()),
            Some(AdminNeeds::Passkey) => "administrators need to sign in with a passkey",
            Some(AdminNeeds::TwoFa) => "enable two-step verification before using admin rights",
        };
        Err(Error::Forbidden(why.into()).into())
    }

    /// Seeds a system admin when the install has no users. They are to sign in
    /// with a passkey, as soon as they have made one.
    pub fn bootstrap(&self, username: &str, email: &str, password: &str) -> Result<bool> {
        self.db.write_tx_sync(|c| {
            if crate::auth::count_users(c)? > 0 {
                return Ok(false);
            }
            let id = crate::auth::create_user(c, username, email, password)?;
            crate::perm::grant_raw(
                c,
                &Permission {
                    id: 0,
                    principal_type: PrincipalType::User,
                    principal_id: id,
                    resource_type: ResourceType::System,
                    resource_id: None,
                    grant: PermSet {
                        admin: true,
                        ..Default::default()
                    },
                    is_deny: false,
                },
            )?;
            policy::set_state(c, policy::State::New)?;
            Ok(true)
        })
    }
}

async fn health() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({"status": "ok"}))
}

/// Builds the router with the global middleware stack.
pub fn router(state: AppState) -> Router {
    let api = Router::new()
        // auth
        .route("/auth/login", post(auth::login))
        .route("/auth/2fa/verify", post(auth::twofa_login))
        .route("/auth/logout", post(auth::logout))
        .route("/auth/refresh", post(auth::refresh))
        .route("/auth/me", get(auth::me))
        .route("/auth/password", post(auth::change_password))
        .route("/auth/sessions", get(auth::sessions))
        .route(
            "/auth/sessions/revoke-others",
            post(auth::revoke_other_sessions),
        )
        .route("/auth/sessions/{id}", delete(auth::revoke_session))
        .route("/auth/2fa/setup", post(auth::twofa_setup))
        .route("/auth/2fa/enable", post(auth::twofa_enable))
        .route("/auth/2fa/disable", post(auth::twofa_disable))
        .route("/auth/passkey/start", post(passkeys::login_start))
        .route("/auth/passkey/login", post(passkeys::login))
        .route("/auth/passkey/sign/start", post(passkeys::sign_start))
        .route("/auth/passkey/confirm", post(passkeys::confirm))
        .route("/auth/passkey/code/start", post(passkeys::code_start))
        .route("/auth/passkey/code", post(passkeys::code_use))
        .route("/auth/passkeys", get(passkeys::list).post(passkeys::add))
        .route("/auth/passkeys/start", post(passkeys::add_start))
        .route(
            "/auth/passkeys/{id}",
            put(passkeys::rename).delete(passkeys::remove),
        )
        .route("/auth/providers", get(auth::providers))
        .route("/auth/oauth/{provider}", get(auth::oauth_start))
        .route("/auth/oauth/{provider}/callback", get(auth::oauth_callback))
        // For the routes above: anybody can send these, and what has come of
        // an unfinished one is kept in memory.
        .layer(DefaultBodyLimit::max(16 << 10))
        // storages
        .route("/storages", get(storages::list).post(storages::create))
        .route(
            "/storages/{id}",
            put(storages::update).delete(storages::remove),
        )
        .route("/storages/{id}/scan", post(storages::scan))
        .route("/storages/{id}/status", get(storages::status))
        .route("/storages/{id}/scan/cancel", post(storages::cancel))
        .route(
            "/storages/{id}/tags",
            get(files::tags_by_path).post(files::tag_by_path),
        )
        .route("/storages/{id}/root", put(storages::set_root))
        .route("/storages/{id}/thumbnail", get(preview::thumbnail_by_path))
        .route("/storages/{id}/preview", get(preview::info_by_path))
        .route("/storages/{id}/raw", get(preview::raw_by_path))
        .route("/storages/{id}/video", get(preview::video_by_path))
        .route("/storages/{id}/text", get(preview::text_by_path))
        .route("/storages/{id}/archive", get(preview::archive_by_path))
        .route("/storages/{id}/verify", post(storages::scan))
        .route("/storages/{id}/missing", get(storages::missing))
        .route(
            "/storages/{id}/missing/forget",
            post(storages::forget_missing),
        )
        .route("/storages/{id}/cover", put(storages::set_cover))
        .route(
            "/storages/{id}/zip",
            post(bundle::prepare).layer(DefaultBodyLimit::max(2 << 20)),
        )
        .route("/zip/{id}", get(bundle::send))
        .route("/files/{id}/relink", post(storages::relink_file))
        .route(
            "/storages/{id}/permissions",
            get(admin::storage_permissions),
        )
        // files
        .route("/files", get(files::list))
        .route("/files/{id}", get(files::get_file))
        .route("/files/{id}/fields", get(files::fields).post(files::apply))
        .route("/files/{id}/fields/{ftid}", delete(files::remove))
        .route(
            "/files/{id}/thumbnail",
            get(preview::thumbnail).put(files::set_thumbnail),
        )
        .route("/files/{id}/preview", get(preview::info))
        .route("/files/{id}/raw", get(preview::raw))
        .route("/files/{id}/text", get(preview::text))
        .route("/files/{id}/archive", get(preview::archive))
        // vocabulary
        .route(
            "/field-types",
            get(tags::list_types).post(tags::create_type),
        )
        .route(
            "/field-types/{id}",
            put(tags::update_type).delete(tags::delete_type),
        )
        .route("/field-types/{id}/values", get(tags::root_values))
        .route("/field-types/{id}/tree", get(tags::tree))
        .route("/field-types/{id}/unused", get(tags::unused))
        .route("/field-values", post(tags::create_value))
        .route("/field-values/search", get(tags::search_values))
        .route(
            "/field-values/{id}",
            get(tags::get_value)
                .put(tags::update_value)
                .delete(tags::delete_value),
        )
        .route("/field-values/{id}/children", get(tags::children))
        .route(
            "/field-values/{id}/aliases",
            get(tags::aliases).post(tags::add_alias),
        )
        .route(
            "/field-values/{id}/aliases/{aid}",
            delete(tags::delete_alias),
        )
        .route("/field-values/{id}/merge", post(tags::merge))
        .route("/field-values/{id}/usage", get(tags::usage))
        .route(
            "/tags/batch",
            post(files::batch).layer(DefaultBodyLimit::max(2 << 20)),
        )
        .route("/tag-rules", get(rules::list).post(rules::create))
        .route("/tag-rules/preview", post(rules::preview))
        .route("/tag-rules/{id}", delete(rules::remove))
        .route("/tag-rules/{id}/apply", post(rules::apply))
        // search
        .route("/search", get(tags::search))
        .route("/search/facets", get(tags::facets))
        // users / groups / permissions
        .route("/users", get(admin::list_users).post(admin::create_user))
        .route(
            "/users/{id}",
            delete(admin::delete_user).put(admin::update_user),
        )
        .route("/users/{id}/passkey-code", post(passkeys::make_code))
        .route(
            "/admin-passkey",
            get(passkeys::of_admins).post(passkeys::turn_on),
        )
        .route("/groups", get(admin::list_groups).post(admin::create_group))
        .route("/groups/{id}", delete(admin::delete_group))
        .route(
            "/groups/{id}/members",
            get(admin::group_members).post(admin::add_member),
        )
        .route("/groups/{id}/members/{uid}", delete(admin::remove_member))
        .route(
            "/permissions",
            get(admin::list_permissions).post(admin::grant),
        )
        .route("/permissions/{id}", delete(admin::revoke))
        .route("/permissions/effective", get(admin::effective))
        .route("/audit", get(admin::audit))
        .route("/database", get(site::status))
        .route("/database/check", post(site::check))
        .route("/database/move", post(site::start_move))
        .route("/health", get(health))
        .fallback(|| async { ApiError::from(Error::NotFound) })
        .layer(DefaultBodyLimit::max(1 << 20));

    let app = Router::new().nest("/api", api);
    let app = web::attach(app, &state.cfg.web_dist);
    middleware::global(app, middleware::Front::new(state.cfg.clone())).with_state(state)
}
