//! The server's own library in this process: no port, no second set of rules.
use anyhow::{Context, Result, bail};
use axum::Router;
use axum::extract::ConnectInfo;
use filetag_server::{
    api::Site,
    config::Config,
    crypto::{self, KeyRing},
    database::{self, Place},
    storage::{PrivatePaths, set_private},
};
use filetag_shared::{ErrorBody, FileListing, ScanSettings, Storage, StorageInput, enc};
use http::{Request, header};
use http_body_util::BodyExt;
use serde::de::DeserializeOwned;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

pub struct Client {
    app: Router,
    cookie: String,
}

impl Client {
    async fn send(&self, method: &str, url: &str, body: Vec<u8>) -> Result<Vec<u8>> {
        let mut req = Request::builder()
            .method(method)
            .uri(url)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body))?;
        let me: std::net::SocketAddr = ([127, 0, 0, 1], 0).into();
        req.extensions_mut().insert(ConnectInfo(me));
        let (head, body) = self.app.clone().oneshot(req).await?.into_parts();
        let body = body.collect().await?.to_bytes();
        if head.status.as_u16() >= 400 {
            let why = serde_json::from_slice::<ErrorBody>(&body).map(|e| e.error);
            bail!("{} {}", head.status.as_u16(), why.unwrap_or_default());
        }
        Ok(body.into())
    }
    pub async fn get<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        Ok(serde_json::from_slice(
            &self.send("GET", url, vec![]).await?,
        )?)
    }
    pub async fn list(&self, sid: i64, path: &str) -> Result<FileListing> {
        self.get(&format!("/api/files?storage_id={sid}&path={}", enc(path)))
            .await
    }
    pub async fn thumb(&self, sid: i64, path: &str) -> Result<Vec<u8>> {
        let url = format!("/api/storages/{sid}/thumbnail?path={}", enc(path));
        self.send("GET", &url, vec![]).await
    }
    /// The library for a folder; made when the folder is chosen the first time.
    pub async fn library(&self, root: &Path) -> Result<Storage> {
        let root = root.to_str().context("the folder's name is not Unicode")?;
        let known: Vec<Storage> = self.get("/api/storages").await?;
        if let Some(st) = known.into_iter().find(|s| s.root_path == root) {
            return Ok(st);
        }
        let name = Path::new(root).file_name().and_then(|n| n.to_str());
        let made = StorageInput {
            name: Some(name.unwrap_or(root).into()),
            kind: Some("local".into()),
            root_path: Some(root.into()),
            // Never of its own accord.
            scan: Some(ScanSettings {
                rescan_hours: None,
                ..Default::default()
            }),
        };
        let body = serde_json::to_vec(&made)?;
        Ok(serde_json::from_slice(
            &self.send("POST", "/api/storages", body).await?,
        )?)
    }
}

/// Everything in the folder `data`; nothing from the environment.
fn config(data: &Path) -> Config {
    // One session lasts as long as the program.
    let year = Duration::from_secs(365 * 24 * 3600);
    Config {
        db_path: data.join("filetag.db"),
        db_path_set: true,
        access_ttl: year,
        refresh_ttl: year,
        api_rate_per_sec: 1e6,
        api_rate_burst: 1e6,
        // The only one that starts from fixed values: `from_env` would read
        // the DATABASE_URL and the like of somebody's machine.
        ..Config::for_tests(data)
    }
}

/// What the server's `main.rs` does, without a port.
pub async fn open(data: &Path) -> Result<(Arc<Client>, Arc<Site>)> {
    let cfg = config(data);
    // The whole folder: database, key, backups, thumbnails and the lock are
    // not served, even if the chosen folder has them inside.
    set_private(PrivatePaths::new(&cfg.db_path, data, &[data.to_path_buf()]));
    let keys = KeyRing::new(
        &crypto::load_or_create_master_key("", &cfg.keyfile_path)?,
        &[],
    )?;
    let site = Site::new(cfg.clone(), keys.clone(), crypto::random_hex(64).into());
    // Not `database::configured`, which would look at `database.json`.
    let place = Place::File(cfg.db_path.clone());
    let state = site.state(database::open(&place, &cfg, &keys)?)?;
    state.bootstrap("local", "", &crypto::random_hex(16))?;
    let (uid, epoch) = state
        .db
        .read(|c| {
            let sql = "SELECT id, session_epoch FROM users ORDER BY id LIMIT 1";
            Ok(c.query_row(sql, [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?)
        })
        .await?;
    let (access, _) = state.auth.issue_tokens(uid, epoch).await?;
    site.run(state, place);
    let client = Client {
        app: site.router(),
        cookie: format!("ft_access={access}"),
    };
    Ok((Arc::new(client), site))
}
