//! Runtime configuration from environment variables. Secrets are never read
//! from files in the repo — only env or an out-of-tree keyfile (§7.2).

use std::collections::BTreeMap;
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
    fn from_env(e: &mut Env, prefix: &str) -> Self {
        OAuth {
            client_id: e.text(&format!("{prefix}_OAUTH_CLIENT_ID")),
            client_secret: e.text(&format!("{prefix}_OAUTH_CLIENT_SECRET")),
            redirect_url: e.text(&format!("{prefix}_OAUTH_REDIRECT_URL")),
        }
    }
}

/// Settings that no other program gets to see (see [`crate::transcode`]).
pub const SECRETS: &[&str] = &[
    "APP_MASTER_KEY",
    "APP_JWT_KEY",
    "ADMIN_PASSWORD",
    "DATABASE_URL",
    // Not ours, but in the same `.env` (docker-compose.yml).
    "POSTGRES_PASSWORD",
    "GITHUB_OAUTH_CLIENT_SECRET",
    "GOOGLE_OAUTH_CLIENT_SECRET",
];

/// Items one scan takes, unless `SCAN_MAX_ITEMS` says otherwise.
pub const SCAN_MAX_ITEMS: usize = 10_000_000;

/// Connections at the same time, unless `MAX_CONNECTIONS` says otherwise. An
/// idle one takes some 10 kB, and an open file.
pub const MAX_CONNECTIONS: usize = 8192;
/// How long a new connection has for its first request, unless
/// `FIRST_REQUEST_TIMEOUT` says otherwise.
pub const FIRST_REQUEST: Duration = Duration::from_secs(15);

/// What converts videos for browsers that cannot play them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transcode {
    Off,
    /// The first GPU encoder that works; none of them: off.
    Auto,
    Nvenc,
    Qsv,
    Vaapi,
    Amf,
    Videotoolbox,
    /// No GPU: a few viewers are enough to keep the whole machine busy.
    Cpu,
}

impl Transcode {
    fn parse(v: &str) -> Option<Self> {
        Some(match v.to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "nvenc" => Self::Nvenc,
            "qsv" => Self::Qsv,
            "vaapi" => Self::Vaapi,
            "amf" => Self::Amf,
            "videotoolbox" => Self::Videotoolbox,
            "cpu" => Self::Cpu,
            v => match parse_bool(v)? {
                true => Self::Auto,
                false => Self::Off,
            },
        })
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub http_addr: String,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    /// `db_path` was set, and is not just the default.
    pub db_path_set: bool,
    /// PostgreSQL, instead of the SQLite file at `db_path`; empty: not set.
    pub database_url: String,
    /// Something was set that says how to start, so do so without asking.
    pub unattended: bool,
    /// APP_MASTER_KEY (base64, 32 bytes); empty → keyfile.
    pub master_key_b64: String,
    /// APP_JWT_KEY, which signs sessions; empty → a keyfile as well.
    pub jwt_key: String,
    /// Out-of-tree keyfile fallback.
    pub keyfile_path: PathBuf,
    pub access_ttl: Duration,
    pub refresh_ttl: Duration,
    pub github: OAuth,
    pub google: OAuth,
    pub login_max_fails: u32,
    pub login_lockout: Duration,
    pub text_preview_cap: u64,
    /// Number of trusted reverse proxies in front (0 = none): how many
    /// X-Forwarded-For entries, counted from the right, are genuine (§7.4).
    pub trust_proxy: usize,
    pub api_rate_per_sec: f64,
    pub api_rate_burst: f64,
    /// Connections at the same time, of all clients together.
    pub max_connections: usize,
    /// How long a new connection has to send the headers of its first request.
    pub first_request_timeout: Duration,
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
    /// The most items one scan takes: a storage may claim to have any number.
    pub scan_max_items: usize,
    pub transcode: Transcode,
    /// Videos converted at the same time.
    pub transcode_max: usize,
    /// The ffmpeg program; ffprobe is expected beside it.
    pub ffmpeg: PathBuf,
    /// The `filetag-server` program, for [`crate::pdf`]; set when it starts.
    pub itself: Option<PathBuf>,
    /// Settings that are not taken as written, for the log of a server that
    /// starts: a mistyped one is noticed.
    pub notes: Vec<String>,
}

impl Config {
    /// Reads the environment. A value that does not parse is an error, never a
    /// silent default: `REQUIRE_ADMIN_2FA=enabled` must not mean "off".
    pub fn from_env() -> Result<Self, String> {
        let mut e = Env::default();
        let data_dir = PathBuf::from(e.text_or("DATA_DIR", "./data"));
        let db_path = e.text("DB_PATH");
        let db_path_set = !db_path.is_empty();
        // Read elsewhere, where it is too late to refuse them.
        for k in ["ADMIN_USERNAME", "RUST_LOG"] {
            e.text(k);
        }
        let cfg = Config {
            http_addr: e.text_or("HTTP_ADDR", HTTP_ADDR),
            db_path: match db_path_set {
                true => db_path.into(),
                false => data_dir.join("filetag.db"),
            },
            db_path_set,
            database_url: e.text("DATABASE_URL").trim().into(),
            unattended: db_path_set || !e.text("ADMIN_PASSWORD").is_empty(),
            data_dir,
            master_key_b64: e.text("APP_MASTER_KEY"),
            jwt_key: e.long("APP_JWT_KEY", 32),
            keyfile_path: PathBuf::from(e.text_or("APP_KEYFILE", "filetag-master.key")),
            access_ttl: e.dur("ACCESS_TTL", Duration::from_secs(15 * 60)),
            refresh_ttl: e.dur("REFRESH_TTL", Duration::from_secs(7 * 24 * 3600)),
            github: OAuth::from_env(&mut e, "GITHUB"),
            google: OAuth::from_env(&mut e, "GOOGLE"),
            login_max_fails: e.parse("LOGIN_MAX_FAILS", 5),
            login_lockout: e.dur("LOGIN_LOCKOUT", Duration::from_secs(15 * 60)),
            text_preview_cap: e.parse("TEXT_PREVIEW_CAP", 256 * 1024),
            trust_proxy: e.hops("TRUST_PROXY"),
            api_rate_per_sec: e.above_zero("API_RATE_PER_SEC", 30.0),
            api_rate_burst: e.above_zero("API_RATE_BURST", 150.0),
            max_connections: e.get(
                "MAX_CONNECTIONS",
                MAX_CONNECTIONS,
                "a number above 0",
                |v| v.parse().ok().filter(|n| *n > 0),
            ),
            first_request_timeout: e.dur("FIRST_REQUEST_TIMEOUT", FIRST_REQUEST),
            web_dist: web_dist(e.text("WEB_DIST")),
            audit_retention_days: e.parse("AUDIT_RETENTION_DAYS", 365),
            thumb_cache_mb: e.parse("THUMB_CACHE_MB", 512),
            cookie_secure: e.bool("COOKIE_SECURE", false),
            oauth_allow_signup: e.bool("OAUTH_ALLOW_SIGNUP", false),
            backup_keep: e.parse("BACKUP_KEEP", 7),
            require_admin_2fa: e.bool("REQUIRE_ADMIN_2FA", false),
            scan_max_items: e.get("SCAN_MAX_ITEMS", SCAN_MAX_ITEMS, "a number above 0", |v| {
                v.parse().ok().filter(|n| *n > 0)
            }),
            transcode: e.get(
                "TRANSCODE",
                Transcode::Auto,
                "auto, off, nvenc, qsv, vaapi, amf, videotoolbox or cpu",
                Transcode::parse,
            ),
            transcode_max: e.get("TRANSCODE_MAX", 2, "a number from 1 to 100", |v| {
                v.parse().ok().filter(|n| (1..=100).contains(n))
            }),
            ffmpeg: PathBuf::from(e.text_or("FFMPEG", "ffmpeg")),
            itself: None,
            notes: Vec::new(),
        };
        if e.errors.is_empty() {
            Ok(Config {
                notes: e.notes,
                ..cfg
            })
        } else {
            Err(e.errors.join("; "))
        }
    }

    /// A config for tests: everything under `dir`, no OAuth.
    pub fn for_tests(dir: &std::path::Path) -> Self {
        Config {
            http_addr: "127.0.0.1:0".into(),
            data_dir: dir.to_path_buf(),
            db_path: dir.join("t.db"),
            db_path_set: false,
            database_url: String::new(),
            unattended: true,
            master_key_b64: String::new(),
            jwt_key: String::new(),
            keyfile_path: dir.join("master.key"),
            access_ttl: Duration::from_secs(900),
            refresh_ttl: Duration::from_secs(3600),
            github: OAuth::default(),
            google: OAuth::default(),
            login_max_fails: 5,
            login_lockout: Duration::from_secs(900),
            text_preview_cap: 256 * 1024,
            trust_proxy: 0,
            api_rate_per_sec: 1000.0,
            api_rate_burst: 1000.0,
            max_connections: MAX_CONNECTIONS,
            first_request_timeout: FIRST_REQUEST,
            web_dist: dir.join("no-web"),
            audit_retention_days: 365,
            thumb_cache_mb: 512,
            cookie_secure: false,
            oauth_allow_signup: false,
            backup_keep: 7,
            require_admin_2fa: false,
            scan_max_items: SCAN_MAX_ITEMS,
            transcode: Transcode::Off,
            transcode_max: 2,
            ffmpeg: "ffmpeg".into(),
            itself: None,
            notes: Vec::new(),
        }
    }
}

/// The variable `k`, or nothing if it is not set. One that is set, but not to
/// text, is an error, which does not repeat the value.
fn env(k: &str) -> Result<String, String> {
    let v = std::env::var_os(k).unwrap_or_default();
    v.into_string()
        .map_err(|_| format!("{k} is not valid Unicode"))
}

/// Where the built web UI is: `set`, else the first place that has one —
/// the source tree's `web/dist`, or `web` beside the program, as in the
/// release archives.
fn web_dist(set: String) -> PathBuf {
    if !set.is_empty() {
        return set.into();
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("web")));
    let default = PathBuf::from("web/dist");
    [Some(default.clone()), beside, Some("web".into())]
        .into_iter()
        .flatten()
        .find(|d| d.join("index.html").is_file())
        .unwrap_or(default)
}

/// Loads `.env` from the working directory into the environment, as Docker
/// Compose does for the container. Variables that are already set win. Call it
/// first thing in `main`, before other threads exist.
///
/// Only a file that does not exist is no file. One that cannot be read is an
/// error: with the defaults instead, everything it switches on would be off.
pub fn load_env_file() -> Result<(), String> {
    let bad = |why: &dyn std::fmt::Display| {
        format!("the settings in .env (in the folder this was started in) cannot be read: {why}")
    };
    let text = match std::fs::read(".env") {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(bad(&e)),
    };
    // Its contents are not for the log: the number of the line has to do.
    let line = |at: usize| 1 + text[..at].iter().filter(|b| **b == b'\n').count();
    if let Some(at) = text.iter().position(|b| *b == 0) {
        let why = format!("line {} has a NUL character; save it as UTF-8", line(at));
        return Err(bad(&why));
    }
    let text = std::str::from_utf8(&text).map_err(|e| {
        let at = line(e.valid_up_to());
        bad(&format!("line {at} is not UTF-8; save it as UTF-8"))
    })?;
    // Of a setting that is there twice, the last one counts.
    let found: BTreeMap<_, _> = parse_env_file(text).into_iter().collect();
    for (k, v) in found {
        if std::env::var_os(&k).is_none() {
            std::env::set_var(k, v);
        }
    }
    Ok(())
}

/// `KEY=value` lines, read as Docker Compose does: blank lines and `#`
/// comments are skipped, also after a value; quotes around it are removed, and
/// protect a `#` inside. `KEY: value` is the same, as in Compose's own files.
/// Unlike there, a `$` or `\` has no meaning, which single quotes make so for both.
fn parse_env_file(text: &str) -> Vec<(String, String)> {
    // Some editors begin a file with a mark that is no space.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .map(|l| match l.split_once(char::is_whitespace) {
            Some(("export", l)) => l,
            _ => l,
        })
        .filter_map(|l| l.split_once(['=', ':']))
        .filter(|(k, _)| !k.trim().is_empty())
        .map(|(k, v)| {
            let quoted = ['"', '\''].iter().find_map(|q| {
                let v = v.trim().strip_prefix(*q)?;
                // The first quote with nothing but a comment after it, which
                // may have quotes of its own.
                v.match_indices(*q).find_map(|(i, _)| {
                    let rest = v[i + 1..].trim_start();
                    (rest.is_empty() || rest.starts_with('#')).then_some(&v[..i])
                })
            });
            let v = quoted.unwrap_or_else(|| {
                // After a space. One that the value begins with belongs to it.
                let comment = |(i, _): &(usize, _)| v[..*i].ends_with(char::is_whitespace);
                let end = v.match_indices('#').find(comment);
                v[..end.map_or(v.len(), |(i, _)| i)].trim()
            });
            (k.trim().to_string(), v.to_string())
        })
        .collect()
}

const HTTP_ADDR: &str = "0.0.0.0:8080";

/// The listen address, for `healthcheck`, which needs no other setting.
pub fn http_addr() -> Result<String, String> {
    let set = env("HTTP_ADDR")?;
    Ok(if set.is_empty() {
        HTTP_ADDR.into()
    } else {
        set
    })
}

/// The longest time a setting stands for: a century is as good as "never", and
/// whatever adds it to a date or to a clock stays within what those can hold.
/// Thousands of years would be beyond, and a panic where they are used: at
/// every sign-in, say.
const LONGEST: Duration = Duration::from_secs(100 * 365 * 24 * 3600);

/// Typed lookups that collect every bad value, so one start reports them all.
#[derive(Default)]
struct Env {
    errors: Vec<String>,
    /// Values that are accepted, but not taken as written. They name the
    /// setting only, like the errors about secrets: both end up in the log.
    notes: Vec<String>,
}

impl Env {
    /// The value of `k` as it is, or nothing.
    fn text(&mut self, k: &str) -> String {
        env(k).unwrap_or_else(|e| {
            self.errors.push(e);
            String::new()
        })
    }

    fn text_or(&mut self, k: &str, def: &str) -> String {
        let v = self.text(k);
        if v.is_empty() {
            def.into()
        } else {
            v
        }
    }

    /// The value of `k` through `f`; unset or empty means `def`.
    fn get<T>(&mut self, k: &str, def: T, want: &str, f: impl Fn(&str) -> Option<T>) -> T {
        let v = self.text(k);
        let v = v.trim();
        if v.is_empty() {
            return def;
        }
        f(v).unwrap_or_else(|| {
            self.errors.push(format!("{k}={v:?} is not {want}"));
            def
        })
    }

    fn parse<T: std::str::FromStr>(&mut self, k: &str, def: T) -> T {
        self.get(k, def, "a valid number", |v| v.parse().ok())
    }

    fn above_zero(&mut self, k: &str, def: f64) -> f64 {
        self.get(k, def, "a number above 0", |v| {
            v.parse().ok().filter(|n: &f64| n.is_finite() && *n > 0.0)
        })
    }

    fn bool(&mut self, k: &str, def: bool) -> bool {
        self.get(k, def, "true or false", parse_bool)
    }

    /// Longer than [`LONGEST`] counts as that, and is noted: it may be a typo.
    fn dur(&mut self, k: &str, def: Duration) -> Duration {
        let d = self.get(k, def, "a duration like 15m or 1h30m", |v| {
            parse_duration(v).filter(|d| !d.is_zero())
        });
        if d > LONGEST {
            let note = format!("{k} is more than 100 years: 100 years is used instead");
            self.notes.push(note);
        }
        d.min(LONGEST)
    }

    /// A secret of at least `min` characters, or nothing. It is not repeated in
    /// the message, which ends up in the log.
    fn long(&mut self, k: &str, min: usize) -> String {
        let v = self.text(k);
        if !v.is_empty() && v.len() < min {
            let why = format!("{k} must have at least {min} characters");
            self.errors.push(why);
        }
        v
    }

    /// Trusted proxy hops: false = 0, true = 1, or the number of proxies.
    fn hops(&mut self, k: &str) -> usize {
        self.get(k, 0, "true, false or a number of proxies", |v| {
            v.parse().ok().or_else(|| parse_bool(v).map(usize::from))
        })
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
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
    Duration::try_from_secs_f64(total).ok()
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
        assert_eq!(parse_duration("99999999999999999999h"), None);
    }

    /// A time that stands for "never" is still one that can be added to a date
    /// or to a clock: where it is used, going beyond those is a panic.
    #[test]
    fn long_durations_can_be_added_to_any_time() {
        let mut e = Env::default();
        for (i, v) in ["876000h", "99999999h", "99999999999h", "5000000000000000h"]
            .into_iter()
            .enumerate()
        {
            let k = format!("FT_TEST_LONG_{i}");
            std::env::set_var(&k, v);
            let d = e.dur(&k, Duration::from_secs(1));
            assert!(d >= Duration::from_secs(876_000 * 3600), "{v}");
            let date = time::Duration::try_from(d).ok();
            let date = date.and_then(|d| time::OffsetDateTime::now_utc().checked_add(d));
            assert!(date.is_some(), "{v}: the day a sign-in ends");
            assert!(std::time::Instant::now().checked_add(d).is_some(), "{v}");
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            assert!(now.unwrap().as_secs().checked_add(d.as_secs()).is_some());
        }
        assert_eq!(e.errors, Vec::<String>::new());
        // Said of those that are cut short, by name and without the value.
        let noted = [1, 2, 3]
            .map(|i| format!("FT_TEST_LONG_{i} is more than 100 years: 100 years is used instead"));
        assert_eq!(e.notes, noted);
        std::env::set_var("FT_TEST_LONG_NONE", "0s");
        e.dur("FT_TEST_LONG_NONE", Duration::from_secs(1));
        assert_eq!(e.errors.len(), 1, "{:?}", e.errors);
    }

    #[test]
    fn env_file_lines() {
        let got = parse_env_file(
            "# comment\n\nA=1\n B = two words \nC=\"q=u#oted\"\nexport D='x'\nEMPTY=\nnonsense\n\
             E=false # why\nF=a#b\nG= # only a comment\nH=\"a # b\" # c\nI=it's\tok\t#x\n\
             J=\"a\"b\" # not \"c\"\n",
        );
        let want = [
            ("A", "1"),
            ("B", "two words"),
            ("C", "q=u#oted"),
            ("D", "x"),
            ("EMPTY", ""),
            ("E", "false"),
            ("F", "a#b"),
            ("G", ""),
            ("H", "a # b"),
            ("I", "it's\tok"),
            ("J", "a\"b"),
        ];
        assert_eq!(got.len(), want.len());
        for ((k, v), (wk, wv)) in got.iter().zip(want) {
            assert_eq!((k.as_str(), v.as_str()), (wk, wv));
        }
    }

    /// The same file means the same to Docker Compose, whose reading of these
    /// lines this is.
    #[test]
    fn env_file_is_read_as_compose_does() {
        let got = parse_env_file(
            "\u{feff}FIRST=1\r\nTWICE=false\r\nTAB=\"x\"\r\nTWICE=true\r\nGONE=1\r\nGONE=\r\n\
             export\tE1=1\nexport   E2=2\nHASH=#1\nURL=postgres://u:p%20w@h/d?sslmode=disable#x\n\
             KEY=YWJj+/==\nYAML: \"on\"\nSINGLE='a\\b\"$c # d' # it's\nexportED=1\n",
        );
        let want = [
            ("E1", "1"),
            ("E2", "2"),
            ("FIRST", "1"),
            ("GONE", ""),
            ("HASH", "#1"),
            ("KEY", "YWJj+/=="),
            ("SINGLE", "a\\b\"$c # d"),
            ("TAB", "x"),
            ("TWICE", "true"),
            ("URL", "postgres://u:p%20w@h/d?sslmode=disable#x"),
            ("YAML", "on"),
            ("exportED", "1"),
        ];
        let got: BTreeMap<_, _> = got.iter().map(|(k, v)| (&**k, &**v)).collect();
        assert_eq!(got, BTreeMap::from(want));
    }

    #[test]
    fn typed_values_reject_garbage() {
        assert_eq!(parse_bool("ON"), Some(true));
        assert_eq!(parse_bool("off"), Some(false));
        assert_eq!(parse_bool("enabled"), None);
        // Unique names, so tests running in parallel cannot interfere.
        std::env::set_var("FT_TEST_BOOL", "enabled");
        std::env::set_var("FT_TEST_HOPS", "2");
        std::env::set_var("FT_TEST_NUM", "abc");
        let mut e = Env::default();
        assert!(!e.bool("FT_TEST_BOOL", false));
        assert_eq!(e.hops("FT_TEST_HOPS"), 2);
        assert_eq!(e.parse("FT_TEST_NUM", 7), 7);
        assert_eq!(e.parse("FT_TEST_UNSET", 9), 9);
        assert_eq!(e.errors.len(), 2, "{:?}", e.errors);
        for (k, v) in [("NAN", "NaN"), ("ZERO", "0"), ("NEG", "-1"), ("INF", "inf")] {
            let k = format!("FT_TEST_{k}");
            std::env::set_var(&k, v);
            assert_eq!(e.above_zero(&k, 5.0), 5.0, "{v}");
        }
        assert_eq!(e.errors.len(), 6, "{:?}", e.errors);
    }
}
