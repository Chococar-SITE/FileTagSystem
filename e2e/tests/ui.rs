//! Browser end-to-end tests: the real `filetag-server` binary serving the
//! built web UI, driven by headless Chrome over the DevTools protocol.
//!
//! Needs `cargo build -p filetag-server`, `(cd web && trunk build --release)`
//! and a Chrome/Chromium binary. Paths can be overridden with
//! `E2E_SERVER_BIN`, `E2E_WEB_DIST` and `CHROME`. Without the prerequisites
//! the tests skip — unless `E2E_REQUIRED=1` (CI), where that is a failure.

use headless_chrome::protocol::cdp::{Emulation, Input, Network, Page, WebAuthn};
use headless_chrome::{Browser, LaunchOptions, Tab};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ADMIN_PASS: &str = "e2e-admin-pass-1";

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn required() -> bool {
    std::env::var("E2E_REQUIRED").is_ok_and(|v| v == "1")
}

fn skip(why: &str) -> bool {
    assert!(!required(), "E2E_REQUIRED=1 but {why}");
    eprintln!("skipping browser e2e: {why}");
    true
}

fn chrome() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CHROME") {
        return Some(PathBuf::from(p));
    }
    let mut candidates: Vec<PathBuf> = [
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    if let Ok(rd) = std::fs::read_dir("/opt/pw-browsers") {
        for e in rd.flatten() {
            candidates.push(e.path().join("chrome-linux64/chrome"));
            candidates.push(e.path().join("chrome-linux/chrome"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// A minimal valid PNG (solid colour), so thumbnails and covers work.
fn png() -> Vec<u8> {
    // 1×1 RGB pixel, pre-encoded.
    vec![
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ]
}

struct Server {
    child: Child,
    base: String,
    library: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_server() -> Option<Server> {
    start_server_with(&[])
}

fn start_server_with(env: &[(&str, &str)]) -> Option<Server> {
    let password = [("ADMIN_PASSWORD", ADMIN_PASS)];
    launch(&[&password, env].concat(), false)
}

/// A server that has not been set up, and the code to do so from its log.
fn start_new_server() -> Option<(Server, String)> {
    let mut server = launch(&[], true)?;
    let mut log = BufReader::new(server.child.stderr.take().unwrap()).lines();
    let code = log
        .find_map(|l| Some(l.unwrap().split_once("設定碼:")?.1.trim().to_string()))
        .expect("setup code");
    // Nobody reading would block the server once the pipe is full.
    std::thread::spawn(move || log.for_each(drop));
    Some((server, code))
}

fn server_bin() -> PathBuf {
    std::env::var("E2E_SERVER_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|_| workspace().join("target/debug/filetag-server"))
}

/// `log`: the caller reads what the server writes.
fn launch(env: &[(&str, &str)], log: bool) -> Option<Server> {
    let bin = server_bin();
    let web = std::env::var("E2E_WEB_DIST")
        .map(PathBuf::from)
        .unwrap_or_else(|_| workspace().join("web/dist"));
    if !bin.is_file() && skip(&format!("server binary not found at {}", bin.display())) {
        return None;
    }
    if !web.join("index.html").is_file() && skip(&format!("web UI not built at {}", web.display()))
    {
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    for d in ["作品A/角色甲", "作品A/角色乙", "作品B"] {
        std::fs::create_dir_all(library.join(d)).unwrap();
    }
    for f in [
        "作品A/角色甲/01.png",
        "作品A/角色甲/02.png",
        "作品A/角色乙/01.png",
        "作品B/cover.png",
    ] {
        std::fs::write(library.join(f), png()).unwrap();
    }
    std::fs::File::create(library.join("作品A/readme.txt"))
        .unwrap()
        .write_all("<b>not html</b>".as_bytes())
        .unwrap();

    // The free port may be taken by someone else before the server has it.
    for _ in 0..5 {
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap().to_string();
        drop(free);
        let mut child = Command::new(&bin)
            .env_remove("ADMIN_PASSWORD")
            .env_remove("DB_PATH")
            .env_remove("DATABASE_URL")
            .env("HTTP_ADDR", &addr)
            .env("DATA_DIR", dir.path().join("data"))
            .env("APP_KEYFILE", dir.path().join("keys/master.key"))
            .env("WEB_DIST", &web)
            .env("RUST_LOG", "warn")
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(if log {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .spawn()
            .expect("start server");
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            let healthy = Command::new(&bin)
                .arg("healthcheck")
                .env("HTTP_ADDR", &addr)
                .stderr(Stdio::null())
                .status()
                .unwrap();
            if healthy.success() {
                return Some(Server {
                    child,
                    base: format!("http://{addr}"),
                    library,
                    _dir: dir,
                });
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "server did not start"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    panic!("the server ends at once");
}

fn browser() -> Option<Browser> {
    let Some(path) = chrome() else {
        skip("no Chrome/Chromium found (set CHROME)");
        return None;
    };
    let opts = LaunchOptions::default_builder()
        .path(Some(path))
        .headless(true)
        .sandbox(false)
        .window_size(Some((1360, 860)))
        .idle_browser_timeout(Duration::from_secs(120))
        .args(vec![
            std::ffi::OsStr::new("--disable-background-networking"),
            std::ffi::OsStr::new("--disable-component-update"),
            std::ffi::OsStr::new("--no-first-run"),
            // Hermetic: no Google services, pings or update checks mid-test.
            std::ffi::OsStr::new("--disable-sync"),
            std::ffi::OsStr::new("--disable-domain-reliability"),
            std::ffi::OsStr::new("--disable-client-side-phishing-detection"),
            std::ffi::OsStr::new("--no-pings"),
            std::ffi::OsStr::new("--metrics-recording-only"),
            std::ffi::OsStr::new("--disable-features=OptimizationHints,MediaRouter,Translate,AutofillServerCommunication,NetworkTimeServiceQuerying"),
            std::ffi::OsStr::new("--disable-default-apps"),
            std::ffi::OsStr::new("--no-default-browser-check"),
            // A name to which, unlike 127.0.0.1, the rules for plain http apply.
            std::ffi::OsStr::new("--host-resolver-rules=MAP nas.test 127.0.0.1"),
            // The first tab must not load the (remote) New Tab Page.
            std::ffi::OsStr::new("about:blank"),
        ])
        .build()
        .unwrap();
    Some(Browser::new(opts).expect("launch chrome"))
}

/// Small helpers over the tab, all waiting with a generous timeout.
struct Ui {
    tab: Arc<Tab>,
    base: String,
}

impl Ui {
    fn go(&self, path: &str) {
        self.tab
            .navigate_to(&format!("{}{path}", self.base))
            .unwrap()
            .wait_until_navigated()
            .unwrap();
    }

    fn xpath(&self, xp: &str) -> headless_chrome::Element<'_> {
        self.tab
            .wait_for_xpath_with_custom_timeout(xp, Duration::from_secs(20))
            .unwrap_or_else(|e| {
                let page = self.tab.evaluate(
                    "location.href + ' focus: ' + document.activeElement.outerHTML.slice(0, 200)
                     + '\\n' + document.body.innerText.slice(0, 2000)",
                    false,
                );
                let page = page.ok().and_then(|r| r.value).unwrap_or_default();
                panic!("element not found: {xp}: {e}\n{page}")
            })
    }

    fn click_text(&self, tag: &str, text: &str) {
        self.xpath(&format!("//{tag}[contains(normalize-space(.), '{text}')]"))
            .click()
            .unwrap();
    }

    fn see(&self, text: &str) {
        self.xpath(&format!("//body[contains(normalize-space(.), '{text}')]"));
    }

    /// Sets an input's value and fires `input` (works for any script).
    fn fill(&self, css: &str, value: &str) {
        self.tab
            .wait_for_element(css)
            .unwrap_or_else(|e| panic!("input not found: {css}: {e}"));
        let js = format!(
            "(() => {{ const el = document.querySelector({sel}); el.value = {val};
                      el.dispatchEvent(new Event('input', {{ bubbles: true }})); return true; }})()",
            sel = serde_json::to_string(css).unwrap(),
            val = serde_json::to_string(value).unwrap()
        );
        self.tab.evaluate(&js, false).unwrap();
    }

    /// Calls the API from the page (same cookies as the UI) and returns JSON.
    fn api(&self, method: &str, path: &str, body: Value) -> Value {
        let js = format!(
            "fetch({path}, {{ method: {method}, headers: {{ 'content-type': 'application/json' }},
                             body: {method} === 'GET' ? undefined : JSON.stringify({body}) }})
               .then(r => r.status === 204 ? '{{}}' : r.text())",
            path = serde_json::to_string(path).unwrap(),
            method = serde_json::to_string(method).unwrap(),
            body = body
        );
        let v = self.tab.evaluate(&js, true).unwrap();
        let text = v
            .value
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }
}

#[test]
fn browse_tag_search_and_manage() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };

    // Login, then the first-run storage form.
    ui.go("/");
    ui.fill("input[autocomplete=username]", "admin");
    ui.fill("input[autocomplete=current-password]", ADMIN_PASS);
    ui.click_text("button", "登入");
    ui.see("新增儲存空間");
    ui.fill("form.setup input[required]:not([placeholder])", "素材庫");
    ui.fill(
        "form.setup input[placeholder='/srv/library']",
        server.library.to_str().unwrap(),
    );
    ui.click_text("button", "新增並掃描");
    ui.xpath("//button[contains(@class,'name') and normalize-space(.)='作品A']");

    // Vocabulary via the API; tagging through the UI panel and picker.
    let ft = ui.api(
        "POST",
        "/api/field-types",
        serde_json::json!({"name": "作品", "allow_multi": false}),
    );
    let ft = ft["id"].as_i64().expect("field type");
    let v = ui.api(
        "POST",
        "/api/field-values",
        serde_json::json!({"field_type_id": ft, "value": "測試作品"}),
    );
    assert!(v["id"].as_i64().is_some(), "value: {v}");
    ui.xpath("//div[contains(@class,'row-item')][.//button[normalize-space(.)='作品A']]//button[@title='標籤']").click().unwrap();
    ui.fill(".side input[type=search]", "測試作");
    ui.xpath("//button[contains(@class,'pick-item')][contains(., '測試作品')]")
        .click()
        .unwrap();
    ui.see("已套用");
    // The chip shows in the listing; inside, children show it as inherited.
    ui.xpath("//div[contains(@class,'row-item')][.//button[normalize-space(.)='作品A']]//span[contains(@class,'chip')][contains(., '測試作品')]");
    ui.xpath("//button[contains(@class,'name') and normalize-space(.)='作品A']")
        .click()
        .unwrap();
    ui.xpath("//div[contains(@class,'row-item')][.//button[normalize-space(.)='角色甲']]//span[contains(@class,'inherited')]");

    // Text preview is inert text, never HTML.
    ui.xpath("//div[contains(@class,'row-item')][.//button[normalize-space(.)='readme.txt']]//button[@title='預覽']").click().unwrap();
    let pre = ui.xpath("//pre[contains(@class,'pv-text')]");
    assert_eq!(pre.get_inner_text().unwrap().trim(), "<b>not html</b>");

    // Search via a chip link; facets list the value.
    ui.go("/search");
    ui.xpath("//button[contains(@class,'facet-item')][contains(., '測試作品')]")
        .click()
        .unwrap();
    ui.xpath("//div[contains(@class,'result')][contains(., '作品A')]");

    // Admin pages render; storage card shows.
    ui.go("/admin?tab=storages");
    ui.see("素材庫");
    ui.go("/admin?tab=users");
    ui.xpath("//td[contains(., 'admin')]");
    ui.go("/account");
    ui.see("兩步驟驗證");
}

impl Ui {
    fn count(&self, css: &str) -> usize {
        let js = format!(
            "document.querySelectorAll({}).length",
            serde_json::to_string(css).unwrap()
        );
        self.tab
            .evaluate(&js, false)
            .unwrap()
            .value
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize
    }

    fn wait_count(&self, css: &str, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let got = self.count(css);
            if got == n {
                return;
            }
            assert!(Instant::now() < deadline, "expected {n} × {css}, got {got}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn login(&self) {
        self.go("/");
        self.fill("input[autocomplete=username]", "admin");
        self.fill("input[autocomplete=current-password]", ADMIN_PASS);
        self.click_text("button", "登入");
        self.xpath("//nav//a[contains(., 'admin')]");
    }
}

#[test]
fn large_folder_pages_and_filter() {
    let Some(server) = start_server() else { return };
    let many = server.library.join("Many");
    std::fs::create_dir_all(&many).unwrap();
    for i in 0..700 {
        std::fs::write(many.join(format!("f{i:03}.txt")), b"x").unwrap();
    }
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let sid = st["id"].as_i64().expect("storage");
    ui.go(&format!("/browser?s={sid}&p=Many%2F"));
    ui.wait_count(".row-item", 300);
    ui.click_text("button", "顯示更多（還有 400 項）");
    ui.wait_count(".row-item", 600);
    // Another order, or fewer rows, are seen from the start.
    let top = "String(document.querySelector('.listing').scrollTop)";
    let scroll = || {
        ui.run("document.querySelector('.listing').scrollTop = 6000");
        ui.wait_text(top, "6000");
    };
    scroll();
    ui.run(
        "(e => { e.value = e.options[1].value; e.dispatchEvent(new Event('change', { bubbles: true })) })(document.querySelector('.list-head select'))",
    );
    ui.wait_count(".row-item", 300);
    ui.wait_text(top, "0");
    scroll();
    ui.fill(".list-filter", "f");
    ui.wait_text(top, "0");
    ui.fill(".list-filter", "f69");
    ui.wait_count(".row-item", 10); // f690..f699
    ui.fill(".list-filter", "");
    ui.wait_count(".row-item", 300); // a new filter starts from the first page
}

impl Ui {
    fn text_of(&self, js: &str) -> String {
        self.tab
            .evaluate(js, false)
            .unwrap()
            .value
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    }

    fn wait_text(&self, js: &str, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let got = self.text_of(js);
            if got == want {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "expected {want:?}, got {got:?}: {js}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Follows an in-app link, without reloading the page.
    fn nav(&self, href: &str) {
        self.xpath(&format!("//nav//a[@href='{href}']"))
            .click()
            .unwrap();
    }
}

/// An expired access token is renewed behind the scenes: reloading the page
/// must not land on the login form while the refresh token is still valid.
#[test]
fn expired_access_token_does_not_sign_out() {
    let Some(server) = start_server_with(&[("ACCESS_TTL", "2s")]) else {
        return;
    };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    for _ in 0..2 {
        // the access cookie expires with its token
        std::thread::sleep(Duration::from_secs(3));
        ui.go("/search"); // fires several requests at once
        ui.xpath("//nav//a[contains(., 'admin')]");
        ui.see("依分類瀏覽");
    }
    assert_eq!(ui.count("input[autocomplete=current-password]"), 0);
}

/// A page whose access token has run out asks for a new one once, however
/// many requests wait for it. Each asking for itself repeats the refresh
/// token, which is theft to the server where they come from several addresses.
#[test]
fn one_renewal_for_all_requests_of_a_page() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    ui.run(
        "window.renewals = 0; window.waiting = 0; window.answer = fetch;
         window.fetch = r => {
           if (r.url.includes('/auth/refresh')) window.renewals++;
           window.waiting++;
           return answer(r).finally(() => window.waiting--) }",
    );
    // As if it had run out.
    let access = Network::DeleteCookies {
        name: "ft_access".into(),
        url: None,
        domain: None,
        path: None,
        partition_key: None,
    };
    ui.tab.delete_cookies(vec![access]).unwrap();
    ui.nav("/search"); // fires several requests at once
    ui.wait_text("`${renewals > 0 && waiting == 0}`", "true");
    assert_eq!(ui.text_of("`${renewals}`"), "1");
    ui.see("依分類瀏覽");
    ui.xpath("//nav//a[contains(., 'admin')]");
}

/// A page that is opened with an access token that is no longer new renews it
/// before it runs out, not as late as for a new one: what the browser asks for
/// by itself (thumbnails, videos, downloads) cannot renew it and would fail.
#[test]
fn reloaded_page_renews_its_token_in_time() {
    const TTL: u64 = 30;
    let Some(server) = start_server_with(&[("ACCESS_TTL", "30s")]) else {
        return;
    };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    let issued = Instant::now();
    ui.login();
    // More than a third of its life is over when the page starts again.
    std::thread::sleep(Duration::from_secs(TTL / 2));
    ui.go("/account");
    ui.xpath("//nav//a[contains(., 'admin')]");
    // As an <img> asks: with the cookie or without, and nobody tries again.
    let asks = "fetch('/api/auth/me').then(r => String(r.status))";
    while issued.elapsed() < Duration::from_secs(TTL + 5) {
        let answer = ui.tab.evaluate(asks, true).unwrap().value;
        let after = issued.elapsed().as_secs();
        assert_eq!(answer, Some("200".into()), "after {after} s");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// An https site opened with http://, where the browser keeps no cookies and
/// the server signs nobody in: the login page still comes, and says so instead
/// of coming back empty. Not at the browser's own machine, where a network
/// error is no reason to say so either.
#[test]
fn cookies_refused_over_http() {
    let Some(server) = start_server_with(&[("COOKIE_SECURE", "true")]) else {
        return;
    };
    let Some(browser) = browser() else { return };
    let open = |base: String| {
        let tab = browser.new_tab().unwrap();
        let ui = Ui { tab, base };
        ui.go("/");
        ui.wait_count("form.login", 1);
        ui
    };
    let sign_in = |ui: &Ui| {
        ui.fill("input[autocomplete=username]", "admin");
        ui.fill("input[autocomplete=current-password]", ADMIN_PASS);
        ui.click_text("button", "登入");
    };
    let refused = open(server.base.replace("127.0.0.1", "nas.test"));
    sign_in(&refused);
    refused.xpath("//*[@role='alert'][contains(., 'https://')]");
    refused.wait_count("button[type=submit]:enabled", 1);

    let kept = open(server.base.clone());
    kept.run(
        "window.answer = fetch; window.fetch = r => r.url.includes('/auth/me')
           ? Promise.reject(new TypeError('offline')) : answer(r)",
    );
    sign_in(&kept);
    kept.xpath("//nav//a[contains(., 'admin')]");
}

/// Somebody else signs in in another tab: this one notices when it is shown
/// again, or else when it renews its token. Otherwise it is left alone.
#[test]
fn somebody_else_in_another_tab() {
    for (ttl, shown_again) in [("15m", true), ("6s", false)] {
        let Some(server) = start_server_with(&[("ACCESS_TTL", ttl)]) else {
            return;
        };
        let Some(browser) = browser() else { return };
        let ui = || Ui {
            tab: browser.new_tab().unwrap(),
            base: server.base.clone(),
        };
        let old = ui();
        old.login();
        let bob = serde_json::json!({"username": "bob", "password": "bob-pass-1"});
        old.api("POST", "/api/users", bob.clone());
        old.go("/account");
        old.see("系統管理員");
        old.run("window.kept = 'kept'");
        let new = ui(); // in front from here on
        if shown_again {
            old.tab.bring_to_front().unwrap();
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!(old.text_of("window.kept"), "kept");
            new.tab.bring_to_front().unwrap();
        }

        // No page of the app, and not signed out first: were `old` to renew its
        // token with nobody signed in, the login page would be right.
        new.go("/api/auth/providers");
        new.api("POST", "/api/auth/login", bob);
        if shown_again {
            old.tab.bring_to_front().unwrap();
        }
        old.xpath("//nav//a[contains(., 'bob')]");
        old.see("兩步驟驗證");
        assert!(!old
            .text_of("document.body.innerText")
            .contains("系統管理員"));
        assert_eq!(old.count("nav a[href='/admin']"), 0);
    }
}

/// The current code of the app that was set up with `secret`.
fn totp(secret: &str) -> String {
    totp_rs::Builder::new()
        .with_secret(totp_rs::Secret::try_from_base32(secret).unwrap())
        .build()
        .unwrap()
        .generate_current()
        .to_string()
}

/// Turning on the second factor takes the password; administrators who sign in
/// with a passkey may use that.
#[test]
fn second_factor_from_the_page() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.replace("127.0.0.1", "localhost"),
    };
    ui.device();
    ui.login();
    let password = "form:has(input[inputmode=numeric]) input[type=password]";
    let set_up = |hint| {
        ui.go("/account");
        ui.see(hint);
        ui.click_text("button", "設定兩步驟驗證");
        ui.wait_count(password, 1);
        let secret = ui.text_of("document.querySelector('.secret').textContent");
        let code = totp(&secret.replace(' ', ""));
        ui.fill("input[inputmode=numeric]", &code);
    };
    set_up("沒有密碼的帳號，要先請管理員設定密碼");
    ui.click_text("button", "啟用");
    // The browser asks for the password.
    assert_eq!(ui.count(&format!("{password}:invalid")), 1);
    ui.fill(password, "wrong-pass-1");
    ui.click_text("button", "啟用");
    ui.see("目前的密碼不正確");
    ui.fill(password, ADMIN_PASS);
    ui.click_text("button", "啟用");
    ui.see("備用碼（只會顯示這一次）");
    let backup = ui.text_of("document.querySelector('.codes code').textContent");
    ui.fill("input[placeholder=驗證碼或備用碼]", &backup);
    ui.click_text("button", "停用");
    ui.see("未啟用");

    ui.fill(".passkeys input[type=password]", ADMIN_PASS);
    ui.click_text("button", "新增 Passkey");
    ui.wait_count(".passkeys tbody tr", 1);
    ui.nav("/admin");
    ui.click_text("button", "啟用");
    ui.see("已啟用：系統管理員只能用 Passkey 登入");
    set_up("要輸入目前密碼，或以 Passkey 確認");
    ui.see("不記得密碼就留空");
    ui.click_text("button", "啟用");
    ui.see("備用碼（只會顯示這一次）");
}

/// The second step takes a backup code however it is typed, and leads back to
/// the first; signing out is only shown when it happened.
#[test]
fn second_step_and_signing_out() {
    let Some(mut server) = start_server() else {
        return;
    };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let none = serde_json::json!({});
    let setup = ui.api("POST", "/api/auth/2fa/setup", none);
    let code = totp(setup["secret"].as_str().expect("secret"));
    let codes = ui.api(
        "POST",
        "/api/auth/2fa/enable",
        serde_json::json!({ "code": code, "password": ADMIN_PASS }),
    );
    let backup = codes["backup_codes"][0].as_str().expect("backup code");

    ui.click_text("button", "登出");
    let password = |ui: &Ui| {
        ui.fill("input[autocomplete=username]", "admin");
        ui.fill("input[autocomplete=current-password]", ADMIN_PASS);
        ui.click_text("button", "登入");
        ui.wait_count("input[autocomplete=one-time-code]", 1);
    };
    password(&ui);
    ui.click_text("button", "重新登入");
    ui.wait_count("input[autocomplete=one-time-code]", 0);
    password(&ui);
    ui.wait_text("document.activeElement.autocomplete", "one-time-code");
    let typed = backup.replace('-', " ").to_uppercase();
    ui.fill("input[autocomplete=one-time-code]", &typed);
    ui.click_text("button", "登入");
    ui.xpath("//nav//a[contains(., 'admin')]");

    server.child.kill().unwrap();
    server.child.wait().unwrap();
    ui.click_text("button", "登出");
    ui.see("登出失敗");
    assert_eq!(ui.count("nav"), 2, "navigation bar and breadcrumbs");
}

/// A video the browser cannot play: the server converts it for those who have
/// the right, and jumping ahead does not wait for everything in between.
#[test]
fn video_converted_by_the_server() {
    let Some(server) = start_server_with(&[("TRANSCODE", "cpu")]) else {
        return;
    };
    let made = Command::new("ffmpeg")
        .args("-v error -f lavfi -i testsrc2=s=320x240:r=25:d=90 -f lavfi -i sine=d=90".split(' '))
        .args(["-c:v", "mpeg4", "-c:a", "mp3"])
        .arg(server.library.join("old.avi"))
        .status();
    if !made.is_ok_and(|s| s.success()) && skip("ffmpeg is missing") {
        return;
    }
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let bob = ui.api(
        "POST",
        "/api/users",
        serde_json::json!({"username": "bob", "password": "bob-pass-1"}),
    );
    ui.api(
        "POST",
        "/api/permissions",
        serde_json::json!({"principal_type": "user", "principal_id": bob["id"],
            "resource_type": "storage", "resource_id": st["id"], "grant": {"read": true}}),
    );
    let preview = || {
        ui.go("/browser");
        ui.xpath("//div[contains(@class,'row-item')][.//button[normalize-space(.)='old.avi']]//button[@title='預覽']")
            .click()
            .unwrap();
        ui.see("瀏覽器無法播放這部影片");
    };
    preview();
    ui.click_text("button", "由伺服器轉檔播放");
    let playing = |from: f64, to: f64| {
        let js = format!(
            "(() => {{ const v = document.querySelector('.drawer video');
                return String(!!v && v.currentTime > {from} && v.currentTime < {to}
                    && v.videoWidth === 320 && Math.round(v.duration) === 90); }})()"
        );
        ui.wait_text(&js, "true");
    };
    playing(0.5, 30.0);
    let jump = |to: u32| {
        ui.run(&format!(
            "document.querySelector('.drawer video').currentTime = {to}"
        ));
    };
    let ended = || {
        let js = "String(document.querySelector('.drawer video').ended)";
        ui.wait_text(js, "true");
    };
    // The server is gone for good, or so it seems: trying again goes on there.
    ui.run(
        "window.answer = fetch;
         window.gone = r => /video/.test(r.url) ? Promise.reject(new TypeError()) : answer(r);
         window.fetch = gone",
    );
    jump(80);
    ui.see("連不上伺服器");
    ui.run("window.fetch = answer");
    ui.click_text("button", "重試");
    playing(80.5, 90.1);
    ended();
    // Gone for a moment: nobody notices. And what was fetched before joins what
    // comes now, up to the end.
    ui.run("window.fetch = gone");
    jump(60);
    std::thread::sleep(Duration::from_millis(700));
    ui.run("window.fetch = answer");
    ui.run("const v = document.querySelector('.drawer video'); v.playbackRate = 4; v.play()");
    playing(60.5, 89.0);
    ended();
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));

    ui.go("/browser");
    ui.fill("input[autocomplete=username]", "bob");
    ui.fill("input[autocomplete=current-password]", "bob-pass-1");
    ui.click_text("button", "登入");
    ui.xpath("//nav//a[contains(., 'bob')]");
    preview();
    ui.see("您沒有「影片轉檔」權限");
    assert_eq!(
        ui.count(".drawer-body button"),
        0,
        "nothing to convert with"
    );
}

/// Thumbnails of PDFs and videos; an icon where there cannot be one.
#[test]
fn thumbnails_of_pdfs_and_videos() {
    let Some(server) = start_server() else { return };
    let page = "%PDF-1.7
        1 0 obj <</Type/Catalog/Pages 2 0 R>> endobj
        2 0 obj <</Type/Pages/Kids[3 0 R]/Count 1>> endobj
        3 0 obj <</Type/Page/Parent 2 0 R/MediaBox[0 0 300 400]>> endobj
        trailer <</Root 1 0 R>>";
    let folder = server.library.join("作品B");
    std::fs::write(folder.join("書.pdf"), page).unwrap();
    std::fs::write(folder.join("壞.pdf"), "%PDF").unwrap();
    let made = Command::new("ffmpeg")
        .args("-v error -f lavfi -i testsrc2=s=320x180:d=2".split(' '))
        .arg(folder.join("影片.mkv"))
        .status();
    let video = made.is_ok_and(|s| s.success());
    assert!(video || skip("ffmpeg is missing"));
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let lib = serde_json::json!({"name": "lib", "root_path": server.library});
    ui.api("POST", "/api/storages", lib);
    ui.go("/browser");
    // The size of the picture in a row, or its icon.
    let shows = |name: &str, what: &str| {
        let js = format!(
            "(() => {{ const row = [...document.querySelectorAll('.row-item')]
                    .find(r => r.querySelector('.name').innerText === '{name}');
                const img = row?.querySelector('.thumb img');
                return img ? img.naturalWidth + 'x' + img.naturalHeight
                    : row?.querySelector('.thumb').innerText ?? ''; }})()"
        );
        ui.wait_text(&js, what);
    };
    shows("作品B", "1x1");
    ui.click_text("button", "作品B");
    shows("書.pdf", "192x256");
    shows("壞.pdf", "📄");
    if video {
        shows("影片.mkv", "256x144");
    }
    ui.click_text("button", "書.pdf");
    ui.click_text("button", "設為「作品B」的封面");
    ui.see("已設為資料夾封面");
    ui.go("/browser");
    shows("作品B", "192x256");
}

/// Pages keep working when left mid-scan, and controls show the real state.
#[test]
fn leaving_mid_scan_filters_and_selects() {
    let Some(server) = start_server() else { return };
    for i in 0..2000 {
        let d = server.library.join(format!("Many/d{}", i % 50));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("{i}.txt")), b"x").unwrap();
    }
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let mut ids = Vec::new();
    for (name, dir) in [("first", "作品B"), ("second", "")] {
        let st = ui.api(
            "POST",
            "/api/storages",
            serde_json::json!({"name": name, "root_path": server.library.join(dir),
                "scan": {"rescan_hours": 24, "exclude": [], "skip_hidden": false}}),
        );
        ids.push(st["id"].as_i64().expect("storage"));
    }

    // The storage picker shows the storage being browsed, not the first one.
    ui.go(&format!("/browser?s={}", ids[1]));
    ui.wait_text(
        "document.querySelector('.toolbar select').selectedOptions[0]?.textContent ?? ''",
        "second",
    );

    // Leave while the scan is still being followed: nothing may panic.
    ui.tab
        .evaluate(
            "window.__errors = []; addEventListener('error', e => __errors.push(e.message)); 0",
            false,
        )
        .unwrap();
    ui.click_text("button", "⟳ 掃描");
    ui.nav("/tags");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(ui.text_of("window.__errors.join('; ')"), "");

    // The tag filter narrows the top level of the tree as you type.
    let ft = ui.api(
        "POST",
        "/api/field-types",
        serde_json::json!({"name": "角色", "allow_multi": true}),
    );
    let ft = ft["id"].as_i64().expect("field type");
    for v in ["凱爾希", "阿米婭", "陳"] {
        ui.api(
            "POST",
            "/api/field-values",
            serde_json::json!({"field_type_id": ft, "value": v}),
        );
    }
    ui.go(&format!("/tags?ft={ft}"));
    ui.wait_count(".tree-row", 3);
    ui.fill("input[placeholder^='篩選']", "凱");
    ui.wait_count(".tree-row", 1);

    // The settings form shows the configured rescan interval.
    ui.go("/admin?tab=storages");
    ui.click_text("button", "設定");
    ui.wait_text(
        "document.querySelector('form select')?.selectedOptions[0]?.textContent ?? ''",
        "每天",
    );
}

impl Ui {
    /// Runs a statement in the page.
    fn run(&self, js: &str) {
        self.tab.evaluate(&format!("{js}; 0"), false).unwrap();
    }

    /// The button of the row with this name.
    fn row_button(&self, name: &str, title: &str) -> headless_chrome::Element<'_> {
        self.xpath(&format!(
            "//div[contains(@class,'row-item')][.//button[normalize-space(.)='{name}']]//button[@title='{title}']"
        ))
    }

    fn open(&self, folder: &str) {
        self.xpath(&format!(
            "//button[contains(@class,'name') and normalize-space(.)='{folder}']"
        ))
        .click()
        .unwrap();
    }
}

const FOCUS: &str =
    "(() => { const e = document.activeElement; return e.title || e.ariaLabel; })()";

/// A folder that does not answer holds up no other one, and meanwhile offers
/// nothing of the last; every name can be opened; "back" leads back.
#[test]
fn getting_around() {
    let Some(server) = start_server() else { return };
    let odd = "50%20off & 100% #1?";
    std::fs::create_dir_all(server.library.join(odd)).unwrap();
    std::fs::write(server.library.join(odd).join("found.txt"), b"x").unwrap();
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    for (name, dir) in [("first", ""), ("second", "作品A")] {
        ui.api(
            "POST",
            "/api/storages",
            serde_json::json!({"name": name, "root_path": server.library.join(dir)}),
        );
    }
    ui.go("/search");
    ui.see("依分類瀏覽");
    ui.nav("/browser");
    ui.wait_count(".row-item", 3);
    ui.run("history.back()");
    ui.see("依分類瀏覽");
    ui.wait_text("document.title", "搜尋 · FileTag");

    ui.nav("/browser");
    ui.open(odd);
    ui.xpath("//button[normalize-space(.)='found.txt']");
    ui.wait_text("document.title", &format!("{odd} · FileTag"));
    ui.run("history.back()");
    ui.wait_count(".row-item", 3);

    ui.run(
        "window.answer = fetch; window.fetch = r =>
           /files.*path=(%E4%BD%9C%E5%93%81A%2F)?$/.test(r.url) ? new Promise(() => {}) : answer(r)",
    );
    ui.open("作品A");
    ui.wait_count(".row-item", 0);
    ui.run("window.fetch = r => /files.*A%2F$/.test(r.url) ? new Promise(() => {}) : answer(r)");
    ui.click_text("button", "根目錄");
    ui.open("作品B");
    ui.xpath("//button[normalize-space(.)='cover.png']");
}

/// The keyboard gets into the preview and back out; a double click is one
/// click; on a phone, a long page leaves the tabs their room.
#[test]
fn keyboard_double_click_and_phone() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    ui.go("/browser");
    ui.wait_count(".row-item", 2);
    ui.double_click(".row-item .name");
    ui.wait_text("decodeURIComponent(location.search)", "?s=1&p=作品A/");
    ui.row_button("readme.txt", "預覽").focus().unwrap();
    ui.tab.press_key("Enter").unwrap();
    ui.see("<b>not html</b>");
    ui.wait_text(FOCUS, "關閉");
    ui.tab.press_key("Escape").unwrap();
    ui.wait_count(".drawer", 0);
    ui.wait_text(FOCUS, "預覽");
    ui.row_button("readme.txt", "標籤").focus().unwrap();
    ui.tab.press_key("Enter").unwrap();
    ui.wait_text(FOCUS, "項目的標籤");
    let topic = ui.api(
        "POST",
        "/api/field-types",
        serde_json::json!({"name": "主題", "allow_multi": true}),
    );
    let values: Vec<_> = ["戰後臺灣攝影", "街頭與市場", "人物肖像", "黑白底片"]
        .iter()
        .map(|v| {
            let v = serde_json::json!({"field_type_id": topic["id"], "value": v});
            let v = ui.api("POST", "/api/field-values", v);
            serde_json::json!({"field_type_id": topic["id"], "field_value_id": v["id"]})
        })
        .collect();
    ui.api(
        "POST",
        "/api/tags/batch",
        serde_json::json!({"targets": [{"storage_id": st["id"], "path": "作品A/readme.txt"}],
            "apply": values}),
    );

    let grant = |action: &str| {
        serde_json::json!({"principal_type": "user", "principal_id": 1,
            "resource_type": "storage", "resource_id": st["id"], "grant": {action: true}})
    };
    for action in ["read", "write_meta", "manage"] {
        ui.api("POST", "/api/permissions", grant(action));
    }
    ui.go("/admin?tab=perms");
    let rules = || {
        let all = ui.api("GET", "/api/permissions", Value::Null);
        all.as_array().expect("permissions").len()
    };
    let before = rules();
    let double_click = "(async () => {
        const { x, y } = document.querySelector('.table .actions button').getBoundingClientRect();
        for (const detail of [1, 2]) {
            const click = new MouseEvent('click', { detail, bubbles: true, cancelable: true });
            document.elementFromPoint(x + 9, y + 9).dispatchEvent(click);
            await new Promise(done => setTimeout(done, 300));
        }
    })()";
    ui.wait_count(".table .actions button", before);
    ui.tab.evaluate(double_click, true).unwrap();
    ui.wait_count(".table .actions button", before - 1);
    assert_eq!(rules(), before - 1);

    // Nothing seems to happen, so the button is pressed again.
    ui.go("/admin?tab=groups");
    ui.fill("input[placeholder='新群組名稱']", "編輯");
    ui.run(
        "window.answer = fetch;
         window.fetch = r => new Promise(done => setTimeout(done, 500)).then(() => answer(r))",
    );
    for _ in 0..2 {
        ui.run("document.querySelector('.split form button').click()");
    }
    ui.xpath("//button[contains(@class,'field-item')][.='編輯']");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(ui.count(".toast-err"), 0, "it has worked");

    let phone: Emulation::SetDeviceMetricsOverride = serde_json::from_value(serde_json::json!(
        {"width": 340, "height": 500, "deviceScaleFactor": 1.0, "mobile": true}
    ))
    .unwrap();
    ui.tab.call_method(phone).unwrap();
    ui.go("/admin?tab=perms");
    ui.wait_count(".table .actions button", before - 1);
    for part in [".tabs", ".table"] {
        let height = format!("String(document.querySelector('{part}').offsetHeight > 30)");
        ui.wait_text(&height, "true");
    }
    // The tabs scroll sideways: the open one is in view, also after a change.
    let in_view = "(() => {
        const [tabs, open] = ['.tabs', '.tabs .active'].map(
            css => document.querySelector(css).getBoundingClientRect());
        return String(open.left >= tabs.left && open.right <= tabs.right);
    })()";
    ui.go("/admin?tab=audit");
    ui.wait_text(in_view, "true");
    // So does the log, whose details would be a few characters wide.
    let details = "document.querySelector('td > code')?.parentElement.offsetWidth";
    ui.wait_text(&format!("String({details} >= 260)"), "true");
    ui.run("document.querySelector('.tabs a').click()");
    ui.wait_text(
        "document.querySelector('.tabs .active').textContent",
        "儲存空間",
    );
    ui.wait_text(in_view, "true");
    // However many tags a file has, and however long its name is, its buttons
    // stay beside its name.
    let long = "作品A/IMG_20240503_123456_original_from_the_camera_0001.jpg";
    std::fs::write(server.library.join(long), png()).unwrap();
    ui.go("/browser?s=1&p=%E4%BD%9C%E5%93%81A%2F");
    ui.wait_count(".row-item .chip", 4);
    let beside = "(() => {
        const rows = [...document.querySelectorAll('.row-item')];
        return String(rows.some(r => r.querySelector('.name').textContent.length > 40) && rows.every(row => {
            const [name, preview, tags] = ['.name', '.icon-btn', '.tag-btn'].map(
                css => row.querySelector(css).getBoundingClientRect());
            return [preview, tags].every(
                b => b.top < name.bottom && b.bottom > name.top && b.left >= name.right);
        }));
    })()";
    ui.wait_text(beside, "true");
}

/// Someone with read access to a single folder finds it, and is offered only
/// what they may do.
#[test]
fn reader_of_one_folder() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let bob = ui.api(
        "POST",
        "/api/users",
        serde_json::json!({"username": "bob", "password": "bob-pass-1"}),
    );
    let ft = ui.api(
        "POST",
        "/api/field-types",
        serde_json::json!({"name": "作品"}),
    );
    let used = ui.api(
        "POST",
        "/api/field-types",
        serde_json::json!({"name": "狀態"}),
    );
    ui.api(
        "POST",
        "/api/field-values",
        serde_json::json!({"field_type_id": used["id"], "value": "完成"}),
    );
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));

    let sign_in = || {
        ui.go("/browser");
        ui.fill("input[autocomplete=username]", "bob");
        ui.fill("input[autocomplete=current-password]", "bob-pass-1");
        ui.click_text("button", "登入");
        ui.xpath("//nav//a[contains(., 'bob')]");
    };
    // Without any rights: a helpful message, not an "add storage" form.
    sign_in();
    ui.see("目前沒有您可以瀏覽的內容");
    assert_eq!(ui.count("form.setup"), 0);
    ui.nav("/tags");
    ui.see("作品");
    assert_eq!(ui.count(".tags-side button.btn"), 0, "no 新增 button");
    ui.go(&format!("/tags?ft={}", ft["id"]));
    ui.see("這個欄位還沒有值");
    assert_eq!(ui.count(".field-editor"), 0);
    // Nor how much a value is used, or that nothing does.
    ui.go(&format!("/tags?ft={}", used["id"]));
    ui.wait_count(".tree-row", 1);
    assert_eq!(ui.count(".tree-row .count, .tree-row.unused"), 0);
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));

    ui.login();
    ui.api(
        "POST",
        "/api/permissions",
        serde_json::json!({"principal_type": "user", "principal_id": bob["id"],
            "resource_type": "file", "storage_id": st["id"], "path": "作品A/角色甲",
            "grant": {"read": true}}),
    );
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));
    sign_in();
    for step in ["作品A", "角色甲"] {
        ui.wait_count(".row-item", 1);
        ui.xpath(&format!(
            "//button[contains(@class,'name') and normalize-space(.)='{step}']"
        ))
        .click()
        .unwrap();
    }
    ui.wait_count(".row-item", 2); // 01.png, 02.png
    ui.click_text("button", "01.png");
    ui.see("尚無標籤");
    assert_eq!(ui.count(".picker"), 0, "read-only: no tag picker");
    assert_eq!(ui.count(".toolbar .btn"), 0, "read-only: no scan button");
}

impl Ui {
    /// Like `fill`, for the input or selection with this label.
    fn answer(&self, label: &str, value: &str) {
        let js = "function (value) {
            this.value = value;
            for (const e of ['input', 'change']) this.dispatchEvent(new Event(e, { bubbles: true }));
        }";
        self.xpath(&format!(
            "//label[starts-with(normalize-space(.), '{label}')]//*[self::input or self::select]"
        ))
        .call_js_fn(js, vec![value.into()], false)
        .unwrap();
    }
}

/// A database made on the server for tests, and its account of the same name.
struct Made<'a> {
    url: &'a str,
    name: &'a str,
}

impl Drop for Made<'_> {
    fn drop(&mut self) {
        let _ = Command::new("psql")
            .arg(self.url)
            .args([
                "-c",
                &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name),
            ])
            .args(["-c", &format!("DROP ROLE IF EXISTS {}", self.name)])
            .output();
    }
}

/// A new server is set up in the browser, and its administrator sees which
/// database it uses. With `TEST_DATABASE_URL` it also moves to PostgreSQL and
/// back.
#[test]
fn first_start_and_database() {
    let Some((server, code)) = start_new_server() else {
        return;
    };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.go("/");
    ui.see("這台伺服器是新的");
    ui.answer("設定碼", "0123456789abcdef");
    ui.answer("帳號", "admin");
    ui.answer("密碼", ADMIN_PASS);
    ui.answer("再輸入一次密碼", "something else");
    ui.click_text("button", "完成設定");
    ui.see("兩次輸入的密碼不一致");
    ui.answer("再輸入一次密碼", ADMIN_PASS);
    ui.click_text("button", "完成設定");
    ui.see("設定碼不正確");
    ui.answer("設定碼", &code);
    ui.click_text("button", "完成設定");
    // Signed in already.
    ui.xpath("//nav//a[contains(., 'admin')]");
    ui.see("新增儲存空間");

    ui.go("/admin?tab=database");
    ui.see("filetag.db");
    ui.answer("主機", "127.0.0.1");
    ui.answer("連接埠", "1");
    ui.answer("連線加密", "off");
    ui.see("明文");
    ui.answer("管理員的密碼", "wrong");
    ui.click_text("button", "測試連線");
    ui.see("連不上資料庫伺服器");

    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    // postgres://user:password@host:port/…
    let (user, rest) = url
        .split_once("://")
        .and_then(|(_, r)| r.split_once(':'))
        .expect("TEST_DATABASE_URL");
    let (password, rest) = rest.split_once('@').expect("TEST_DATABASE_URL");
    let address = rest.split('/').next().unwrap();
    let (host, port) = address.rsplit_once(':').unwrap_or((address, "5432"));
    let name = format!("ft_e2e_{}", std::process::id());
    let _made = Made {
        url: &url,
        name: &name,
    };
    ui.answer("主機", host);
    ui.answer("連接埠", port);
    ui.answer("資料庫名稱", &name);
    ui.answer("資料庫的帳號", &name);
    ui.answer("資料庫伺服器的管理員", user);
    ui.answer("管理員的密碼", password);
    ui.click_text("button", "測試連線");
    ui.see("可以建立資料庫與帳號");
    ui.answer("您在這個網站的密碼", ADMIN_PASS);
    ui.click_text("button", "開始搬移");
    ui.see("搬移完成");
    ui.xpath(&format!(
        "//code[contains(., '{name}@{host}:{port}/{name}')]"
    ));

    ui.click_text("label", "SQLite 檔案");
    ui.answer("您在這個網站的密碼", ADMIN_PASS);
    ui.click_text("button", "開始搬移");
    ui.xpath("//code[contains(., 'filetag.db')]");
    ui.see("搬移完成");
    // Still signed in, and both are in the log.
    ui.go("/admin?tab=audit");
    ui.wait_text(
        "String([...document.querySelectorAll('td')].filter(e => e.textContent === '搬移資料庫').length)",
        "2",
    );
}

/// The forms of the classification page can be worked with from the keyboard:
/// each opens with the focus in it, and where it was opened gets it back.
#[test]
fn classification_forms_keep_the_focus() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let ft = ui.api(
        "POST",
        "/api/field-types",
        serde_json::json!({"name": "角色", "allow_multi": true}),
    );
    for v in ["b", "c", "d"] {
        ui.api(
            "POST",
            "/api/field-values",
            serde_json::json!({"field_type_id": ft["id"], "value": v}),
        );
    }
    ui.go(&format!("/tags?ft={}", ft["id"]));
    ui.wait_count(".tree-row", 3);
    let press = |line: &str, what: &str| {
        ui.xpath(&format!("//button[@aria-label='{what}：{line}']"))
            .focus()
            .unwrap();
        ui.tab.press_key("Enter").unwrap();
    };
    let enter = |text: &str| {
        ui.tab.type_str(text).unwrap();
        ui.tab.press_key("Enter").unwrap();
    };
    let field = "document.activeElement.placeholder + '=' + document.activeElement.value";

    // Several children in a row.
    press("b", "新增子值");
    for (i, child) in ["b1", "b2"].into_iter().enumerate() {
        ui.wait_text(field, "子值名稱=");
        enter(child);
        ui.wait_count(".tree-row", 4 + i);
        ui.wait_text(field, "子值名稱=");
    }
    ui.click_text("button", "關閉");
    ui.wait_text(FOCUS, "新增子值");

    // Several aliases.
    press("b", "別名");
    for n in 1..=2 {
        ui.wait_text(field, "新增別名（同義詞、外文名…）=");
        enter(&format!("alias{n}"));
        ui.see(&format!("別名 {n}"));
        ui.wait_text(field, "新增別名（同義詞、外文名…）=");
    }
    ui.click_text("button", "取消");
    ui.wait_text(FOCUS, "別名");

    // A new name moves the line, here past the others.
    press("b", "重新命名");
    ui.wait_text(field, "新名稱=b");
    enter("x");
    ui.see("bx");
    let first = "document.querySelector('.tree-label').textContent";
    press("bx", "重新命名");
    ui.wait_text(field, "新名稱=bx");
    ui.fill(".node-action input", "z");
    ui.tab.press_key("Enter").unwrap();
    ui.wait_text(first, "c");
    let focus = "document.activeElement.ariaLabel";
    std::thread::sleep(Duration::from_millis(300));
    ui.wait_text(focus, "重新命名：z");

    press("d", "移動到…");
    ui.wait_text("document.activeElement.ariaLabel", "目標");
    ui.click_text("button", "取消");
    ui.wait_text(focus, "移動到…：d");

    // What is gone cannot have the focus.
    press("d", "刪除");
    ui.click_text("button", "確定刪除");
    ui.wait_count(".tree-row", 4);
    ui.wait_text("document.activeElement.className", "tree");
}

/// Coming back to the tab asks who is signed in, and saving one field loads all
/// of them again. Neither takes away what is being typed.
#[test]
fn what_is_typed_stays() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let asked = "String(window.asked)";
    let come_back = || {
        ui.run(
            "window.asked = 0; window.answer ??= fetch;
             window.fetch = async (r, how) => {
                 const a = await answer(r, how);
                 if (r.url?.endsWith('/auth/me')) asked += 1;
                 return a;
             };
             document.dispatchEvent(new Event('visibilitychange', { bubbles: true }))",
        );
        ui.wait_text(asked, "1");
        // The answer is read and shown after that.
        std::thread::sleep(Duration::from_millis(500));
    };
    let value = |css: &str| ui.text_of(&format!("document.querySelector(\"{css}\").value"));

    let root = "form.setup input[placeholder='/srv/library']";
    ui.fill(root, "/srv/half");
    come_back();
    assert_eq!(value(root), "/srv/half");

    let [work, role] = ["作品", "角色"].map(|name| {
        let field = serde_json::json!({"name": name, "allow_multi": false});
        let field = ui.api("POST", "/api/field-types", field);
        field["id"].as_i64().expect("field type")
    });
    ui.go(&format!("/tags?ft={work}"));
    let about = ".field-editor input[aria-label='欄位說明']";
    ui.fill(about, "half a sentence");
    ui.fill(".tags-main input[type=search]", "half a word");
    come_back();
    assert_eq!(value(about), "half a sentence");
    assert_eq!(value(".tags-main input[type=search]"), "half a word");

    // Saved, but the answer comes only when another field is being edited.
    ui.run(
        "window.fetch = async (r, how) => {
             if (r.method === 'PUT') await new Promise(go => window.go = go);
             const a = await answer(r, how);
             if (r.url?.endsWith('/field-types') && r.method === 'GET') asked += 1;
             return a;
         };
         window.asked = 0",
    );
    ui.click_text("button", "儲存");
    ui.wait_text("typeof window.go", "function");
    ui.click_text("button", "角色");
    ui.wait_text("location.search", &format!("?ft={role}"));
    let name = ".field-editor .title-input";
    ui.wait_text(&format!("document.querySelector('{name}').value"), "角色");
    ui.fill(about, "another sentence");
    ui.run("window.go()");
    ui.wait_text(asked, "1");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(value(about), "another sentence");
}

/// A rule is tried out before it can be saved, and takes only changes that are
/// tried out as well. It can be used from the keyboard and on a phone.
#[test]
fn tagging_rules() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let long = format!("作品A/{}.png", "x".repeat(200));
    std::fs::write(server.library.join(&long), png()).unwrap();
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let ft = ui.field("種類", &["圖片", "文字"]);
    ui.go("/admin?tab=storages");
    ui.card_button("lib", "⟳ 掃描").click().unwrap();
    ui.see("掃描完成");

    let phone: Emulation::SetDeviceMetricsOverride = serde_json::from_value(serde_json::json!(
        {"width": 390, "height": 844, "deviceScaleFactor": 1.0, "mobile": true}
    ))
    .unwrap();
    ui.tab.call_method(phone).unwrap();
    ui.go(&format!("/tags?ft={ft}"));
    let press = |xpath: &str| {
        ui.xpath(xpath).focus().unwrap();
        ui.tab.press_key("Enter").unwrap();
    };
    press("//summary[contains(., '自動貼標籤')]");
    ui.see("還沒有規則");
    press("//button[.='＋ 新增規則']");
    let focus = "document.activeElement.ariaLabel || document.activeElement.textContent";
    ui.wait_text(focus, "儲存空間");
    ui.select(".rule-form select", st["id"].as_i64().unwrap());
    ui.fill(".rule-form input[aria-label=資料夾]", "作品A");
    ui.run("(e => { e.value = 'extension'; e.dispatchEvent(new Event('change', { bubbles: true })) })(document.querySelector('.rule-form select[aria-label=條件]'))");
    ui.fill(".rule-form input[aria-label=文字]", "txt");
    ui.click("//button[.='預覽']");
    ui.see("請先選擇要貼上的標籤");
    ui.fill(".rule-form input[type=search]", "圖片");
    ui.click("//button[contains(@class,'pick-item')][contains(., '圖片')]");
    ui.click("//button[.='預覽']");
    ui.see("已知的項目中有 1 個符合");
    ui.see("lib：作品A/readme.txt");
    ui.xpath("//button[.='建立規則']");
    ui.fill(".rule-form input[aria-label=文字]", "PNG");
    ui.wait_count(".rule-matches", 0);
    assert_eq!(ui.count(".rule-form .btn.primary"), 1, "only the preview");
    ui.click("//button[.='預覽']");
    ui.see("已知的項目中有 4 個符合，套用時會貼上其中 4 個");
    ui.see(&long);
    let wide = "(e => String(e.scrollWidth > e.clientWidth))(document.querySelector('.tags-page'))";
    assert_eq!(ui.text_of(wide), "false", "fits on a phone");
    ui.click("//button[.='建立規則']");
    let what = "「lib」的「作品A/」裡副檔名是「PNG」的檔案";
    ui.see(&format!("{what} → 種類：圖片"));
    ui.wait_text(focus, "＋ 新增規則");

    press(&format!("//button[@aria-label='套用到現有項目：{what}']"));
    press("//button[.='確定套用']");
    ui.see("已貼上 4 個標籤");
    ui.wait_text(focus, &format!("套用到現有項目：{what}"));
    assert_eq!(ui.text_of(wide), "false", "fits on a phone");

    // Deleting the value would take the rule along; deleting the rule leaves
    // the tags.
    ui.click("//button[@aria-label='刪除：圖片']");
    ui.see("用到它的 1 條自動貼標籤規則也會一起刪除");
    ui.click("//form[contains(@class,'node-action')]//button[.='取消']");
    press(&format!("//button[@aria-label='刪除：{what}']"));
    press("//li//button[.='取消']");
    ui.wait_text(focus, &format!("刪除：{what}"));
    press(&format!("//button[@aria-label='刪除：{what}']"));
    ui.see("已經貼上的標籤會保留");
    press("//li//button[.='確定刪除']");
    ui.see("還沒有規則");
    ui.wait_text(focus, "＋ 新增規則");
    ui.go("/admin?tab=audit");
    ui.see("規則 #1 貼上 4 個標籤");
    ui.see(&format!("{what} → 種類：圖片"));
    ui.go(&format!("/browser?s={}&p=作品A/角色甲/", st["id"]));
    ui.xpath("//span[contains(@class,'chip')][contains(., '圖片')]");
}

/// On a phone a search shows its results at once, with a hint at what is gone
/// from the disk; lists that end early and words that lead nowhere say so.
#[test]
fn search_on_a_phone() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let ft = ui.api(
        "POST",
        "/api/field-types",
        serde_json::json!({"name": "角色", "allow_multi": true}),
    );
    let mut value = 0;
    for i in 0..33 {
        let v = ui.api(
            "POST",
            "/api/field-values",
            serde_json::json!({"field_type_id": ft["id"], "value": format!("v{i}")}),
        );
        value = v["id"].as_i64().expect("value");
        let tags = format!("/api/storages/{}/tags", st["id"]);
        for path in ["作品A/", "作品B/"] {
            ui.api(
                "POST",
                &tags,
                serde_json::json!({"path": path, "field_type_id": ft["id"], "field_value_id": value}),
            );
        }
    }
    let scan = || {
        let scanned = || ui.api("GET", "/api/storages", Value::Null)[0]["last_scan_at"].clone();
        let before = scanned();
        let url = format!("/api/storages/{}/scan", st["id"]);
        ui.api("POST", &url, serde_json::json!({}));
        let deadline = Instant::now() + Duration::from_secs(20);
        while scanned() == before {
            assert!(Instant::now() < deadline, "the scan does not end");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    scan();
    std::fs::rename(server.library.join("作品B"), server.library.join("作品C")).unwrap();
    scan();

    let phone: Emulation::SetDeviceMetricsOverride = serde_json::from_value(serde_json::json!(
        {"width": 390, "height": 844, "deviceScaleFactor": 1.0, "mobile": true}
    ))
    .unwrap();
    ui.tab.call_method(phone).unwrap();
    ui.go("/search");
    ui.wait_count(".facet-item", 30);
    ui.see("還有 3 個");
    ui.fill("input[aria-label=找標籤]", "nowhere");
    ui.see("沒有符合的標籤");

    // Choosing one folds the facets, also when they were opened by hand.
    let open = "String(document.querySelector('.facets').open)";
    ui.wait_text(open, "true");
    ui.run("document.querySelector('.facet-item').click()");
    ui.wait_count(".result", 2);
    ui.wait_text(open, "false");
    ui.run("document.querySelector('.facets > summary').click()");
    ui.wait_text(open, "true");
    ui.run("document.querySelector('.facet-item').click()");
    ui.wait_text(open, "false");

    ui.go(&format!(
        "/search?filters[0][field_type_id]={}&filters[0][field_value_id]={value}",
        ft["id"]
    ));
    ui.wait_count(".result", 2);
    let name = "document.querySelector('.result .card-name').getBoundingClientRect()";
    ui.wait_text(&format!("String({name}.bottom < innerHeight)"), "true");
    ui.wait_count(".result .badge.warn", 1);
    ui.click_text("a", "⚠ 遺失");
    ui.see("遺失的項目");
    ui.see("作品B/");
}

/// Untagged files are found by a part of their name, with the keyboard, alone
/// or together with a tag; and the page says what it cannot find.
#[test]
fn search_by_name() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let ft = ui.field("角色", &["a"]);
    ui.api(
        "POST",
        &format!("/api/storages/{}/tags", st["id"]),
        serde_json::json!({"path": "作品A/角色甲/01.png", "field_type_id": ft, "field_value_id": 1}),
    );

    const FIELD: &str = "input[aria-label=找檔名]";
    let search = |words: &str| {
        ui.tab.wait_for_element(FIELD).unwrap().focus().unwrap();
        ui.run("document.activeElement.select()");
        ui.tab.type_str(words).unwrap();
        ui.tab.press_key("Enter").unwrap();
    };
    ui.go("/search");
    ui.see("「lib」還沒有完整掃描過");
    search("PNG");
    ui.wait_count(".result", 1);
    ui.api(
        "POST",
        &format!("/api/storages/{}/scan", st["id"]),
        serde_json::json!({}),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while ui.api("GET", "/api/storages", Value::Null)[0]["last_scan_at"].is_null() {
        assert!(Instant::now() < deadline, "the scan does not end");
        std::thread::sleep(Duration::from_millis(100));
    }
    ui.tab.reload(false, None).unwrap();
    ui.wait_count(".result", 4);
    assert!(!ui.text_of("document.body.innerText").contains("掃描過，"));
    let typed = format!("document.querySelector('{FIELD}').value");
    ui.wait_text(&typed, "PNG");

    // All words, and in the name itself: not 作品B/cover.png.
    search("0 .png");
    ui.wait_count(".result", 3);
    search("品");
    ui.wait_count(".result", 2);
    ui.run("history.back()");
    ui.wait_count(".result", 3);
    ui.wait_text(&typed, "0 .png");
    ui.xpath("//button[contains(@class,'facet-item')]")
        .click()
        .unwrap();
    ui.wait_count(".result", 1);
    ui.wait_count(".filter", 2);

    ui.xpath("//button[@aria-label='移除條件 檔名：0 .png']")
        .click()
        .unwrap();
    ui.wait_count(".filter", 1);
    ui.wait_text(&typed, "");
    ui.wait_text("document.activeElement.className", "chip-x");
    search("nowhere");
    ui.see("沒有符合的項目");
}

/// Who may manage everything without being a system administrator is sent to
/// where they can scan, not to the administrators' pages.
#[test]
fn search_leads_a_manager_to_the_scan() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    for (name, root) in [("lib", "作品A"), ("other", "作品B")] {
        ui.api(
            "POST",
            "/api/storages",
            serde_json::json!({"name": name, "root_path": server.library.join(root)}),
        );
    }
    let bob = serde_json::json!({"username": "bob", "password": "bob-pass-1"});
    let bob = ui.api("POST", "/api/users", bob);
    ui.api(
        "POST",
        "/api/permissions",
        serde_json::json!({"principal_type": "user", "principal_id": bob["id"],
            "resource_type": "system", "grant": {"read": true, "manage": true}}),
    );
    let links = "[...document.querySelectorAll('#about-names a')].map(a => a.getAttribute('href')).join(' ')";
    ui.go("/search");
    ui.see("「lib」「other」還沒有完整掃描過");
    ui.wait_text(links, "/admin?tab=storages");
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));

    ui.go("/search");
    ui.fill("input[autocomplete=username]", "bob");
    ui.fill("input[autocomplete=current-password]", "bob-pass-1");
    ui.click_text("button", "登入");
    ui.see("「lib」「other」還沒有完整掃描過");
    ui.wait_text(links, "/browser?s=1&p= /browser?s=2&p=");
    ui.xpath("//*[@id='about-names']//a[contains(., 'other')]")
        .click()
        .unwrap();
    ui.click_text("button", "⟳ 掃描");
    ui.see("掃描完成");
    assert!(!ui.text_of("document.body.innerText").contains("系統管理員"));
    // Only the other one is left.
    ui.nav("/search");
    ui.see("「lib」還沒有完整掃描過");
    ui.wait_text(links, "/browser?s=1&p=");

    // Nothing to follow for who cannot scan.
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));
    ui.login();
    let carol = serde_json::json!({"username": "carol", "password": "carol-pass-1"});
    let carol = ui.api("POST", "/api/users", carol);
    ui.api(
        "POST",
        "/api/permissions",
        serde_json::json!({"principal_type": "user", "principal_id": carol["id"],
            "resource_type": "system", "grant": {"read": true}}),
    );
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));
    ui.go("/search");
    ui.fill("input[autocomplete=username]", "carol");
    ui.fill("input[autocomplete=current-password]", "carol-pass-1");
    ui.click_text("button", "登入");
    ui.see("「lib」還沒有完整掃描過，有些檔案會找不到。請管理員掃描。");
    assert_eq!(ui.count("#about-names a"), 0);
}

/// An open preview is a step of its own in the browser's history: "back" closes
/// it and stays in the folder, and however it is closed, "back" leads on.
#[test]
fn back_closes_the_preview() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let shown = |name: &str| {
        let title = "document.querySelector('.drawer[open] h2')?.textContent ?? ''";
        ui.wait_text(title, name);
    };
    let in_folder = |rows: usize| {
        shown("");
        ui.wait_count(".row-item", rows);
    };
    ui.go("/browser");
    ui.open("作品A");
    ui.open("角色甲");
    for close in [
        "history.back()",
        "document.querySelector('.drawer [aria-label=關閉]').click()",
        "document.querySelector('.drawer').click()",
    ] {
        ui.row_button("01.png", "預覽").click().unwrap();
        shown("01.png");
        // Another one in its place is not another step.
        ui.run("document.querySelectorAll('.row-item button[title=預覽]')[1].click()");
        shown("02.png");
        ui.run(close);
        in_folder(2);
        ui.wait_text("history.state ?? ''", "");
    }
    ui.wait_text(FOCUS, "預覽");
    ui.run("history.forward()");
    shown("02.png");
    ui.run("location.reload()");
    std::thread::sleep(Duration::from_millis(500));
    shown("02.png");
    ui.run("history.back()");
    in_folder(2);
    ui.run("history.back()");
    ui.xpath("//button[normalize-space(.)='readme.txt']");

    let ft = ui.api("POST", "/api/field-types", serde_json::json!({"name": "k"}));
    let v = ui.api(
        "POST",
        "/api/field-values",
        serde_json::json!({"field_type_id": ft["id"], "value": "v"}),
    );
    ui.api(
        "POST",
        &format!("/api/storages/{}/tags", st["id"]),
        serde_json::json!({"path": "作品B/cover.png", "field_type_id": ft["id"],
            "field_value_id": v["id"]}),
    );
    ui.nav("/search");
    ui.xpath("//button[contains(@class,'facet-item')]")
        .click()
        .unwrap();
    for close in [
        "history.back()",
        "document.querySelector('.drawer [aria-label=關閉]').click()",
    ] {
        ui.click_text("button", "預覽");
        shown("cover.png");
        ui.run(close);
        shown("");
        ui.wait_text("history.state ?? ''", "");
        ui.wait_count(".result", 1);
    }
    ui.run("history.back()");
    ui.see("選擇一個或多個標籤來搜尋");
}

impl Ui {
    /// Clicks what is in the middle of this element twice, like a double
    /// click: the second one hits whatever is there by then.
    fn double_click(&self, css: &str) {
        let js = format!(
            "(async () => {{
                const r = document.querySelector({}).getBoundingClientRect();
                for (const detail of [1, 2]) {{
                    const click = new MouseEvent('click', {{ detail, bubbles: true, cancelable: true }});
                    document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2).dispatchEvent(click);
                    await new Promise(done => setTimeout(done, 300));
                }}
            }})()",
            serde_json::to_string(css).unwrap()
        );
        self.tab.evaluate(&js, true).unwrap();
    }

    /// A field with these values; returns its id.
    fn field(&self, name: &str, values: &[&str]) -> i64 {
        let body = serde_json::json!({"name": name, "allow_multi": true});
        let ft = self.api("POST", "/api/field-types", body);
        let ft = ft["id"].as_i64().expect("field type");
        for v in values {
            let body = serde_json::json!({"field_type_id": ft, "value": v});
            self.api("POST", "/api/field-values", body);
        }
        ft
    }

    fn select(&self, css: &str, value: i64) {
        self.run(&format!(
            "(e => {{ e.value = '{value}'; e.dispatchEvent(new Event('change', {{ bubbles: true }})); }})(document.querySelector('{css}'))"
        ));
    }

    fn tick(&self, name: &str) {
        self.xpath(&format!("//input[@aria-label='選取 {name}']"))
            .click()
            .unwrap();
    }
}

/// Tagging one thing after the other: the pickers stay as they are, a double
/// click tags once, and the keyboard reaches the panel for what is selected.
#[test]
fn tagging_many() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let values: Vec<String> = (0..250).map(|i| format!("t{i:03}")).collect();
    let ft = ui.field(
        "角色",
        &values.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    ui.go("/browser");

    // One item: a double click on a hit, and picking far down in the tree.
    ui.row_button("作品B", "標籤").click().unwrap();
    ui.select(".side select", ft);
    ui.wait_count(".pick-tree .pick-item", 201);
    ui.fill(".side input[type=search]", "t249");
    ui.wait_count(".pick-list .pick-item", 1);
    ui.double_click(".pick-list .pick-item");
    let tags = "[...document.querySelectorAll('.side .chip-value')].map(e => e.textContent).join()";
    ui.wait_text(tags, "t249");
    ui.click_text("button", "顯示更多（還有 50 個");
    ui.wait_count(".pick-tree .pick-item", 250);
    let far =
        "//ul[@class='pick-tree']//button[starts-with(@title, '套用')][starts-with(., 't240')]";
    ui.xpath(far).focus().unwrap();
    ui.tab.press_key("Enter").unwrap();
    ui.wait_text(tags, "t240,t249");
    ui.wait_count(".pick-tree .pick-item", 250);
    ui.wait_text("document.activeElement.textContent.split(' ')[0]", "t240");
    ui.double_click(".side .chip-x");
    ui.wait_text(tags, "t249");

    // Several: field and text survive another tick and a tag.
    ui.tick("作品A");
    ui.see("已選 1 項");
    ui.select(".side select", ft);
    ui.wait_count(".pick-tree .pick-item", 201);
    ui.fill(".side input[type=search]", "t00");
    ui.tick("作品B");
    ui.see("已選 2 項");
    ui.wait_count(".pick-list .pick-item", 11); // t000..t009, and to add t00
    ui.xpath("//ul[@class='pick-list']//button[contains(., 't007')]")
        .click()
        .unwrap();
    ui.xpath(
        "//section[contains(., '批次移除')]//span[contains(@class, 'chip')][contains(., 't007')]",
    );
    ui.wait_count(".pick-tree .pick-item", 201);
    ui.xpath("//button[normalize-space(.)='批次標籤']")
        .focus()
        .unwrap();
    ui.tab.press_key("Enter").unwrap();
    ui.wait_text(FOCUS, "已選項目的標籤");

    // The next value moves up to where the first one was.
    ui.go("/search");
    ui.wait_count(".facet-item", 2);
    ui.double_click(".facet-item");
    ui.wait_count(".filter", 1);
    ui.wait_count(".facet-item", 1);

    // More conditions than the server takes.
    let filters = (0..21).map(|i| {
        let value = i + 1;
        format!("filters[{i}][field_type_id]={ft}&filters[{i}][field_value_id]={value}")
    });
    let filters: Vec<String> = filters.collect();
    ui.go(&format!("/search?{}", filters.join("&")));
    ui.see("條件最多 20 個");
    ui.wait_count(".filter", 21);
}

/// "Back" leads to the place in the list one came from; a click starts at the
/// top.
#[test]
fn back_to_the_same_place() {
    let Some(server) = start_server() else { return };
    for i in 0..400 {
        std::fs::create_dir_all(server.library.join(format!("Many/d{i:03}"))).unwrap();
    }
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    ui.go("/browser");
    ui.open("Many");
    ui.click_text("button", "顯示更多（還有 100 項）");
    ui.wait_count(".row-item", 400);
    let top = "String(document.querySelector('.listing').scrollTop)";
    ui.run("document.querySelector('.listing').scrollTop = 14000");
    ui.wait_text(top, "14000");
    ui.open("d360");
    ui.see("此資料夾是空的");
    ui.wait_text(top, "0");
    ui.run("history.back()");
    ui.wait_count(".row-item", 400);
    ui.wait_text(top, "14000");

    // Also from another page, and with the list narrowed.
    ui.fill(".list-filter", "d3");
    ui.wait_count(".row-item", 100);
    ui.run("document.querySelector('.listing').scrollTop = 900");
    ui.wait_text(top, "900");
    ui.nav("/tags");
    ui.see("分類管理");
    ui.run("history.back()");
    ui.wait_count(".row-item", 100);
    ui.wait_text(top, "900");
    ui.wait_text("document.querySelector('.list-filter').value", "d3");

    ui.click_text("button", "根目錄");
    ui.wait_count(".row-item", 3);
    ui.wait_text("document.querySelector('.list-filter').value", "");
    ui.open("Many");
    ui.wait_count(".row-item", 300);
    ui.wait_text(top, "0");
}

/// The right to tag is that on the item, not that on the folder it is in.
#[test]
fn tagging_one_delegated_folder() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let bob = ui.api(
        "POST",
        "/api/users",
        serde_json::json!({"username": "bob", "password": "bob-pass-1"}),
    );
    ui.field("作品", &["測試作品"]);
    for (path, grant) in [
        ("", serde_json::json!({"read": true})),
        ("作品A", serde_json::json!({"write_meta": true})),
    ] {
        ui.api(
            "POST",
            "/api/permissions",
            serde_json::json!({"principal_type": "user", "principal_id": bob["id"],
                "resource_type": "file", "storage_id": st["id"], "path": path, "grant": grant}),
        );
    }
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));
    ui.go("/browser");
    ui.fill("input[autocomplete=username]", "bob");
    ui.fill("input[autocomplete=current-password]", "bob-pass-1");
    ui.click_text("button", "登入");

    ui.row_button("作品B", "標籤").click().unwrap();
    ui.see("尚無標籤");
    assert_eq!(ui.count(".picker"), 0);
    ui.row_button("作品A", "標籤").click().unwrap();
    ui.fill(".side input[type=search]", "測試作");
    ui.xpath("//button[contains(@class,'pick-item')][contains(., '測試作品')]")
        .click()
        .unwrap();
    ui.see("已套用");

    ui.tick("作品A");
    ui.see("批次套用");
    ui.wait_count(".side section:not([hidden])", 2);
    ui.tick("作品B");
    ui.see("您沒有「編輯標籤」權限：作品B");
    ui.wait_count(".side section:not([hidden])", 0);
}

impl Ui {
    /// A button on the card with this heading.
    fn card_button(&self, heading: &str, text: &str) -> headless_chrome::Element<'_> {
        self.xpath(&format!(
            "//div[contains(@class,'card')][.//h2[contains(., '{heading}')]]//button[contains(., '{text}')]"
        ))
    }
}

/// Changing one member or user leaves alone what was chosen or typed for
/// another, and a list that could not be read is not shown as empty.
#[test]
fn choices_survive_other_changes() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let [alice, _, carol] = ["alice", "bob", "carol"].map(|name| {
        let user = ui.api(
            "POST",
            "/api/users",
            serde_json::json!({"username": name, "email": "", "password": "some-pass-1"}),
        );
        user["id"].as_i64().expect("user")
    });
    let group = ui.api("POST", "/api/groups", serde_json::json!({"name": "編輯組"}));
    let members = format!("/api/groups/{}/members", group["id"]);
    ui.api("POST", &members, serde_json::json!({"user_id": alice}));

    ui.go("/admin?tab=groups");
    ui.click_text("button", "編輯組");
    let chosen = "document.querySelector('select').selectedOptions[0].textContent";
    let choose = |id: i64| {
        ui.wait_count(&format!("option[value='{id}']"), 1);
        ui.run(&format!(
            "(e => {{ e.value = {id}; e.dispatchEvent(new Event('change', {{ bubbles: true }})) }})(document.querySelector('select'))"
        ));
    };
    ui.xpath("//button[@aria-label='將 alice 移出群組']");
    choose(carol);
    ui.xpath("//button[@aria-label='將 alice 移出群組']")
        .click()
        .unwrap();
    ui.see("尚無成員");
    ui.wait_count(&format!("option[value='{alice}']"), 1);
    assert_eq!(ui.text_of(chosen), "carol");
    ui.click_text("button", "加入");
    ui.xpath("//button[@aria-label='將 carol 移出群組']");
    ui.wait_text(chosen, "— 加入使用者 —");
    let now = ui.api("GET", &members, Value::Null);
    assert_eq!(now.as_array().unwrap().len(), 1, "{now}");
    assert_eq!(now[0]["username"], "carol");

    ui.go("/admin?tab=groups");
    ui.run(
        "window.answer = fetch; window.fetch = r => r.url.endsWith('/members')
           ? Promise.resolve(new Response('', { status: 500 })) : answer(r)",
    );
    ui.click_text("button", "編輯組");
    ui.wait_count(".chips .error", 1);
    ui.wait_count(".chips .hint", 0);

    ui.go("/admin?tab=users");
    ui.xpath("//tr[contains(., 'bob')]//button[normalize-space(.)='重設密碼']")
        .click()
        .unwrap();
    ui.fill("td input[type=password]", "half-typed");
    ui.xpath("//tr[contains(., 'carol')]//button[normalize-space(.)='停用']")
        .click()
        .unwrap();
    ui.xpath("//tr[contains(., 'carol')]//button[normalize-space(.)='啟用']");
    ui.wait_text(
        "document.querySelector('td input[type=password]')?.value ?? 'gone'",
        "half-typed",
    );
}

/// A scan that ends leaves the open settings alone; closing them drops what
/// was typed.
#[test]
fn storage_settings_survive_a_scan() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let root = server.library.to_str().unwrap();
    for name in ["first", "second"] {
        ui.api(
            "POST",
            "/api/storages",
            serde_json::json!({"name": name, "root_path": root}),
        );
    }

    ui.go("/admin?tab=storages");
    ui.card_button("first", "設定").click().unwrap();
    ui.answer("根目錄", "/half/typed");
    ui.answer("最大深度", "5");
    let typed = "[...document.querySelectorAll('form input:is([placeholder], [type=number])')].map(e => e.value).join()";
    for name in ["second", "first"] {
        ui.card_button(name, "⟳ 掃描").click().unwrap();
        ui.xpath(&format!(
            "//div[contains(@class,'card')][.//h2[contains(., '{name}')]]/p[contains(., '上次完整掃描：2')]"
        ));
        assert_eq!(ui.text_of(typed), "/half/typed,5", "after scanning {name}");
    }
    ui.click_text("button", "取消");
    ui.wait_count("form", 0);
    ui.card_button("first", "設定").click().unwrap();
    ui.wait_text(typed, &format!("{root},"));
    ui.answer("最大深度", "5");
    ui.card_button("first", "儲存").click().unwrap();
    ui.see("深度 ≤ 5");
    ui.wait_count("form", 0);

    // The form for a new one starts empty each time, and its scan is followed.
    ui.click_text("button", "＋ 新增儲存空間");
    ui.answer("名稱", "third");
    ui.answer("根目錄", root);
    ui.click_text("button", "新增並掃描");
    ui.xpath("//h2[contains(., 'third')]");
    ui.wait_count("form", 0);
    ui.click_text("button", "＋ 新增儲存空間");
    ui.wait_text(typed, ",");
    assert_eq!(ui.text_of("document.querySelector('form input').value"), "");
}

/// A share of a NAS is added, looked at and changed, also on a phone. What
/// goes wrong is said in the form, which stays as it is.
#[test]
fn storage_on_a_nas() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    // The server refuses to look for a NAS on its own loopback address.
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    probe.connect("192.0.2.1:9").expect("no network");
    let host = probe.local_addr().unwrap().ip();
    let folder = smb_server::LocalFsBackend::new(&server.library).unwrap();
    let share = smb_server::Share::new("media", folder).user("tags", smb_server::Access::Read);
    let nas = smb_server::SmbServer::builder()
        .listen((host, 0).into())
        .user("tags", "nas-pass")
        .share(share)
        .build()
        .unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let port = runtime.block_on(nas.bind()).unwrap().port();
    runtime.spawn(nas.serve());

    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let phone: Emulation::SetDeviceMetricsOverride = serde_json::from_value(serde_json::json!(
        {"width": 360, "height": 740, "deviceScaleFactor": 1.0, "mobile": true}
    ))
    .unwrap();
    ui.tab.call_method(phone).unwrap();
    ui.go("/admin?tab=storages");
    ui.click_text("button", "＋ 新增儲存空間");
    ui.answer("名稱", "NAS 影片");
    ui.click_text("label", "NAS 的網路分享");
    for (label, value) in [
        ("NAS 的位址", "127.0.0.1"),
        ("連接埠", &port.to_string()),
        ("分享的名稱", "media"),
        ("NAS 的帳號", "tags"),
        ("密碼", "nas-pass"),
    ] {
        ui.answer(label, value);
    }
    ui.click_text("button", "新增並掃描");
    ui.see("不能使用這個位址");
    let fits = "String(document.documentElement.scrollWidth <= innerWidth)";
    assert_eq!(ui.text_of(fits), "true");
    ui.answer("NAS 的位址", &host.to_string());
    ui.click_text("button", "新增並掃描");
    ui.xpath("//h2[contains(., 'NAS 影片')]");
    ui.wait_count("form", 0);
    ui.see(&format!("smb://{host}:{port}/media"));

    // The password is not shown again, and does not have to be typed again.
    ui.card_button("NAS 影片", "設定").click().unwrap();
    let typed =
        "[...document.querySelectorAll('form label.grow > input')].map(e => e.value).join()";
    ui.wait_text(typed, &format!("{host},media,,tags,,"));
    ui.answer("分享裡的資料夾", "作品A");
    ui.card_button("NAS 影片", "儲存").click().unwrap();
    ui.see(&format!("smb://{host}:{port}/media/作品A"));
    ui.click_text("a", "瀏覽");
    ui.see("readme.txt");
}

/// Clearing one missing item keeps the path being typed for another.
#[test]
fn missing_items_keep_input() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let scan = || {
        ui.go("/admin?tab=storages");
        ui.card_button("lib", "⟳ 掃描").click().unwrap();
        ui.see("掃描完成");
    };
    scan();
    for f in ["作品A/角色甲/02.png", "作品B/cover.png"] {
        std::fs::remove_file(server.library.join(f)).unwrap();
    }
    scan();
    ui.go(&format!("/missing?s={}", st["id"]));
    ui.wait_count("td input", 2);
    ui.run(
        "(e => { e.value = '作品A/new.png'; e.dispatchEvent(new Event('input', { bubbles: true })) })(document.querySelectorAll('td input')[1])",
    );
    ui.xpath("//tr[contains(., '02.png')]//button[normalize-space(.)='清除']")
        .click()
        .unwrap();
    ui.wait_count("td input", 1);
    ui.see("共 1 項");
    assert_eq!(
        ui.text_of("document.querySelector('td input').value"),
        "作品A/new.png"
    );

    // A folder goes with what was in it, once it is said how much that is.
    let topic = ui.api(
        "POST",
        "/api/field-types",
        serde_json::json!({"name": "主題"}),
    );
    let value = ui.api(
        "POST",
        "/api/field-values",
        serde_json::json!({"field_type_id": topic["id"], "value": "舊"}),
    );
    ui.api(
        "POST",
        "/api/tags/batch",
        serde_json::json!({
            "targets": [{"storage_id": st["id"], "path": "作品A/角色乙/01.png"}],
            "apply": [{"field_type_id": topic["id"], "field_value_id": value["id"]}],
        }),
    );
    std::fs::remove_dir_all(server.library.join("作品A")).unwrap();
    scan();
    ui.go(&format!("/missing?s={}", st["id"]));
    ui.see("共 7 項");
    let row = "//tr[contains(., '作品A/') and contains(., '裡面的項目有標籤')][1]";
    ui.xpath(&format!("{row}//button[normalize-space(.)='清除']"))
        .click()
        .unwrap();
    ui.see("裡面的 5 項紀錄會一起清除");
    ui.see("共 7 項");
    ui.click_text("button", "確定清除");
    ui.see("已清除 6 筆紀錄");
    ui.see("共 1 項");
    ui.see("作品B/cover.png");
}

/// A rule stays behind when its folder is renamed on disk, and the page of the
/// missing items says so. Who may not mend that is not offered to.
#[test]
fn rules_left_behind() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let bob = ui.api(
        "POST",
        "/api/users",
        serde_json::json!({"username": "bob", "password": "bob-pass-1"}),
    );
    for (kind, path, deny) in [
        ("storage", None, false),
        ("file", Some("作品B/"), true),
        ("file", Some("作品A/角色甲/"), false),
    ] {
        ui.api(
            "POST",
            "/api/permissions",
            serde_json::json!({"principal_type": "user", "principal_id": bob["id"],
                "resource_type": kind, "resource_id": st["id"], "storage_id": st["id"], "path": path,
                "grant": {"read": true}, "is_deny": deny}),
        );
    }
    let scan = || {
        ui.go("/admin?tab=storages");
        ui.card_button("lib", "⟳ 掃描").click().unwrap();
        ui.see("掃描完成");
    };
    scan();
    for (from, to) in [("作品B", "作品C"), ("作品A/角色甲", "作品A/角色丙")] {
        std::fs::rename(server.library.join(from), server.library.join(to)).unwrap();
    }
    scan();
    ui.go("/admin?tab=perms");
    ui.see("檢查有效權限");
    let path = "input[aria-label=路徑]";
    ui.wait_count(&format!("{path}:disabled"), 1);
    ui.run("(s => { s.value = s.options[1].value; s.dispatchEvent(new Event('change', { bubbles: true })) })(document.querySelector('select[aria-label=範圍]'))");
    ui.wait_count(&format!("{path}:enabled"), 1);
    let missing = format!("/missing?s={}", st["id"]);
    ui.go(&missing);
    ui.see("1 條權限，尚未用在新位置");
    ui.see("按「對應」把它們接到新位置");
    assert!(ui.count("td.actions button") > 0);
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));

    ui.go("/browser");
    ui.fill("input[autocomplete=username]", "bob");
    ui.fill("input[autocomplete=current-password]", "bob-pass-1");
    ui.click_text("button", "登入");
    ui.xpath("//nav//a[contains(., 'bob')]");
    ui.go(&missing);
    ui.see("請聯絡管理員");
    ui.see("作品A/角色甲/");
    assert_eq!(ui.count("td.actions, .page button"), 0);
    ui.api("POST", "/api/auth/logout", serde_json::json!({}));

    ui.go("/browser");
    ui.fill("input[autocomplete=username]", "bob");
    ui.fill("input[autocomplete=current-password]", "wrong");
    for _ in 0..6 {
        ui.click_text("button", "登入");
        std::thread::sleep(Duration::from_millis(700));
    }
    ui.see("已暫時鎖定");
}

/// Pictures of a folder that was left are no longer loaded: the next one would
/// wait for them.
#[test]
fn a_left_folder_loads_no_more() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let folder = "%E4%BD%9C%E5%93%81A%2F%E8%A7%92%E8%89%B2%E7%94%B2%2F"; // 作品A/角色甲/
    ui.go(&format!("/browser?s={}&p={folder}", st["id"]));
    ui.wait_count(".row-item img[src]", 2);
    ui.run("window.left = document.querySelector('.row-item img')");
    ui.click_text("button", "根目錄");
    ui.see("作品B");
    let left = "`${window.left.isConnected} ${window.left.hasAttribute('src')}`";
    assert_eq!(ui.text_of(left), "false false");
}

/// The device list follows a password change, and a tag is not offered for
/// deletion before it is known what that would remove.
#[test]
fn devices_after_password_change_and_unknown_impact() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.go("/");
    ui.wait_count("input[autocomplete=username][autocapitalize=none]", 1);
    ui.login();
    ui.api(
        "POST",
        "/api/auth/login",
        serde_json::json!({"username": "admin", "password": ADMIN_PASS}),
    );
    ui.go("/account");
    ui.wait_count("tbody tr", 2);
    ui.answer("目前密碼", ADMIN_PASS);
    ui.answer("新密碼", "e2e-admin-pass-2");
    ui.answer("再輸入一次", "e2e-admin-pass-2");
    ui.click_text("button", "更新密碼");
    ui.wait_count("tbody tr", 1);
    ui.see("目前這台");

    let ft = ui.api(
        "POST",
        "/api/field-types",
        serde_json::json!({"name": "角色", "allow_multi": true}),
    );
    ui.api(
        "POST",
        "/api/field-values",
        serde_json::json!({"field_type_id": ft["id"], "value": "陳"}),
    );
    ui.go(&format!("/tags?ft={}", ft["id"]));
    ui.run(
        "window.answer = fetch; window.fetch = r => r.url.includes('dry_run')
           ? Promise.resolve(new Response('', { status: 500 })) : answer(r)",
    );
    let delete = || {
        ui.xpath("//button[@aria-label='刪除：陳']")
            .click()
            .unwrap();
    };
    delete();
    ui.wait_count(".node-action .error", 1);
    ui.wait_count(".node-action .btn.danger", 0);
    delete();
    ui.run("window.fetch = answer");
    delete();
    ui.see("將刪除 1 個值");
    ui.click_text("button", "確定刪除");
    ui.wait_count(".tree-row", 0);
}

/// The address is that of the page shown, also when a link leads where "back"
/// had led before: closing a preview there stays there.
#[test]
fn address_after_back_and_forward() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let at = |place: &str, title: &str| {
        ui.wait_text(
            "decodeURIComponent(location.pathname + location.search)",
            place,
        );
        ui.wait_text("document.title", &format!("{title} · FileTag"));
    };
    ui.go("/browser");
    ui.open("作品A");
    at("/browser?s=1&p=作品A/", "作品A");
    ui.open("角色甲");
    at("/browser?s=1&p=作品A/角色甲/", "角色甲");
    ui.run("history.back()");
    at("/browser?s=1&p=作品A/", "作品A");
    ui.run("history.forward()");
    at("/browser?s=1&p=作品A/角色甲/", "角色甲");
    ui.xpath("//nav[@class='crumbs']//button[.='作品A']")
        .click()
        .unwrap();
    at("/browser?s=1&p=作品A/", "作品A");
    ui.row_button("readme.txt", "預覽").click().unwrap();
    ui.see("<b>not html</b>");
    ui.tab.press_key("Escape").unwrap();
    ui.wait_count(".drawer", 0);
    ui.wait_text("history.state ?? ''", "");
    at("/browser?s=1&p=作品A/", "作品A");
    ui.run("history.back()");
    at("/browser?s=1&p=作品A/角色甲/", "角色甲");

    // Between pages as well.
    ui.nav("/tags");
    ui.nav("/account");
    at("/account", "我的帳號");
    ui.run("history.back()");
    at("/tags", "分類管理");
    ui.run("history.forward()");
    at("/account", "我的帳號");
    ui.nav("/tags");
    at("/tags", "分類管理");
}

/// The value chosen to merge into stays chosen when others are added, and the
/// form for a new field opens more than once.
#[test]
fn merging_into_the_value_shown() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let ft = ui.field("角色", &["b", "c", "m"]);
    ui.go(&format!("/tags?ft={ft}"));
    ui.xpath("//button[@aria-label='合併到…：c']")
        .click()
        .unwrap();
    let tree = ui.api("GET", &format!("/api/field-types/{ft}/tree"), Value::Null);
    let m = tree.as_array().unwrap().iter().find(|v| v["value"] == "m");
    ui.wait_count(".node-action option", 3);
    ui.select(".node-action select", m.unwrap()["id"].as_i64().unwrap());
    let chosen = "document.querySelector('.node-action select').selectedOptions[0].textContent";
    ui.wait_text(chosen, "m");
    for (i, added) in ["a", "d", "z"].into_iter().enumerate() {
        ui.fill("input[placeholder^='新增最上層']", added);
        ui.xpath("//button[.='新增']").click().unwrap();
        ui.wait_count(".node-action option", 4 + i);
        assert_eq!(ui.text_of(chosen), "m", "after adding {added}");
    }
    ui.xpath("//button[.='合併']").click().unwrap();
    ui.see("已合併");
    ui.xpath("//div[contains(@class,'tree-row')][.//span[.='m']][.//span[.='別名 1']]");

    for _ in 0..2 {
        ui.wait_count(".tags-side form", 0);
        ui.click_text("button", "＋ 新增");
        ui.wait_text("document.activeElement.placeholder", "欄位名稱（如：角色）");
        ui.click_text("button", "取消");
        ui.wait_text("document.activeElement.textContent", "＋ 新增");
    }
}

/// "Back" leads to as many results as were loaded and to the place among them;
/// another search starts at the top.
#[test]
fn back_to_the_same_results() {
    let Some(server) = start_server() else { return };
    let folders: Vec<String> = (0..150).map(|i| format!("Many/d{i:03}/")).collect();
    for f in &folders {
        std::fs::create_dir_all(server.library.join(f)).unwrap();
    }
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let ft = ui.field("角色", &["a", "b"]);
    let targets: Vec<_> = (folders.iter())
        .map(|f| serde_json::json!({"storage_id": st["id"], "path": f}))
        .collect();
    let apply = [1, 2].map(|v| serde_json::json!({"field_type_id": ft, "field_value_id": v}));
    ui.api(
        "POST",
        "/api/tags/batch",
        serde_json::json!({"targets": targets, "apply": apply}),
    );

    let phone: Emulation::SetDeviceMetricsOverride = serde_json::from_value(serde_json::json!(
        {"width": 390, "height": 844, "deviceScaleFactor": 1.0, "mobile": true}
    ))
    .unwrap();
    // On a phone the page scrolls as a whole.
    for scrolls in [".results", ".search"] {
        if scrolls == ".search" {
            ui.tab.call_method(phone.clone()).unwrap();
        }
        let top = format!("String(document.querySelector('{scrolls}').scrollTop)");
        let scroll = |y: u32| {
            ui.run(&format!(
                "document.querySelector('{scrolls}').scrollTop = {y}"
            ));
            ui.wait_text(&top, &y.to_string());
            // The page hears of it with the next frame.
            std::thread::sleep(Duration::from_millis(100));
        };
        ui.go(&format!(
            "/search?filters[0][field_type_id]={ft}&filters[0][field_value_id]=1"
        ));
        ui.wait_count(".result", 60);
        ui.click_text("button", "載入更多");
        ui.wait_count(".result", 120);
        scroll(4000);
        ui.run("document.querySelectorAll('.card-name')[100].click()");
        ui.see("此資料夾是空的");
        ui.run("history.back()");
        ui.wait_count(".result", 120);
        ui.wait_text(&top, "4000");
        ui.see("120 項以上");

        // From one search to the next.
        ui.run("document.querySelector('.result .chip-link[href*=\"value_id%5D=2\"]').click()");
        ui.wait_count(".result", 60);
        ui.wait_text(&top, "0");
        ui.run("history.back()");
        ui.wait_count(".result", 120);
        ui.wait_text(&top, "4000");
    }
}

/// What a click takes away hands the focus to its neighbour, and a file that
/// is gone from the disk does not stay selected.
#[test]
fn the_focus_moves_on() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    ui.field("角色", &["a", "b"]);
    for name in ["alice", "bob"] {
        ui.api(
            "POST",
            "/api/users",
            serde_json::json!({"username": name, "password": "some-pass-1"}),
        );
    }
    let press = |button: &str| {
        ui.xpath(button).focus().unwrap();
        ui.tab.press_key("Enter").unwrap();
    };

    // Tags.
    ui.go("/browser");
    press("//button[@aria-label='作品A 的標籤']");
    for (n, tag) in ["a", "b"].into_iter().enumerate() {
        ui.fill(".side input[type=search]", tag);
        press(&format!(
            "//ul[@class='pick-list']//button[contains(., '{tag}')]"
        ));
        ui.wait_count(".side .chip-x", n + 1);
        ui.wait_text("document.activeElement.type", "search");
    }
    press("//aside//button[@aria-label='移除 b']");
    ui.wait_count(".side .chip-x", 1);
    ui.wait_text("document.activeElement.ariaLabel", "移除 a");
    ui.tab.press_key("Enter").unwrap();
    ui.wait_text("document.activeElement.ariaLabel", "項目的標籤");

    // Two are selected, and one of them goes.
    ui.tick("作品A");
    ui.tick("作品B");
    ui.see("已選 2 項");
    std::fs::remove_dir_all(server.library.join("作品B")).unwrap();
    for (tag, answer) in [("a", "找不到該路徑"), ("b", "已為 1 個項目套用「b」")] {
        ui.fill(".side input[type=search]", tag);
        press(&format!(
            "//ul[@class='pick-list']//button[contains(., '{tag}')]"
        ));
        ui.see(answer);
        ui.wait_text(
            "document.querySelector('.side h2').textContent",
            "已選 1 項",
        );
    }

    // Conditions.
    ui.go("/search");
    press("//button[contains(@class, 'facet-item')]");
    ui.wait_count(".filter", 1);
    ui.wait_text("document.activeElement.textContent", "縮小範圍");

    // Users.
    ui.go("/admin?tab=users");
    let row = "document.activeElement.textContent
        + ' ' + document.activeElement.closest('tr')?.querySelector('b').textContent";
    let of_bob = |text: &str| format!("//tr[contains(., 'bob')]//button[.='{text}']");
    press(&of_bob("刪除"));
    ui.wait_text(row, "取消 bob");
    ui.tab.press_key("Enter").unwrap();
    ui.wait_text(row, "刪除 bob");
    press(&of_bob("刪除"));
    press(&of_bob("確定刪除"));
    ui.wait_count("tbody tr", 2);
    ui.wait_text(row, "重設密碼 alice");
}

impl Ui {
    /// From now on, answers to requests that match take a second and a half.
    fn slow(&self, requests: &str) {
        self.run(&format!(
            "window.answer ??= fetch;
             window.fetch = r => {requests}.test(r.method + ' ' + r.url)
                 ? new Promise(done => setTimeout(done, 1500)).then(() => answer(r)) : answer(r)"
        ));
    }
}

/// An answer that comes late says nothing about what is asked by then, and does
/// nothing to a page that is gone.
#[test]
fn late_answers() {
    let Some(server) = start_server() else { return };
    for i in 0..300 {
        std::fs::create_dir_all(server.library.join(format!("Many/d{i:03}"))).unwrap();
    }
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    ui.api(
        "POST",
        "/api/users",
        serde_json::json!({"username": "alice", "password": "some-pass-1"}),
    );
    let ft = ui.field("角色", &["b", "c"]);
    let apply = serde_json::json!([{"field_type_id": ft, "field_value_id": 1}]);
    let targets: Vec<_> = (0..60)
        .map(|i| serde_json::json!({"storage_id": st["id"], "path": format!("Many/d{i:03}/")}))
        .collect();
    ui.api(
        "POST",
        "/api/tags/batch",
        serde_json::json!({"targets": targets, "apply": apply}),
    );
    let late = || std::thread::sleep(Duration::from_millis(1700));

    // Another user's rights.
    ui.go("/admin?tab=perms");
    let of_user = |id: i64| {
        ui.wait_count(
            &format!("select[aria-label=使用者] option[value='{id}']"),
            1,
        );
        ui.select("select[aria-label=使用者]", id);
    };
    ui.slow("/user_id=1/");
    of_user(1);
    ui.xpath("//button[.='檢查']").click().unwrap();
    of_user(2);
    late();
    assert_eq!(ui.count("form .badge"), 0, "the answer about admin");
    ui.xpath("//button[.='檢查']").click().unwrap();
    ui.wait_count("form .badge.deny", 6);

    // The form of another line, and the next of several names.
    ui.go(&format!("/tags?ft={ft}"));
    ui.slow("/PUT|POST/");
    ui.xpath("//button[@aria-label='重新命名：b']")
        .click()
        .unwrap();
    ui.fill(".node-action input", "bx");
    ui.click_text("button", "確定");
    ui.xpath("//button[@aria-label='新增子值：c']")
        .click()
        .unwrap();
    ui.fill(".node-action input", "c1");
    ui.see("bx");
    let typed = "document.querySelector('.node-action input')?.value ?? 'closed'";
    ui.wait_text(typed, "c1");
    ui.click_text("button", "確定");
    ui.fill(".node-action input", "c2");
    ui.wait_count(".tree-row", 3);
    ui.wait_text(typed, "c2");

    // Pages that are gone.
    let failures = "(window.failures ?? ['none are recorded']).join()";
    let record = || {
        ui.run("window.failures = []; addEventListener('error', e => failures.push(e.message))");
    };
    ui.go("/browser?s=1&p=Many/");
    ui.wait_count(".row-item", 300);
    record();
    ui.row_button("d000", "標籤").click().unwrap();
    ui.select(".side select", ft);
    ui.fill(".side input[type=search]", "new");
    ui.xpath("//button[contains(., '＋ 在「角色」新增「new」')]");
    ui.slow("/POST/");
    ui.run("document.querySelector('.pick-item.create').click()");
    ui.nav("/tags");
    late();
    assert_eq!(ui.text_of(failures), "", "after adding a value");

    let search = format!("/search?filters[0][field_type_id]={ft}&filters[0][field_value_id]=1");
    for (page, list, shown) in [
        ("/browser?s=1&p=Many/", ".listing", ".row-item"),
        (&search, ".results", ".result"),
    ] {
        ui.go(page);
        ui.wait_count(shown, if shown == ".result" { 60 } else { 300 });
        record();
        ui.run(&format!("document.querySelector('{list}').scrollTop = 500"));
        std::thread::sleep(Duration::from_millis(100));
        ui.nav("/account");
        ui.see("變更密碼");
        // Drawing is slow, and the next click comes before.
        ui.run(
            "window.draw ??= requestAnimationFrame;
             window.requestAnimationFrame = f => setTimeout(() => draw(f), 700);
             history.back()",
        );
        ui.wait_count(shown, if shown == ".result" { 60 } else { 300 });
        ui.nav("/account");
        ui.see("變更密碼");
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(ui.text_of(failures), "", "after leaving {page}");
    }
}

/// What is chosen while an answer is on its way stays chosen, and what was
/// asked for is done to what was chosen then.
#[test]
fn choices_made_before_the_answer() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let lib = serde_json::json!({"name": "lib", "root_path": server.library});
    let st = ui.api("POST", "/api/storages", lib)["id"].clone();
    let user = serde_json::json!({"username": "alice", "password": "some-pass-1"});
    ui.api("POST", "/api/users", user);
    for name in ["甲組", "乙組"] {
        ui.api("POST", "/api/groups", serde_json::json!({ "name": name }));
    }
    let ft = ui.field("角色", &["b"]);
    let late = || std::thread::sleep(Duration::from_millis(1700));

    // A new value goes to the items that were selected when it was added.
    ui.go("/browser");
    ui.tick("作品A");
    ui.select(".side select", ft);
    ui.fill(".side input[type=search]", "new");
    ui.xpath("//button[contains(., '＋ 在「角色」新增「new」')]");
    ui.slow("/POST .*field-values/");
    ui.run("document.querySelector('.pick-item.create').click()");
    ui.tick("作品B");
    ui.tick("作品A");
    ui.see("已選 1 項");
    ui.see("已為 1 個項目套用「new」");
    let tags = |path: &str| {
        let url = format!("/api/storages/{st}/tags?path={path}");
        ui.api("GET", &url, Value::Null).to_string()
    };
    assert!(tags("作品A").contains("new"), "{}", tags("作品A"));
    assert!(!tags("作品B").contains("new"), "{}", tags("作品B"));

    // A new group, and a new field, while looking at another one.
    let active =
        "document.querySelector('.field-item.active')?.innerText.trim().split('\\n')[0] ?? ''";
    ui.go("/admin?tab=groups");
    ui.wait_count(".field-item", 2);
    ui.slow("/POST/");
    ui.fill("input[placeholder='新群組名稱']", "丙組");
    ui.click_text("button", "新增");
    ui.click_text("button", "乙組");
    ui.wait_count(".field-item", 3);
    late();
    ui.wait_text(active, "乙組");

    ui.go("/tags");
    ui.wait_count(".field-item", 1);
    let add_field = |name: &str| {
        ui.click_text("button", "＋ 新增");
        ui.fill("input[aria-label=欄位名稱]", name);
        ui.click_text("button", "建立");
    };
    // Two in a row: the list with the first alone arrives last.
    ui.run(
        "window.answer ??= fetch; let first = true;
         window.fetch = async r => {
             const a = await answer(r);
             if (r.url.endsWith('/field-types') && r.method === 'GET' && first) {
                 first = false;
                 await new Promise(done => window.release = done);
             }
             return a;
         }",
    );
    for (name, n) in [("作品", 1), ("場景", 3)] {
        add_field(name);
        ui.wait_count(".tags-side form", 0);
        ui.wait_count(".field-item", n);
    }
    ui.run("release()");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(ui.count(".field-item"), 3);
    ui.slow("/POST/");
    add_field("畫師");
    ui.click_text("button", "角色");
    ui.wait_count(".field-item", 4);
    late();
    ui.wait_text(active, "角色");

    // A password that was reset closes only its own question.
    ui.go("/admin?tab=users");
    let of_alice = |button: &str| {
        let css = format!("//tr[contains(., 'alice')]//button[.='{button}']");
        ui.xpath(&css).click().unwrap();
    };
    ui.slow("/PUT/");
    of_alice("重設密碼");
    ui.fill("td.actions input", "other-pass-1");
    of_alice("確定");
    of_alice("取消");
    of_alice("刪除");
    ui.see("已重設密碼");
    late();
    ui.see("刪除後無法復原");
}

impl Ui {
    /// From now on, requests that match fail; none do if this never matches.
    fn fail(&self, requests: &str) {
        self.run(&format!(
            "window.answer ??= fetch;
             window.fetch = r => {requests}.test(r.method + ' ' + r.url)
                 ? Promise.resolve(new Response('', {{ status: 500 }})) : answer(r)"
        ));
    }

    fn click(&self, xpath: &str) {
        self.xpath(xpath).click().unwrap();
    }
}

const NONE: &str = "/^$/";

/// A storage whose disk hangs says so, and is shown once that is over.
#[test]
fn a_disk_that_hangs() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    ui.go("/browser");
    ui.see("作品B");
    let error = serde_json::json!({"error": filetag_shared::NOT_ANSWERING}).to_string();
    ui.run(&format!(
        "window.answer = fetch;
         window.fetch = r => r.url.includes('/api/files')
             ? Promise.resolve(new Response('{error}', {{ status: 503 }})) : answer(r)"
    ));
    ui.open("作品A");
    ui.see("這個儲存空間的磁碟沒有回應");
    ui.run("window.fetch = answer");
    ui.click_text("button", "重試");
    ui.see("角色甲");
}

/// What was in a folder is there as soon as the folder is relinked, though no
/// scan has been at its new place; and a name may begin with a space.
#[test]
fn relinked_items_are_there() {
    let Some(server) = start_server() else { return };
    let lib = &server.library;
    std::fs::create_dir_all(lib.join("W/Alb")).unwrap();
    std::fs::create_dir(lib.join("V")).unwrap();
    for i in 0..300 {
        std::fs::write(lib.join(format!("W/Alb/p{i}.txt")), b"x").unwrap();
    }
    std::fs::write(lib.join("only.txt"), b"one of its kind").unwrap();
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": lib}),
    );
    let sid = st["id"].as_i64().expect("storage");
    let scan = |path: &str| {
        let url = format!("/api/storages/{sid}");
        let body = serde_json::json!({ "path": path });
        ui.api("POST", &format!("{url}/scan"), body);
        while ui.api("GET", &format!("{url}/status"), Value::Null)["state"] == "scanning" {
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    scan("");
    std::fs::rename(lib.join("W/Alb"), lib.join("V/Album")).unwrap();
    scan("W/");
    ui.go(&format!("/missing?s={sid}"));
    ui.see("共 301 項");
    ui.fill("td input", "V/Album/");
    ui.click("//tr[contains(., 'W/Alb/')][1]//button[.='對應']");
    ui.see("已對應到 V/Album/（301 筆紀錄）");
    ui.see("沒有遺失的項目");

    std::fs::create_dir(lib.join(" new")).unwrap();
    std::fs::rename(lib.join("only.txt"), lib.join(" new/only.txt")).unwrap();
    scan("");
    ui.go(&format!("/missing?s={sid}"));
    ui.see("可能搬到 new/only.txt");
    ui.click("//button[.='對應']");
    ui.see("沒有遺失的項目");
}

/// A request that gets lost does not end the scan, nor is every reason why
/// there is no scan the same.
#[test]
fn a_scan_is_followed_to_its_end() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    ui.go("/admin?tab=storages");
    // What the server says is going on, one after the other; then the truth.
    let states = |list: &str| {
        ui.run(&format!(
            "window.answer ??= fetch; window.states = [{list}];
             window.fetch = r => {{
                 if (!r.url.endsWith('/status') || !states.length) return answer(r);
                 const state = states.shift();
                 return state ? Promise.resolve(Response.json({{ state, processed: 7 }}))
                     : Promise.reject(new TypeError());
             }}"
        ));
    };
    states("'scanning', null, 'scanning'");
    ui.card_button("lib", "⟳ 掃描").click().unwrap();
    ui.see("掃描完成");
    assert_eq!(ui.text_of("String(states.length)"), "0");
    states("'scanning', null, 'idle'");
    ui.card_button("lib", "⟳ 掃描").click().unwrap();
    ui.see("掃描中斷了");
    ui.card_button("lib", "⟳ 掃描");

    std::fs::rename(&server.library, server.library.with_extension("away")).unwrap();
    ui.card_button("lib", "⟳ 掃描").click().unwrap();
    ui.see("找不到這個儲存空間的根目錄");
}

/// Lists that are cut say so, and those that could not be read do not look
/// empty.
#[test]
fn cut_and_unread_lists_say_so() {
    let Some(server) = start_server() else { return };
    std::fs::create_dir_all(server.library.join("Many")).unwrap();
    for i in 0..5000 {
        std::fs::write(server.library.join(format!("Many/{i}")), b"").unwrap();
    }
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let names: Vec<String> = (1..=31).map(|i| format!("Chapter {i:02}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let ft = ui.field("章節", &names);

    ui.go("/browser");
    ui.row_button("Many", "標籤").click().unwrap();
    let more = "還有更多，請輸入更完整的關鍵字";
    let looks = |field: &str| {
        ui.fill(field, "chapter");
        ui.wait_count(".pick-item", 30);
        ui.see(more);
        ui.fill(field, "chapter 0");
        ui.wait_count(".pick-item", 9);
        assert!(!ui.text_of("document.body.innerText").contains(more));
    };
    looks(".side input[type=search]");
    ui.go("/search");
    looks("input[aria-label=找標籤]");

    let of_many = serde_json::json!({
        "targets": [{"storage_id": st["id"], "path": "Many/"}],
        "apply": [{"field_type_id": ft, "field_value_id": 1}],
    });
    ui.api("POST", "/api/tags/batch", of_many);
    ui.go("/admin?tab=storages");
    ui.card_button("lib", "⟳ 掃描").click().unwrap();
    ui.see("掃描完成");
    let found = format!("/search?filters[0][field_type_id]={ft}&filters[0][field_value_id]=1");
    ui.go(&format!("{found}&inherit=1"));
    ui.see("只統計前 5000 項");
    ui.go(&found);
    ui.see("1 項");
    ui.wait_count(".facets .hint", 0);

    // Aliases.
    let alias = serde_json::json!({"alias": "第一章"});
    ui.api("POST", "/api/field-values/1/aliases", alias);
    ui.go(&format!("/tags?ft={ft}"));
    ui.fail("/aliases/");
    ui.click("//button[@aria-label='別名：Chapter 01']");
    ui.wait_count(".node-action .error", 1);
    ui.fail(NONE);

    // Storages, in three places.
    let choices = |label: &str| format!("select[aria-label={label}] option");
    ui.fail("/storages$/");
    ui.nav("/search");
    ui.wait_count(".search-side .error", 1);
    ui.wait_count(&choices("儲存空間"), 0);
    ui.fail(NONE);
    ui.click("//span[@class='error']/button[.='重試']");
    ui.wait_count(&choices("儲存空間"), 2);
    ui.wait_count(".search-side .error", 0);
    ui.go("/admin?tab=users");
    ui.fail("/storages$/");
    ui.run("document.querySelector(\".tabs a[href$='perms']\").click()");
    ui.wait_count("form .error", 2);
    ui.fail(NONE);
    ui.click("//span[@class='error']/button[.='重試']");
    ui.wait_count("form .error", 0);
    ui.wait_count(&choices("儲存空間"), 2);
    ui.wait_count(&choices("範圍"), 2);
}

/// The audit log says in words what is gone for good.
#[test]
fn the_audit_log_in_words() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let sid = st["id"].as_i64().expect("storage");
    let ids = ui.field("角色", &["甲", "乙"]);
    assert_eq!(ids, 1);
    let into = serde_json::json!({"target_id": 2});
    ui.api("POST", "/api/field-values/1/merge", into);
    let eve = serde_json::json!({"username": "eve", "password": "some-pass-1"});
    let eve = ui.api("POST", "/api/users", eve)["id"].clone();
    let rule = serde_json::json!({"principal_type": "user", "principal_id": eve,
        "grant": {"read": true}, "is_deny": true,
        "resource_type": "file", "storage_id": sid, "path": "作品B/"});
    ui.api("POST", "/api/permissions", rule);
    std::fs::remove_dir_all(server.library.join("作品B")).unwrap();
    ui.go("/admin?tab=storages");
    ui.card_button("lib", "⟳ 掃描").click().unwrap();
    ui.see("掃描完成");
    ui.go(&format!("/missing?s={sid}"));
    ui.click_text("button", "清除");
    ui.click_text("button", "確定清除");
    ui.see("沒有遺失的項目");
    ui.go("/admin?tab=audit");
    ui.see("角色：甲 → 乙");
    ui.see("1 項：作品B/");
    ui.see("連同 1 條權限規則：作品B/：拒絕 eve 讀取");
}

/// Adding a passkey, signing in with it, and removing it, with Chrome's
/// virtual device. Chrome takes `localhost` for secure, 127.0.0.1 has no name.
#[test]
fn signing_in_with_a_passkey() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let mut ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.go("/");
    ui.wait_count("input[autocomplete=username]", 1);
    assert_eq!(ui.count(".login .passkey"), 0, "not at an IP address");
    ui.login();
    ui.go("/account");
    ui.see("目前的網址不能使用 Passkey");
    assert_eq!(ui.count(".passkeys form"), 0);

    ui.base = server.base.replace("127.0.0.1", "localhost");
    let device = ui.device();
    let finger = |right| ui.finger(&device, right);
    let there = |there: bool| {
        ui.tab
            .call_method(WebAuthn::SetAutomaticPresenceSimulation {
                authenticator_id: device.clone(),
                enabled: there,
            })
            .unwrap();
    };

    // None yet: not an error, and the button keeps the keyboard.
    ui.go("/");
    ui.click_text("button", "使用 Passkey 登入");
    ui.see("沒有用 Passkey 登入");
    assert_eq!(ui.count(".error"), 0);
    let focus = "document.activeElement.innerText";
    ui.wait_text(focus, "使用 Passkey 登入");
    ui.login();
    ui.go("/account");
    ui.fill(".passkeys input[type=password]", "wrong-pass-1");
    ui.click_text("button", "新增 Passkey");
    ui.see("目前的密碼不正確");
    ui.fill(".passkeys input[type=password]", ADMIN_PASS);

    // Leaving takes the browser's question back.
    there(false);
    ui.click_text("button", "新增 Passkey");
    ui.see("請依瀏覽器的指示操作");
    ui.nav("/tags");
    ui.see("還沒有欄位");
    there(true);
    ui.nav("/account");
    ui.see("看到不認得的 Passkey");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(ui.count(".passkeys tbody tr"), 0);

    // The wrong finger is no error either.
    finger(false);
    ui.fill(".passkeys input[type=password]", ADMIN_PASS);
    ui.click_text("button", "新增 Passkey");
    ui.xpath("//button[contains(., '新增 Passkey') and not(@disabled)]");
    assert_eq!(ui.count(".toast-err, .passkeys tbody tr"), 0);
    finger(true);
    ui.fill(".passkeys form label:first-child input", "我的手機");
    ui.click_text("button", "新增 Passkey");
    ui.see("已新增 Passkey");
    ui.wait_count(".passkeys tbody tr", 1);
    ui.see("尚未使用");
    ui.fill(".passkeys input[type=password]", ADMIN_PASS);
    ui.click_text("button", "新增 Passkey");
    ui.see("已經有這個帳號的 Passkey");

    ui.click_text("button", "登出");
    // As if the browser had refused the cookies.
    ui.wait_count(".login .passkey", 1);
    ui.run(
        "window.answer = fetch; window.fetch = r => r.url.includes('/auth/me')
           ? Promise.resolve(new Response('{}', {status: 401})) : answer(r)",
    );
    ui.click_text("button", "使用 Passkey 登入");
    ui.xpath("//*[@role='alert'][contains(., 'https://')]");
    ui.wait_text(focus, "使用 Passkey 登入");
    ui.run("window.fetch = answer");
    ui.click_text("button", "使用 Passkey 登入");
    ui.xpath("//nav//a[contains(., 'admin')]");

    ui.go("/account");
    ui.xpath("//button[@aria-label='重新命名：我的手機']")
        .click()
        .unwrap();
    ui.fill(".passkeys td input", "舊手機");
    ui.click_text("button", "確定");
    ui.xpath("//button[@aria-label='移除：舊手機']")
        .click()
        .unwrap();
    ui.wait_text(focus, "取消");
    ui.click_text("button", "確定移除");
    ui.see("已移除 Passkey");
    ui.wait_count(".passkeys tbody tr", 0);
    ui.wait_text(focus, "Passkey");
    ui.go("/admin?tab=audit");
    ui.see(&format!("我的手機（{}）", ui.base));

    // The device does not know that it was removed.
    ui.click_text("button", "登出");
    ui.click_text("button", "使用 Passkey 登入");
    ui.see("這個 Passkey 無法登入");
}

/// With a code from the terminal, for somebody who knows nothing else.
#[test]
fn a_passkey_with_a_code_from_the_terminal() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let mut ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.go("/passkey");
    ui.see("目前的網址不能使用 Passkey");
    assert_eq!(ui.count("form"), 0);

    ui.base = server.base.replace("127.0.0.1", "localhost");
    let device = ui.device();
    let start = format!("{}/passkey", ui.base);
    let new_code = || {
        let recover = Command::new(server_bin())
            .args(["recover-admin", "admin", &ui.base])
            .env_remove("DATABASE_URL")
            .env("DATA_DIR", server._dir.path().join("data"))
            .env("APP_KEYFILE", server._dir.path().join("keys/master.key"))
            .output()
            .unwrap();
        let said = String::from_utf8(recover.stdout).unwrap();
        let link = said.lines().find(|l| l.trim().starts_with(&start));
        let link = link.expect("a link").trim();
        link.split_once('#').unwrap().1.to_string()
    };
    let code = new_code();

    // The code moves from the address bar into the field, and stays there after
    // another one that was wrong. Nothing is sent by itself.
    ui.go("/passkey#0123");
    let shown = "location.href + ' ' + document.querySelector('input').value";
    ui.wait_text(shown, &format!("{start} 0123"));
    ui.click_text("button", "繼續");
    ui.see("這個代碼無效");
    ui.wait_text("document.activeElement.tagName", "INPUT");
    ui.run(&format!("location.hash = '{code}'"));
    ui.wait_text(shown, &format!("{start} {code}"));
    // The answer comes after another link was opened: it is not about that one.
    ui.slow("/code.start/");
    ui.click_text("button", "繼續");
    ui.wait_count("button:disabled", 1);
    ui.run("location.hash = '4567'");
    ui.wait_text(shown, &format!("{start} 4567"));
    ui.wait_count("button:enabled", 1);
    assert_eq!(ui.count("#what"), 0);
    ui.run(&format!("window.fetch = answer; location.hash = '{code}'"));
    ui.wait_text(shown, &format!("{start} {code}"));
    ui.click_text("button", "繼續");
    ui.see("admin 原有的 Passkey 會全部移除");
    ui.wait_text("document.activeElement.maxLength + ''", "200");

    ui.finger(&device, false);
    ui.click_text("button", "建立 Passkey");
    ui.see("代碼還可以用");
    ui.finger(&device, true);
    ui.fill(".login input", "新手機");
    ui.click_text("button", "建立 Passkey");
    ui.xpath("//nav//a[contains(., 'admin')]");
    ui.go("/account");
    ui.wait_count(".passkeys tbody tr", 1);
    ui.see("新手機");
    ui.go("/admin?tab=audit");
    ui.see("以一次性代碼建立 Passkey");
    ui.see(&format!("新手機（{}）", ui.base));

    // Used up; and the page is there for those signed in, too.
    ui.go("/passkey");
    ui.fill(".login input", &code);
    ui.click_text("button", "繼續");
    ui.see("這個代碼無效");
    ui.go("/account");
    ui.click_text("button", "登出");
    ui.click_text("button", "使用 Passkey 登入");
    ui.xpath("//nav//a[contains(., 'admin')]");

    // As if the browser had refused the cookies. The code is used, and making
    // another passkey would replace the new one on the device: not offered.
    ui.go("/passkey");
    ui.fill(".login input", &new_code());
    ui.click_text("button", "繼續");
    ui.see("admin 原有的 Passkey 會全部移除");
    ui.run(
        "window.answer = fetch; window.fetch = r => r.url.includes('/auth/me')
           ? Promise.resolve(new Response('{}', {status: 401})) : answer(r)",
    );
    ui.click_text("button", "建立 Passkey");
    ui.xpath("//*[@role='alert'][contains(., 'https://')]");
    ui.see("Passkey 已經建立");
    assert_eq!(ui.count("#what"), 0);
    ui.wait_text(shown, &format!("{start} "));
    ui.go("/account");
    ui.click_text("button", "登出");
    ui.click_text("button", "使用 Passkey 登入");
    ui.xpath("//nav//a[contains(., 'admin')]");
}

/// From one administrator to another, and to oneself for a second device.
#[test]
fn one_time_codes_from_the_page() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let mut ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.go("/");
    ui.login();
    ui.go("/admin");
    ui.xpath(
        "//section[contains(., '目前的網址不能使用 Passkey')]//li[contains(., '沒有 Passkey')]",
    );
    let buttons = ".admin-passkeys li button";
    assert_eq!(ui.count(buttons), 0);

    ui.base = server.base.replace("127.0.0.1", "localhost");
    let device = ui.device();
    ui.go("/");
    ui.login();
    let user = serde_json::json!({"username": "ann", "password": "password-1"});
    let ann = ui.api("POST", "/api/users", user)["id"].clone();
    let rule = serde_json::json!({"principal_type": "user", "principal_id": ann,
        "resource_type": "system", "grant": {"admin": true}});
    ui.api("POST", "/api/permissions", rule);
    ui.go("/admin");
    ui.see("請先到「我的帳號」新增這個網址的 Passkey");
    assert_eq!(ui.count(buttons), 0);
    ui.click_text("a", "「我的帳號」");
    ui.fill(".passkeys input[type=password]", ADMIN_PASS);
    ui.fill(".passkeys form label:first-child input", "舊手機");
    ui.click_text("button", "新增 Passkey");
    ui.wait_count(".passkeys tbody tr", 1);
    ui.nav("/admin");
    ui.wait_count(buttons, 2);
    ui.see("舊手機");

    // Nobody else is asked who is not sure, and a wrong finger gets nothing.
    let focus = "document.activeElement.innerText";
    ui.click_text("button", "一次性代碼");
    ui.see("就能以 ann 的身分管理本站");
    ui.wait_text(focus, "取消");
    ui.click_text("button", "取消");
    ui.wait_text(focus, "一次性代碼");
    ui.click_text("button", "一次性代碼");
    ui.finger(&device, false);
    ui.click_text("button", "以 Passkey 確認");
    ui.see("沒有發出代碼");
    ui.wait_text(focus, "以 Passkey 確認");
    ui.finger(&device, true);
    ui.click_text("button", "以 Passkey 確認");
    ui.see(&format!("請對方開啟 {}/passkey 輸入", ui.base));
    ui.wait_text("document.activeElement.className", "one-time");
    // What happens to the list does not take the code away.
    ui.fill("input[placeholder=帳號]", "bob");
    ui.fill("input[placeholder^=初始密碼]", "password-1");
    ui.click_text("button", "建立");
    ui.see("已建立 bob");
    ui.wait_count(".table tbody tr", 3);
    assert_eq!(ui.count(".one-time"), 1);
    ui.click_text("button", "關閉");
    ui.wait_text(focus, "一次性代碼");

    ui.click_text("button", "在另一個網址或裝置新增");
    ui.see("原有的 Passkey 會保留");
    ui.click_text("button", "以 Passkey 確認");
    ui.see("請在另一個網址或裝置開啟");
    let code = ui.text_of("document.querySelector('.one-time').innerText");

    // On another device, not signed in.
    ui.click_text("button", "登出");
    ui.wait_count(".login", 1);
    let remove = WebAuthn::RemoveVirtualAuthenticator {
        authenticator_id: device,
    };
    ui.tab.call_method(remove).unwrap();
    ui.device();
    ui.go("/passkey");
    ui.fill(".login input", &code);
    ui.click_text("button", "繼續");
    ui.see("為 admin 再新增一個 Passkey，原有的都保留");
    ui.fill(".login input", "新手機");
    ui.click_text("button", "建立 Passkey");
    ui.xpath("//nav//a[contains(., 'admin')]");
    ui.go("/account");
    ui.wait_count(".passkeys tbody tr", 2);

    // The new one signs in, and signs for a code as well.
    ui.click_text("button", "登出");
    ui.click_text("button", "使用 Passkey 登入");
    ui.xpath("//nav//a[contains(., 'admin')]");
    ui.go("/admin");
    ui.see("新手機");
    ui.click_text("button", "一次性代碼");
    ui.click_text("button", "以 Passkey 確認");
    ui.wait_count(".one-time", 1);
}

/// Administrators sign in only with a passkey: turned on with the button, and a
/// second one made with the first.
#[test]
fn administrators_only_with_a_passkey() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let mut ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.go("/");
    ui.login();
    ui.go("/admin");
    ui.see("要保護管理權限，請啟用兩步驟驗證。");
    ui.base = server.base.replace("127.0.0.1", "localhost");
    let device = ui.device();
    ui.go("/");
    ui.login();
    assert_eq!(ui.count(".wizard"), 0, "not asked for one at localhost");
    let user = serde_json::json!({"username": "ann", "password": "password-1"});
    let ann = ui.api("POST", "/api/users", user)["id"].clone();
    let rule = serde_json::json!({"principal_type": "user", "principal_id": ann,
        "resource_type": "system", "grant": {"admin": true}});
    ui.api("POST", "/api/permissions", rule);
    ui.go("/admin");
    ui.see("要啟用或發出一次性代碼，請先到「我的帳號」");
    ui.see("之後需要您給一次性代碼的管理員：ann。");
    let button = ".turn-on";
    assert_eq!(ui.count(button), 0);
    ui.nav("/account");
    ui.fill(".passkeys input[type=password]", ADMIN_PASS);
    ui.click_text("button", "新增 Passkey");
    ui.wait_count(".passkeys tbody tr", 1);

    let focus = "document.activeElement.innerText";
    ui.nav("/admin");
    ui.finger(&device, false);
    ui.click_text("button", "啟用");
    ui.see("也沒有啟用");
    ui.wait_text(focus, "啟用");
    ui.finger(&device, true);
    ui.click_text("button", "啟用");
    ui.see("已啟用：系統管理員只能用 Passkey 登入");
    ui.wait_count(button, 0);
    ui.wait_text(focus, "系統管理員的 Passkey");

    // The password no longer does; the passkey does.
    ui.click_text("button", "登出");
    ui.see("系統管理員請用 Passkey 登入。");
    ui.fill("input[autocomplete=username]", "admin");
    ui.fill("input[type=password]", ADMIN_PASS);
    ui.click_text("button", "登入");
    ui.see("帳號或密碼錯誤");
    ui.click_text("button", "使用 Passkey 登入");
    ui.xpath("//nav//a[contains(., '管理')]");
    ui.go("/admin?tab=audit");
    ui.see("系統管理員只能用 Passkey 登入");

    // This device has one already: another is used, but only for the new one.
    ui.go("/account");
    ui.see("只有一個 Passkey");
    assert_eq!(ui.count(".passkeys input[type=password]"), 0);
    ui.click_text("button", "以 Passkey 確認");
    ui.see("已確認。");
    ui.wait_text(focus, "建立新的 Passkey");
    ui.click_text("button", "建立新的 Passkey");
    ui.see("已經有這個帳號的 Passkey");
    let remove = WebAuthn::RemoveVirtualAuthenticator {
        authenticator_id: device,
    };
    ui.tab.call_method(remove).unwrap();
    ui.device();
    ui.fill(".passkeys form label:first-child input", "第二個");
    ui.click_text("button", "建立新的 Passkey");
    ui.wait_count(".passkeys tbody tr", 2);
    ui.xpath("//button[contains(., '以 Passkey 確認')]");
    let text = ui.text_of("document.body.innerText");
    assert!(!text.contains("只有一個 Passkey"), "{text}");
    ui.click_text("button", "登出");
    ui.click_text("button", "使用 Passkey 登入");
    ui.xpath("//nav//a[contains(., '管理')]");

    // Signed in before with the password, at the other address.
    ui.base = server.base.clone();
    ui.go("/");
    ui.see("系統管理員要用 Passkey 才能管理。");
    ui.click_text("button", "登出");
    ui.see("這個網址不行");
}

/// A session left open is not enough for important changes: the page asks for
/// the passkey and then sends the same request again.
#[test]
fn important_changes_ask_for_the_passkey() {
    let Some(server) = start_server() else { return };
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.replace("127.0.0.1", "localhost"),
    };
    let device = ui.device();
    ui.go("/");
    ui.login();
    ui.go("/account");
    ui.fill(".passkeys input[type=password]", ADMIN_PASS);
    ui.click_text("button", "新增 Passkey");
    ui.wait_count(".passkeys tbody tr", 1);
    ui.nav("/admin");
    ui.click_text("button", "啟用");
    ui.see("已啟用：系統管理員只能用 Passkey 登入");

    let dialog = ".confirm-passkey[open]";
    let create = |name: &str| {
        ui.fill("input[placeholder=帳號]", name);
        ui.fill("input[placeholder^=初始密碼]", "password-1");
        ui.click_text("button", "建立");
    };
    create("ann");
    ui.see("已建立 ann");
    assert_eq!(ui.count(dialog), 0, "just now");

    server.forget_proofs();
    create("bob");
    ui.see("這項操作需要確認是您本人");
    ui.click_text("dialog//button", "取消");
    ui.see("已取消，沒有做任何變更");
    ui.wait_count(dialog, 0);
    let name = "document.querySelector('input[placeholder=帳號]').value";
    ui.wait_text(name, "bob");
    ui.wait_count(".table tbody tr", 2);

    ui.click_text("button", "建立");
    ui.wait_count(dialog, 1);
    ui.finger(&device, false);
    ui.click_text("dialog//button", "以 Passkey 確認");
    ui.see("沒有完成確認");
    ui.finger(&device, true);
    ui.click_text("dialog//button", "以 Passkey 確認");
    ui.see("已建立 bob");
    ui.wait_count(dialog, 0);
    ui.wait_count(".table tbody tr", 3);
    create("eve");
    ui.see("已建立 eve");
    assert_eq!(ui.count(dialog), 0, "confirmed for a while");
}

impl Server {
    /// As if the passkeys had been proven long ago.
    fn forget_proofs(&self) {
        let db = self._dir.path().join("data/filetag.db");
        let db = rusqlite::Connection::open(db).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        let sql = "UPDATE user_sessions SET passkey_at='2026-01-02 03:04:05'
                   WHERE passkey_at IS NOT NULL";
        assert!(db.execute(sql, []).unwrap() > 0);
    }
}

impl Ui {
    /// Adds a device for passkeys to the browser, in use and unlocked.
    fn device(&self) -> String {
        self.tab
            .call_method(WebAuthn::Enable { enable_ui: None })
            .unwrap();
        let options = serde_json::json!({"options": {"protocol": "ctap2", "transport": "internal",
            "hasResidentKey": true, "hasUserVerification": true, "isUserVerified": true,
            "automaticPresenceSimulation": true}});
        let device: WebAuthn::AddVirtualAuthenticator = serde_json::from_value(options).unwrap();
        self.tab.call_method(device).unwrap().authenticator_id
    }

    /// The right finger for this device from now on, or a wrong one.
    fn finger(&self, device: &str, right: bool) {
        self.tab
            .call_method(WebAuthn::SetUserVerified {
                authenticator_id: device.into(),
                is_user_verified: right,
            })
            .unwrap();
    }

    /// What the open preview shows, and where in the list that is.
    fn wait_preview(&self, name: &str, position: &str) {
        let shown = "['h2', '.drawer-title span'].map(
            css => document.querySelector('.drawer[open] ' + css)?.textContent).join()";
        self.wait_text(shown, &format!("{name},{position}"));
    }

    fn wait_ends(&self, first: bool, last: bool) {
        let ends = "['上一個檔案', '下一個檔案'].map(
            l => document.querySelector(`[aria-label=${l}]`).ariaDisabled).join()";
        self.wait_text(ends, &format!("{first},{last}"));
    }

    /// The list shows this row or card, whose button has the focus.
    fn wait_followed(&self, list: &str, name: &str) {
        let js = format!(
            "(() => {{
                const e = document.activeElement, list = document.querySelector('{list}');
                const [a, b] = [e, list].map(e => e.getBoundingClientRect());
                return a.top >= b.top && a.bottom <= b.bottom && !document.querySelector('.drawer')
                    && e.closest('.row-item, .result')?.querySelector('.name, .card-name').textContent;
            }})() || ''"
        );
        self.wait_text(&js, name);
    }
}

/// From one file to the next without closing the preview, in the order of the
/// list behind it, which goes along.
#[test]
fn previous_and_next() {
    let Some(server) = start_server() else { return };
    let many = server.library.join("Many");
    std::fs::create_dir_all(many.join("folder")).unwrap();
    for i in 0..310 {
        std::fs::write(many.join(format!("f{i:03}.txt")), b"x").unwrap();
    }
    let mix = server.library.join("Mix");
    std::fs::create_dir_all(mix.join("folder")).unwrap();
    for name in ["1.png", "2.png", "3.png", "6.jpg"] {
        std::fs::write(mix.join(name), png()).unwrap();
    }
    std::fs::write(mix.join("folder/7.png"), png()).unwrap();
    let mut big = png();
    big.resize((50 << 20) + 1, 0);
    std::fs::write(mix.join("folder/8.png"), big).unwrap();
    std::fs::write(mix.join("4.mp3"), b"no sound").unwrap();
    std::fs::write(mix.join("5.txt"), "text\n".repeat(200)).unwrap();
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let key = |key: &str| {
        ui.tab.press_key(key).unwrap();
    };
    ui.go("/browser");
    ui.open("Mix");
    ui.row_button("1.png", "預覽").click().unwrap();
    ui.wait_preview("1.png", "1 / 6");
    ui.wait_ends(true, false);
    ui.wait_text(FOCUS, "關閉");
    ui.run("window.steps = history.length");

    // One picture ahead, and only one; it is not fetched again.
    let fetched = "performance.getEntriesByType('resource').map(e => e.name)
        .filter(n => n.includes('/raw')).map(n => n.slice(-5)).join()";
    ui.wait_text(fetched, "1.png,2.png");
    ui.run("window.first = document.querySelector('.pv-media')");
    key("ArrowRight");
    ui.wait_preview("2.png", "2 / 6");
    ui.wait_text(fetched, "1.png,2.png,3.png");
    ui.wait_text("String(first.hasAttribute('src'))", "false");
    key("ArrowLeft");
    ui.wait_preview("1.png", "1 / 6");
    key("ArrowLeft");
    ui.wait_preview("1.png", "1 / 6");
    ui.click_text("button", "›");
    ui.click_text("button", "›");
    ui.wait_preview("3.png", "3 / 6");
    ui.wait_text(FOCUS, "下一個檔案（→）");

    // Players and texts keep the keys, and "back" is still "back".
    let press = |css: &str, init: &str| {
        ui.run(&format!(
            "document.querySelector('{css}').dispatchEvent(new KeyboardEvent('keydown',
                {{ key: 'ArrowRight', bubbles: true, {init} }}))"
        ));
    };
    ui.wait_count(".drawer img:not([hidden])", 1);
    press(".drawer img", "altKey: true");
    press(".drawer img", "repeat: true");
    ui.wait_preview("3.png", "3 / 6");
    press(".drawer img", "");
    ui.wait_preview("4.mp3", "4 / 6");
    ui.xpath("//audio").focus().unwrap();
    key("ArrowRight");
    ui.wait_preview("4.mp3", "4 / 6");
    // What had the focus goes away.
    ui.click_text("button", "›");
    ui.wait_preview("5.txt", "5 / 6");
    ui.wait_count(".pv-text", 1);
    press(".pv-text", "");
    ui.wait_preview("5.txt", "5 / 6");
    ui.xpath("//a[.='下載']").focus().unwrap();
    key("ArrowRight");
    ui.wait_preview("6.jpg", "6 / 6");
    ui.wait_text(FOCUS, "關閉");
    ui.wait_ends(false, true);
    key("ArrowRight");
    ui.wait_preview("6.jpg", "6 / 6");

    // Still one step in the history.
    ui.wait_text("String(history.length === steps)", "true");
    ui.run("history.back()");
    ui.wait_followed(".listing", "6.jpg");
    ui.run("history.forward()");
    ui.wait_preview("6.jpg", "6 / 6");
    key("Escape");
    ui.wait_followed(".listing", "6.jpg");

    // A huge picture is not fetched before it is asked for.
    ui.open("folder");
    ui.row_button("7.png", "預覽").click().unwrap();
    ui.wait_preview("7.png", "1 / 2");
    let asked = "String(performance.getEntriesByType('resource')
        .some(e => e.name.includes('/preview') && e.name.endsWith('8.png')))";
    ui.wait_text(asked, "true");
    std::thread::sleep(Duration::from_millis(300));
    ui.wait_count(".drawer img", 1);
    ui.wait_text(&format!("String({fetched}.includes('8.png'))"), "false");
    key("ArrowRight");
    ui.wait_preview("8.png", "2 / 2");
    ui.wait_text(&format!("String({fetched}.includes('8.png'))"), "true");
    key("Escape");
    ui.wait_followed(".listing", "8.png");
    ui.run("history.go(-2)");
    ui.wait_count(".row-item", 4);

    // As sorted and filtered; also beyond the rows shown.
    ui.open("Many");
    ui.wait_count(".row-item", 300);
    ui.row_button("f298.txt", "預覽").click().unwrap();
    ui.wait_preview("f298.txt", "299 / 310");
    for i in 299..302 {
        key("ArrowRight");
        ui.wait_preview(&format!("f{i}.txt"), &format!("{} / 310", i + 1));
    }
    key("Escape");
    ui.wait_count(".row-item", 311);
    ui.wait_followed(".listing", "f301.txt");
    ui.fill(".list-filter", "5");
    ui.wait_count(".row-item", 58);
    ui.row_button("f015.txt", "預覽").click().unwrap();
    ui.wait_preview("f015.txt", "2 / 58");
    key("ArrowRight");
    ui.wait_preview("f025.txt", "3 / 58");
}

/// The results of a search come in pages: going on loads the next one. On a
/// phone by swiping.
#[test]
fn next_results_and_swiping() {
    let Some(server) = start_server() else { return };
    let many = server.library.join("Many");
    // More than a page of nothing to preview.
    for i in 0..130 {
        std::fs::create_dir_all(many.join(format!("b{i:03}"))).unwrap();
    }
    for name in ["a.txt", "c.txt", "d.txt"] {
        std::fs::write(many.join(name), "text\n".repeat(200)).unwrap();
    }
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    ui.login();
    let st = ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let ft = ui.field("k", &["v"]);
    let folders = (0..130).map(|i| format!("b{i:03}/"));
    let paths = std::iter::once("a.txt".to_string())
        .chain(folders)
        .chain(["c.txt", "d.txt"].map(String::from));
    let targets: Vec<_> = paths
        .map(|p| serde_json::json!({"storage_id": st["id"], "path": format!("Many/{p}")}))
        .collect();
    let apply = serde_json::json!([{"field_type_id": ft, "field_value_id": 1}]);
    ui.api(
        "POST",
        "/api/tags/batch",
        serde_json::json!({"targets": targets, "apply": apply}),
    );
    let phone: Emulation::SetDeviceMetricsOverride = serde_json::from_value(serde_json::json!(
        {"width": 390, "height": 844, "deviceScaleFactor": 1.0, "mobile": true}
    ))
    .unwrap();
    ui.tab.call_method(phone).unwrap();
    let touch = |kind: &str, points: Value| {
        let event: Input::DispatchTouchEvent =
            serde_json::from_value(serde_json::json!({"type": kind, "touchPoints": points}))
                .unwrap();
        ui.tab.call_method(event).unwrap();
    };
    let swipe = |from: (i32, i32), to: (i32, i32)| {
        touch(
            "touchStart",
            serde_json::json!([{"x": from.0, "y": from.1}]),
        );
        touch("touchMove", serde_json::json!([{"x": to.0, "y": to.1}]));
        touch("touchEnd", serde_json::json!([]));
    };

    ui.go(&format!(
        "/search?filters[0][field_type_id]={ft}&filters[0][field_value_id]=1"
    ));
    ui.wait_count(".result", 60);
    ui.click_text("button", "預覽");
    ui.wait_preview("a.txt", "1 / 1+");
    ui.wait_ends(true, false);
    ui.wait_count(".pv-text", 1);
    ui.fail("/search/");
    swipe((300, 400), (100, 410));
    ui.wait_preview("a.txt", "1 / 1+，無法載入更多，請再試一次");
    ui.fail(NONE);
    swipe((300, 400), (100, 410));
    ui.wait_preview("c.txt", "2 / 3");
    ui.wait_count(".pv-text", 1);
    // Not a scroll, two fingers, or a little shake.
    swipe((300, 600), (200, 300));
    swipe((200, 400), (180, 400));
    touch(
        "touchStart",
        serde_json::json!([{"x": 300, "y": 400, "id": 0}]),
    );
    touch(
        "touchStart",
        serde_json::json!([{"x": 300, "y": 400, "id": 0}, {"x": 200, "y": 500, "id": 1}]),
    );
    touch(
        "touchEnd",
        serde_json::json!([{"x": 100, "y": 400, "id": 0}]),
    );
    touch("touchEnd", serde_json::json!([]));
    ui.wait_preview("c.txt", "2 / 3");
    swipe((300, 400), (100, 390));
    ui.wait_preview("d.txt", "3 / 3");
    ui.wait_ends(false, true);
    swipe((300, 400), (100, 400));
    swipe((100, 400), (300, 400));
    ui.wait_preview("c.txt", "2 / 3");
    ui.xpath("//button[@aria-label='關閉']").click().unwrap();
    ui.wait_followed(".search", "c.txt");
}

/// A folder, or what is ticked in it, comes as one file; that there is no
/// place left is said on the page.
#[test]
fn downloading_a_folder() {
    let Some(server) = start_server() else { return };
    // Chrome saves other names than ASCII only in a UTF-8 locale.
    for name in ["Set", "Other"] {
        std::fs::create_dir_all(server.library.join(name).join("角色")).unwrap();
        std::fs::write(server.library.join(name).join("角色/01.png"), png()).unwrap();
    }
    let Some(browser) = browser() else { return };
    let ui = Ui {
        tab: browser.new_tab().unwrap(),
        base: server.base.clone(),
    };
    let saved = tempfile::tempdir().unwrap();
    let to = Page::SetDownloadBehavior {
        behavior: Page::SetDownloadBehaviorBehaviorOption::Allow,
        download_path: saved.path().to_str().map(str::to_string),
    };
    ui.tab.call_method(to).unwrap();
    ui.login();
    ui.api(
        "POST",
        "/api/storages",
        serde_json::json!({"name": "lib", "root_path": server.library}),
    );
    let holds = |file: &str, name: &str| {
        let start = Instant::now();
        let archive = loop {
            if let Ok(archive) = std::fs::read(saved.path().join(file)) {
                break archive;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "no {file}");
            std::thread::sleep(Duration::from_millis(100));
        };
        assert!(archive.starts_with(b"PK"));
        archive.windows(name.len()).any(|w| w == name.as_bytes())
    };
    ui.go("/browser");
    ui.open("Set");
    ui.xpath("//button[normalize-space(.)='角色']");
    ui.click_text("button", "下載資料夾");
    ui.see("開始下載 ZIP");
    assert!(holds("Set.zip", "Set/角色/01.png"));

    ui.click_text("button", "根目錄");
    ui.tick("Other");
    ui.click_text("button", "下載選取");
    assert!(holds("Other.zip", "Other/角色/01.png"));
    assert!(!holds("Other.zip", "Set/"));

    let all = serde_json::json!({"paths": [""]});
    ui.api("POST", "/api/storages/1/zip", all.clone());
    ui.api("POST", "/api/storages/1/zip", all);
    ui.click_text("button", "下載選取");
    ui.see("您已有 2 個 ZIP 下載在進行中");

    // On a phone the button leaves the filter its room.
    let phone: Emulation::SetDeviceMetricsOverride = serde_json::from_value(serde_json::json!(
        {"width": 340, "height": 700, "deviceScaleFactor": 1.0, "mobile": true}
    ))
    .unwrap();
    ui.tab.call_method(phone).unwrap();
    let wide = "String(document.querySelector('.list-filter').offsetWidth > 100)";
    ui.wait_text(wide, "true");
}
