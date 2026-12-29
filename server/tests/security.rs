//! Regressions for account, session and permission weaknesses.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use filetag_server::clock;
use serde_json::json;

async fn new_user(a: &mut Client, name: &str) -> i64 {
    let r = a
        .post(
            "/api/users",
            json!({"username": name, "email": format!("{name}@x.io"), "password": "password-1"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    r.json()["id"].as_i64().unwrap()
}

/// Two tabs (or parallel requests) refresh with the same cookie at once: both
/// must stay signed in, and get the SAME successor so theft is still detected.
#[tokio::test]
async fn concurrent_refresh_keeps_the_session() {
    let env = setup();
    let mut tab1 = admin(&env).await;
    let mut tab2 = Client::new(&env);
    tab2.cookies = tab1.cookies.clone();
    let old = tab1.cookies["ft_refresh"].clone();
    for t in [&mut tab1, &mut tab2] {
        assert_eq!(
            t.post("/api/auth/refresh", json!({})).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(t.get("/api/auth/me").await.status, StatusCode::OK);
    }
    assert_eq!(tab1.cookies["ft_refresh"], tab2.cookies["ft_refresh"]);

    // Long after the rotation, the old token is a replay: the family dies.
    env.db
        .write_sync(|c| {
            Ok(c.execute(
                "UPDATE refresh_tokens SET revoked_at='2026-01-01 00:00:00' WHERE revoked_at IS NOT NULL",
                [],
            )?)
        })
        .unwrap();
    let mut thief = Client::new(&env);
    thief.cookies.insert("ft_refresh".into(), old);
    assert_eq!(
        thief.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        tab1.get("/api/auth/me").await.status,
        StatusCode::UNAUTHORIZED
    );
}

/// Repeating a refresh is for whoever sent it first. Somebody else with the
/// cookie, who knows when its owner renews, is caught like any other thief.
#[tokio::test]
async fn only_the_same_client_may_repeat_a_refresh() {
    type From<'a> = [(&'a str, &'a str); 2];
    async fn refresh(c: &mut Client, from: From<'_>) -> StatusCode {
        c.req(Method::POST, "/api/auth/refresh", None, &from)
            .await
            .status
    }
    let env = setup_with(|c| c.trust_proxy = 1);
    let home: From = [
        ("x-forwarded-for", "2001:db8:1:2::1"),
        ("user-agent", "Firefox"),
    ];
    let same_network: From = [("x-forwarded-for", "2001:db8:1:2:aaaa::9"), home[1]];
    let elsewhere: From = [("x-forwarded-for", "203.0.113.7"), home[1]];
    let other_browser: From = [home[0], ("user-agent", "curl")];

    for (thief_from, thief_first) in [
        (elsewhere, false),
        (elsewhere, true),
        (other_browser, false),
        (other_browser, true),
    ] {
        let what = format!("{thief_from:?}, first: {thief_first}");
        let mut owner = admin(&env).await;
        let mut thief = Client::new(&env);
        thief.cookies = owner.cookies.clone();
        let (first, second) = match thief_first {
            true => ((&mut thief, thief_from), (&mut owner, home)),
            false => ((&mut owner, home), (&mut thief, thief_from)),
        };
        assert_eq!(refresh(first.0, first.1).await, StatusCode::NO_CONTENT);
        assert_eq!(
            refresh(second.0, second.1).await,
            StatusCode::UNAUTHORIZED,
            "{what}"
        );
        // Neither keeps the session: its owner has to sign in again, and so
        // learns of it.
        let r = first.0.get("/api/auth/me").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{what}");
        assert_eq!(
            refresh(first.0, first.1).await,
            StatusCode::UNAUTHORIZED,
            "{what}"
        );
    }

    // The owner's other tabs, also from another address of the same network.
    let mut owner = admin(&env).await;
    let before = owner.cookies.clone();
    assert_eq!(refresh(&mut owner, home).await, StatusCode::NO_CONTENT);
    let mut tabs = Vec::new();
    for n in 0..50 {
        let mut tab = Client::new(&env);
        tab.cookies = before.clone();
        let from = [home, same_network][n % 2];
        assert_eq!(refresh(&mut tab, from).await, StatusCode::NO_CONTENT);
        assert_eq!(tab.cookies["ft_refresh"], owner.cookies["ft_refresh"]);
        tabs.push(tab);
    }
    let r = tabs[49].get("/api/auth/me").await;
    assert_eq!(r.status, StatusCode::OK);
    // But not without end.
    let mut tab = Client::new(&env);
    tab.cookies = before;
    assert_eq!(refresh(&mut tab, home).await, StatusCode::UNAUTHORIZED);
    let r = owner.get("/api/auth/me").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

/// A session ended because its refresh token came again is on record, with
/// where from: its owner only sees the login page. Once, and not for tokens of
/// a session that was signed out.
#[tokio::test]
async fn a_session_ended_by_a_reused_token_is_on_record() {
    async fn refresh(c: &mut Client, ip: &str) -> StatusCode {
        let from = [("x-forwarded-for", ip)];
        c.req(Method::POST, "/api/auth/refresh", None, &from)
            .await
            .status
    }
    async fn on_record(env: &Env) -> Vec<serde_json::Value> {
        let log = admin(env).await.get("/api/audit?limit=100").await.json();
        let all = log.as_array().unwrap().iter();
        all.filter(|e| e["action"] == "session.replay")
            .cloned()
            .collect()
    }
    let env = setup_with(|c| c.trust_proxy = 1);
    let (home, elsewhere) = ("198.51.100.1", "203.0.113.7");
    let mut owner = admin(&env).await;
    let me = owner.get("/api/auth/me").await.json()["user"]["id"].clone();
    let mut thief = Client::new(&env);
    thief.cookies = owner.cookies.clone();
    assert_eq!(refresh(&mut owner, home).await, StatusCode::NO_CONTENT);
    assert_eq!(on_record(&env).await, [] as [serde_json::Value; 0]);
    let stolen = thief.cookies.clone();
    for _ in 0..3 {
        thief.cookies = stolen.clone();
        let r = refresh(&mut thief, elsewhere).await;
        assert_eq!(r, StatusCode::UNAUTHORIZED);
    }
    let entries = on_record(&env).await;
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["user_id"], me);
    let detail = entries[0]["detail"].as_str().unwrap();
    let detail: serde_json::Value = serde_json::from_str(detail).unwrap();
    assert_eq!(detail, json!({"ip": elsewhere}));

    // Signed out, with another tab still open: nobody's theft.
    let mut tab = admin(&env).await;
    let open = tab.cookies.clone();
    let r = tab.post("/api/auth/logout", json!({})).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    tab.cookies = open;
    assert_eq!(refresh(&mut tab, home).await, StatusCode::UNAUTHORIZED);
    assert_eq!(on_record(&env).await.len(), 1);
}

/// PostgreSQL may run on another machine, whose clock is behind (or ahead).
#[tokio::test]
async fn the_retry_window_goes_by_the_servers_clock() {
    let env = setup();
    if !env.db.is_postgres() {
        return;
    }
    for wrong in ["- interval '1 hour'", "+ interval '1 hour'"] {
        env.db
            .write_sync(|c| {
                let sql = format!(
                    "CREATE OR REPLACE FUNCTION utc_now() RETURNS TEXT LANGUAGE sql STABLE AS
                     $$ SELECT to_char((statement_timestamp() {wrong}) AT TIME ZONE 'UTC',
                                       'YYYY-MM-DD HH24:MI:SS') $$"
                );
                Ok(c.execute_batch(&sql)?)
            })
            .unwrap();
        let mut tab1 = admin(&env).await;
        let mut tab2 = Client::new(&env);
        tab2.cookies = tab1.cookies.clone();
        for t in [&mut tab1, &mut tab2] {
            let r = t.post("/api/auth/refresh", json!({})).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "{wrong}");
        }
        let sql = "SELECT max(revoked_at) FROM refresh_tokens";
        let at: String = env
            .db
            .read_sync(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .unwrap();
        let off = clock::now() - clock::parse(&at).unwrap();
        assert!(off.abs() < clock::Duration::minutes(1), "{wrong}: {at}");
    }
}

/// After logout the old token must not be revived by the retry allowance.
#[tokio::test]
async fn logout_is_final_even_within_the_retry_window() {
    let env = setup();
    let mut c = admin(&env).await;
    let first = c.cookies["ft_refresh"].clone();
    c.post("/api/auth/refresh", json!({})).await;
    let second = c.cookies["ft_refresh"].clone();
    c.post("/api/auth/logout", json!({})).await;
    for tok in [first, second] {
        let mut x = Client::new(&env);
        x.cookies.insert("ft_refresh".into(), tok);
        assert_eq!(
            x.post("/api/auth/refresh", json!({})).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
}

/// SQLite may hand a deleted user's id to the next account; the old owner's
/// still-unexpired access token must not work as the new user.
#[tokio::test]
async fn deleted_users_token_is_not_inherited_by_a_reused_id() {
    let env = setup();
    let mut a = admin(&env).await;
    let id = new_user(&mut a, "eve").await;
    let mut eve = Client::new(&env);
    eve.login("eve", "password-1").await;
    assert_eq!(eve.get("/api/auth/me").await.status, StatusCode::OK);
    a.delete(&format!("/api/users/{id}")).await;
    let next = new_user(&mut a, "victim").await;
    if !env.db.is_postgres() {
        assert_eq!(next, id, "id is reused");
    }
    assert_eq!(
        eve.get("/api/auth/me").await.status,
        StatusCode::UNAUTHORIZED
    );
}

/// A hijacked session must not be able to guess its way through 2FA removal.
#[tokio::test]
async fn disabling_2fa_is_throttled() {
    let env = setup();
    let mut a = admin(&env).await;
    let setup = a.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(setup["secret"].as_str().unwrap());
    assert_eq!(
        a.post(
            "/api/auth/2fa/enable",
            json!({ "code": code, "password": ADMIN_PASS })
        )
        .await
        .status,
        StatusCode::OK
    );
    let mut last = StatusCode::OK;
    for _ in 0..6 {
        last = a
            .post("/api/auth/2fa/disable", json!({"code": "000000"}))
            .await
            .status;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

/// Whoever finds somebody signed in must not be able to put their own app in
/// front of the account: its owner could no longer sign in.
#[tokio::test]
async fn turning_2fa_on_takes_the_password() {
    let env = setup();
    let mut a = admin(&env).await;
    new_user(&mut a, "bob").await;
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let setup = bob.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(setup["secret"].as_str().unwrap());
    for with in [
        json!({ "code": code }),
        json!({ "code": code, "password": "guess" }),
    ] {
        let r = bob.post("/api/auth/2fa/enable", with).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.json()["error"], "current password is incorrect");
    }
    let log = a.get("/api/audit?limit=1").await.json();
    assert_eq!(log[0]["action"], "login.fail");
    let detail = log[0]["detail"].as_str().unwrap();
    assert!(detail.contains("twofa_enable"), "{detail}");
    let r = Client::new(&env).login("bob", "password-1").await.json();
    assert_eq!(r["twofa_required"], false);

    // The code has not been used up by that.
    let with = json!({ "code": code, "password": "password-1" });
    let r = bob.post("/api/auth/2fa/enable", with).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    let r = Client::new(&env).login("bob", "password-1").await.json();
    assert_eq!(r["twofa_required"], true);

    // Nor may the password be guessed here.
    let mut last = StatusCode::OK;
    for _ in 0..6 {
        let with = json!({ "code": "000000", "password": "guess" });
        last = a.post("/api/auth/2fa/enable", with).await.status;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

/// Every sign-in leaves a trace: which account, how far it got, from where.
#[tokio::test]
async fn sign_ins_are_audited() {
    let env = setup();
    let mut a = admin(&env).await;
    let setup = a.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(setup["secret"].as_str().unwrap());
    let codes = a
        .post(
            "/api/auth/2fa/enable",
            json!({ "code": code, "password": ADMIN_PASS }),
        )
        .await
        .json();
    let backup = codes["backup_codes"][0].as_str().unwrap().to_string();

    let mut c = Client::new(&env);
    c.login("admin", "wrong").await;
    c.login("admin", ADMIN_PASS).await;
    for (code, want) in [("123", 401), (backup.as_str(), 200)] {
        let r = c
            .post("/api/auth/2fa/verify", json!({ "code": code }))
            .await;
        assert_eq!(r.status, want);
    }
    let log = c.get("/api/audit?limit=4").await.json();
    let got: Vec<_> = log
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["action"].as_str().unwrap(), e["user_id"].as_i64()))
        .collect();
    assert_eq!(
        got,
        [
            ("login", Some(1)),
            ("login.fail", Some(1)),
            ("login.pending", Some(1)),
            ("login.fail", None),
        ]
    );
    for e in log.as_array().unwrap() {
        assert!(e["detail"].as_str().unwrap().contains("10.0.0.1"), "{e}");
    }
    // Older entries follow page by page, without gaps or repeats.
    let all = c.get("/api/audit?limit=1000").await.json();
    let last = log[3]["id"].as_i64().unwrap();
    let next = c.get(&format!("/api/audit?limit=2&before={last}")).await;
    assert_eq!(
        next.json().as_array().unwrap()[..],
        all.as_array().unwrap()[4..6]
    );
}

/// Signing in through a provider ends on a page, never on raw JSON, and is
/// audited like any other sign-in.
#[tokio::test]
async fn oauth_sign_in_round_trip() {
    use axum::routing::{get, post};
    let provider = axum::Router::new()
        .route(
            "/token",
            post(|| async { axum::Json(json!({"access_token": "t"})) }),
        )
        .route(
            "/user",
            get(|| async {
                axum::Json(json!({"sub": "77", "email": "Bob@X.com", "email_verified": true}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, provider).await });
    let env = setup_state(
        |_| {},
        |s| {
            let auth = std::sync::Arc::get_mut(&mut s.auth).unwrap();
            auth.register_oauth(
                "google",
                filetag_server::auth::OAuthProvider {
                    kind: "google".into(),
                    client_id: "id".into(),
                    client_secret: "secret".into(),
                    auth_url: format!("{base}/authorize"),
                    token_url: format!("{base}/token"),
                    user_url: format!("{base}/user"),
                    emails_url: None,
                    redirect_url: "http://localhost/cb".into(),
                    scopes: vec!["email".into()],
                },
            );
        },
    );
    let mut a = admin(&env).await;
    async fn sign_in(c: &mut Client) -> String {
        let r = c.get("/api/auth/oauth/google").await;
        let to = r.headers["location"].to_str().unwrap().to_string();
        let state = to
            .split(['?', '&'])
            .find_map(|p| p.strip_prefix("state="))
            .unwrap();
        let r = c
            .get(&format!(
                "/api/auth/oauth/google/callback?code=c&state={state}"
            ))
            .await;
        r.headers["location"].to_str().unwrap().to_string()
    }
    let mut c = Client::new(&env);
    assert_eq!(sign_in(&mut c).await, "/login?error=no_account");
    let e = &a.get("/api/audit?limit=1").await.json()[0];
    assert_eq!(e["action"], "login.fail");
    assert!(e["detail"].as_str().unwrap().contains("google"), "{e}");
    let bob = a
        .post(
            "/api/users",
            json!({"username": "bob", "password": "password-1", "email": "bob@x.com"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    assert_eq!(sign_in(&mut c).await, "/");
    assert_eq!(
        c.get("/api/auth/me").await.json()["user"]["username"],
        "bob"
    );
    let e = &a.get("/api/audit?limit=1").await.json()[0];
    assert_eq!(
        (&e["action"], &e["user_id"]),
        (&json!("login"), &json!(bob))
    );
    assert!(e["detail"].as_str().unwrap().contains("google"), "{e}");

    a.put(&format!("/api/users/{bob}"), json!({"is_active": false}))
        .await;
    let mut c = Client::new(&env);
    assert_eq!(sign_in(&mut c).await, "/login?error=oauth");
    let e = &a.get("/api/audit?limit=1").await.json()[0];
    assert_eq!(e["action"], "login.fail");
    assert_eq!(c.get("/api/auth/me").await.status, StatusCode::UNAUTHORIZED);
}

/// Several accounts may be created without an e-mail address.
#[tokio::test]
async fn email_is_optional() {
    let env = setup();
    let mut a = admin(&env).await;
    for u in ["ann", "ben"] {
        let r = a
            .post(
                "/api/users",
                json!({"username": u, "email": "", "password": "password-1"}),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{u}");
    }
}

/// The system must never end up with nobody able to administer it.
#[tokio::test]
async fn the_last_admin_cannot_be_removed() {
    let env = setup();
    let mut a = admin(&env).await;
    let me = a.get("/api/auth/me").await.json()["user"]["id"]
        .as_i64()
        .unwrap();
    let perms = a.get("/api/permissions").await.json();
    let own = perms[0]["id"].as_i64().unwrap();
    assert_eq!(
        a.delete(&format!("/api/permissions/{own}")).await.status,
        StatusCode::CONFLICT
    );
    let deny = json!({"principal_type": "user", "principal_id": me,
        "resource_type": "system", "grant": {"admin": true}, "is_deny": true});
    assert_eq!(
        a.post("/api/permissions", deny).await.status,
        StatusCode::CONFLICT
    );
    // admin through a group: neither leaving nor deleting the group may
    // strand the system once the direct grant is gone
    let gid = a.post("/api/groups", json!({"name": "ops"})).await.json()["id"]
        .as_i64()
        .unwrap();
    a.post(
        &format!("/api/groups/{gid}/members"),
        json!({ "user_id": me }),
    )
    .await;
    let all = json!({"read": true, "write_meta": true, "write_file": true, "manage": true, "admin": true});
    a.post(
        "/api/permissions",
        json!({"principal_type": "group", "principal_id": gid, "resource_type": "system", "grant": all}),
    )
    .await;
    assert_eq!(
        a.delete(&format!("/api/permissions/{own}")).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        a.delete(&format!("/api/groups/{gid}/members/{me}"))
            .await
            .status,
        StatusCode::CONFLICT
    );
    assert_eq!(
        a.delete(&format!("/api/groups/{gid}")).await.status,
        StatusCode::CONFLICT
    );
    // nor may joining a group that is denied the right
    let gid = a.post("/api/groups", json!({"name": "blocked"})).await;
    let gid = gid.json()["id"].as_i64().unwrap();
    let deny = json!({"principal_type": "group", "principal_id": gid,
        "resource_type": "system", "grant": {"admin": true}, "is_deny": true});
    assert_eq!(
        a.post("/api/permissions", deny).await.status,
        StatusCode::CREATED
    );
    let members = format!("/api/groups/{gid}/members");
    assert_eq!(
        a.post(&members, json!({ "user_id": me })).await.status,
        StatusCode::CONFLICT
    );
    assert_eq!(a.get(&members).await.json(), json!([]));
    assert_eq!(a.get("/api/users").await.status, StatusCode::OK);
}

/// Managing one storage must not let someone point it at the whole server,
/// lift a restriction placed on them, or learn server paths as a reader.
#[tokio::test]
async fn storage_rights_stay_inside_the_storage() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let grant = |set: serde_json::Value, deny: bool| {
        json!({"principal_type": "user", "principal_id": bob_id, "resource_type": "storage",
               "resource_id": sid, "grant": set, "is_deny": deny})
    };
    a.post("/api/permissions", grant(json!({"read": true}), false))
        .await;
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let seen = bob.get("/api/storages").await.json();
    assert_eq!(seen[0]["root_path"], "", "readers do not see server paths");

    a.post("/api/permissions", grant(json!({"admin": true}), false))
        .await;
    let deny = a
        .post("/api/permissions", grant(json!({"write_file": true}), true))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let elsewhere = std::env::temp_dir();
    let elsewhere = elsewhere.to_str().unwrap();
    for r in [
        bob.put(
            &format!("/api/storages/{sid}"),
            json!({"root_path": elsewhere}),
        )
        .await,
        bob.put(
            &format!("/api/storages/{sid}/root"),
            json!({"root_path": elsewhere}),
        )
        .await,
    ] {
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    // renaming is within a storage manager's remit
    assert_eq!(
        bob.put(&format!("/api/storages/{sid}"), json!({"name": "lib2"}))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        bob.delete(&format!("/api/permissions/{deny}")).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        a.delete(&format!("/api/permissions/{deny}")).await.status,
        StatusCode::NO_CONTENT
    );
}

/// Someone who manages a storage but is no administrator of it can put moved
/// items back, but not carry permission rules from one place to another or
/// drop them; and learns nothing about places that are off limits.
#[tokio::test]
async fn moving_or_forgetting_items_does_not_move_permissions() {
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    for d in ["Secret", "Open", "Plain"] {
        std::fs::create_dir(root.join(d)).unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let rule = |path: Option<&str>, set: serde_json::Value, deny: bool| {
        let mut v = json!({"principal_type": "user", "principal_id": bob_id, "grant": set,
            "is_deny": deny, "resource_type": "storage", "resource_id": sid});
        if let Some(p) = path {
            v["resource_type"] = "file".into();
            v["storage_id"] = sid.into();
            v["path"] = p.into();
        }
        v
    };
    for r in [
        rule(
            None,
            json!({"read": true, "write_meta": true, "manage": true}),
            false,
        ),
        rule(Some("Secret/"), json!({"read": true, "manage": true}), true),
        rule(Some("Open/"), json!({"write_file": true}), false),
        rule(Some("Plain/"), json!({"read": true}), true),
    ] {
        assert_eq!(
            a.post("/api/permissions", r).await.status,
            StatusCode::CREATED
        );
    }
    let id_of = |path: &str| {
        let path = path.to_string();
        env.db
            .write_sync(move |c| {
                c.execute(
                    "INSERT INTO files(storage_id,path,is_dir,path_status) VALUES (?1,?2,TRUE,'missing')
                     ON CONFLICT(storage_id,path) DO UPDATE SET path_status='missing'",
                    filetag_server::db::params![sid, path],
                )?;
                Ok(c.query_row("SELECT id FROM files WHERE path=?", [&path], |r| r.get::<_, i64>(0))?)
            })
            .unwrap()
    };
    let (secret, open, gone) = (id_of("Secret/"), id_of("Open/"), id_of("Gone/"));
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let relink = |id: i64, to: &str| (format!("/api/files/{id}/relink"), json!({ "path": to }));
    let forget = format!("/api/storages/{sid}/missing/forget");

    // The deny on Secret/ would end up on GameB/.
    let (url, body) = relink(secret, "GameB/");
    assert_eq!(bob.post(&url, body).await.status, StatusCode::FORBIDDEN);
    // The grant on Open/ would end up there.
    let (url, body) = relink(open, "GameB/");
    let r = bob.post(&url, body.clone()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.json()["error"]
        .as_str()
        .unwrap()
        .contains("permission rules"));
    // One exists, the other does not: the same answer.
    for to in ["Secret/", "Secret/nothing"] {
        let (url, body) = relink(gone, to);
        assert_eq!(
            bob.post(&url, body).await.status,
            StatusCode::FORBIDDEN,
            "{to}"
        );
    }
    for id in [secret, open] {
        let r = bob.post(&forget, json!({ "ids": [id] })).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    // Without rules both work, and an administrator may do all of it.
    let (to_gone, body_gone) = relink(gone, "GameB/");
    assert_eq!(bob.post(&to_gone, body_gone).await.status, StatusCode::OK);
    let lost = id_of("Lost/");
    let r = bob.post(&forget, json!({ "ids": [lost] })).await;
    assert_eq!((r.status, &r.json()["count"]), (StatusCode::OK, &json!(1)));
    let (url, body) = relink(open, "GameA/");
    assert_eq!(a.post(&url, body).await.status, StatusCode::OK);
}

/// Behind a proxy only the address the proxy itself appended counts.
#[tokio::test]
async fn forwarded_headers_cannot_be_forged() {
    let env = setup_with(|c| {
        c.trust_proxy = 1;
        c.login_max_fails = 3;
    });
    let mut c = Client::new(&env);
    let mut last = StatusCode::OK;
    for i in 0..4 {
        last = c
            .req(
                Method::POST,
                "/api/auth/login",
                Some(json!({"username": "admin", "password": "wrong"})),
                // the client forges a new first hop each time
                &[(
                    "x-forwarded-for",
                    format!("9.9.9.{i}, 203.0.113.7").as_str(),
                )],
            )
            .await
            .status;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    // A proxy that rewrites Host passes the original as X-Forwarded-Host.
    let r = c
        .req(
            Method::POST,
            "/api/auth/login",
            Some(json!({"username": "admin", "password": ADMIN_PASS})),
            &[
                ("x-forwarded-for", "198.51.100.1"),
                ("host", "filetag:8080"),
                ("x-forwarded-host", "files.example"),
                ("origin", "https://files.example"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

/// An admin can help a user who lost their phone and backup codes.
#[tokio::test]
async fn admin_can_reset_a_lost_second_factor() {
    let env = setup();
    let mut a = admin(&env).await;
    let id = new_user(&mut a, "kim").await;
    let mut kim = Client::new(&env);
    kim.login("kim", "password-1").await;
    let s = kim.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(s["secret"].as_str().unwrap());
    kim.post(
        "/api/auth/2fa/enable",
        json!({ "code": code, "password": "password-1" }),
    )
    .await;
    let r = Client::new(&env).login("kim", "password-1").await.json();
    assert_eq!(r["twofa_required"], true);

    assert_eq!(
        a.put(&format!("/api/users/{id}"), json!({"reset_2fa": true}))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        kim.get("/api/auth/me").await.status,
        StatusCode::UNAUTHORIZED,
        "existing sessions end"
    );
    let r = Client::new(&env).login("kim", "password-1").await.json();
    assert_eq!(r["twofa_required"], false);
}

/// `recover-admin`: password, 2FA, deactivation and lost rights all at once.
#[tokio::test]
async fn operator_can_recover_a_locked_out_admin() {
    let env = setup();
    let mut a = admin(&env).await;
    new_user(&mut a, "spare").await;
    env.db
        .write_tx_sync(|c| {
            c.execute_batch(
                "UPDATE users SET is_active=FALSE WHERE username='admin';
                 INSERT INTO user_2fa(user_id, totp_secret, is_enabled) VALUES (1,'x',TRUE);
                 DELETE FROM permissions;
                 INSERT INTO groups(id,name) VALUES (1,'blocked'),(2,'staff');
                 INSERT INTO user_groups(user_id,group_id) VALUES (1,1),(1,2);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,can_admin,is_deny)
                   VALUES ('user',1,'system',TRUE,TRUE),('group',1,'system',TRUE,TRUE);",
            )?;
            Ok(())
        })
        .unwrap();
    let hash = filetag_server::auth::hash_password("brand-new-pass").unwrap();
    let (_, left) = env
        .db
        .write_tx_sync(|c| filetag_server::auth::recover_admin(c, "admin", Some(&hash)))
        .unwrap();
    assert_eq!(left, ["blocked"], "and stays in the others");
    let mut a = Client::new(&env);
    assert_eq!(
        a.login("admin", "brand-new-pass").await.status,
        StatusCode::OK
    );
    assert_eq!(a.get("/api/users").await.status, StatusCode::OK);
    assert!(env
        .db
        .write_tx_sync(|c| filetag_server::auth::recover_admin(c, "nobody", None))
        .is_err());
}

/// An operation whose audit record cannot be written must not happen (§7.5).
#[tokio::test]
async fn changes_and_their_audit_record_are_atomic() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let ft = a
        .post("/api/field-types", json!({"name": "f"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let mut vals = Vec::new();
    for v in ["a", "b"] {
        let r = a
            .post(
                "/api/field-values",
                json!({"field_type_id": ft, "value": v}),
            )
            .await;
        vals.push(r.json()["id"].as_i64().unwrap());
    }
    env.db
        .write_sync(|c| Ok(c.execute_batch("ALTER TABLE audit_log RENAME TO audit_gone")?))
        .unwrap();
    let batch = json!({"targets": [{"storage_id": sid, "path": "GameA/"}],
        "apply": [{"field_type_id": ft, "field_value_id": vals[0]}]});
    let failed = [
        a.post("/api/tags/batch", batch).await.status,
        a.post(
            &format!("/api/field-values/{}/merge", vals[0]),
            json!({"target_id": vals[1]}),
        )
        .await
        .status,
        a.delete(&format!("/api/storages/{sid}")).await.status,
    ];
    assert!(failed
        .iter()
        .all(|s| *s == StatusCode::INTERNAL_SERVER_ERROR));
    let (tags, values, storages): (i64, i64, i64) = env
        .db
        .read_sync(|c| {
            Ok(c.query_row(
                "SELECT (SELECT count(*) FROM file_fields), (SELECT count(*) FROM field_values),
                        (SELECT count(*) FROM storage_providers)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!((tags, values, storages), (0, 2, 1));
}

/// A password reset ends all sessions, also the one that somebody with the old
/// password is starting at that very moment.
#[tokio::test]
async fn no_session_from_the_old_password_survives_a_reset() {
    let env = setup();
    let mut a = admin(&env).await;
    let id = new_user(&mut a, "bob").await;
    let mut thief = Client::new(&env);
    let reset = async {
        // Comparing the password has started by then.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        env.db
            .write_tx_sync(|c| {
                filetag_server::auth::set_password_hash(c, id, "x")?;
                filetag_server::auth::revoke_sessions(c, id)
            })
            .unwrap();
    };
    tokio::join!(thief.login("bob", "password-1"), reset);
    assert_eq!(
        thief.get("/api/auth/me").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        thief.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
}

/// The entries of the audit log since entry `after`, oldest first: action and
/// detail.
async fn audited(a: &mut Client, after: usize) -> Vec<(String, serde_json::Value)> {
    let log = a.get("/api/audit?limit=1000").await.json();
    let mut log: Vec<_> = log
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let detail = e["detail"].as_str().unwrap_or("null");
            (
                e["action"].as_str().unwrap().to_string(),
                serde_json::from_str(detail).unwrap(),
            )
        })
        .collect();
    log.reverse();
    log.split_off(after)
}

/// Names no account can have do not get around the lockout, or anybody could
/// fill the audit log.
#[tokio::test]
async fn overlong_names_are_locked_out_too() {
    let env = setup_with(|c| c.login_max_fails = 2); // per IP: 8
    let mut a = admin(&env).await;
    let before = audited(&mut a, 0).await.len();
    let long = "x".repeat(65);
    let mut c = Client::new(&env);
    for i in 0..12 {
        let want = if i < 8 { 401 } else { 429 };
        assert_eq!(c.login(&long, "guess").await.status, want, "{i}");
    }
    let log = audited(&mut a, before).await;
    let count = |what: &str| log.iter().filter(|(a, _)| a == what).count();
    assert_eq!((count("login.fail"), count("login.locked")), (8, 1));
}

/// Every lock is on record, once, and so are wrong guesses at the password of
/// somebody who is signed in.
#[tokio::test]
async fn lockouts_are_audited() {
    let env = setup_with(|c| c.login_max_fails = 2);
    let mut a = admin(&env).await;
    let id = new_user(&mut a, "bob").await;
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let before = audited(&mut a, 0).await.len();
    for _ in 0..4 {
        Client::new(&env).login("bob", "guess").await;
    }
    for _ in 0..4 {
        let guess = json!({"current": "guess", "new": "password-2"});
        bob.post("/api/auth/password", guess).await;
    }
    // A new password that is too short is no guess.
    let short = json!({"current": "password-1", "new": "x"});
    bob.post("/api/auth/password", short).await;
    let fail = (
        "login.fail".to_string(),
        json!({"username": "bob", "ip": "10.0.0.1"}),
    );
    let guess = (
        "login.fail".to_string(),
        json!({"password_change": true, "ip": "10.0.0.1"}),
    );
    let locked = |detail| ("login.locked".to_string(), detail);
    assert_eq!(
        audited(&mut a, before).await,
        [
            fail.clone(),
            locked(fail.1.clone()),
            fail,
            guess.clone(),
            locked(json!({"check": "password"})),
            guess,
        ]
    );

    // A reset gives them a fresh start with the new password.
    let new = json!({"password": "password-3"});
    let r = a.put(&format!("/api/users/{id}"), new).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(bob.login("bob", "password-3").await.status, StatusCode::OK);
    let change = json!({"current": "password-3", "new": "password-4"});
    let r = bob.post("/api/auth/password", change).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
}

/// Without the master key the codes of the app cannot be checked; everything
/// else about such an account goes on, and a backup code still gets them in.
#[tokio::test]
async fn a_lost_master_key_does_not_lock_everybody_out() {
    let env = setup();
    let mut a = admin(&env).await;
    let setup = a.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(setup["secret"].as_str().unwrap());
    let codes = a
        .post(
            "/api/auth/2fa/enable",
            json!({ "code": code, "password": ADMIN_PASS }),
        )
        .await
        .json();
    env.db
        .write_sync(|c| {
            let sql = "UPDATE user_2fa SET totp_secret='gone:AAAA'";
            Ok(c.execute(sql, [])?)
        })
        .unwrap();
    assert_eq!(a.get("/api/auth/me").await.json()["twofa_enabled"], true);
    let mut c = Client::new(&env);
    let r = c.login("admin", ADMIN_PASS).await;
    assert_eq!(r.json()["twofa_required"], true);
    let code = |i: usize| json!({ "code": codes["backup_codes"][i] });
    let r = c.post("/api/auth/2fa/verify", code(0)).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = c.post("/api/auth/2fa/disable", code(1)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
}

/// What is gone has to be in the log by name: SQLite gives its id to the next.
#[tokio::test]
async fn the_audit_log_says_what_was_removed() {
    let env = setup();
    let mut a = admin(&env).await;
    let bob = new_user(&mut a, "bob").await;
    let team = a.post("/api/groups", json!({"name": "team"})).await.json()["id"].clone();
    let rule = json!({"principal_type": "group", "principal_id": team, "resource_type": "system",
        "grant": {"read": true}, "is_deny": true});
    let id = a.post("/api/permissions", rule).await.json()["id"].clone();
    let before = audited(&mut a, 0).await.len();
    for url in [
        format!("/api/permissions/{id}"),
        format!("/api/groups/{team}"),
        format!("/api/users/{bob}"),
    ] {
        assert_eq!(a.delete(&url).await.status, StatusCode::NO_CONTENT, "{url}");
    }
    let log = audited(&mut a, before - 1).await;
    assert_eq!(log[0].0, "perm.grant");
    assert_eq!(log[1], ("perm.revoke".into(), log[0].1.clone()));
    assert_eq!(log[2], ("group.change".into(), json!({"deleted": "team"})));
    assert_eq!(log[3], ("user.delete".into(), json!({"username": "bob"})));
}

/// And nothing that did not happen: a request that changes nothing is answered
/// as before, but leaves no entry.
#[tokio::test]
async fn the_audit_log_says_nothing_of_what_did_not_happen() {
    let env = setup();
    let mut a = admin(&env).await;
    let bob_id = new_user(&mut a, "bob").await;
    let team = a.post("/api/groups", json!({"name": "team"})).await.json()["id"].clone();
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let before = audited(&mut a, 0).await.len();

    // No other device to sign out, and one that is signed out already.
    let sessions = "/api/auth/sessions";
    let others = format!("{sessions}/revoke-others");
    assert_eq!(bob.post(&others, json!({})).await.json()["count"], 0);
    let mut phone = Client::new(&env);
    phone.login("bob", "password-1").await;
    let list = bob.get(sessions).await.json();
    let mut list = list.as_array().unwrap().iter();
    let id = &list.find(|s| s["current"] == false).unwrap()["id"];
    let that = format!("{sessions}/{}", id.as_str().unwrap());
    for _ in 0..2 {
        assert_eq!(bob.delete(&that).await.status, StatusCode::NO_CONTENT);
    }
    assert_eq!(phone.get("/api/auth/me").await.status, 401);
    // A one-time code of his ends with it, which is worth an entry.
    let issue = |c: &_| filetag_server::auth::issue_code(c, 1, Some(bob_id));
    env.db.write_tx_sync(|c| issue(c)).unwrap();
    assert_eq!(bob.post(&others, json!({})).await.json()["count"], 0);

    // Nobody to take out of a group, and no group.
    let members = format!("/api/groups/{team}/members");
    let bob_there = format!("{members}/{bob_id}");
    assert_eq!(a.delete(&bob_there).await.status, StatusCode::NO_CONTENT);
    let nowhere = format!("/api/groups/999999/members/{bob_id}");
    assert_eq!(a.delete(&nowhere).await.status, StatusCode::NOT_FOUND);
    let r = a.delete(&format!("{members}/999999")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = a.post(&members, json!({"user_id": bob_id})).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    for _ in 0..2 {
        assert_eq!(a.delete(&bob_there).await.status, StatusCode::NO_CONTENT);
    }

    // No second factor to turn off. The one being set up stays.
    let off = "/api/auth/2fa/disable";
    let setup = bob.post("/api/auth/2fa/setup", json!({})).await.json();
    for _ in 0..2 {
        let r = bob.post(off, json!({"code": "x"})).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
    }
    let code = totp(setup["secret"].as_str().unwrap());
    let with = json!({"code": code, "password": "password-1"});
    let r = bob.post("/api/auth/2fa/enable", with).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    let backup = r.json()["backup_codes"][0].clone();
    for code in [backup, "x".into()] {
        let r = bob.post(off, json!({ "code": code })).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
    }

    let about = ["session.revoke", "group.change", "2fa.change"];
    let mut log = audited(&mut a, before).await;
    log.retain(|(action, _)| about.contains(&action.as_str()));
    let entry = |action: &str, detail| (action.to_string(), detail);
    let want = [
        entry("session.revoke", json!({"count": 1})),
        entry(
            "session.revoke",
            json!({"count": 0, "others": true, "codes": 1}),
        ),
        entry(
            "group.change",
            json!({"add_user": bob_id, "username": "bob"}),
        ),
        entry(
            "group.change",
            json!({"remove_user": bob_id, "username": "bob"}),
        ),
        entry("2fa.change", json!({"enabled": true})),
        entry("2fa.change", json!({"enabled": false})),
    ];
    assert_eq!(log, want);
}

/// So do changes that take something along: a value merged into another, a
/// membership, and a missing item with its rules.
#[tokio::test]
async fn the_audit_log_says_what_went_along() {
    let env = setup();
    let mut a = admin(&env).await;
    let field = json!({"name": "角色", "allow_multi": true});
    let field = a.post("/api/field-types", field).await.json()["id"].clone();
    let mut values = Vec::new();
    let above = json!({"field_type_id": field, "value": "above"});
    let above = a.post("/api/field-values", above).await.json()["id"].clone();
    for parent in [json!(null), above] {
        let v = json!({"field_type_id": field, "value": "name", "parent_id": parent});
        values.push(a.post("/api/field-values", v).await.json()["id"].clone());
    }
    let eve = new_user(&mut a, "eve").await;
    let team = a.post("/api/groups", json!({"name": "team"})).await.json()["id"].clone();
    let sid = storage(&mut a, &env.root).await;
    let lib = std::path::Path::new(&env.root).join("Gone");
    std::fs::create_dir(&lib).unwrap();
    for i in 0..100 {
        std::fs::write(lib.join(format!("{i:03}.txt")), b"").unwrap();
    }
    let rule = |path: String| {
        json!({"principal_type": "user", "principal_id": eve, "grant": {"read": true},
            "is_deny": true, "resource_type": "file", "storage_id": sid, "path": path})
    };
    for i in 0..30 {
        let r = a
            .post("/api/permissions", rule(format!("Gone/{i:03}.txt")))
            .await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let r = a.post("/api/permissions", rule("Gone".into())).await;
    assert_eq!(r.status, StatusCode::CREATED);
    env.db
        .write_sync(|c| {
            c.execute_many(
                &format!("INSERT INTO files(storage_id, path, is_dir) VALUES ({sid}, ?, FALSE)"),
                (100..400).map(|i| [format!("Gone/{i}.txt")]),
            )?;
            Ok(c.execute("UPDATE files SET path_status='missing'", [])?)
        })
        .unwrap();
    let list = a.get(&format!("/api/storages/{sid}/missing")).await.json();
    let items = list["items"].as_array().unwrap();
    let gone = items.iter().find(|i| i["file"]["path"] == "Gone/").unwrap();
    std::fs::remove_dir_all(&lib).unwrap();

    let before = audited(&mut a, 0).await.len();
    let merge = format!("/api/field-values/{}/merge", values[0]);
    let r = a.post(&merge, json!({"target_id": values[1]})).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let members = format!("/api/groups/{team}/members");
    let r = a.post(&members, json!({ "user_id": eve })).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = a.delete(&format!("{members}/{eve}")).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let forget = json!({"ids": [gone["file"]["id"]], "below": true});
    let r = a
        .post(&format!("/api/storages/{sid}/missing/forget"), forget)
        .await;
    assert_eq!(r.json()["count"], 331);

    let log = audited(&mut a, before).await;
    let merged =
        json!({"field": "角色", "value": "name", "into": values[1], "into_value": "above / name"});
    assert_eq!(log[0], ("field_value.merge".into(), merged));
    let detail = json!({"add_user": eve, "username": "eve"});
    assert_eq!(log[1], ("group.change".into(), detail));
    let detail = json!({"remove_user": eve, "username": "eve"});
    assert_eq!(log[2], ("group.change".into(), detail));
    let (action, detail) = &log[3];
    assert_eq!(action, "file.forget");
    assert_eq!(
        (&detail["count"], &detail["rule_count"]),
        (&json!(331), &json!(31))
    );
    let paths = detail["paths"].as_array().unwrap();
    assert_eq!(
        (&paths[0], &paths[1]),
        (&json!("Gone/"), &json!("Gone/000.txt"))
    );
    let rules = detail["rules"].as_array().unwrap();
    assert_eq!(
        rules[0],
        json!({"principal_type": "user", "principal_id": eve, "principal": "eve", "is_deny": true,
            "grant": rules[0]["grant"], "storage_id": sid, "path": "Gone/"})
    );
    assert_eq!(rules[0]["grant"]["read"], true);
    // Some of so many are enough.
    assert_eq!(paths.len(), 10);
    assert!((5..=20).contains(&rules.len()), "{}", rules.len());
}

/// Over HTTPS every cookie that gets somebody in is `Secure`.
#[tokio::test]
async fn cookies_are_secure_over_https() {
    let google = |c: &mut filetag_server::config::Config| {
        c.google.client_id = "id".into();
        c.google.client_secret = "secret".into();
    };
    /// Each cookie set by signing in (either way) and refreshing, and whether
    /// it is `Secure`; and the last response.
    async fn cookies(env: &Env, headers: &[(&str, &str)]) -> (Vec<bool>, Resp) {
        let mut c = Client::new(env);
        let body = json!({"username": "admin", "password": ADMIN_PASS});
        let mut all = Vec::new();
        let mut last = None;
        for (method, url, body) in [
            (Method::POST, "/api/auth/login", Some(body)),
            (Method::POST, "/api/auth/refresh", None),
            (Method::GET, "/api/auth/oauth/google", None),
        ] {
            let r = c.req(method, url, body, headers).await;
            all.extend(r.headers.get_all("set-cookie").iter().cloned());
            last = Some(r);
        }
        let secure = |c: &axum::http::HeaderValue| c.to_str().unwrap().contains("; Secure");
        (all.iter().map(secure).collect(), last.unwrap())
    }
    let https = [("x-forwarded-proto", "https")];

    let env = setup_with(|c| {
        google(c);
        c.cookie_secure = true;
    });
    let (secure, r) = cookies(&env, &[]).await;
    assert_eq!(secure, [true; 6]);
    assert!(r.headers.contains_key("strict-transport-security"));

    let env = setup_with(|c| {
        google(c);
        c.trust_proxy = 1;
    });
    assert_eq!(cookies(&env, &https).await.0, [true; 6]);
    assert_eq!(cookies(&env, &[]).await.0, [false; 6]);
    // Anybody can send the header when there is no proxy.
    let env = setup_with(google);
    assert_eq!(cookies(&env, &https).await.0, [false; 6]);
}

/// A page at the http address of an https site is not that site: whoever is
/// on the way can have written it.
#[tokio::test]
async fn an_http_page_cannot_change_an_https_site() {
    /// A change without a body, which a form on any page can send.
    async fn change(env: &Env, headers: &[(&str, &str)]) -> Resp {
        let mut c = admin(env).await;
        let url = "/api/auth/sessions/revoke-others";
        c.req(Method::POST, url, None, headers).await
    }
    let host = ("host", "files.example");
    let (http, https) = (
        ("origin", "http://files.example"),
        ("origin", "https://files.example"),
    );
    let by_https = ("x-forwarded-proto", "https");
    let hsts = |r: &Resp| r.headers.contains_key("strict-transport-security");

    let env = setup_with(|c| c.cookie_secure = true);
    let r = change(&env, &[host, http]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json()["error"], filetag_shared::HTTPS_ONLY);
    let r = change(&env, &[host, ("origin", "HTTP://files.example")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(change(&env, &[host, https]).await.status, StatusCode::OK);
    // The web UI asks for a new access token before it shows the login page.
    // Also that is a change, and refused in the words the page knows: to it
    // they mean "no session here", not "no server".
    let refresh = "/api/auth/refresh";
    let mut page = Client::new(&env);
    let r = page.req(Method::POST, refresh, None, &[host, http]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json()["error"], filetag_shared::HTTPS_ONLY);
    // A session there is, is neither renewed nor ended by it.
    let mut c = admin(&env).await;
    let before = c.cookies.clone();
    let r = c.req(Method::POST, refresh, None, &[host, http]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(c.cookies, before);
    let r = c.req(Method::POST, refresh, None, &[host, https]).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_ne!(c.cookies["ft_refresh"], before["ft_refresh"]);
    // Nobody else can answer at an address of the browser's own machine,
    // which sends `Secure` cookies there too.
    for local in [
        "localhost:8080",
        "127.0.0.1:8080",
        "[::1]:8080",
        "localhost",
        // Every name below `localhost` is that machine, to browsers.
        "files.localhost:8080",
        "Files.LocalHost",
        "localhost.:8080",
    ] {
        let from = [("host", local), ("origin", &*format!("http://{local}"))];
        assert_eq!(change(&env, &from).await.status, StatusCode::OK, "{local}");
    }
    for other in ["localhost.evil.example", "notlocalhost:8080"] {
        let from = [("host", other), ("origin", &*format!("http://{other}"))];
        let r = change(&env, &from).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{other}");
    }

    // Behind a proxy that says how each request came.
    let env = setup_with(|c| c.trust_proxy = 1);
    let r = change(&env, &[host, http, by_https]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(hsts(&r));
    let r = change(&env, &[host, https, by_https]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(hsts(&r));
    let r = change(&env, &[host, http, ("x-forwarded-proto", "http")]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!hsts(&r));
    // `trunk serve` in front of the server, as when working on the web UI.
    let from = [
        ("host", "localhost:8080"),
        ("x-forwarded-host", "localhost:5173"),
        ("origin", "http://localhost:5173"),
    ];
    let r = change(&env, &from).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!hsts(&r));

    // Without a proxy anybody can send the header: it says nothing.
    let env = setup();
    let r = change(&env, &[host, http, by_https]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!hsts(&r));
    assert_eq!(change(&env, &[host, https]).await.status, StatusCode::OK);
}

/// Whoever administers a storage, but is denied one folder in it, cannot move
/// that deny out of the way together with the folder above it.
#[tokio::test]
async fn relinking_a_parent_lifts_no_deny() {
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    for d in ["Dir/Priv", "Dir/Noread", "Other", "Third", "Dst/Priv"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
        std::fs::write(root.join(d).join("s.txt"), b"topsecret").unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let carol_id = new_user(&mut a, "carol").await;
    let all = json!({"read": true, "write_meta": true, "write_file": true,
        "transcode": true, "manage": true, "admin": true});
    let rule = |who: i64, path: Option<&str>, set: &serde_json::Value, deny: bool| {
        let mut v = json!({"principal_type": "user", "principal_id": who, "grant": set,
            "is_deny": deny, "resource_type": "storage", "resource_id": sid});
        if let Some(p) = path {
            v["resource_type"] = "file".into();
            v["storage_id"] = sid.into();
            v["path"] = p.into();
        }
        v
    };
    let read = json!({"read": true});
    for r in [
        rule(bob_id, None, &all, false),
        rule(bob_id, Some("Dir/Priv/"), &all, true),
        rule(bob_id, Some("Dir/Noread/"), &read, true),
        rule(bob_id, Some("Dst/Priv/"), &all, true),
        // For carol a grant below a folder bob may move, to a place he may not.
        rule(carol_id, Some("Other/Priv/"), &read, false),
        rule(carol_id, Some("Third/s.txt"), &read, false),
    ] {
        let path = r["path"].as_str().unwrap_or_default();
        std::fs::create_dir_all(root.join(path.trim_end_matches("s.txt"))).unwrap();
        let r = a.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let id_of = |path: &str| {
        let path = path.to_string();
        env.db
            .write_sync(move |c| {
                let sql = "INSERT INTO files(storage_id,path,is_dir) VALUES (?1,?2,TRUE)
                           ON CONFLICT DO NOTHING";
                c.execute(sql, filetag_server::db::params![sid, path])?;
                let sql = "SELECT id FROM files WHERE path=?";
                Ok(c.query_row(sql, [&path], |r| r.get::<_, i64>(0))?)
            })
            .unwrap()
    };
    let relink = |from: &str, to: &str| {
        let url = format!("/api/files/{}/relink", id_of(from));
        (url, json!({ "path": to }))
    };
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let secret = format!("/api/storages/{sid}/text?path=Dir/Priv/s.txt");
    for (from, to) in [
        ("Dir/", "Third"),
        ("Dir/Noread/", "Third"),
        ("Other/", "Dst"),
    ] {
        let (url, body) = relink(from, to);
        let r = bob.post(&url, body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{from}");
        assert_eq!(bob.get(&secret).await.status, StatusCode::FORBIDDEN);
    }
    // A rule he could just as well revoke and grant himself, he may move; a
    // system administrator may move all of them.
    let (url, body) = relink("Third/", "GameB");
    assert_eq!(bob.post(&url, body).await.status, StatusCode::OK);
    let (url, body) = relink("Dir/", "Other");
    assert_eq!(a.post(&url, body).await.status, StatusCode::OK);
}

/// Whoever manages a storage, but may not read one folder in it, cannot bring
/// what is remembered there to a place they do read, nor have it forgotten.
#[tokio::test]
async fn what_is_off_limits_is_not_relinked_into_view() {
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    for d in ["Plain/sub", "Open", "Public/empty", "Public/Kept"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    for f in ["Plain/sub/budget.txt", "Plain/top.txt", "Public/a.txt"] {
        std::fs::write(root.join(f), b"x").unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let rule = |path: Option<&str>, set: serde_json::Value, deny: bool| {
        let mut v = json!({"principal_type": "user", "principal_id": bob_id, "grant": set,
            "is_deny": deny, "resource_type": "storage", "resource_id": sid});
        if let Some(p) = path {
            v["resource_type"] = "file".into();
            v["storage_id"] = sid.into();
            v["path"] = p.into();
        }
        v
    };
    for r in [
        rule(None, json!({"read": true, "manage": true}), false),
        rule(Some("Plain/"), json!({"read": true}), true),
        rule(Some("Public/Kept/"), json!({"manage": true}), true),
    ] {
        let r = a.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let ft = a.post("/api/field-types", json!({"name": "k"})).await;
    let ft = ft.json()["id"].clone();
    let value = json!({"field_type_id": ft, "value": "v"});
    let v = a.post("/api/field-values", value).await.json()["id"].clone();
    let tags = format!("/api/storages/{sid}/tags");
    let mut ids = std::collections::HashMap::new();
    for path in [
        "Plain/sub/",
        "Plain/sub/budget.txt",
        "Plain/top.txt",
        "Open/",
    ] {
        let tag = json!({"path": path, "field_type_id": ft, "field_value_id": v});
        let r = a.post(&tags, tag).await;
        ids.insert(path, r.json()["file_id"].as_i64().unwrap());
    }
    let paths = || {
        let rows = env.db.read_sync(|c| {
            let sql =
                "SELECT f.path FROM files f JOIN file_fields ff ON ff.file_id=f.id ORDER BY 1";
            let mut st = c.prepare(sql)?;
            let rows = st.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
        });
        rows.unwrap()
    };
    let tagged = paths();
    assert_eq!(tagged.len(), 4);
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let relink = |from: &str, to: &str| {
        let url = format!("/api/files/{}/relink", ids[from]);
        (url, json!({ "path": to }))
    };
    let missing = format!("/api/storages/{sid}/missing");
    let search = format!("/api/search?storage_id={sid}&name=budget");

    // A folder below the one he may not read, a file in it, and a place in
    // which he may not manage everything.
    for (from, to) in [
        ("Plain/sub/", "Public/empty"),
        ("Plain/top.txt", "Public/a.txt"),
        ("Open/", "Public"),
        ("Open/", "Plain/sub"),
    ] {
        let (url, body) = relink(from, to);
        let r = bob.post(&url, body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{from}");
        assert_eq!(paths(), tagged, "{from}");
    }
    assert_eq!(bob.get(&missing).await.json()["total"], 0);
    let found = bob.get(&search).await.json();
    assert_eq!(found["results"].as_array().unwrap().len(), 0);

    // Nor are the rows there his to forget, by number or as unused ones.
    env.db
        .write_sync(move |c| {
            let unused =
                "INSERT INTO files(storage_id,path,is_dir) VALUES (?,'Plain/gone.txt',FALSE)";
            c.execute(unused, [sid])?;
            let gone = "UPDATE files SET path_status='missing' WHERE substr(path,1,6)='Plain/'";
            Ok(c.execute(gone, [])?)
        })
        .unwrap();
    let forget = format!("{missing}/forget");
    for dry in [true, false] {
        let named = json!({"ids": [ids["Plain/sub/"]], "dry_run": dry});
        let r = bob.post(&forget, named).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        let unused = json!({"all_unused": true, "dry_run": dry});
        let r = bob.post(&forget, unused).await;
        assert_eq!((r.status, &r.json()["count"]), (StatusCode::OK, &json!(0)));
    }
    assert_eq!(paths(), tagged);

    // What he may read and manage he still moves, and an administrator all of it.
    let (url, body) = relink("Open/", "Public/empty");
    assert_eq!(bob.post(&url, body).await.status, StatusCode::OK);
    let (url, body) = relink("Plain/sub/", "Public/Kept");
    assert_eq!(a.post(&url, body).await.status, StatusCode::OK);
    let unused = json!({"all_unused": true, "dry_run": true});
    assert_eq!(a.post(&forget, unused).await.json()["count"], 1);
}

/// A right to tag, manage or administer a folder does not tell what is in it:
/// without `read`, a name that is there gets the same answer as one that is not.
#[tokio::test]
async fn names_are_not_probed_without_read() {
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    std::fs::create_dir_all(root.join("Plain/sub")).unwrap();
    std::fs::write(root.join("Plain/there.txt"), b"x").unwrap();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let carol_id = new_user(&mut a, "carol").await;
    let all = json!({"read": true, "write_meta": true, "write_file": true,
        "transcode": true, "manage": true, "admin": true});
    let rule = |who: i64, path: Option<&str>, set: serde_json::Value, deny: bool| {
        let mut v = json!({"principal_type": "user", "principal_id": who, "grant": set,
            "is_deny": deny, "resource_type": "storage", "resource_id": sid});
        if let Some(p) = path {
            v["resource_type"] = "file".into();
            v["storage_id"] = sid.into();
            v["path"] = p.into();
        }
        v
    };
    for r in [
        rule(bob_id, None, all, false),
        rule(bob_id, Some("Plain/"), json!({"read": true}), true),
        rule(carol_id, None, json!({"manage": true}), false),
    ] {
        let r = a.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let ft = a.post("/api/field-types", json!({"name": "k"})).await;
    let ft = ft.json()["id"].clone();
    let value = json!({"field_type_id": ft, "value": "v"});
    let v = a.post("/api/field-values", value).await.json()["id"].clone();
    let tags = format!("/api/storages/{sid}/tags");
    let tag = |path: &str| json!({"path": path, "field_type_id": ft, "field_value_id": v});
    let known = a.post(&tags, tag("GameB/")).await.json()["file_id"].clone();
    let scan = format!("/api/storages/{sid}/scan");
    let cover = format!("/api/storages/{sid}/cover");
    let relink = format!("/api/files/{known}/relink");
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;

    let mut answers = Vec::new();
    for path in ["Plain/there.txt", "Plain/sub", "Plain/nothing"] {
        // A value that does not exist: nothing is to change.
        let nothing = json!({"path": path, "field_type_id": ft, "field_value_id": 999_999});
        let batch = json!({"targets": [{"storage_id": sid, "path": path}],
            "apply": [{"field_type_id": ft, "field_value_id": 999_999}]});
        let grant = rule(carol_id, Some(path), json!({"write_file": true}), true);
        for (what, r) in [
            ("tag", bob.post(&tags, nothing).await),
            ("batch", bob.post("/api/tags/batch", batch).await),
            ("scan", bob.post(&scan, json!({ "path": path })).await),
            ("cover", bob.put(&cover, json!({ "folder": path })).await),
            ("relink", bob.post(&relink, json!({ "path": path })).await),
            ("grant", bob.post("/api/permissions", grant).await),
        ] {
            answers.push((what, path, r.status.as_u16(), r.json()["error"].clone()));
        }
    }
    for answer in &answers {
        let (what, path, ..) = *answer;
        assert_eq!(
            *answer,
            (what, path, 403, json!("forbidden")),
            "{answers:?}"
        );
    }

    // What he may read, he is still told about.
    let r = bob.post(&tags, tag("GameA/nothing.txt")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = bob.post(&scan, json!({"path": "GameA/readme.txt"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // The storage itself is no secret to whoever manages it: all of it can be
    // scanned without `read`, but no folder picked out of it.
    let mut carol = Client::new(&env);
    carol.login("carol", "password-1").await;
    for path in ["GameA", "GameA/nothing"] {
        let r = carol.post(&scan, json!({ "path": path })).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
    }
    let r = carol.post(&scan, json!({})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    while env.state.jobs.is_running(sid) {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Nor by its number, where the disk has no answer: for a name that no request
/// can spell (the scanner keeps one with a control character in it), and for a
/// folder that is gone. The rules hold for them as for the items next to them.
#[cfg(unix)]
#[tokio::test]
async fn odd_names_take_read_as_well() {
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    std::fs::create_dir_all(root.join("Plain/odd\tfolder")).unwrap();
    std::fs::create_dir_all(root.join("Away")).unwrap();
    for name in ["Icon\r", "there.txt"] {
        std::fs::write(root.join("Plain").join(name), b"x").unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let rule = |set: serde_json::Value, deny: bool| {
        json!({"principal_type": "user", "principal_id": bob_id, "grant": set,
            "is_deny": deny, "resource_type": "storage", "resource_id": sid})
    };
    let off_limits = |path: &str| {
        let mut v = rule(json!({"read": true}), true);
        v["resource_type"] = "file".into();
        v["storage_id"] = sid.into();
        v["path"] = path.into();
        v
    };
    for r in [
        rule(json!({"read": true, "write_meta": true}), false),
        off_limits("Plain/"),
        off_limits("Away/"),
    ] {
        let r = a.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let scan = format!("/api/storages/{sid}/scan");
    assert_eq!(a.post(&scan, json!({})).await.status, StatusCode::ACCEPTED);
    while env.state.jobs.is_running(sid) {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    std::fs::remove_dir(root.join("Away")).unwrap();
    let id_of = |path: &str| -> i64 {
        let sql = "SELECT id FROM files WHERE path=?";
        let id = env
            .db
            .read_sync(|c| Ok(c.query_row(sql, [path], |r| r.get(0))?));
        id.unwrap_or_else(|e| panic!("{path:?}: {e}"))
    };
    let tagged = || -> i64 {
        let sql = "SELECT count(*) FROM file_fields";
        let n = env
            .db
            .read_sync(|c| Ok(c.query_row(sql, [], |r| r.get(0))?));
        n.unwrap()
    };
    let ft = a.post("/api/field-types", json!({"name": "k"})).await;
    let ft = ft.json()["id"].clone();
    let value = json!({"field_type_id": ft, "value": "v"});
    let v = a.post("/api/field-values", value).await.json()["id"].clone();
    let field = json!({"field_type_id": ft, "field_value_id": v});
    let cover = json!({"thumbnail_path": "GameA/art/pic.png"});
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;

    let paths = [
        "Plain/there.txt",
        "Plain/Icon\r",
        "Plain/odd\tfolder/",
        "Away/",
    ];
    let mut answers = Vec::new();
    for path in paths {
        let file = format!("/api/files/{}", id_of(path));
        for (what, r) in [
            ("see", bob.get(&file).await),
            (
                "tag",
                bob.post(&format!("{file}/fields"), field.clone()).await,
            ),
            ("untag", bob.delete(&format!("{file}/fields/{ft}")).await),
            (
                "cover",
                bob.put(&format!("{file}/thumbnail"), cover.clone()).await,
            ),
        ] {
            answers.push((what, path, r.status.as_u16()));
        }
    }
    for answer in &answers {
        let (what, path, _) = *answer;
        assert_eq!(*answer, (what, path, 403), "{answers:?}");
    }
    assert_eq!(tagged(), 0);

    // Whoever may read them tags them by their number, like all that is gone:
    // the disk cannot be asked about such a name either.
    for path in paths {
        let fields = format!("/api/files/{}/fields", id_of(path));
        let r = a.post(&fields, field.clone()).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{path:?}");
    }
    assert_eq!(tagged(), 4);
}

/// A symlink in the library leads nowhere the rules do not.
#[cfg(unix)]
#[tokio::test]
async fn links_do_not_lead_around_a_deny() {
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    std::fs::create_dir_all(root.join("Secret/Plans")).unwrap();
    std::fs::create_dir_all(root.join("Public")).unwrap();
    std::fs::write(root.join("Secret/Plans/budget.txt"), b"secret").unwrap();
    std::fs::write(root.join("Secret/film.mp4"), b"secret").unwrap();
    std::fs::write(root.join("Secret/p.png"), png(9, 9)).unwrap();
    for (to, name) in [
        ("../Secret", "link"),
        ("../Secret/p.png", "top.png"),
        ("../Secret/film.mp4", "film.mp4"),
        ("../GameA", "game"),
    ] {
        std::os::unix::fs::symlink(to, root.join("Public").join(name)).unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let mut rule = json!({"principal_type": "user", "principal_id": bob_id,
        "grant": {"read": true, "write_meta": true, "manage": true, "transcode": true},
        "resource_type": "storage", "resource_id": sid});
    let r = a.post("/api/permissions", rule.clone()).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let ft = a.post("/api/field-types", json!({"name": "k"})).await;
    let ft = ft.json()["id"].clone();
    let value = json!({"field_type_id": ft, "value": "v"});
    let v = a.post("/api/field-values", value).await.json()["id"].clone();
    let tag = |path: &str| json!({"path": path, "field_type_id": ft, "field_value_id": v});
    let tags = format!("/api/storages/{sid}/tags");
    let mut ids = Vec::new();
    for path in ["Public/top.png", "Public/link/Plans/budget.txt"] {
        let r = a.post(&tags, tag(path)).await;
        ids.push(r.json()["file_id"].as_i64().unwrap());
    }
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let public = format!("/api/files?storage_id={sid}&path=Public");
    let names = |list: serde_json::Value| -> Vec<String> {
        let entries = list["entries"].as_array().unwrap().iter();
        entries
            .map(|e| e["path"].as_str().unwrap().to_string())
            .collect()
    };
    let mut gets = vec![format!("{public}/link"), format!("{public}/link/Plans")];
    for path in ["Public/top.png", "Public/link/Plans/budget.txt"] {
        for what in ["raw", "preview", "text", "tags"] {
            gets.push(format!("/api/storages/{sid}/{what}?path={path}"));
        }
    }
    gets.push(format!("/api/storages/{sid}/thumbnail?path=Public/top.png"));
    for id in &ids {
        for what in ["", "/raw", "/preview", "/text", "/fields"] {
            gets.push(format!("/api/files/{id}{what}"));
        }
    }
    gets.push(format!("/api/files/{}/thumbnail", ids[0]));
    // Who may read both sees no difference.
    for url in &gets {
        assert_eq!(bob.get(url).await.status, StatusCode::OK, "{url}");
    }
    assert_eq!(names(bob.get(&public).await.json()).len(), 4);

    rule["is_deny"] = true.into();
    rule["resource_type"] = "file".into();
    rule["storage_id"] = sid.into();
    rule["path"] = "Secret/".into();
    let r = a.post("/api/permissions", rule).await;
    assert_eq!(r.status, StatusCode::CREATED);
    // Nor does he learn what is not there.
    gets.push(format!("{public}/link/nothing"));
    gets.push(format!("/api/storages/{sid}/raw?path=Public/link/nothing"));
    gets.push(format!("/api/storages/{sid}/video?path=Public/film.mp4"));
    for url in &gets {
        assert_eq!(bob.get(url).await.status, StatusCode::FORBIDDEN, "{url}");
    }
    let r = bob.get(&format!("{public}/nothing")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    for path in ["Public/top.png", "Public/link", "Public/link/nothing"] {
        let r = bob.post(&tags, tag(path)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
        let body = json!({"targets": [{"storage_id": sid, "path": path}],
            "apply": [{"field_type_id": ft, "field_value_id": v}]});
        let r = bob.post("/api/tags/batch", body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
    }
    let field = json!({"field_type_id": ft, "field_value_id": v});
    let url = format!("/api/files/{}/fields", ids[0]);
    assert_eq!(bob.post(&url, field).await.status, StatusCode::FORBIDDEN);
    let scan = format!("/api/storages/{sid}/scan");
    let r = bob.post(&scan, json!({"path": "Public/link"})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // The other link still works, and has the rights of both places.
    assert_eq!(names(bob.get(&public).await.json()), ["Public/game/"]);
    let game = bob.get(&format!("{public}/game")).await.json();
    assert_eq!(names(game.clone()).len(), 3);
    // But not even who may manage both can scan through it.
    let r = bob.post(&scan, json!({"path": "Public/game/art"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"], filetag_server::ingest::BEHIND_LINK);
    assert_eq!(game["can"]["write_meta"], true);
    let explain = "/api/permissions/effective?resource_type=file";
    let url = format!("{explain}&user_id={bob_id}&storage_id={sid}&path=Public/link");
    assert_eq!(a.get(&url).await.json()["effective"]["read"], false);

    // What is gone can still be looked up by its number.
    std::fs::remove_file(root.join("Public/top.png")).unwrap();
    let url = format!("/api/files/{}", ids[0]);
    assert_eq!(bob.get(&url).await.status, StatusCode::OK);
}

/// One link leads to the next: a deny holds for every place on the way, not
/// only for the last.
#[cfg(unix)]
#[tokio::test]
async fn a_chain_of_links_does_not_lead_around_a_deny() {
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    for d in ["Public", "Mid/sub", "Archive"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(root.join("Archive/a.txt"), b"kept").unwrap();
    std::fs::write(root.join("Archive/p.png"), png(9, 9)).unwrap();
    for (to, link) in [
        ("../Mid", "Public/l1"),
        ("../Archive", "Mid/l2"),
        ("../Archive/a.txt", "Mid/f.txt"),
        ("../../Archive", "Mid/sub/l3"),
        // The second link is in what the first one says.
        ("../Mid/l2", "Public/short"),
        ("../Mid/sub/../l2/a.txt", "Public/s.txt"),
        // Nothing of `Mid` is used on this way.
        ("../Archive", "Public/direct"),
    ] {
        std::os::unix::fs::symlink(to, root.join(link)).unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let mut who = std::collections::HashMap::new();
    for name in ["bob", "erin", "dave"] {
        who.insert(name, new_user(&mut a, name).await);
    }
    let rule = |name: &str, path: &str, set: &str, deny: bool| {
        json!({"principal_type": "user", "principal_id": who[name], "grant": {set: true},
            "is_deny": deny, "resource_type": "file", "storage_id": sid, "path": path})
    };
    for r in [
        rule("bob", "Public/", "read", false),
        rule("erin", "", "admin", false),
    ] {
        let r = a.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let mut erin = Client::new(&env);
    erin.login("erin", "password-1").await;

    let list = |path: &str| format!("/api/files?storage_id={sid}&path={path}");
    let get = |what: &str, path: &str| format!("/api/storages/{sid}/{what}?path={path}");
    let mut through = vec![
        list("Public/l1/l2"),
        list("Public/l1/sub/l3"),
        list("Public/short"),
        get("thumbnail", "Public/l1/l2/p.png"),
        get("thumbnail", "Public/short/p.png"),
    ];
    for path in [
        "Public/l1/l2/a.txt",
        "Public/l1/f.txt",
        "Public/l1/sub/l3/a.txt",
        "Public/short/a.txt",
        "Public/s.txt",
    ] {
        for what in ["raw", "preview", "text", "tags"] {
            through.push(get(what, path));
        }
    }
    let direct = [
        list("Public/direct"),
        get("raw", "Public/direct/a.txt"),
        get("thumbnail", "Public/direct/p.png"),
    ];
    // Who is refused nowhere sees no difference.
    for url in through.iter().chain(&direct) {
        assert_eq!(bob.get(url).await.status, StatusCode::OK, "{url}");
    }
    let names = |list: serde_json::Value| -> Vec<String> {
        let entries = list["entries"].as_array().unwrap().iter();
        entries
            .map(|e| e["path"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names(bob.get(&list("Public")).await.json()).len(), 4);
    let r = rule("dave", "Public/l1/l2/", "read", false);
    let r = erin.post("/api/permissions", r).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let granted = format!("/api/permissions/{}", r.json()["id"]);
    assert_eq!(a.delete(&granted).await.status, StatusCode::NO_CONTENT);

    for name in ["bob", "erin"] {
        let r = a.post("/api/permissions", rule(name, "Mid/", "read", true));
        assert_eq!(r.await.status, StatusCode::CREATED);
    }
    // Nor does he learn what is not there.
    through.push(list("Public/l1/l2/nothing"));
    through.push(get("raw", "Public/short/nothing"));
    for url in &through {
        assert_eq!(bob.get(url).await.status, StatusCode::FORBIDDEN, "{url}");
    }
    for url in &direct {
        assert_eq!(bob.get(url).await.status, StatusCode::OK, "{url}");
    }
    let shown = names(bob.get(&list("Public")).await.json());
    assert_eq!(shown, ["Public/direct/"]);
    let explain = "/api/permissions/effective?resource_type=file";
    for (path, read) in [("Public/l1/l2", false), ("Public/direct", true)] {
        let url = format!(
            "{explain}&user_id={}&storage_id={sid}&path={path}",
            who["bob"]
        );
        let set = a.get(&url).await.json();
        assert_eq!(set["effective"]["read"], read, "{path}");
    }
    // Nor can who is refused on the way hand it out.
    for path in ["Public/l1/l2/", "Public/short/", "Public/s.txt"] {
        let r = erin.post("/api/permissions", rule("dave", path, "read", false));
        assert_eq!(r.await.status, StatusCode::FORBIDDEN, "{path}");
    }
    let r = erin.post(
        "/api/permissions",
        rule("dave", "Public/direct/", "read", false),
    );
    assert_eq!(r.await.status, StatusCode::CREATED);
}

/// Nor does a symlink lead around the restrictions of whoever hands out rights:
/// what is refused to them where it leads, they cannot open to others.
#[cfg(unix)]
#[tokio::test]
async fn a_link_hands_out_nothing_refused_where_it_leads() {
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    for d in ["Top/Secret", "Public/old/Secret", "Public/old/Open"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::create_dir_all(root.join("Top/Open")).unwrap();
    std::fs::create_dir_all(root.join("Public/new")).unwrap();
    std::fs::write(root.join("Top/Secret/s.txt"), b"topsecret").unwrap();
    for (to, name) in [
        ("../Top/Secret", "link"),
        ("../Top/Secret", "part"),
        ("../Top/Secret/s.txt", "s.txt"),
        ("../Top", "above"),
        ("../Top/Open", "open"),
    ] {
        std::os::unix::fs::symlink(to, root.join("Public").join(name)).unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let mut who = std::collections::HashMap::new();
    for name in ["erin", "frank", "gina", "dave"] {
        who.insert(name, new_user(&mut a, name).await);
    }
    let rule = |name: &str, path: &str, set: &str, deny: bool| {
        json!({"principal_type": "user", "principal_id": who[name], "grant": {set: true},
            "is_deny": deny, "resource_type": "file", "storage_id": sid, "path": path})
    };
    let me = a.get("/api/auth/me").await.json()["user"]["id"].clone();
    let mut own = rule("erin", "Top/Secret/", "read", true);
    own["principal_id"] = me;
    for r in [
        rule("erin", "", "admin", false),
        rule("erin", "Top/Secret/", "read", true),
        // The rules say nothing to frank about where the links lead.
        rule("frank", "Public/", "admin", false),
        own,
    ] {
        let r = a.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let id_of = |path: &str| {
        let path = path.to_string();
        let find = move |c: &mut filetag_server::db::Connection| {
            let sql = "INSERT INTO files(storage_id,path,is_dir) VALUES (?1,?2,?3)
                       ON CONFLICT DO NOTHING";
            let values = filetag_server::db::params![sid, path, path.ends_with('/')];
            c.execute(sql, values)?;
            let sql = "SELECT id FROM files WHERE path=?";
            Ok(c.query_row(sql, [&path], |r| r.get::<_, i64>(0))?)
        };
        env.db.write_sync(find).unwrap()
    };
    let by_id = |name: &str, path: &str, set: &str| {
        json!({"principal_type": "user", "principal_id": who[name], "grant": {set: true},
            "resource_type": "file", "resource_id": id_of(path)})
    };
    let mut erin = Client::new(&env);
    erin.login("erin", "password-1").await;
    let mut frank = Client::new(&env);
    frank.login("frank", "password-1").await;
    let mut gina = Client::new(&env);
    gina.login("gina", "password-1").await;
    let mut dave = Client::new(&env);
    dave.login("dave", "password-1").await;
    let secret = format!("/api/storages/{sid}/text?path=Public/link/s.txt");

    for path in [
        "Public/link/",
        "Public/s.txt",
        "Public/above/",
        // Not there yet.
        "Public/link/later/",
    ] {
        for set in ["read", "admin"] {
            if !path.contains("later") {
                let r = erin
                    .post("/api/permissions", rule("dave", path, set, false))
                    .await;
                assert_eq!(r.status, StatusCode::FORBIDDEN, "{set} on {path}");
            }
            let r = erin
                .post("/api/permissions", by_id("dave", path, set))
                .await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{set} on {path} by id");
        }
    }
    assert_eq!(dave.get(&secret).await.status, StatusCode::FORBIDDEN);
    // What is not refused there she may hand out, as may those who are refused
    // nothing there, and a system administrator.
    for path in ["Public/link/", "Public/above/"] {
        let r = by_id("dave", path, "write_meta");
        let r = erin.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED, "{path}");
    }
    let r = by_id("dave", "Public/open/", "read");
    let r = erin.post("/api/permissions", r).await;
    assert_eq!(r.status, StatusCode::CREATED);
    for c in [&mut frank, &mut a] {
        let r = by_id("dave", "Public/link/", "read");
        let r = c.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
        assert_eq!(dave.get(&secret).await.status, StatusCode::OK);
        let url = format!("/api/permissions/{}", r.json()["id"]);
        assert_eq!(c.delete(&url).await.status, StatusCode::NO_CONTENT);
    }

    // The same for a deny: anybody may set it, but not lift it. By its number:
    // asking by name would tell her what is in a folder she may not read.
    let deny_by_id = |name: &str, path: &str, set: &str| {
        let mut r = by_id(name, path, set);
        r["is_deny"] = true.into();
        r
    };
    let r = rule("dave", "Public/link/", "read", true);
    let r = erin.post("/api/permissions", r).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = deny_by_id("dave", "Public/link/", "read");
    let r = erin.post("/api/permissions", r).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let deny = format!("/api/permissions/{}", r.json()["id"]);
    assert_eq!(erin.delete(&deny).await.status, StatusCode::FORBIDDEN);
    let relink = |from: &str, to: &str| {
        let url = format!("/api/files/{}/relink", id_of(from));
        (url, json!({ "path": to }))
    };
    let (url, body) = relink("Public/link/", "Public/new");
    assert_eq!(erin.post(&url, body).await.status, StatusCode::FORBIDDEN);
    assert_eq!(a.delete(&deny).await.status, StatusCode::NO_CONTENT);

    // Nor may gina, who administers only something in what she moves.
    for set in ["read", "manage"] {
        let r = a.post("/api/permissions", rule("gina", "", set, false));
        assert_eq!(r.await.status, StatusCode::CREATED);
    }
    for r in [
        by_id("gina", "Public/part/s.txt", "admin"),
        by_id("gina", "Public/new/s.txt", "admin"),
        // By their numbers as well: he is refused `read` there himself.
        deny_by_id("gina", "Top/Secret/", "read"),
        deny_by_id("dave", "Public/part/s.txt", "read"),
    ] {
        let r = a.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let (url, body) = relink("Public/part/", "Public/new");
    let r = gina.post(&url, body).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let why = r.json()["error"].clone();
    assert!(why.as_str().unwrap().contains("permission rules"), "{why}");

    // Nor does a grant get there by being moved, itself or with what is above.
    let r = rule("dave", "Public/old/Secret/", "read", false);
    let r = erin.post("/api/permissions", r).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let grant = format!("/api/permissions/{}", r.json()["id"]);
    for (from, to) in [
        ("Public/old/Secret/", "Public/link"),
        ("Public/old/", "Public/above"),
    ] {
        let (url, body) = relink(from, to);
        let r = erin.post(&url, body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{from}");
    }
    assert_eq!(erin.delete(&grant).await.status, StatusCode::NO_CONTENT);
    let r = rule("dave", "Public/old/Open/", "read", false);
    let r = erin.post("/api/permissions", r).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let (url, body) = relink("Public/old/", "Public/above");
    assert_eq!(erin.post(&url, body).await.status, StatusCode::OK);
    assert_eq!(dave.get(&secret).await.status, StatusCode::FORBIDDEN);
}

/// Links that collect a selection for somebody open what they lead to, though
/// no rule there mentions them; a refusal there still counts, whether of the
/// action itself or of the `admin` it would follow from.
#[cfg(unix)]
#[tokio::test]
async fn a_selection_is_shared_through_links() {
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    std::fs::create_dir_all(root.join("Library/Album/Private")).unwrap();
    std::fs::create_dir_all(root.join("ForBob")).unwrap();
    std::fs::write(root.join("Library/Album/c.png"), png(9, 9)).unwrap();
    std::fs::write(root.join("Library/Album/Private/d.png"), png(9, 9)).unwrap();
    std::os::unix::fs::symlink("../Library/Album", root.join("ForBob/Album")).unwrap();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let rule = |path: &str, set: &str, deny: bool| {
        json!({"principal_type": "user", "principal_id": bob_id, "grant": {set: true},
            "is_deny": deny, "resource_type": "file", "storage_id": sid, "path": path})
    };
    let granted = a
        .post("/api/permissions", rule("ForBob/", "read", false))
        .await;
    assert_eq!(granted.status, StatusCode::CREATED);
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;

    let list = |path: &str| format!("/api/files?storage_id={sid}&path={path}");
    let raw = |path: &str| format!("/api/storages/{sid}/raw?path={path}");
    let effective = format!(
        "/api/permissions/effective?user_id={bob_id}&resource_type=file&storage_id={sid}&path=ForBob/Album/"
    );
    let found = bob.get(&list("ForBob/")).await.json();
    assert_eq!(found["entries"][0]["path"], "ForBob/Album/");
    for url in [
        list("ForBob/Album/"),
        list("ForBob/Album/Private/"),
        raw("ForBob/Album/c.png"),
    ] {
        assert_eq!(bob.get(&url).await.status, StatusCode::OK, "{url}");
    }
    let r = bob.get(&raw("ForBob/Album/nothing")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let set = a.get(&effective).await.json();
    assert_eq!(set["effective"]["read"], true);
    assert_eq!(set["effective"]["write_meta"], false);
    // Only what the link shows, not the place itself.
    for url in [list("Library/"), raw("Library/Album/c.png")] {
        assert_eq!(bob.get(&url).await.status, StatusCode::FORBIDDEN, "{url}");
    }

    let r = a
        .post(
            "/api/permissions",
            rule("Library/Album/Private/", "read", true),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let found = bob.get(&list("ForBob/Album/")).await.json();
    assert_eq!(found["entries"].as_array().unwrap().len(), 1, "{found}");
    let private = raw("ForBob/Album/Private/d.png");
    assert_eq!(bob.get(&private).await.status, StatusCode::FORBIDDEN);

    // What `admin` gives on the way ends where `admin` is refused.
    let id = granted.json()["id"].clone();
    let gone = a.delete(&format!("/api/permissions/{id}")).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    let r = a
        .post("/api/permissions", rule("ForBob/", "admin", false))
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let album = raw("ForBob/Album/c.png");
    assert_eq!(bob.get(&album).await.status, StatusCode::OK);
    let r = a
        .post("/api/permissions", rule("Library/", "admin", true))
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(bob.get(&album).await.status, StatusCode::FORBIDDEN);
    let set = a.get(&effective).await.json();
    assert_eq!(set["effective"]["read"], false);
}

/// Whoever holds `admin` anywhere is told that it takes two-step verification,
/// unless it is taken from them in the same place.
#[tokio::test]
async fn admins_of_one_storage_hear_about_required_2fa() {
    let env = setup_with(|c| c.require_admin_2fa = true);
    let mut a = admin(&env).await;
    env.db
        .write_sync(|c| {
            Ok(c.execute_batch(
                "INSERT INTO storage_providers(name,type,root_path) VALUES ('s','local','/r');
                 INSERT INTO user_2fa(user_id,totp_secret,is_enabled) VALUES (1,'x',TRUE);
                 INSERT INTO groups(name) VALUES ('team');",
            )?)
        })
        .unwrap();
    let (stef, bob) = (
        new_user(&mut a, "stef").await,
        new_user(&mut a, "bob").await,
    );
    let sid = a.get("/api/storages").await.json()[0]["id"].clone();
    let team = a.get("/api/groups").await.json()[0]["id"].clone();
    let r = a
        .post(
            &format!("/api/groups/{team}/members"),
            json!({"user_id": stef}),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let mut told = Vec::new();
    for (kind, who, set, deny) in [
        ("user", bob, "read", false),
        ("group", team.as_i64().unwrap(), "admin", false),
        ("user", stef, "admin", true),
    ] {
        let rule = json!({"principal_type": kind, "principal_id": who, "grant": {set: true},
            "is_deny": deny, "resource_type": "storage", "resource_id": sid});
        let r = a.post("/api/permissions", rule).await;
        assert_eq!(r.status, StatusCode::CREATED);
        for name in ["bob", "stef"] {
            let mut c = Client::new(&env);
            c.login(name, "password-1").await;
            told.push(c.get("/api/auth/me").await.json()["admin_needs_2fa"] == true);
        }
    }
    assert_eq!(told, [false, false, false, true, false, false]);
}

/// Ids of folders tell nobody where a rule was, least of all once it is gone.
#[tokio::test]
async fn the_audit_log_says_where_a_rule_was() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob = new_user(&mut a, "bob").await;
    let rule = json!({"principal_type": "user", "principal_id": bob, "grant": {"read": true},
        "is_deny": true, "resource_type": "file", "storage_id": sid, "path": "GameA"});
    let before = audited(&mut a, 0).await.len();
    let id = a.post("/api/permissions", rule).await.json()["id"].clone();
    let r = a.delete(&format!("/api/permissions/{id}")).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let log = audited(&mut a, before).await;
    assert_eq!(log.len(), 2);
    for (action, detail) in &log {
        assert_eq!(
            (&detail["storage_id"], &detail["path"]),
            (&json!(sid), &json!("GameA/")),
            "{action}"
        );
    }
}

/// Forgetting an item is no way to drop a deny one may not lift.
#[tokio::test]
async fn forgetting_an_item_lifts_no_deny() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let carol_id = new_user(&mut a, "carol").await;
    let rule = |who: i64, path: Option<&str>, set: &str, deny: bool| {
        let mut v = json!({"principal_type": "user", "principal_id": who, "grant": {set: true},
            "is_deny": deny, "resource_type": "storage", "resource_id": sid});
        if let Some(p) = path {
            v["resource_type"] = "file".into();
            v["storage_id"] = sid.into();
            v["path"] = p.into();
        }
        v
    };
    for r in [
        rule(bob_id, None, "admin", false),
        rule(bob_id, Some("GameA/"), "read", true),
        rule(carol_id, Some("GameB/"), "read", true),
    ] {
        let r = a.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let ids = env
        .db
        .write_sync(|c| {
            c.execute("UPDATE files SET path_status='missing'", [])?;
            let mut st = c.prepare("SELECT id FROM files ORDER BY path")?;
            let ids = st.query_map([], |r| r.get(0))?;
            Ok(ids.collect::<rusqlite::Result<Vec<i64>>>()?)
        })
        .unwrap();
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let forget = format!("/api/storages/{sid}/missing/forget");
    let r = bob.post(&forget, json!({ "ids": [ids[0]] })).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // What he could revoke he may forget; a system administrator, anything.
    let r = bob.post(&forget, json!({ "ids": [ids[1]] })).await;
    assert_eq!((r.status, &r.json()["count"]), (StatusCode::OK, &json!(1)));
    let r = a.post(&forget, json!({ "ids": [ids[0]] })).await;
    assert_eq!((r.status, &r.json()["count"]), (StatusCode::OK, &json!(1)));
}

/// PostgreSQL cannot index names of any length. Longer ones from before the
/// limit go on as they are.
#[tokio::test]
async fn names_and_addresses_have_a_limit() {
    let env = setup();
    let mut a = admin(&env).await;
    let person = |name: &str, email: &str| json!({"username": name, "email": email, "password": "password123"});
    for (len, status) in [(254, 201), (255, 400), (100_000, 400)] {
        let name = format!("u{len}");
        let r = a.post("/api/users", person(&name, &"é".repeat(len))).await;
        assert_eq!(r.status, status, "e-mail of {len}");
        if status == 400 {
            assert_eq!(r.json()["error"], "email too long");
        }
    }
    for (len, status) in [(200, 201), (201, 400), (100_000, 400)] {
        let r = a
            .post("/api/groups", json!({"name": "組".repeat(len)}))
            .await;
        assert_eq!(r.status, status, "group of {len}");
        if status == 400 {
            assert_eq!(r.json()["error"], "name too long");
        }
    }
    env.db
        .write_sync(|c| {
            c.execute(
                "UPDATE users SET email=? WHERE username='u254'",
                ["x".repeat(2000)],
            )?;
            c.execute("UPDATE groups SET name=?", ["g".repeat(2000)])?;
            Ok(())
        })
        .unwrap();
    let users = a.get("/api/users").await.json();
    let id = users[1]["id"].as_i64().unwrap();
    let group = a.get("/api/groups").await.json()[0]["id"].as_i64().unwrap();
    let r = a
        .post(
            &format!("/api/groups/{group}/members"),
            json!({"user_id": id}),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = a
        .put(
            &format!("/api/users/{id}"),
            json!({"password": "password456"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let mut c = Client::new(&env);
    assert_eq!(c.login("u254", "password456").await.status, StatusCode::OK);
    // Nor can it look for a NUL character.
    assert_eq!(c.delete("/api/auth/sessions/%00").await.status, 404);
}

/// What counts is the file that is sent, not what was at its path when the
/// rules were looked up.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn swapping_a_file_for_a_link_does_not_get_around_a_deny() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let env = setup();
    let root = std::path::PathBuf::from(&env.root);
    let same = |dir: &str, text: &str| {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join("t.txt"), text).unwrap();
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(text, options).unwrap();
        let zip = zip.finish().unwrap().into_inner();
        std::fs::write(root.join(dir).join("z.zip"), zip).unwrap();
        let side = if text == "secret" { 9 } else { 5 };
        std::fs::write(root.join(dir).join("p.png"), png(side, side)).unwrap();
    };
    same("Secret", "secret");
    same("plain", "public");
    std::fs::create_dir(root.join("Mine")).unwrap();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let mut rule = json!({"principal_type": "user", "principal_id": bob_id,
        "grant": {"read": true}, "resource_type": "storage", "resource_id": sid});
    let r = a.post("/api/permissions", rule.clone()).await;
    assert_eq!(r.status, StatusCode::CREATED);
    rule["is_deny"] = true.into();
    rule["resource_type"] = "file".into();
    rule["storage_id"] = sid.into();
    rule["path"] = "Secret/".into();
    let r = a.post("/api/permissions", rule).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;

    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let swapping = std::thread::spawn({
        let (stop, mine) = (stop.clone(), root.join("Mine"));
        move || {
            let put = |to: &str, name: &str| {
                std::os::unix::fs::symlink(to, mine.join("new")).unwrap();
                std::fs::rename(mine.join("new"), mine.join(name)).unwrap();
            };
            while !stop.load(Ordering::Relaxed) {
                for from in ["../plain", "../Secret"] {
                    put(from, "dir");
                }
            }
        }
    });
    let mut sent = 0;
    std::fs::write(root.join("Secret/secret.txt"), "").unwrap();
    for i in 0..500 {
        let (what, file) = [
            ("raw", "t.txt"),
            ("text", "t.txt"),
            ("archive", "z.zip"),
            ("thumbnail", "p.png"),
            ("list", ""),
        ][i % 5];
        let url = match what {
            "list" => format!("/api/files?storage_id={sid}&path=Mine/dir/"),
            _ => format!("/api/storages/{sid}/{what}?path=Mine/dir/{file}"),
        };
        let r = bob.get(&url).await;
        if r.status != StatusCode::OK {
            continue;
        }
        sent += 1;
        let secret = match what {
            "thumbnail" => image::load_from_memory(&r.body).unwrap().height() == 9,
            _ => String::from_utf8_lossy(&r.body).contains("secret"),
        };
        assert!(!secret, "request {i}: {what}");
    }
    stop.store(true, Ordering::Relaxed);
    swapping.join().unwrap();
    assert!(sent > 0);
}

/// Forgetting a folder with what is below it takes along only what one could
/// forget on its own, and may see.
#[tokio::test]
async fn forgetting_a_folder_leaves_what_is_off_limits() {
    let env = setup();
    let lib = std::path::Path::new(&env.root);
    for d in ["Gone/Carol", "Gone/Fixed", "Gone/Secret", "Ruled"] {
        std::fs::create_dir_all(lib.join(d)).unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = new_user(&mut a, "bob").await;
    let carol_id = new_user(&mut a, "carol").await;
    let rule = |who: i64, path: &str, set: serde_json::Value, deny: bool| {
        json!({"principal_type": "user", "principal_id": who, "grant": set, "is_deny": deny,
            "resource_type": "file", "storage_id": sid, "path": path})
    };
    for r in [
        json!({"principal_type": "user", "principal_id": bob_id, "resource_type": "storage",
            "resource_id": sid, "grant": {"read": true, "manage": true}}),
        rule(carol_id, "Gone/Carol/", json!({"read": true}), false),
        rule(bob_id, "Gone/Fixed/", json!({"manage": true}), true),
        rule(bob_id, "Gone/Secret/", json!({"read": true}), true),
        rule(carol_id, "Ruled/", json!({"read": true}), false),
    ] {
        let r = a.post("/api/permissions", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    for d in ["Gone", "Ruled"] {
        std::fs::remove_dir_all(lib.join(d)).unwrap();
    }
    env.db
        .write_sync(move |c| {
            Ok(c.execute_batch(&format!(
                "INSERT INTO files(storage_id,path,is_dir) VALUES ({sid},'Gone/',TRUE),
                   ({sid},'Gone/a.txt',FALSE),({sid},'Gone/Carol/b.txt',FALSE),({sid},'Gone/Fixed/c.txt',FALSE),
                   ({sid},'Gone/Secret/d.txt',FALSE),({sid},'Gone2/',TRUE),({sid},'Ruled/e.txt',FALSE);
                 UPDATE files SET path_status='missing';
                 INSERT INTO files(storage_id,path,is_dir) VALUES ({sid},'Gone/found.txt',FALSE);"
            ))?)
        })
        .unwrap();
    let rows = || {
        let rows = env.db.read_sync(|c| {
            let mut st = c.prepare("SELECT path, id FROM files WHERE path <> ''")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<std::collections::BTreeMap<String, i64>>>()?)
        });
        rows.unwrap()
    };
    let ids = rows();
    let forget = format!("/api/storages/{sid}/missing/forget");
    let below = |path: &str, dry: bool| json!({"ids": [ids[path]], "below": true, "dry_run": dry});
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;

    // What he names must be his to forget.
    for path in ["Ruled/", "Gone/Fixed/"] {
        for dry in [true, false] {
            let r = bob.post(&forget, below(path, dry)).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
        }
    }
    assert_eq!(rows(), ids);
    for dry in [true, false] {
        assert_eq!(rows(), ids);
        let r = bob.post(&forget, below("Gone/", dry)).await;
        assert_eq!((r.status, &r.json()["count"]), (StatusCode::OK, &json!(3)));
    }
    let mut left = ids.clone();
    left.retain(|path, _| !["Gone/", "Gone/a.txt", "Gone/Carol/b.txt"].contains(&&**path));
    assert_eq!(rows(), left);
    let r = a.post(&forget, below("Ruled/", false)).await;
    assert_eq!((r.status, &r.json()["count"]), (StatusCode::OK, &json!(2)));
}

/// Password checks wait in one queue. One client signing in again and again,
/// even rightly, must not fill it.
#[tokio::test]
async fn one_client_cannot_fill_the_queue_for_signing_in() {
    let env = setup_with(|c| c.trust_proxy = 1);
    let mut signed_in = Client::new(&env);
    assert_eq!(
        signed_in.login("admin", ADMIN_PASS).await.status,
        StatusCode::OK
    );
    let mut tries = tokio::task::JoinSet::new();
    let mut start = |uri: &'static str, body: serde_json::Value, ip: &'static str| {
        let mut c = Client::new(&env);
        c.cookies = signed_in.cookies.clone();
        tries.spawn(async move {
            let from = [
                ("x-forwarded-for", ip),
                ("host", "files.example"),
                ("origin", "https://files.example"),
            ];
            (ip, c.req(Method::POST, uri, Some(body), &from).await.status)
        });
    };
    let right = json!({"username": "admin", "password": ADMIN_PASS});
    for _ in 0..8 {
        start("/api/auth/login", right.clone(), "10.0.0.1");
    }
    start("/api/auth/login", right, "10.0.0.2");
    // The same queue.
    let change = json!({"current": "wrong", "new": "password-1"});
    let add = json!({"password": "wrong"});
    for _ in 0..3 {
        start("/api/auth/password", change.clone(), "10.0.0.3");
        start("/api/auth/passkeys/start", add.clone(), "10.0.0.3");
    }
    let done = tries.join_all().await;
    let count = |ip, status| done.iter().filter(|d| **d == (ip, status)).count();
    assert_eq!(count("10.0.0.1", StatusCode::OK), 5);
    assert_eq!(count("10.0.0.1", StatusCode::TOO_MANY_REQUESTS), 3);
    assert_eq!(count("10.0.0.2", StatusCode::OK), 1);
    assert_eq!(count("10.0.0.3", StatusCode::TOO_MANY_REQUESTS), 1);
}

/// Anybody can send these, so the server keeps little of them in memory.
#[tokio::test]
async fn requests_for_signing_in_are_small() {
    let env = setup();
    let mut c = Client::new(&env);
    let r = c.login("admin", &"x".repeat(17 << 10)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"], "too much at once");
    // The others may be longer.
    let mut a = admin(&env).await;
    let body = json!({"name": "g", "description": "x".repeat(17 << 10)});
    assert_eq!(
        a.post("/api/groups", body).await.status,
        StatusCode::CREATED
    );
}

/// Sends `body` only once `meanwhile` is done, long after who sends it was checked.
async fn held_back(
    c: &Client,
    (method, uri): (Method, &str),
    body: &serde_json::Value,
    meanwhile: impl std::future::Future<Output = ()> + Send + 'static,
) -> StatusCode {
    let body = body.to_string();
    let rest = async move {
        meanwhile.await;
        Ok::<_, std::convert::Infallible>(body)
    };
    let request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", format!("ft_access={}", c.cookies["ft_access"]))
        .header("content-type", "application/json")
        .body(axum::body::Body::from_stream(futures_util::stream::once(
            rest,
        )))
        .unwrap();
    let r = tower::ServiceExt::oneshot(c.app.clone(), request).await;
    r.unwrap().status()
}

/// The rest of a request may come hours after its beginning. Whoever has lost
/// their session or their rights by then must not get anything done with it.
#[tokio::test]
async fn what_is_held_back_counts_for_nothing_later() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let eve = new_user(&mut a, "eve").await;
    let crew = a.post("/api/groups", json!({"name": "crew"})).await.json()["id"].clone();
    let member = format!("/api/groups/{crew}/members");
    let all = json!({"principal_type": "group", "principal_id": crew, "resource_type": "system",
                     "grant": {"admin": true, "manage": true, "read": true}});
    assert_eq!(
        a.post("/api/permissions", all).await.status,
        StatusCode::CREATED
    );
    let reset = json!({"password": "password-2", "reset_2fa": true});
    let made = json!({"username": "mallory", "email": "", "password": "password-1"});
    let right = json!({"principal_type": "user", "principal_id": eve, "resource_type": "system",
                       "grant": {"admin": true}});
    assert_eq!(sid, 1);
    let requests = [
        (Method::PUT, "/api/users/1", reset),
        (Method::POST, "/api/users", made),
        (Method::POST, "/api/permissions", right),
        (Method::POST, "/api/storages/1/scan", json!({})),
        (Method::POST, "/api/auth/2fa/enable", json!({"code": "1"})),
    ];
    for (method, uri, body) in requests {
        for (what, want) in [
            ("sign out", StatusCode::UNAUTHORIZED),
            ("leave the group", StatusCode::CONFLICT),
            ("close the account", StatusCode::UNAUTHORIZED),
        ] {
            a.post(&member, json!({ "user_id": eve })).await;
            let mut c = Client::new(&env);
            assert_eq!(c.login("eve", "password-1").await.status, StatusCode::OK);
            let mut same = Client::new(&env);
            same.cookies = c.cookies.clone();
            let mut other = Client::new(&env);
            other.cookies = a.cookies.clone();
            let leave = format!("{member}/{eve}");
            let meanwhile = async move {
                let r = match what {
                    "sign out" => same.post("/api/auth/logout", json!({})).await,
                    "leave the group" => other.delete(&leave).await,
                    _ => {
                        let off = json!({"is_active": false});
                        other.put(&format!("/api/users/{eve}"), off).await
                    }
                };
                assert_eq!(r.status, StatusCode::NO_CONTENT, "{what}");
            };
            let got = held_back(&c, (method.clone(), uri), &body, meanwhile).await;
            assert_eq!(got, want, "{uri}: {what}");
            let on = json!({"is_active": true});
            a.put(&format!("/api/users/{eve}"), on).await;
        }
    }
    let users = a.get("/api/users").await.json();
    assert_eq!(users.as_array().unwrap().len(), 2, "{users}");
    // Who is still there may take their time.
    let body = json!({"username": "bob", "email": "", "password": "password-1"});
    let got = held_back(&a, (Method::POST, "/api/users"), &body, async {}).await;
    assert_eq!(got, StatusCode::CREATED);
    assert_eq!(admin(&env).await.get("/api/auth/me").await.status, 200);
}
