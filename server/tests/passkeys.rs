//! Signing in with a passkey (§6.5), from the browser's question to the
//! session, with a device written for these tests. The single checks are tested
//! in `auth/webauthn.rs`.

mod common;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use common::authenticator::Authenticator;
use common::*;
use serde_json::{json, Value};
use tower::ServiceExt;

const HERE: &str = "https://files.example";
const LOGIN: &str = "/api/auth/passkey/login";
const LIST: &str = "/api/auth/passkeys";
const START: &str = "/api/auth/passkeys/start";

fn phone() -> Authenticator {
    Authenticator::new(HERE, -7)
}

/// An account with a passkey, signed in.
async fn user_with(env: &Env, a: &mut Client, name: &str) -> (i64, Client, Authenticator) {
    let new = json!({"username": name, "password": "password-1"});
    let id = a.post("/api/users", new).await.json()["id"].as_i64();
    let (mut c, mut device) = (Client::new(env), phone());
    c.login(name, "password-1").await;
    let r = add_passkey(&mut c, "password-1", &mut device).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    (id.unwrap(), c, device)
}

async fn ask(c: &mut Client) -> Value {
    let r = post_from(c, HERE, "/api/auth/passkey/start", json!({})).await;
    r.json()
}

async fn login_status(env: &Env, device: &Authenticator) -> StatusCode {
    passkey_login(&mut Client::new(env), device).await.status
}

/// Action and detail of the newest entries, the newest first.
async fn audited(a: &mut Client, n: usize) -> Vec<(String, Value)> {
    let log = a.get(&format!("/api/audit?limit={n}")).await.json();
    let entry = |e: &Value| {
        let detail = serde_json::from_str(e["detail"].as_str().unwrap_or("null"));
        (e["action"].as_str().unwrap().into(), detail.unwrap())
    };
    log.as_array().unwrap().iter().map(entry).collect()
}

#[tokio::test]
async fn from_adding_one_to_removing_it() {
    let env = setup();
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    for algorithm in [-48, -49, -50, -8, -7] {
        let mut device = Authenticator::new(HERE, algorithm);
        let r = add_passkey(&mut a, ADMIN_PASS, &mut device).await;
        assert_eq!(r.status, StatusCode::CREATED, "{algorithm}: {}", r.json());
        // Works without a user name, on a computer never seen before.
        let mut c = Client::new(&env);
        let r = passkey_login(&mut c, &device).await;
        assert_eq!(r.status, StatusCode::OK, "{algorithm}: {}", r.json());
        assert_eq!(r.json()["user"]["username"], "admin");
        assert_eq!(c.get("/api/users").await.status, StatusCode::OK);
    }
    let from = json!({"passkey": true, "ip": "10.0.0.1"});
    let added = json!({"name": "phone", "origin": HERE});
    assert_eq!(
        audited(&mut a, 2).await,
        [("login".into(), from), ("passkey.add".into(), added)]
    );

    let list = a.get(LIST).await.json();
    assert_eq!(list.as_array().unwrap().len(), 5);
    let one = &list[0];
    assert_eq!(
        (&one["name"], &one["origin"]),
        (&json!("phone"), &json!(HERE))
    );
    assert!(one["created_at"].is_string() && one["last_used_at"].is_string());

    let uri = format!("{LIST}/{}", one["id"]);
    let r = a.put(&uri, json!({"name": "  舊手機 "})).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(a.get(LIST).await.json()[0]["name"], "舊手機");
    for bad in ["  ".to_string(), "x".repeat(201)] {
        let r = a.put(&uri, json!({ "name": bad })).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }

    // Nobody else's.
    let (_, mut bob, device) = user_with(&env, &mut a, "bob").await;
    assert_eq!(bob.get(LIST).await.json().as_array().unwrap().len(), 1);
    for r in [
        bob.put(&uri, json!({"name": "mine"})).await,
        bob.delete(&uri).await,
    ] {
        assert_eq!(r.status, StatusCode::NOT_FOUND);
    }

    let id = bob.get(LIST).await.json()[0]["id"].clone();
    let r = bob.delete(&format!("{LIST}/{id}")).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let gone = ("passkey.remove".into(), json!({"name": "phone"}));
    assert_eq!(audited(&mut a, 1).await, [gone]);
    assert_eq!(login_status(&env, &device).await, StatusCode::UNAUTHORIZED);
}

/// Requests for signing in must be small (`DefaultBodyLimit`): these are the
/// longest key, signature and id, with a signature and certificates of the
/// device, which some send although we do not ask.
#[tokio::test]
async fn the_largest_ones_fit() {
    use common::authenticator::{b64, bytes, head, text, unb64};
    let env = setup();
    let mut a = admin(&env).await;
    let mut device = Authenticator::new(HERE, -50);
    device.id = (0..1023u16).map(|i| i as u8).collect();
    let with = json!({ "password": ADMIN_PASS });
    let options = post_from(&mut a, HERE, START, with).await.json();
    let mut new = device.create(&options);
    let object = unb64(&new["attestation"]);
    let none = [text("fmt"), text("none"), text("attStmt"), head(5, 0)].concat();
    assert!(object[1..].starts_with(&none));
    let sent = [
        head(5, 3),
        [text("fmt"), text("packed"), text("attStmt"), head(5, 2)].concat(),
        [text("sig"), bytes(&[7; 4627])].concat(),
        [text("x5c"), bytes(&[7; 2048])].concat(),
        object[1 + none.len()..].to_vec(),
    ];
    new["attestation"] = b64(sent.concat()).into();
    new["name"] = "機".repeat(200).into();
    assert!(new.to_string().len() > 14 << 10);
    let r = post_from(&mut a, HERE, LIST, new).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    assert_eq!(login_status(&env, &device).await, StatusCode::OK);
}

/// The questions are what browsers need to hear, and tell nobody anything.
#[tokio::test]
async fn what_the_browser_is_asked() {
    let env = setup();
    passkeys_optional(&env);
    let mut nobody = Client::new(&env);
    let q = ask(&mut nobody).await;
    assert_eq!(q["rpId"], "files.example");
    assert_eq!(q["userVerification"], "required");
    assert_eq!(q.as_object().unwrap().len(), 4, "no list of passkeys: {q}");

    let mut a = admin(&env).await;
    let mut device = phone();
    add_passkey(&mut a, ADMIN_PASS, &mut device).await;
    let with = json!({ "password": ADMIN_PASS });
    let q = post_from(&mut a, "https://files.example:8443", START, with).await;
    let q = q.json();
    assert_eq!(q["rp"]["id"], "files.example");
    assert_eq!(q["user"]["name"], "admin");
    assert_eq!(q["attestation"], "none");
    let who = &q["authenticatorSelection"];
    assert_eq!(who["residentKey"], "required");
    assert_eq!(who["userVerification"], "required");
    let offered: Vec<_> = q["pubKeyCredParams"].as_array().unwrap().iter().collect();
    let numbers: Vec<_> = offered.iter().map(|p| p["alg"].as_i64().unwrap()).collect();
    assert_eq!(numbers, [-48, -49, -50, -8, -7]);
    // The device has one, but it does not work at this port: may be replaced.
    assert_eq!(q["excludeCredentials"], json!([]));
    let with = json!({ "password": ADMIN_PASS });
    let q = post_from(&mut a, HERE, START, with).await.json();
    let known = common::authenticator::b64(&device.id);
    assert_eq!(q["excludeCredentials"][0]["id"], known);

    // Not where browsers would refuse, nor without knowing the address.
    for origin in [
        "http://files.example",
        "https://10.1.2.3",
        "https://[::1]:8080",
    ] {
        let r = post_from(&mut a, origin, "/api/auth/passkey/start", json!({})).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{origin}");
        let with = json!({ "password": ADMIN_PASS });
        let r = post_from(&mut a, origin, START, with).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{origin}");
    }
    let r = a.post("/api/auth/passkey/start", json!({})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "no Origin");
    let from = [
        ("host", "files.example"),
        ("origin", "https://evil.example"),
    ];
    let uri = "/api/auth/passkey/start";
    let r = a.req(Method::POST, uri, Some(json!({})), &from).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    for (uri, body) in [(START, json!({"password": ADMIN_PASS})), (LIST, json!({}))] {
        let r = post_from(&mut nobody, HERE, uri, body).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
}

/// All of these get the same answer.
#[tokio::test]
async fn what_does_not_sign_in() {
    let env = setup_with(|c| c.login_max_fails = 1000);
    let mut a = admin(&env).await;
    let (_, _, mut device) = user_with(&env, &mut a, "bob").await;
    let mut c = Client::new(&env);
    let mut refused = async |what: &str, body: Value| {
        let r = post_from(&mut c, HERE, LOGIN, body).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{what}");
        assert_eq!(r.json(), json!({"error": "invalid credentials"}), "{what}");
        assert!(c.cookies.is_empty(), "{what}");
    };
    let mut n = Client::new(&env);

    // Used before; for adding one; made up.
    let signed = device.get(&ask(&mut n).await);
    let r = post_from(&mut Client::new(&env), HERE, LOGIN, signed.clone()).await;
    assert_eq!(r.status, StatusCode::OK);
    refused("a repetition", signed).await;
    let with = json!({ "password": ADMIN_PASS });
    let to_add = post_from(&mut a, HERE, START, with).await.json();
    refused("a question for something else", device.get(&to_add)).await;
    let made_up = common::authenticator::b64([1; 56]);
    refused("no question", device.get(&json!({ "challenge": made_up }))).await;
    let elsewhere = post_from(
        &mut n,
        "https://files.example:8443",
        "/api/auth/passkey/start",
        json!({}),
    );
    refused("from another address", device.get(&elsewhere.await.json())).await;

    // Another address, which the owner of `evil.example` can claim to be.
    let evil = "https://evil.example";
    let q = post_from(&mut n, evil, "/api/auth/passkey/start", json!({})).await;
    device.origin = evil.into();
    for rp_id in ["evil.example", "files.example"] {
        device.rp_id = rp_id.into();
        let r = post_from(&mut n, evil, LOGIN, device.get(&q.json())).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{rp_id}");
    }
    refused("another origin", device.get(&ask(&mut a).await)).await;
    device.origin = HERE.into();
    device.rp_id = "evil.example".into();
    refused("another domain", device.get(&ask(&mut a).await)).await;
    device.rp_id = "files.example".into();

    device.flags ^= 0b100;
    refused("nobody verified", device.get(&ask(&mut a).await)).await;
    device.flags ^= 0b100;

    // Somebody else's: their key under this id, or this key as theirs.
    let (_, _, other) = user_with(&env, &mut a, "eve").await;
    let mut signed = other.get(&ask(&mut a).await);
    signed["id"] = common::authenticator::b64(&device.id).into();
    refused("another key", signed).await;
    let mut signed = device.get(&ask(&mut a).await);
    signed["user_handle"] = common::authenticator::b64(&other.handle).into();
    refused("another user", signed).await;
    refused("a stranger", phone().get(&ask(&mut a).await)).await;
    refused(
        "nothing",
        json!({"id": "", "client_data": "", "authenticator_data": "",
        "signature": "", "user_handle": ""}),
    )
    .await;

    // A copy of the device counts on its own.
    device.count = 5;
    assert_eq!(login_status(&env, &device).await, StatusCode::OK);
    refused("the same count", device.get(&ask(&mut a).await)).await;
    device.count = 6;
    assert_eq!(login_status(&env, &device).await, StatusCode::OK);
}

/// Of the same answer sent many times at once, one counts.
#[tokio::test(flavor = "multi_thread")]
async fn one_answer_one_session() {
    let env = setup();
    let mut a = admin(&env).await;
    let (id, _, device) = user_with(&env, &mut a, "bob").await;
    let signed = device.get(&ask(&mut a).await);
    let mut all = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let (mut c, signed) = (Client::new(&env), signed.clone());
        all.spawn(async move { post_from(&mut c, HERE, LOGIN, signed).await.status });
    }
    let ok = all
        .join_all()
        .await
        .into_iter()
        .filter(|s| *s == StatusCode::OK);
    assert_eq!(ok.count(), 1);
    let sql = "SELECT count(*) FROM user_sessions WHERE user_id=?";
    let sessions: i64 = env
        .db
        .read_sync(|c| Ok(c.query_row(sql, [id], |r| r.get(0))?))
        .unwrap();
    assert_eq!(sessions, 2, "with the one from the password");
}

/// What it takes to add one, and that a question belongs to who has asked.
#[tokio::test]
async fn adding_takes_the_password_and_the_code() {
    let env = setup();
    let mut a = admin(&env).await;
    let (id, mut bob, _) = user_with(&env, &mut a, "bob").await;
    let wrong = post_from(&mut bob, HERE, START, json!({"password": "guess"})).await;
    assert_eq!(wrong.status, StatusCode::BAD_REQUEST);
    assert_eq!(wrong.json()["error"], "current password is incorrect");
    let entry = json!({"passkey_add": true, "ip": "10.0.0.1"});
    assert_eq!(audited(&mut a, 1).await, [("login.fail".into(), entry)]);

    // With the second factor on, a passkey would get around it.
    let secret = bob.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(secret["secret"].as_str().unwrap());
    let codes = bob
        .post(
            "/api/auth/2fa/enable",
            json!({ "code": code, "password": "password-1" }),
        )
        .await
        .json();
    let mut with = json!({"password": "password-1"});
    let r = post_from(&mut bob, HERE, START, with.clone()).await;
    assert_eq!(r.json()["error"], "invalid code");
    with["code"] = codes["backup_codes"][0].clone();
    let options = post_from(&mut bob, HERE, START, with).await;
    assert_eq!(options.status, StatusCode::OK);
    let options = options.json();

    // Not for another account, nor for the same one in another session.
    let mut device = phone();
    let made = device.create(&options);
    let r = post_from(&mut a, HERE, LIST, made.clone()).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let mut other = Client::new(&env);
    other.login("bob", "password-1").await;
    let code = json!({"code": codes["backup_codes"][1]});
    let r = other.post("/api/auth/2fa/verify", code).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = post_from(&mut other, HERE, LIST, made.clone()).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // An answer that was no good may be corrected, one that was is used up.
    device.flags ^= 0b100;
    let r = post_from(&mut bob, HERE, LIST, device.create(&options)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    device.flags ^= 0b100;
    let r = post_from(&mut bob, HERE, LIST, made.clone()).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = post_from(&mut bob, HERE, LIST, made).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // It replaces both, so nobody is asked for a code.
    let mut c = Client::new(&env);
    let r = passkey_login(&mut c, &device).await;
    assert_eq!(r.json()["twofa_required"], false);
    assert_eq!(c.get("/api/auth/me").await.json()["user"]["id"], id);

    // A question from before the password was changed.
    let ask = json!({"password": "password-1", "code": codes["backup_codes"][2]});
    let options = post_from(&mut bob, HERE, START, ask).await.json();
    let change = json!({"current": "password-1", "new": "password-2"});
    let r = bob.post("/api/auth/password", change).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = post_from(&mut bob, HERE, LIST, phone().create(&options)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn there_is_a_most_and_no_id_twice() {
    let env = setup();
    let mut a = admin(&env).await;
    let (_, mut bob, device) = user_with(&env, &mut a, "bob").await;
    // The same id for another account, with another key.
    let mut copy = phone();
    copy.id = device.id.clone();
    let r = add_passkey(&mut a, ADMIN_PASS, &mut copy).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(login_status(&env, &device).await, StatusCode::OK);

    let with = json!({"password": "password-1"});
    let early = post_from(&mut bob, HERE, START, with.clone()).await.json();
    for _ in 1..20 {
        let r = add_passkey(&mut bob, "password-1", &mut phone()).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    }
    let r = post_from(&mut bob, HERE, START, with).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = post_from(&mut bob, HERE, LIST, phone().create(&early)).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let list = bob.get(LIST).await.json();
    assert_eq!(list.as_array().unwrap().len(), 20);
}

/// Whoever took over an account and added a passkey is out once it was given
/// back to its owner. Signing out devices does not touch passkeys.
#[tokio::test]
async fn who_gets_an_account_back_gets_it_alone() {
    let env = setup();
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    let (id, mut bob, device) = user_with(&env, &mut a, "bob").await;
    let user = format!("/api/users/{id}");
    let refused = StatusCode::UNAUTHORIZED;

    // Deactivated: like the password, it works again afterwards.
    let mut c = Client::new(&env);
    passkey_login(&mut c, &device).await;
    a.put(&user, json!({"is_active": false})).await;
    assert_eq!(c.get("/api/auth/me").await.status, refused);
    assert_eq!(login_status(&env, &device).await, refused);
    a.put(&user, json!({"is_active": true})).await;
    assert_eq!(login_status(&env, &device).await, StatusCode::OK);

    bob.login("bob", "password-1").await;
    let r = bob
        .post("/api/auth/sessions/revoke-others", json!({}))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(login_status(&env, &device).await, StatusCode::OK);

    for (reset, password) in [
        (json!({"reset_2fa": true}), "password-1"),
        (json!({"password": "password-2"}), "password-2"),
    ] {
        let mut device = phone();
        bob.login("bob", password).await;
        if password == "password-2" {
            // Still the old one.
            bob.login("bob", "password-1").await;
        }
        add_passkey(&mut bob, "password-1", &mut device).await;
        assert_eq!(login_status(&env, &device).await, StatusCode::OK);
        let r = a.put(&user, reset).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
        assert_eq!(login_status(&env, &device).await, refused);
        bob.login("bob", password).await;
        assert_eq!(bob.get(LIST).await.json(), json!([]));
        let (action, detail) = audited(&mut a, 3).await.pop().unwrap();
        assert_eq!(action, "user.update");
        assert!(detail["passkeys_removed"].as_i64() > Some(0), "{detail}");
    }

    let mut device = phone();
    add_passkey(&mut a, ADMIN_PASS, &mut device).await;
    let hash = filetag_server::auth::hash_password("brand-new-pass").unwrap();
    env.db
        .write_tx_sync(|c| filetag_server::auth::recover_admin(c, "admin", Some(&hash)))
        .unwrap();
    assert_eq!(login_status(&env, &device).await, refused);
    assert_eq!(a.get("/api/auth/me").await.status, refused);

    // And they go with the account.
    a.login("admin", "brand-new-pass").await;
    bob.login("bob", "password-2").await;
    let mut device = phone();
    add_passkey(&mut bob, "password-2", &mut device).await;
    assert_eq!(a.delete(&user).await.status, StatusCode::NO_CONTENT);
    assert_eq!(login_status(&env, &device).await, refused);
}

/// Without an administrator: whoever knew the password and added a passkey has
/// no way in left, though they signed in again after the password was changed.
#[tokio::test]
async fn removing_one_signs_out_the_other_devices() {
    let env = setup();
    let mut a = admin(&env).await;
    let (_, mut bob, device) = user_with(&env, &mut a, "bob").await;
    let change = json!({"current": "password-1", "new": "password-2"});
    let r = bob.post("/api/auth/password", change).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let mut thief = Client::new(&env);
    let r = passkey_login(&mut thief, &device).await;
    assert_eq!(r.status, StatusCode::OK);

    let id = bob.get(LIST).await.json()[0]["id"].clone();
    let r = bob.delete(&format!("{LIST}/{id}")).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    for uri in ["/api/auth/me", "/api/auth/sessions"] {
        assert_eq!(thief.get(uri).await.status, StatusCode::UNAUTHORIZED);
    }
    let r = thief.post("/api/auth/refresh", json!({})).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(login_status(&env, &device).await, StatusCode::UNAUTHORIZED);
    // This one stays signed in, now and later.
    for _ in 0..2 {
        let list = bob.get("/api/auth/sessions").await.json();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["current"], true);
        let r = bob.post("/api/auth/refresh", json!({})).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
    }
}

/// Who sends a request is checked before all of it has arrived. Held back until
/// the passkey behind that session was removed, it must not lead to a way back in.
#[tokio::test]
async fn a_request_held_back_does_not_outlive_its_session() {
    let env = setup();
    let mut a = admin(&env).await;
    let (_, mut bob, _) = user_with(&env, &mut a, "bob").await;
    let mut thief = Client::new(&env);
    let mut another = phone();
    let change = json!({"current": "password-1", "new": "password-2"});
    let enable = "/api/auth/2fa/enable";
    for (uri, mut body) in [
        (LIST, Value::Null),
        (enable, Value::Null),
        ("/api/auth/password", change),
    ] {
        let mut device = phone();
        add_passkey(&mut bob, "password-1", &mut device).await;
        let id = bob.get(LIST).await.json()[1]["id"].clone();
        let r = passkey_login(&mut thief, &device).await;
        assert_eq!(r.status, StatusCode::OK);
        if uri == LIST {
            let with = json!({"password": "password-1"});
            let options = post_from(&mut thief, HERE, START, with).await;
            body = another.create(&options.json());
        }
        if uri == enable {
            let setup = thief.post("/api/auth/2fa/setup", json!({})).await.json();
            let code = totp(setup["secret"].as_str().unwrap());
            body = json!({ "code": code, "password": "password-1" });
        }
        let access = &thief.cookies["ft_access"];
        let (app, cookies) = (bob.app.clone(), bob.cookies.clone());
        let rest = async move {
            let mut bob = Client { app, cookies };
            let r = bob.delete(&format!("{LIST}/{id}")).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT);
            Ok::<_, std::convert::Infallible>(body.to_string())
        };
        let request = axum::http::Request::post(uri)
            .header("host", "files.example")
            .header("origin", HERE)
            .header("cookie", format!("ft_access={access}"))
            .header("content-type", "application/json")
            .body(Body::from_stream(futures_util::stream::once(rest)))
            .unwrap();
        let r = env.app.clone().oneshot(request).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{uri}");
        assert!(!r.headers().contains_key("set-cookie"), "{uri}");
    }
    assert_eq!(login_status(&env, &another).await, StatusCode::UNAUTHORIZED);
    let r = Client::new(&env).login("bob", "password-1").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["twofa_required"], false);
}

#[tokio::test]
async fn failures_lock_like_those_of_passwords() {
    let env = setup_with(|c| c.login_max_fails = 2);
    let mut a = admin(&env).await;
    let (_, _, mut device) = user_with(&env, &mut a, "bob").await;
    let (_, _, other) = user_with(&env, &mut a, "eve").await;
    device.flags ^= 0b100;
    for want in [401, 401, 429] {
        assert_eq!(login_status(&env, &device).await, want);
    }
    device.flags ^= 0b100;
    assert_eq!(
        login_status(&env, &device).await,
        429,
        "though all is right"
    );
    assert_eq!(login_status(&env, &other).await, 200, "another passkey");
    let locked = json!({"passkey": true, "ip": "10.0.0.1"});
    let log = audited(&mut a, 10).await;
    let entries = |what: &str| log.iter().filter(|(a, _)| a == what).collect::<Vec<_>>();
    assert_eq!(entries("login.fail").len(), 2);
    assert_eq!(entries("login.locked"), [&("login.locked".into(), locked)]);
    // Many different ones: the address is locked, for passwords too.
    for _ in 0..6 {
        login_status(&env, &phone()).await;
    }
    assert_eq!(login_status(&env, &other).await, 429);
    let r = Client::new(&env).login("admin", ADMIN_PASS).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
}

/// `REQUIRE_ADMIN_2FA` asks for the app. With just a passkey added, the
/// password alone would still do.
#[tokio::test]
async fn a_passkey_is_not_the_second_factor_admins_need() {
    let env = setup_with(|c| c.require_admin_2fa = true);
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    let mut device = phone();
    add_passkey(&mut a, ADMIN_PASS, &mut device).await;
    let mut c = Client::new(&env);
    passkey_login(&mut c, &device).await;
    for c in [&mut a, &mut c] {
        let me = c.get("/api/auth/me").await.json();
        assert_eq!(
            (&me["is_admin"], &me["admin_needs_2fa"]),
            (&json!(false), &json!(true))
        );
    }
    let secret = c.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(secret["secret"].as_str().unwrap());
    c.post(
        "/api/auth/2fa/enable",
        json!({ "code": code, "password": ADMIN_PASS }),
    )
    .await;
    let mut c = Client::new(&env);
    passkey_login(&mut c, &device).await;
    assert_eq!(c.get("/api/auth/me").await.json()["is_admin"], true);
}

/// Behind a proxy that changes the host, as with the Origin check.
#[tokio::test]
async fn the_address_is_that_of_the_proxy() {
    let headers = [
        ("host", "filetag:8080"),
        ("x-forwarded-host", "files.example"),
        ("origin", HERE),
    ];
    for (trust, want) in [(1, 200), (0, 403)] {
        let env = setup_with(|c| c.trust_proxy = trust);
        let mut c = Client::new(&env);
        let uri = "/api/auth/passkey/start";
        let r = c.req(Method::POST, uri, Some(json!({})), &headers).await;
        assert_eq!(r.status, want);
        if want == 200 {
            assert_eq!(r.json()["rpId"], "files.example");
        }
    }
}

const CODE: &str = "/api/auth/passkey/code";
const CODE_START: &str = "/api/auth/passkey/code/start";

/// Another system administrator, with a passkey.
async fn second_admin(env: &Env, a: &mut Client) -> (i64, Client, Authenticator) {
    let (id, c, device) = user_with(env, a, "ann").await;
    make_admin(a, id).await;
    (id, c, device)
}

async fn make_admin(a: &mut Client, id: i64) {
    let rule = json!({"principal_type": "user", "principal_id": id,
        "resource_type": "system", "grant": {"admin": true}});
    let r = a.post("/api/permissions", rule).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
}

/// `by`: nobody for the terminal.
fn code_for(env: &Env, id: i64, by: Option<i64>) -> String {
    let issue = |c: &_| filetag_server::auth::issue_code(c, id, by);
    env.db.write_tx_sync(|c| issue(c)).unwrap()
}

/// From a browser that is not signed in: the answer to the code, and what
/// `device` makes of it, to be sent.
async fn begin(env: &Env, code: &str, device: &mut Authenticator) -> (Value, Value) {
    let mut c = Client::new(env);
    let r = post_from(&mut c, &device.origin, CODE_START, json!({ "code": code })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    let about = r.json();
    let mut made = device.create(&about["options"]);
    made["code"] = code.into();
    (about, made)
}

async fn finish(env: &Env, made: &Value, device: &Authenticator) -> (Client, Resp) {
    let mut c = Client::new(env);
    let r = post_from(&mut c, &device.origin, CODE, made.clone()).await;
    (c, r)
}

#[track_caller]
fn assert_no_code(r: &Resp) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"], "this code is not valid (any more)");
    assert!(!r.headers.contains_key("set-cookie"));
}

/// From another administrator or the terminal: the account goes back to its
/// owner alone, but not before the code is used.
#[tokio::test]
async fn a_code_replaces_every_passkey() {
    let env = setup();
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    let (id, mut ann, old) = second_admin(&env, &mut a).await;
    // As many as there may be.
    let more = |c: &filetag_server::db::Connection| {
        let sql = "INSERT INTO user_passkeys(user_id, credential_id, algorithm, public_key,
                     origin, backup_eligible, sign_count, name) VALUES (?,?,-7,'x','x',FALSE,0,'x')";
        for n in 1..20 {
            c.execute(sql, [id, n])?;
        }
        Ok(())
    };
    env.db.write_sync(|c| more(c)).unwrap();
    let code = code_for(&env, id, Some(1));
    let kept: String = env
        .db
        .read_sync(|c| {
            let sql = "SELECT code_hash FROM passkey_codes";
            Ok(c.query_row(sql, [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(kept.len(), 64);
    let entry = ("passkey.code".into(), Value::Null);
    assert_eq!(audited(&mut a, 1).await, [entry]);

    // Typed the way people do.
    let typed = format!(" {} ", code.replace('-', " ").to_uppercase());
    let mut new = phone();
    let (about, made) = begin(&env, &typed, &mut new).await;
    assert_eq!(
        (&about["username"], &about["adds"]),
        (&json!("ann"), &json!(false))
    );
    // The same device may make another one.
    assert_eq!(about["options"]["excludeCredentials"], json!([]));
    assert_eq!(login_status(&env, &old).await, StatusCode::OK);
    assert_eq!(ann.get("/api/auth/me").await.status, StatusCode::OK);

    let (mut c, r) = finish(&env, &made, &new).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert_eq!(r.json()["user"]["username"], "ann");
    assert_eq!(c.get("/api/auth/me").await.json()["is_admin"], true);
    let gone = StatusCode::UNAUTHORIZED;
    assert_eq!(ann.get("/api/auth/me").await.status, gone);
    assert_eq!(login_status(&env, &old).await, gone);
    assert_eq!(login_status(&env, &new).await, StatusCode::OK);
    assert_eq!(c.get(LIST).await.json().as_array().unwrap().len(), 1);
    let (action, detail) = audited(&mut a, 4).await.remove(3);
    assert_eq!(action, "passkey.recover");
    let want = json!({"name": "phone", "origin": HERE, "removed": 20, "ip": "10.0.0.1"});
    assert_eq!(detail, want);

    // Used up, for both steps.
    let again = json!({ "code": code });
    let r = post_from(&mut Client::new(&env), HERE, CODE_START, again).await;
    assert_no_code(&r);
    assert_no_code(&finish(&env, &made, &new).await.1);
}

/// For another address or device: nothing goes.
#[tokio::test]
async fn a_code_for_oneself_adds_a_passkey() {
    let env = setup();
    let mut a = admin(&env).await;
    let mut old = phone();
    add_passkey(&mut a, ADMIN_PASS, &mut old).await;
    for origin in [HERE, "https://new.example"] {
        let mut new = Authenticator::new(origin, -7);
        let code = code_for(&env, 1, Some(1));
        let (about, made) = begin(&env, &code, &mut new).await;
        assert_eq!(about["adds"], true);
        let known = about["options"]["excludeCredentials"].as_array().unwrap();
        assert_eq!(known.len(), usize::from(origin == HERE));
        let (_, r) = finish(&env, &made, &new).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json());
        assert_eq!(a.get("/api/auth/me").await.status, StatusCode::OK);
        for device in [&old, &new] {
            assert_eq!(login_status(&env, device).await, StatusCode::OK);
        }
    }
}

/// What ends a code, also when it happens between its two requests: all with
/// the same answer. Ann's code, made by somebody else each time.
#[tokio::test]
async fn when_a_code_is_no_longer_valid() {
    let env = setup_with(|c| c.login_max_fails = 1000);
    let mut a = admin(&env).await;
    let (ann, ..) = second_admin(&env, &mut a).await;
    let hash = filetag_server::auth::hash_password("password-1").unwrap();
    let mut n = 0;
    for what in [
        "expired",
        "replaced",
        "account deactivated and activated again",
        "account reset",
        "account no administrator",
        "issuer deactivated",
        "issuer deactivated behind our back",
        "issuer deleted",
        "issuer no administrator",
        "issuer recovered",
        "issuer changed the password",
    ] {
        println!("{what}");
        n += 1;
        let name = format!("eve{n}");
        let new = |c: &_| filetag_server::auth::insert_user(c, &name, "", &hash);
        let eve = env.db.write_sync(|c| new(c)).unwrap();
        make_admin(&mut a, eve).await;
        let code = code_for(&env, ann, Some(eve));
        let mut device = phone();
        let (_, made) = begin(&env, &code, &mut device).await;
        let sql = |sql: &str| {
            let run = |c: &filetag_server::db::Connection| Ok(c.execute_batch(sql)?);
            env.db.write_sync(|c| run(c)).unwrap()
        };
        let user = |id: i64| format!("/api/users/{id}");
        let no_admin = |id: i64| sql(&format!("DELETE FROM permissions WHERE principal_id={id}"));
        match what {
            "expired" => {
                let ends = "SELECT expires_at FROM passkey_codes";
                let ends = env
                    .db
                    .read_sync(|c| Ok(c.query_row(ends, [], |r| r.get::<_, String>(0))?));
                let ends = filetag_server::clock::parse(&ends.unwrap()).unwrap();
                let left = (ends - filetag_server::clock::now()).whole_seconds();
                assert!((1700..=1800).contains(&left), "{left}");
                let now = filetag_server::clock::sqlite(filetag_server::clock::now());
                sql(&format!("UPDATE passkey_codes SET expires_at='{now}'"));
            }
            "replaced" => drop(code_for(&env, ann, None)),
            "account deactivated and activated again" => {
                for on in [false, true] {
                    a.put(&user(ann), json!({ "is_active": on })).await;
                }
            }
            "account reset" => {
                a.put(&user(ann), json!({"password": "password-1"})).await;
            }
            "account no administrator" => no_admin(ann),
            "issuer deactivated" => {
                a.put(&user(eve), json!({"is_active": false})).await;
            }
            "issuer deactivated behind our back" => {
                sql(&format!("UPDATE users SET is_active=FALSE WHERE id={eve}"));
            }
            "issuer deleted" => {
                a.delete(&user(eve)).await;
            }
            "issuer no administrator" => no_admin(eve),
            "issuer recovered" => env
                .db
                .write_tx_sync(|c| filetag_server::auth::recover_admin(c, &name, None).map(drop))
                .unwrap(),
            _ => {
                let mut by = Client::new(&env);
                by.login(&name, "password-1").await;
                let change = json!({"current": "password-1", "new": "password-2"});
                let r = by.post("/api/auth/password", change).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT);
            }
        }
        let mut c = Client::new(&env);
        let r = post_from(&mut c, HERE, CODE_START, json!({ "code": code })).await;
        assert_no_code(&r);
        assert_no_code(&finish(&env, &made, &device).await.1);
        assert_eq!(login_status(&env, &device).await, 401, "{what}");
        if what == "account no administrator" {
            make_admin(&mut a, ann).await;
        }
    }
}

/// Whoever knows the password could otherwise cancel the owner's code.
#[tokio::test]
async fn a_code_outlives_a_new_password_of_its_account() {
    let env = setup();
    let mut a = admin(&env).await;
    let (id, mut thief, _) = second_admin(&env, &mut a).await;
    let code = code_for(&env, id, Some(1));
    let change = json!({"current": "password-1", "new": "password-2"});
    let r = thief.post("/api/auth/password", change).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let mut device = phone();
    let (_, made) = begin(&env, &code, &mut device).await;
    assert_eq!(finish(&env, &made, &device).await.1.status, StatusCode::OK);
    let me = thief.get("/api/auth/me").await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);
}

/// Each with a question of its own: only the code can stop the others.
#[tokio::test(flavor = "multi_thread")]
async fn one_code_one_passkey() {
    let env = setup_with(|c| c.login_max_fails = 1000);
    passkeys_optional(&env);
    let code = code_for(&env, 1, None);
    let mut all = Vec::new();
    for _ in 0..10 {
        let mut device = phone();
        let (_, made) = begin(&env, &code, &mut device).await;
        all.push((device, made));
    }
    let mut c = Client::new(&env);
    let mut sent = tokio::task::JoinSet::new();
    for (device, made) in all {
        let mut c = Client::new(&env);
        sent.spawn(async move { post_from(&mut c, &device.origin, CODE, made).await });
    }
    let answers = sent.join_all().await;
    let (ok, no): (Vec<_>, Vec<_>) = answers.iter().partition(|r| r.status == StatusCode::OK);
    assert_eq!((ok.len(), no.len()), (1, 9));
    no.into_iter().for_each(assert_no_code);
    c.login("admin", ADMIN_PASS).await;
    assert_eq!(c.get(LIST).await.json().as_array().unwrap().len(), 1);
}

/// The browser's question belongs to one code, at one address.
#[tokio::test]
async fn a_question_for_something_else_makes_no_passkey() {
    let env = setup();
    let mut a = admin(&env).await;
    let (id, ..) = second_admin(&env, &mut a).await;
    let (mine, other) = (code_for(&env, 1, None), code_for(&env, id, None));
    let with = json!({ "password": ADMIN_PASS });
    let to_add = post_from(&mut a, HERE, START, with).await.json();
    let for_other = begin(&env, &other, &mut phone()).await.0;
    let elsewhere = "https://files.example:8443";
    let elsewhere = begin(&env, &mine, &mut Authenticator::new(elsewhere, -7)).await;
    for options in [&to_add, &for_other["options"], &elsewhere.0["options"]] {
        let mut device = phone();
        let mut made = device.create(options);
        made["code"] = mine.as_str().into();
        let (c, r) = finish(&env, &made, &device).await;
        let error = "the passkey could not be checked; try again";
        assert_eq!(r.json()["error"], error);
        assert!(c.cookies.is_empty());
        // Nor is the one for a code good for adding one with a session.
        let (_, made) = begin(&env, &mine, &mut device).await;
        let r = post_from(&mut a, HERE, LIST, made).await;
        assert_eq!(r.json()["error"], error);
    }
    // The code is still there.
    let mut device = phone();
    let (_, made) = begin(&env, &mine, &mut device).await;
    assert_eq!(finish(&env, &made, &device).await.1.status, StatusCode::OK);
}

#[tokio::test]
async fn wrong_codes_lock_the_address_only() {
    let env = setup_with(|c| {
        c.login_max_fails = 1; // of one address: 4
        c.trust_proxy = 1;
    });
    let code = code_for(&env, 1, None);
    let mut c = Client::new(&env);
    let mut from = async |ip: &str, uri: &str, code: &str| {
        let from = [
            ("host", "files.example"),
            ("origin", HERE),
            ("x-forwarded-for", ip),
        ];
        let body = json!({"code": code, "name": "x", "client_data": "", "attestation": ""});
        c.req(Method::POST, uri, Some(body), &from).await.status
    };
    for (uri, code) in [
        (CODE_START, ""),
        (CODE_START, "00000-00000-00000-00000"),
        (CODE, "00000"),
        (CODE, "中文"),
    ] {
        assert_eq!(from("1.1.1.1", uri, code).await, 400);
    }
    for uri in [CODE_START, CODE] {
        assert_eq!(from("1.1.1.1", uri, &code).await, 429, "though it is right");
    }
    assert_eq!(from("2.2.2.2", CODE_START, &code).await, 200);
}

const SIGN: &str = "/api/auth/passkey/sign/start";
const ADMINS: &str = "/api/admin-passkey";

fn code_uri(id: i64) -> String {
    format!("/api/users/{id}/passkey-code")
}

/// What to sign for a code for the account `id`.
async fn ask_for_code(c: &mut Client, id: i64) -> Value {
    let r = post_from(c, HERE, SIGN, json!({"for": "code", "user": id})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    r.json()
}

/// The way the page gets one.
async fn code_from(c: &mut Client, device: &Authenticator, id: i64) -> Resp {
    let signed = device.get(&ask_for_code(c, id).await);
    post_from(c, HERE, &code_uri(id), signed).await
}

fn codes(env: &Env) -> i64 {
    let sql = "SELECT count(*) FROM passkey_codes";
    let count = |c: &filetag_server::db::Connection| Ok(c.query_row(sql, [], |r| r.get(0))?);
    env.db.read_sync(|c| count(c)).unwrap()
}

/// The administrator from the start, with a passkey.
async fn first_admin(env: &Env) -> (Client, Authenticator) {
    let (mut a, mut device) = (admin(env).await, phone());
    let r = add_passkey(&mut a, ADMIN_PASS, &mut device).await;
    assert_eq!(r.status, StatusCode::CREATED);
    (a, device)
}

#[tokio::test]
async fn administrators_give_each_other_codes() {
    let env = setup();
    let (mut a, mine) = first_admin(&env).await;
    user_with(&env, &mut a, "bob").await;
    let (ann, mut lost, old) = second_admin(&env, &mut a).await;
    let list = a.get(ADMINS).await.json()["admins"].clone();
    let names = |list: &Value| {
        let one = |a: &Value| (a["id"].as_i64().unwrap(), a["username"].clone());
        list.as_array().unwrap().iter().map(one).collect::<Vec<_>>()
    };
    let want = [(1, json!("admin")), (ann, json!("ann"))];
    assert_eq!(names(&list), want, "and not bob");
    assert_eq!(list[1]["passkeys"], lost.get(LIST).await.json());

    let options = ask_for_code(&mut a, ann).await;
    let known = json!([{"type": "public-key", "id": common::authenticator::b64(&mine.id)}]);
    assert_eq!(options["allowCredentials"], known);
    assert_eq!(options["userVerification"], "required");
    // Of a device that was asked for one by its id, as phones do.
    let mut signed = mine.get(&options);
    signed["user_handle"] = "".into();
    let r = post_from(&mut a, HERE, &code_uri(ann), signed).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    let code = r.json()["code"].as_str().unwrap().to_string();
    let log = &a.get("/api/audit?limit=1").await.json()[0];
    let who = (&log["action"], &log["user_id"], &log["resource_id"]);
    assert_eq!(who, (&json!("passkey.code"), &json!(1), &json!(ann)));

    // Nothing goes before it is used.
    let mut new = phone();
    let (about, made) = begin(&env, &code, &mut new).await;
    assert_eq!(about["adds"], false);
    assert_eq!(login_status(&env, &old).await, StatusCode::OK);
    assert_eq!(lost.get("/api/auth/me").await.status, StatusCode::OK);
    let (mut c, r) = finish(&env, &made, &new).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert_eq!(login_status(&env, &old).await, StatusCode::UNAUTHORIZED);
    let me = lost.get("/api/auth/me").await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);
    assert_eq!(c.get(ADMINS).await.status, StatusCode::OK);

    // For oneself: another address, and the first passkey stays.
    let r = code_from(&mut a, &mine, 1).await;
    let mut there = Authenticator::new("https://new.example", -7);
    let code = r.json()["code"].as_str().unwrap().to_string();
    let (about, made) = begin(&env, &code, &mut there).await;
    assert_eq!(about["adds"], true);
    assert_eq!(finish(&env, &made, &there).await.1.status, StatusCode::OK);
    for device in [&mine, &there] {
        assert_eq!(login_status(&env, device).await, StatusCode::OK);
    }
}

/// A session alone, such as a stolen cookie, gets no code, and nobody but a
/// system administrator, whatever they sign.
#[tokio::test]
async fn who_gets_no_code() {
    let env = setup();
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let (ann, _, anns) = second_admin(&env, &mut a).await;
    // An administrator without a passkey, or with one for another address.
    for _ in 0..2 {
        let r = post_from(&mut a, HERE, SIGN, json!({"for": "code", "user": ann})).await;
        assert_eq!(r.status, StatusCode::CONFLICT);
        assert_eq!(r.json()["error"], "you have no passkey for this address");
        let mut elsewhere = Authenticator::new("https://files.example:8443", -7);
        add_passkey(&mut a, ADMIN_PASS, &mut elsewhere).await;
    }
    let (bob, mut b, bobs) = user_with(&env, &mut a, "bob").await;
    let rule = json!({"principal_type": "user", "principal_id": bob,
        "resource_type": "storage", "resource_id": sid, "grant": {"admin": true}});
    let r = a.post("/api/permissions", rule).await;
    assert_eq!(r.status, StatusCode::CREATED);
    for id in [ann, bob, 1, 999] {
        let r = code_from(&mut b, &bobs, id).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{id}");
        assert_eq!(r.json(), json!({"error": "forbidden"}));
    }
    assert_eq!(b.get(ADMINS).await.status, StatusCode::FORBIDDEN);
    let mut nobody = Client::new(&env);
    let what = json!({"for": "code", "user": ann});
    let signed = anns.get(&ask(&mut nobody).await);
    for r in [
        nobody.get(ADMINS).await,
        post_from(&mut nobody, HERE, SIGN, what).await,
        post_from(&mut nobody, HERE, &code_uri(ann), signed).await,
    ] {
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(codes(&env), 0);
}

/// `REQUIRE_ADMIN_2FA`: without the app there are no such rights.
#[tokio::test]
async fn no_code_without_the_second_factor_admins_need() {
    let env = setup_with(|c| c.require_admin_2fa = true);
    passkeys_optional(&env);
    let (mut a, device) = first_admin(&env).await;
    let r = code_from(&mut a, &device, 1).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(a.get(ADMINS).await.status, StatusCode::FORBIDDEN);
    assert_eq!(codes(&env), 0);
}

#[tokio::test]
async fn codes_are_for_active_administrators() {
    let env = setup();
    let (mut a, device) = first_admin(&env).await;
    let (bob, ..) = user_with(&env, &mut a, "bob").await;
    let (ann, ..) = second_admin(&env, &mut a).await;
    let off = json!({"is_active": false});
    a.put(&format!("/api/users/{ann}"), off).await;
    for id in [bob, ann, 999] {
        let r = code_from(&mut a, &device, id).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        let error = "one-time codes are for active system administrators";
        assert_eq!(r.json()["error"], error);
    }
    assert_eq!(codes(&env), 0);
}

/// The signature has to be one's own, for this account, in this session, new.
#[tokio::test]
async fn a_code_takes_a_signature_for_exactly_that() {
    let env = setup_with(|c| c.login_max_fails = 1000);
    passkeys_optional(&env);
    let (mut a, mut device) = first_admin(&env).await;
    let (ann, mut anns, other) = second_admin(&env, &mut a).await;
    let mut elsewhere = admin(&env).await;
    let refused = async |a: &mut Client, what: &str, signed: Value| {
        let r = post_from(a, HERE, &code_uri(ann), signed).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}");
        let error = "the passkey could not be checked; try again";
        assert_eq!(r.json()["error"], error, "{what}");
        assert_eq!(codes(&env), 0, "{what}");
    };
    let q = device.get(&ask_for_code(&mut a, 1).await);
    refused(&mut a, "for another account", q).await;
    let q = device.get(&ask(&mut a).await);
    refused(&mut a, "for signing in", q).await;
    let with = json!({ "password": ADMIN_PASS });
    let q = post_from(&mut a, HERE, START, with).await.json();
    refused(&mut a, "for adding one", device.get(&q)).await;
    let q = device.get(&ask_for_code(&mut elsewhere, ann).await);
    refused(&mut a, "in another session", q).await;
    let q = device.get(&ask_for_code(&mut anns, ann).await);
    refused(&mut a, "asked by somebody else", q).await;
    // With somebody else's passkey, also if it does not say so.
    let mut q = other.get(&ask_for_code(&mut a, ann).await);
    refused(&mut a, "signed by somebody else", q.clone()).await;
    q["user_handle"] = "".into();
    refused(&mut a, "signed by nobody in particular", q).await;
    let mut q = device.get(&ask_for_code(&mut a, ann).await);
    q["signature"] = other.get(&ask_for_code(&mut a, ann).await)["signature"].clone();
    refused(&mut a, "another signature", q).await;
    device.flags ^= 0b100;
    let q = device.get(&ask_for_code(&mut a, ann).await);
    refused(&mut a, "nobody verified", q).await;
    device.flags ^= 0b100;

    // Nor does it sign anybody in; and it is good for one code.
    let signed = device.get(&ask_for_code(&mut a, ann).await);
    let r = post_from(&mut Client::new(&env), HERE, LOGIN, signed.clone()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = post_from(&mut a, HERE, &code_uri(ann), signed.clone()).await;
    assert_eq!(r.status, StatusCode::CREATED);
    env.db
        .write_sync(|c| Ok(c.execute("DELETE FROM passkey_codes", [])?))
        .unwrap();
    refused(&mut a, "used before", signed).await;
}

/// The signature is right, but what counted when the request began no longer
/// does when all of it has arrived.
#[tokio::test]
async fn a_code_asked_for_too_late() {
    let env = setup();
    let (mut a, _) = first_admin(&env).await;
    for (what, want) in [
        ("signed out", 401),
        ("no administrator", 403),
        ("the other is none", 400),
    ] {
        let name = what.replace(' ', "");
        let (id, mut eve, device) = user_with(&env, &mut a, &name).await;
        make_admin(&mut a, id).await;
        let target = match what {
            "the other is none" => second_admin(&env, &mut a).await.0,
            _ => id,
        };
        let body = device.get(&ask_for_code(&mut eve, target).await);
        let mut same = Client {
            app: eve.app.clone(),
            cookies: eve.cookies.clone(),
        };
        let db = env.db.clone();
        let rest = async move {
            if what == "signed out" {
                same.post("/api/auth/logout", json!({})).await;
            } else {
                let sql = "DELETE FROM permissions WHERE principal_id=?";
                db.write_sync(|c| Ok(c.execute(sql, [target])?)).unwrap();
            }
            Ok::<_, std::convert::Infallible>(body.to_string())
        };
        let access = &eve.cookies["ft_access"];
        let request = axum::http::Request::post(code_uri(target))
            .header("host", "files.example")
            .header("origin", HERE)
            .header("cookie", format!("ft_access={access}"))
            .header("content-type", "application/json")
            .body(Body::from_stream(futures_util::stream::once(rest)))
            .unwrap();
        let r = env.app.clone().oneshot(request).await.unwrap();
        assert_eq!(r.status(), want, "{what}");
        assert_eq!(codes(&env), 0, "{what}");
    }
    // The rights gone just after the request was let in: asked again with the
    // code.
    let (id, mut eve, device) = user_with(&env, &mut a, "eve").await;
    let signed = device.get(&ask_for_code(&mut eve, 1).await);
    let signed = serde_json::from_value(signed).unwrap();
    let auth = &env.state.auth;
    let by = auth.jwt().verify(&eve.cookies["ft_access"]).unwrap();
    assert_eq!(by.uid, id);
    let r = auth.code_for(HERE, &by, 1, signed).await;
    assert!(matches!(r, Err(filetag_server::error::Error::Forbidden(_))));
    assert_eq!(codes(&env), 0);
}

/// Whoever has planted a passkey can make codes with it. They go with it, and
/// with the devices the owner signs out, but not one that somebody else made.
#[tokio::test]
async fn whoever_is_put_out_has_no_codes_left() {
    let env = setup();
    passkeys_optional(&env);
    let (mut a, _) = first_admin(&env).await;
    let (ann, mut owner, planted) = second_admin(&env, &mut a).await;
    let sessions = "/api/auth/sessions";
    for what in ["the others", "that device", "the passkey"] {
        let mut thief = Client::new(&env);
        passkey_login(&mut thief, &planted).await;
        let mut made = Vec::new();
        for id in [ann, 1] {
            let r = code_from(&mut thief, &planted, id).await;
            assert_eq!(r.status, StatusCode::CREATED);
            made.push(r.json());
        }
        let r = match what {
            "the others" => {
                let uri = format!("{sessions}/revoke-others");
                owner.post(&uri, json!({})).await
            }
            "that device" => {
                let list = owner.get(sessions).await.json();
                let mut list = list.as_array().unwrap().iter();
                let id = &list.find(|s| s["current"] == false).unwrap()["id"];
                let uri = format!("{sessions}/{}", id.as_str().unwrap());
                owner.delete(&uri).await
            }
            _ => {
                let id = owner.get(LIST).await.json()[0]["id"].clone();
                owner.delete(&format!("{LIST}/{id}")).await
            }
        };
        assert!(r.status.is_success(), "{what}");
        let out = thief.get("/api/auth/me").await.status;
        assert_eq!(out, StatusCode::UNAUTHORIZED, "{what}");
        for code in made {
            println!("{what}");
            assert_no_code(&post_from(&mut Client::new(&env), HERE, CODE_START, code).await);
        }
    }
    for by in [None, Some(1)] {
        let code = code_for(&env, ann, by);
        let uri = format!("{sessions}/revoke-others");
        owner.post(&uri, json!({})).await;
        begin(&env, &code, &mut phone()).await;
    }
}

#[tokio::test]
async fn failed_signatures_lock_the_account_for_codes_only() {
    let env = setup_with(|c| c.login_max_fails = 2);
    let (mut a, mut device) = first_admin(&env).await;
    device.flags ^= 0b100;
    for want in [400, 400, 429] {
        assert_eq!(code_from(&mut a, &device, 1).await.status, want);
    }
    device.flags ^= 0b100;
    let r = code_from(&mut a, &device, 1).await;
    assert_eq!(
        r.status,
        StatusCode::TOO_MANY_REQUESTS,
        "though it is right"
    );
    assert_eq!(login_status(&env, &device).await, StatusCode::OK);
    let locked = ("login.locked".into(), json!({"check": "passkey"}));
    assert!(audited(&mut a, 5).await.contains(&locked));
}
