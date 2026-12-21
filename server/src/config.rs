//! Runtime configuration from environment variables. Secrets are never read
//! from files in the repo — only env or an out-of-tree keyfile (§7.2).

use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct OAuth {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_url: String,
}

impl OAuth {
    pub fn configured(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }
    fn from_env(prefix: &str) -> Self {
        OAuth {
            client_id: env(&format!("{prefix}_OAUTH_CLIENT_ID")),
            client_secret: env(&format!("{prefix}_OAUTH_CLIENT_SECRET")),
            redirect_url: env(&format!("{prefix}_OAUTH_REDIRECT_URL")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub http_addr: String,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    /// APP_MASTER_KEY (base64, 32 bytes); empty → keyfile.
    pub master_key_b64: String,
    /// Out-of-tree keyfile fallback.
    pub keyfile_path: PathBuf,
    pub access_ttl: Duration,
    pub refresh_ttl: Duration,
    pub github: OAuth,
    pub google: OAuth,
    pub login_max_fails: u32,
    pub login_lockout: Duration,
    pub text_preview_cap: u64,
    /// Honour X-Forwarded-For only behind a trusted proxy (§7.4).
    pub trust_proxy: bool,
    pub api_rate_per_sec: f64,
    pub api_rate_burst: f64,
    /// Built web UI directory (served as an SPA when present).
    pub web_dist: PathBuf,
    /// Audit entries older than this many days are purged (0 = keep forever).
    pub audit_retention_days: u32,
    /// Thumbnail cache size cap in MiB (least recently used evicted first).
    pub thumb_cache_mb: u64,
    /// Force the `Secure` cookie flag (set when served over HTTPS).
    pub cookie_secure: bool,
    /// Let OAuth sign-ins create new accounts. Off: only accounts that
    /// already exist (matched by verified email) can link and sign in.
    pub oauth_allow_signup: bool,
    /// Daily database snapshots kept in `<data>/backups` (0 = no backups).
    pub backup_keep: usize,
    /// Admin rights (system or storage) only count once the account has 2FA.
    pub require_admin_2fa: bool,
}

impl Config {
    pub fn from_env() -> Self {
        let data_dir = PathBuf::from(env_or("DATA_DIR", "./data"));
        let db_path = std::env::var("DB_PATH")
            .ok()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("filetag.db"));
        Config {
            http_addr: env_or("HTTP_ADDR", "0.0.0.0:8080"),
            db_path,
            data_dir,
            master_key_b64: env("APP_MASTER_KEY"),
            keyfile_path: PathBuf::from(env_or("APP_KEYFILE", "filetag-master.key")),
            access_ttl: env_dur("ACCESS_TTL", Duration::from_secs(15 * 60)),
            refresh_ttl: env_dur("REFRESH_TTL", Duration::from_secs(7 * 24 * 3600)),
            github: OAuth::from_env("GITHUB"),
            google: OAuth::from_env("GOOGLE"),
            login_max_fails: env_parse("LOGIN_MAX_FAILS", 5),
            login_lockout: env_dur("LOGIN_LOCKOUT", Duration::from_secs(15 * 60)),
            text_preview_cap: env_parse("TEXT_PREVIEW_CAP", 256 * 1024),
            trust_proxy: env_bool("TRUST_PROXY", false),
            api_rate_per_sec: env_parse("API_RATE_PER_SEC", 30.0),
            api_rate_burst: env_parse("API_RATE_BURST", 150.0),
            web_dist: PathBuf::from(env_or("WEB_DIST", "web/dist")),
            audit_retention_days: env_parse("AUDIT_RETENTION_DAYS", 365),
            thumb_cache_mb: env_parse("THUMB_CACHE_MB", 512),
            cookie_secure: env_bool("COOKIE_SECURE", false),
            oauth_allow_signup: env_bool("OAUTH_ALLOW_SIGNUP", false),
            backup_keep: env_parse("BACKUP_KEEP", 7),
            require_admin_2fa: env_bool("REQUIRE_ADMIN_2FA", false),
        }
    }

    /// A config for tests: everything under `dir`, no OAuth.
    pub fn for_tests(dir: &std::path::Path) -> Self {
        Config {
            http_addr: "127.0.0.1:0".into(),
            data_dir: dir.to_path_buf(),
            db_path: dir.join("t.db"),
            master_key_b64: String::new(),
            keyfile_path: dir.join("master.key"),
            access_ttl: Duration::from_secs(900),
            refresh_ttl: Duration::from_secs(3600),
            github: OAuth::default(),
            google: OAuth::default(),
            login_max_fails: 5,
            login_lockout: Duration::from_secs(900),
            text_preview_cap: 256 * 1024,
            trust_proxy: false,
            api_rate_per_sec: 1000.0,
            api_rate_burst: 1000.0,
            web_dist: dir.join("no-web"),
            audit_retention_days: 365,
            thumb_cache_mb: 512,
            cookie_secure: false,
            oauth_allow_signup: false,
            backup_keep: 7,
            require_admin_2fa: false,
        }
    }
}

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_default()
}

fn env_or(k: &str, def: &str) -> String {
    std::env::var(k)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| def.to_string())
}

fn env_parse<T: std::str::FromStr>(k: &str, def: T) -> T {
    std::env::var(k)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(def)
}

fn env_bool(k: &str, def: bool) -> bool {
    match std::env::var(k)
        .ok()
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("1" | "true" | "t" | "yes") => true,
        Some("0" | "false" | "f" | "no") => false,
        _ => def,
    }
}

fn env_dur(k: &str, def: Duration) -> Duration {
    std::env::var(k)
        .ok()
        .and_then(|v| parse_duration(&v))
        .unwrap_or(def)
}

/// Parses Go-style durations such as `15m`, `1h30m`, `90s`, `500ms`.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut total = 0f64;
    let mut rest = s;
    while !rest.is_empty() {
        let num_end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
        if num_end == 0 {
            return None;
        }
        let n: f64 = rest[..num_end].parse().ok()?;
        rest = &rest[num_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let mult = match &rest[..unit_end] {
            "ms" => 0.001,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        total += n * mult;
        rest = &rest[unit_end..];
    }
    Some(Duration::from_secs_f64(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("15m"), Some(Duration::from_secs(900)));
        assert_eq!(parse_duration("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("10"), None);
    }
}
