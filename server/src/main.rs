//! FileTagSystem server entry point.

use axum::serve::ListenerExt;
use filetag_server::api::Site;
use filetag_server::auth::{self, policy};
use filetag_server::config::Config;
use filetag_server::crypto::{self, KeyRing};
use filetag_server::database::{self, Place};
use filetag_server::db::{self, Db};
use filetag_server::error::{Error, Result};
use filetag_server::pdf;
use filetag_server::serve::Limits;
use filetag_server::storage::PrivatePaths;
use socket2::{SockRef, TcpKeepalive};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

#[cfg(not(all(target_env = "musl", target_arch = "x86_64")))]
use std::alloc::System as Allocator;
/// Why: see `Cargo.toml`.
#[cfg(all(target_env = "musl", target_arch = "x86_64"))]
use tikv_jemallocator::Jemalloc as Allocator;

#[global_allocator]
static ALLOCATOR: pdf::Capped<Allocator> = pdf::Capped(Allocator);

const USAGE: &str = "\
filetag-server                         start the server (settings: see .env.example)
filetag-server healthcheck             does the server on this machine answer?
filetag-server recover-admin [user] [address]
                                       new password and admin rights, no two-step verification;
                                       with the site's address (https://files.example) also a
                                       one-time code to make a passkey there. Where
                                       administrators sign in only with a passkey: the code,
                                       and no password
filetag-server recover-admin --password [user]
                                       a new password in any case; administrators sign in with
                                       passwords again, but the others need a new one
filetag-server export-database <file>  write everything to a new SQLite file
filetag-server --version";

fn main() {
    // First, before our secrets are read: what it draws comes from anywhere.
    match std::env::args().nth(1).as_deref() {
        Some(pdf::COMMAND) => return pdf::draw(),
        Some(pdf::PICTURE) => return pdf::draw_picture(std::env::args().skip(2)),
        // Nor do these need any settings.
        Some("--help" | "-h") => return println!("{USAGE}"),
        Some("--version") => return println!("filetag-server {}", env!("CARGO_PKG_VERSION")),
        _ => {}
    }
    if let Err(e) = filetag_server::config::load_env_file() {
        eprintln!("filetag-server: {e}");
        std::process::exit(1);
    }
    // `filetag-server healthcheck`: the container HEALTHCHECK (the image has
    // no shell or curl), so it must not start the server or touch the DB.
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        std::process::exit(healthcheck());
    }
    match std::env::args().nth(1).as_deref() {
        Some("recover-admin") => std::process::exit(recover_admin(std::env::args().skip(2))),
        Some("export-database") => std::process::exit(export_database(std::env::args().nth(2))),
        // Not a server: a second one on the same database would be the worst
        // answer to a mistyped command.
        Some(other) => {
            eprintln!("unknown command {other:?}\n\n{USAGE}");
            std::process::exit(2);
        }
        None => serve(),
    }
}

/// The database, for a command that works beside a running server.
fn open_beside() -> std::result::Result<Db, String> {
    let cfg = Config::from_env()?;
    let run = || {
        // The key is only read: a command must not make one.
        let key = std::fs::read_to_string(&cfg.keyfile_path).unwrap_or_default();
        let key = match cfg.master_key_b64.trim() {
            "" if key.is_empty() => crypto::generate_key().to_vec(),
            "" => crypto::parse_key(&key)?,
            key => crypto::parse_key(key)?,
        };
        match database::configured(&cfg, &KeyRing::new(&key, &[])?)? {
            Some(Place::Postgres(target)) => Db::connect(*target, false),
            Some(Place::File(path)) if path.exists() => Db::open_beside(&path),
            _ => Err(Error::internal(format!(
                "no database at {}",
                cfg.db_path.display()
            ))),
        }
    };
    run().map_err(|e| e.to_string())
}

/// `filetag-server export-database <file>`: writes everything to a new SQLite
/// file, whichever database is in use. As `filetag.db` in an empty data folder
/// it is a complete database again.
fn export_database(file: Option<String>) -> i32 {
    let run = || -> std::result::Result<String, String> {
        let file = file.ok_or("which file?")?;
        // Nor beside the log of an earlier database: SQLite would take that for
        // the new one's, and write old pages over it.
        for end in ["", "-wal", "-shm"] {
            if Path::new(&format!("{file}{end}")).exists() {
                return Err(format!("{file}{end} exists already"));
            }
        }
        open_beside()?
            .read_sync(|c| db::snapshot(c, Path::new(&file)))
            .map_err(|e| e.to_string())?;
        Ok(file)
    };
    match run() {
        Ok(file) => {
            println!("written: {file}");
            0
        }
        Err(e) => {
            eprintln!("export-database: {e}");
            1
        }
    }
}

/// The address that people open the site at, for a link: with nothing after it
/// that would lead elsewhere, and one where passkeys work.
fn site_address(typed: &str) -> std::result::Result<&str, String> {
    let address = typed.strip_suffix('/').unwrap_or(typed);
    let other = |c: char| "/?#@:\\".contains(c) || c.is_whitespace() || c.is_control();
    match filetag_shared::passkey_domain(address) {
        Some(domain) if !domain.contains(other) => Ok(address),
        _ => Err(format!(
            "{typed:?} is no address where passkeys work: https and a name, as in https://files.example"
        )),
    }
}

/// A link as a QR code. Black on white, whatever the colours of the terminal:
/// not every camera can read it the other way round.
fn qr_code(link: &str) -> Option<String> {
    use qrcode::render::unicode::Dense1x2;
    let code = qrcode::QrCode::new(link).ok()?.render::<Dense1x2>().build();
    let line = |l| format!("  \x1b[38;5;16;48;5;231m{l}\x1b[0m\n");
    Some(code.lines().map(line).collect())
}

/// What [`recover_admin`] has done.
#[derive(Default)]
struct Recovered {
    password: Option<String>,
    code: Option<String>,
    /// Groups that the account had to leave.
    left: Vec<String>,
    /// Administrators no longer sign in only with a passkey, and those whose
    /// password no longer works.
    ended: bool,
    others: Vec<String>,
}

/// `filetag-server recover-admin [username] [address]`: for an operator who is
/// locked out (forgotten password, lost second factor, admin rights gone). Needs
/// access to the data directory, so it grants nothing a shell would not. With
/// an address also a one-time code, for a passkey there. It only comes from
/// here: those in the database are what some client has claimed.
///
/// Where administrators sign in only with a passkey (`policy`), there is a code
/// and no password; `--password` ends that.
fn recover_admin(args: impl Iterator<Item = String>) -> i32 {
    let (options, args): (Vec<_>, Vec<_>) = args.partition(|a| a == "--password");
    let by_password = !options.is_empty();
    let (addresses, names): (Vec<_>, Vec<_>) = args.into_iter().partition(|a| a.contains("://"));
    let username = names
        .first()
        .cloned()
        .or_else(|| std::env::var("ADMIN_USERNAME").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "admin".into());
    let run = || {
        if names.len() > 1 || addresses.len() > 1 {
            return Err(
                "one user and one address at most; an address starts with https://".to_string(),
            );
        }
        if by_password && !addresses.is_empty() {
            return Err("--password gives no code, so it takes no address".into());
        }
        let address = addresses.first().map(|a| site_address(a)).transpose()?;
        let db = open_beside()?;
        let password = crypto::random_hex(16);
        let hash = |password: &str| auth::hash_password(password).map_err(|e| e.to_string());
        let (hash, nobodys) = (hash(&password)?, hash(&crypto::random_hex(16))?);
        db.write_tx_sync(|c| {
            let in_force = policy::in_force(c)?;
            let password = (by_password || !in_force).then_some(password);
            let hash = password.is_some().then_some(&*hash);
            let (id, left) = auth::recover_admin(c, &username, hash)?;
            filetag_server::audit::log(
                c,
                None,
                filetag_server::audit::USER_RECOVER,
                Some("user"),
                Some(id),
                (!left.is_empty()).then(|| serde_json::json!({ "left_groups": left })),
            )?;
            let mut done = Recovered {
                password,
                left,
                ..Default::default()
            };
            if by_password {
                done.ended = in_force;
                done.others = policy::turn_off(c, id, &nobodys)?;
            } else if in_force || address.is_some() {
                done.code = Some(auth::issue_code(c, id, None)?);
            }
            Ok((done, address))
        })
        .map_err(|e| match e {
            Error::NotFound => format!("no user named {username:?}"),
            e => e.to_string(),
        })
    };
    match run() {
        Ok((done, address)) => {
            if let Some(code) = done.code {
                println!("\n  One-time code / 一次性代碼（30 分鐘內有效，只能用一次）:  {code}");
                if let Some(address) = address {
                    let link = format!("{address}/passkey#{}", code.replace('-', ""));
                    println!("  請確認這是您的網站 / make sure this is your site:  {address}");
                    println!("  {link}\n");
                    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                        println!("{}", qr_code(&link).unwrap_or_default());
                    }
                } else {
                    println!("  請開啟您網站的 /passkey 輸入 / open /passkey on your site and enter it there");
                    println!("  要有連結與 QR code，請加上網站的網址 / for a link and a QR code, add the address of the site:");
                    println!("  filetag-server recover-admin {username} https://files.example\n");
                }
            }
            match done.password {
                Some(password) => println!("user {username:?}: new password {password:?}; two-step verification and passkeys removed, system admin rights restored. Change the password after signing in."),
                None => println!("user {username:?}: two-step verification and passkeys removed, signed out everywhere, system admin rights restored. Administrators sign in only with a passkey, which the code makes; the password stays as it was. If you cannot make one, the way back to passwords is: filetag-server recover-admin --password {username}"),
            }
            if !done.left.is_empty() {
                println!(
                    "Taken out of the groups that are denied admin rights: {:?}.",
                    done.left
                );
            }
            if done.ended {
                println!("\n系統管理員現在又能用密碼登入。 / Administrators can sign in with a password again.");
                if !done.others.is_empty() {
                    println!("  {}", done.others.join("\n  "));
                    println!("上列管理員的密碼已失效，請到「管理 → 使用者」重設。 / The passwords of those above no longer work: reset them under 管理 → 使用者 (users).");
                }
                println!("之後要再啟用：「管理 → 使用者」的「系統管理員的 Passkey」。 / To go back to passkeys only: the card 系統管理員的 Passkey there.");
            }
            0
        }
        Err(e) => {
            eprintln!("recover-admin: {e}");
            1
        }
    }
}

/// GET /api/health on the configured address (a wildcard bind is probed on
/// loopback). Exit code 0 = healthy, 1 = not.
fn healthcheck() -> i32 {
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpStream, ToSocketAddrs};
    let addr = match filetag_server::config::http_addr() {
        Ok(addr) => addr,
        Err(e) => {
            eprintln!("healthcheck: {e}");
            return 1;
        }
    };
    let Some(mut sa) = addr.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
        eprintln!("healthcheck: bad HTTP_ADDR {addr:?}");
        return 1;
    };
    if sa.ip().is_unspecified() {
        sa.set_ip(match sa.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    let probe = || -> std::io::Result<bool> {
        let mut s = TcpStream::connect_timeout(&sa, Duration::from_secs(3))?;
        s.set_read_timeout(Some(Duration::from_secs(3)))?;
        s.write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut head = [0u8; 12];
        s.read_exact(&mut head)?;
        Ok(head.starts_with(b"HTTP/1.1 200") || head.starts_with(b"HTTP/1.0 200"))
    };
    match probe() {
        Ok(true) => 0,
        Ok(false) => {
            eprintln!("healthcheck: unhealthy response");
            1
        }
        Err(e) => {
            eprintln!("healthcheck: {e}");
            1
        }
    }
}

fn serve() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        // A line that cannot be written is lost. To say so on stderr would be a
        // panic if that goes to the same place, and what logs would end.
        .log_internal_errors(false)
        // Colour only on a terminal: container / journald logs stay plain text.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();
    #[cfg(unix)]
    raise_open_files();
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let result = runtime.block_on(run());
    // Ends the tasks, and ffmpeg with them, but does not wait for a scan or a
    // database move: that can take minutes. Whatever they were writing is
    // undone by the database.
    runtime.shutdown_timeout(Duration::from_millis(500));
    if let Err(e) = result {
        tracing::error!("fatal: {e}");
        std::process::exit(1);
    }
}

/// Every connection is an open file. By default a program may have 1024 of
/// them, but also ask for more.
#[cfg(unix)]
fn raise_open_files() {
    use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
    let limit = getrlimit(Resource::Nofile);
    let raise = |current| setrlimit(Resource::Nofile, Rlimit { current, ..limit });
    // macOS says "unlimited" and then refuses more than this.
    const MACOS: u64 = 10240;
    if raise(limit.maximum).is_err() && limit.current.is_some_and(|n| n < MACOS) {
        let _ = raise(Some(MACOS));
    }
}

/// As many connections as leave open files for the rest: each may have a file
/// of a storage open, too.
fn connections(wanted: usize) -> usize {
    #[cfg(unix)]
    {
        use rustix::process::{getrlimit, Resource};
        let files = getrlimit(Resource::Nofile).current;
        let most = files.and_then(|n| usize::try_from(n / 2).ok());
        if let Some(most) = most.filter(|most| *most < wanted) {
            tracing::info!(
                "at most {most} connections at a time, not {wanted}: \
                 this program may have twice as many open files"
            );
            return most;
        }
    }
    wanted
}

async fn run() -> Result<()> {
    let mut cfg = Config::from_env().map_err(|e| Error::internal(format!("configuration: {e}")))?;
    cfg.itself = std::env::current_exe().ok();
    for note in &cfg.notes {
        tracing::warn!("{note}");
    }
    for (name, o) in [("GITHUB", &cfg.github), ("GOOGLE", &cfg.google)] {
        let set = [&o.client_id, &o.client_secret, &o.redirect_url].map(|v| !v.is_empty());
        if set[0] != set[1] || (set[0] && !set[2]) {
            tracing::warn!("{name}_OAUTH_* is incomplete: CLIENT_ID, CLIENT_SECRET and REDIRECT_URL are all needed");
        }
    }
    // Made for this account only. One that is there may be so on purpose.
    let made = crypto::private_dir(&cfg.data_dir).map_err(Into::into);
    at("DATA_DIR", &cfg.data_dir, made)?;
    // Thumbnails show what is in the files, and earlier versions left them
    // for everybody on this machine to read.
    let thumbnails = cfg.data_dir.join("thumbnails");
    if let Err(e) = crypto::owner_only_dir(&thumbnails) {
        tracing::warn!("{}: {e}", thumbnails.display());
    }

    // Master key: env or an out-of-tree keyfile (§7.2).
    let master = crypto::load_or_create_master_key(&cfg.master_key_b64, &cfg.keyfile_path);
    let master = match cfg.master_key_b64.trim() {
        "" => at("APP_KEYFILE", &cfg.keyfile_path, master)?,
        _ => master?,
    };
    let keys = KeyRing::new(&master, &[])?;
    let jwt_key = at("JWT keyfile", &jwt_keyfile(&cfg), load_jwt_key(&cfg))?;
    filetag_server::storage::set_private(PrivatePaths::new(
        &cfg.db_path,
        &cfg.data_dir,
        &[
            cfg.data_dir.join("backups"),
            cfg.data_dir.join("thumbnails"),
            cfg.keyfile_path.clone(),
            jwt_keyfile(&cfg),
            ".env".into(),
        ],
    ));

    let place = database::configured(&cfg, &keys)?;
    let site = Site::new(cfg.clone(), keys.clone(), jwt_key);
    match place {
        Some(place) => start(&site, place, &cfg, &keys)?,
        None => {
            let code = site.ask();
            // Like a password: on the terminal only.
            on_terminal(format_args!(
                "\n  This server is new. Open its web page to set it up.\n  這台伺服器尚未設定，請用瀏覽器開啟它的網頁完成設定。\n\n  Setup code / 設定碼:  {code}\n"
            ));
        }
    }
    if !cfg.web_dist.join("index.html").is_file() {
        tracing::warn!(
            "no web UI at {} — serving the API only (set WEB_DIST)",
            cfg.web_dist.display()
        );
    }
    let app = site.router();
    let listener = tokio::net::TcpListener::bind(&cfg.http_addr)
        .await
        .map_err(|e| Error::internal(format!("HTTP_ADDR {}: {e}", cfg.http_addr)))?
        // Otherwise the last part of an answer may wait some 40 ms for the
        // browser to confirm the part before.
        .tap_io(|connection| {
            let _ = connection.set_nodelay(true);
            // A phone out of reach never says that it is gone. Without asking,
            // its connections stay until there are too many open files.
            let asking = TcpKeepalive::new()
                .with_time(Duration::from_secs(300))
                .with_interval(Duration::from_secs(30));
            let _ = SockRef::from(&*connection).set_tcp_keepalive(&asking);
        });
    tracing::info!(
        "listening on {} (data dir {})",
        cfg.http_addr,
        cfg.data_dir.display()
    );
    let mut limits = Limits {
        first: cfg.first_request_timeout,
        total: connections(cfg.max_connections),
        ..Limits::default()
    };
    if cfg.trust_proxy > 0 {
        // The proxy's connections are those of everybody.
        limits.connections = usize::MAX;
    }
    let (stop, stopping) = tokio::sync::oneshot::channel();
    let server = filetag_server::serve::serve(listener, app, limits, {
        let site = site.clone();
        async move {
            shutdown_signal().await;
            site.wind_down();
            let _ = stop.send(());
        }
    });
    // A download or a video may go on for hours. `docker stop` kills after 10
    // seconds, so end by ourselves before that, with some time to close the
    // database.
    let too_long = async {
        let _ = stopping.await;
        tokio::time::sleep(Duration::from_secs(7)).await;
    };
    tokio::select! {
        _ = server => {}
        _ = too_long => tracing::info!("open downloads were cut off"),
    }
    site.close().await;
    Ok(())
}

/// For whoever started the server, not for the log. If nobody can be told, that
/// is no reason to end, as it would be with `eprintln!`.
fn on_terminal(what: std::fmt::Arguments) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{what}");
}

/// Opens the database and puts the server in charge.
fn start(site: &Arc<Site>, place: Place, cfg: &Config, keys: &KeyRing) -> Result<()> {
    let db = match &place {
        Place::File(path) => at("database", path, database::open(&place, cfg, keys))?,
        Place::Postgres(_) => database::open(&place, cfg, keys).map_err(|e| {
            let name = database::describe(&place).0;
            Error::internal(format!("database {name}: {e}"))
        })?,
    };
    let state = site.state(db)?;
    let env = |k| std::env::var(k).ok().filter(|s| !s.is_empty());
    let admin_user = env("ADMIN_USERNAME").unwrap_or_else(|| "admin".into());
    let (admin_pass, generated) = match env("ADMIN_PASSWORD") {
        Some(p) => (p, false),
        None => (crypto::random_hex(16), true),
    };
    if state.bootstrap(&admin_user, "", &admin_pass)? {
        if generated {
            // Printed once, to the operator's terminal only — never to a log file by design.
            on_terminal(format_args!("bootstrap: created admin user {admin_user:?} with password {admin_pass:?} — change it now"));
        } else {
            tracing::info!("bootstrap: created admin user {admin_user:?} from ADMIN_PASSWORD");
        }
    }
    site.run(state, place);
    Ok(())
}

/// Ctrl-C, or SIGTERM (what `docker stop` and systemd send).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    tracing::info!("shutting down");
}

/// Names the file a start-up error is about. "Permission denied" alone sends
/// people searching — most often for a mounted folder that belongs to root.
fn at<T>(what: &str, path: &Path, r: Result<T>) -> Result<T> {
    r.map_err(|e| {
        use rusqlite::ErrorCode::{CannotOpen, ReadOnly};
        let denied = match &e {
            Error::Io(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
            Error::Db(e) => matches!(e.sqlite_error_code(), Some(CannotOpen | ReadOnly)),
            _ => false,
        };
        let hint = if denied {
            " (it must be writable for the user the server runs as; in Docker that is 65532)"
        } else {
            ""
        };
        Error::internal(format!("{what} {}: {e}{hint}", path.display()))
    })
}

fn jwt_keyfile(cfg: &Config) -> std::path::PathBuf {
    cfg.keyfile_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("filetag-jwt.key")
}

/// JWT signing key: `APP_JWT_KEY`, else a keyfile beside the master keyfile.
fn load_jwt_key(cfg: &Config) -> Result<Vec<u8>> {
    if !cfg.jwt_key.is_empty() {
        return Ok(cfg.jwt_key.clone().into_bytes());
    }
    let path = jwt_keyfile(cfg);
    match std::fs::read(&path) {
        Ok(data) if data.len() >= 32 => return Ok(data),
        // Cut short, as by a disk that was full. A new one signs everybody
        // out, no more.
        Ok(_) => tracing::warn!("{} is damaged; creating a new key", path.display()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Error::Io(e)),
        Err(_) => {}
    }
    let key = crypto::random_hex(64).into_bytes();
    crypto::write_secret_file(&path, &key)?;
    Ok(key)
}
