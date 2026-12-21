//! FileTagSystem server entry point.

use filetag_server::api::{router, AppState};
use filetag_server::config::Config;
use filetag_server::crypto::{self, KeyRing};
use filetag_server::db::Db;
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        // Colour only on a terminal: container / journald logs stay plain text.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();
    if let Err(e) = run().await {
        tracing::error!("fatal: {e}");
        std::process::exit(1);
    }
}

async fn run() -> filetag_server::error::Result<()> {
    let cfg = Config::from_env();
    std::fs::create_dir_all(&cfg.data_dir)?;

    // Master key: env or an out-of-tree keyfile (§7.2).
    let master = crypto::load_or_create_master_key(&cfg.master_key_b64, &cfg.keyfile_path)?;
    let keys = KeyRing::new(&master, &[])?;
    let jwt_key = load_jwt_key(&cfg)?;
    let db = Db::open(&cfg.db_path)?;

    let state = AppState::new(cfg.clone(), db, keys, &jwt_key)?;
    let admin_user = std::env::var("ADMIN_USERNAME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "admin".into());
    let (admin_pass, generated) = match std::env::var("ADMIN_PASSWORD")
        .ok()
        .filter(|s| !s.is_empty())
    {
        Some(p) => (p, false),
        None => (crypto::random_hex(16), true),
    };
    if state.bootstrap(&admin_user, &admin_pass)? {
        if generated {
            // Printed once, to the operator's terminal only — never to a log file by design.
            eprintln!("bootstrap: created admin user {admin_user:?} with password {admin_pass:?} — change it now");
        } else {
            tracing::info!("bootstrap: created admin user {admin_user:?} from ADMIN_PASSWORD");
        }
    }

    tokio::spawn(filetag_server::maintenance::run(
        state.db.clone(),
        state.jobs.clone(),
        state.cfg.clone(),
    ));
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(&cfg.http_addr).await?;
    tracing::info!(
        "listening on {} (data dir {})",
        cfg.http_addr,
        cfg.data_dir.display()
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    Ok(())
}

/// JWT signing key: `APP_JWT_KEY`, else a keyfile beside the master keyfile.
fn load_jwt_key(cfg: &Config) -> filetag_server::error::Result<Vec<u8>> {
    if let Ok(v) = std::env::var("APP_JWT_KEY") {
        if !v.is_empty() {
            return Ok(v.into_bytes());
        }
    }
    let path = cfg
        .keyfile_path
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("filetag-jwt.key");
    if let Ok(data) = std::fs::read(&path) {
        return Ok(data);
    }
    let key = crypto::random_hex(64).into_bytes();
    crypto::write_secret_file(&path, &key)?;
    Ok(key)
}
