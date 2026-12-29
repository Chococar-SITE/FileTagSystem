//! System administrators sign in only with a passkey (§6.5): what brings that
//! into force, and what it takes from a password then.

mod common;

use axum::http::{Method, StatusCode};
use common::authenticator::Authenticator;
use common::*;
use filetag_server::auth::{policy, OAuthUser};
use filetag_server::clock::{self, Duration};
use filetag_server::error::Error;
use filetag_shared::CONFIRM;
use serde_json::{json, Value};
use std::collections::BTreeSet;

const HERE: &str = "https://files.example";
const LOCAL: &str = "http://localhost:8080";
const LIST: &str = "/api/auth/passkeys";
const START: &str = "/api/auth/passkeys/start";
const SIGN: &str = "/api/auth/passkey/sign/start";
const POLICY: &str = "/api/admin-passkey";
const CONFIRMED: &str = "/api/auth/passkey/confirm";
const PASS: &str = "password-1";

fn state(env: &Env) -> policy::State {
    env.db.read_sync(policy::state).unwrap()
}

fn set_state(env: &Env, state: policy::State) {
    env.db.write_sync(|c| policy::set_state(c, state)).unwrap();
}

/// Of an account, by its name.
fn passkeys(env: &Env, name: &str) -> i64 {
    let sql = "SELECT count(*) FROM user_passkeys p JOIN users u ON u.id=p.user_id
               WHERE u.username=?";
    env.db
        .read_sync(|c| Ok(c.query_row(sql, [name], |r| r.get(0))?))
        .unwrap()
}

async fn new_user(a: &mut Client, name: &str) -> i64 {
    let new = json!({"username": name, "password": PASS});
    let r = a.post("/api/users", new).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    r.json()["id"].as_i64().unwrap()
}

async fn grant_admin(a: &mut Client, to: (&str, i64), on: (&str, Option<i64>)) -> Value {
    let rule = json!({"principal_type": to.0, "principal_id": to.1, "resource_type": on.0,
                      "resource_id": on.1, "grant": {"admin": true}, "is_deny": false});
    let r = a.post("/api/permissions", rule).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    r.json()["id"].clone()
}

async fn by_password(env: &Env, name: &str, password: &str) -> Client {
    let mut c = Client::new(env);
    assert_eq!(c.login(name, password).await.status, StatusCode::OK);
    c
}

/// Signs for `what`, asked for in the session of `c`.
async fn sign_for(c: &mut Client, device: &Authenticator, what: &str) -> Value {
    let r = post_from(c, &device.origin, SIGN, json!({ "for": what })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    device.get(&r.json())
}

/// Asks for a further passkey, with what has signed for that.
async fn start_signed(c: &mut Client, signed: Value) -> Resp {
    post_from(c, HERE, START, json!({ "signed": signed })).await
}

/// `admin_passkey` and `is_admin` in what the page hears about the user.
async fn me(c: &mut Client) -> (String, bool) {
    let me = c.get("/api/auth/me").await.json();
    let passkey = me["admin_passkey"].as_str().unwrap_or_default();
    (passkey.into(), me["is_admin"] == true)
}

fn told(passkey: &str, is_admin: bool) -> (String, bool) {
    (passkey.into(), is_admin)
}

/// In a new installation the first passkey of a system administrator does it,
/// if it is for an address that others can open.
#[tokio::test]
async fn the_first_passkey_at_https_brings_it_into_force() {
    let env = setup();
    let mut a = admin(&env).await;
    assert_eq!(state(&env), policy::State::New);
    assert_eq!(me(&mut a).await, told("first", true));

    // Not that of somebody else, even with `admin` on a storage.
    let sid = storage(&mut a, &env.root).await;
    let bob = new_user(&mut a, "bob").await;
    grant_admin(&mut a, ("user", bob), ("storage", Some(sid))).await;
    let mut b = by_password(&env, "bob", PASS).await;
    let r = add_passkey(&mut b, PASS, &mut Authenticator::new(HERE, -7)).await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(me(&mut b).await, told("no", false));
    // Nor one that works on this computer only.
    for local in [
        LOCAL,
        "https://localhost:8443",
        "http://files.localhost:8080",
        "https://files.localhost",
    ] {
        let r = add_passkey(&mut a, ADMIN_PASS, &mut Authenticator::new(local, -7)).await;
        assert_eq!(r.status, StatusCode::CREATED);
        assert_eq!(state(&env), policy::State::New, "{local}");
    }
    let mut nobody = Client::new(&env);
    let providers = nobody.get("/api/auth/providers").await.json();
    assert_eq!(providers["admin_passkey"], false);
    let mut old = by_password(&env, "admin", ADMIN_PASS).await;
    assert_eq!(me(&mut old).await, told("first", true));

    let mut device = Authenticator::new(HERE, -7);
    let r = add_passkey(&mut a, ADMIN_PASS, &mut device).await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(state(&env), policy::State::On);
    let providers = nobody.get("/api/auth/providers").await.json();
    assert_eq!(providers["admin_passkey"], true);
    // Making one proves one.
    assert_eq!(me(&mut a).await, told("yes", true));
    let log = a.get("/api/audit?limit=2").await.json();
    let mut actions = log.as_array().unwrap().iter().map(|e| &e["action"]);
    assert!(actions.any(|a| a == "admin.passkey"), "{log}");
    // Those from before stay signed in, but not as administrators.
    assert_eq!(me(&mut old).await, told("needed", false));
    assert_eq!(old.get("/api/users").await.status, StatusCode::FORBIDDEN);

    // At an installation from before nothing happens by itself.
    let env = setup();
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    add_passkey(&mut a, ADMIN_PASS, &mut Authenticator::new(HERE, -7)).await;
    assert_eq!(state(&env), policy::State::Off);
    let mut a = by_password(&env, "admin", ADMIN_PASS).await;
    assert_eq!(me(&mut a).await, told("no", true));
}

/// Whatever the client says about the address, and nobody learns that the
/// password was right.
#[tokio::test]
async fn the_right_password_is_answered_like_a_wrong_one() {
    let host = ("host", "files.example");
    let addresses: [&[(&str, &str)]; 6] = [
        &[],
        &[host, ("origin", HERE)],
        &[host, ("origin", "http://files.example")],
        &[("host", "localhost:8080"), ("origin", LOCAL)],
        &[("host", "10.0.0.5"), ("x-forwarded-proto", "https")],
        &[
            ("host", "filetag:8080"),
            ("x-forwarded-host", "files.example"),
            ("x-forwarded-proto", "http"),
            ("x-forwarded-for", "127.0.0.1"),
        ],
    ];
    for trust in [0, 1] {
        let env = setup_with(|c| {
            c.trust_proxy = trust;
            c.login_max_fails = 1000;
        });
        let (mut a, _) = admin_by_passkey(&env).await;
        for from in addresses {
            let mut answers = Vec::new();
            for password in [ADMIN_PASS, "wrong-pass-123"] {
                let mut c = Client::new(&env);
                let body = json!({"username": "admin", "password": password});
                let r = c
                    .req(Method::POST, "/api/auth/login", Some(body), from)
                    .await;
                assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{from:?}");
                assert!(!r.headers.contains_key("set-cookie"), "{from:?}");
                let entry = &a.get("/api/audit?limit=1").await.json()[0];
                let logged = (entry["action"].clone(), entry["detail"].clone());
                answers.push((r.json(), logged));
            }
            assert_eq!(answers[0], answers[1], "{from:?}");
        }
    }

    // It counts like a wrong one, too.
    let env = setup_with(|c| c.login_max_fails = 3);
    admin_by_passkey(&env).await;
    for want in [401, 401, 401, 429] {
        let r = Client::new(&env).login("admin", ADMIN_PASS).await;
        assert_eq!(r.status, want);
    }
}

#[tokio::test]
async fn nor_does_another_provider_sign_in() {
    let env = setup();
    let sql = "UPDATE users SET email='ann@x.com' WHERE username='admin'";
    env.db.write_sync(|c| Ok(c.execute(sql, [])?)).unwrap();
    let sign_in = async || {
        let who = OAuthUser {
            provider_id: "7".into(),
            email: "ann@x.com".into(),
            email_verified: true,
        };
        env.state.auth.login_with_oauth("github", who).await
    };
    assert!(sign_in().await.is_ok());
    admin_by_passkey(&env).await;
    assert!(matches!(sign_in().await, Err(Error::InvalidCredentials)));
}

/// With the password checked before, only the code is missing.
#[tokio::test]
async fn a_second_factor_still_to_come_gives_no_session() {
    let env = setup();
    let mut a = admin(&env).await;
    let secret = a.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(secret["secret"].as_str().unwrap());
    let r = a
        .post(
            "/api/auth/2fa/enable",
            json!({ "code": code, "password": ADMIN_PASS }),
        )
        .await;
    let codes = r.json()["backup_codes"].clone();
    let mut pending = Client::new(&env);
    let r = pending.login("admin", ADMIN_PASS).await;
    assert_eq!(r.json()["twofa_required"], true);

    let with = json!({"password": ADMIN_PASS, "code": codes[0]});
    let options = post_from(&mut a, HERE, START, with).await.json();
    let made = Authenticator::new(HERE, -7).create(&options);
    let r = post_from(&mut a, HERE, LIST, made).await;
    assert_eq!(r.status, StatusCode::CREATED);

    let code = json!({ "code": codes[1] });
    let r = pending.post("/api/auth/2fa/verify", code).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(!pending.cookies.contains_key("ft_access"));
    // Nor is anybody asked for a code any more.
    let r = Client::new(&env).login("admin", ADMIN_PASS).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

/// Turning on the second factor takes the password. Administrators who sign in
/// with a passkey may have forgotten it, and sign instead.
#[tokio::test]
async fn a_second_factor_takes_a_signature_or_the_password() {
    const ENABLE: &str = "/api/auth/2fa/enable";
    let env = setup();
    let (mut a, device) = admin_by_passkey(&env).await;
    new_user(&mut a, "bob").await;
    let secret = a.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(secret["secret"].as_str().unwrap());
    let r = post_from(&mut a, HERE, ENABLE, json!({ "code": code })).await;
    assert_eq!(r.json()["error"], "current password is incorrect");
    // For something else.
    let signed = sign_for(&mut a, &device, "session").await;
    let with = json!({ "code": code, "signed": signed });
    let r = post_from(&mut a, HERE, ENABLE, with).await;
    let error = "the passkey could not be checked; try again";
    assert_eq!(r.json()["error"], error);
    let signed = sign_for(&mut a, &device, "twofa").await;
    let with = json!({ "code": code, "signed": signed });
    let r = post_from(&mut a, HERE, ENABLE, with).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    let me = a.get("/api/auth/me").await.json();
    assert_eq!(me["twofa_enabled"], true);

    // Both ways: the password is all there is at an address without a passkey.
    let backup = &r.json()["backup_codes"][0];
    let r = a.post("/api/auth/2fa/disable", json!({ "code": backup }));
    assert_eq!(r.await.status, StatusCode::NO_CONTENT);
    let secret = a.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(secret["secret"].as_str().unwrap());
    let with = json!({ "code": code, "password": ADMIN_PASS });
    assert_eq!(a.post(ENABLE, with).await.status, StatusCode::OK);

    // Nobody else: somebody else's passkey may be among theirs, and would lock
    // them out although they have changed the password.
    let mut bob = by_password(&env, "bob", PASS).await;
    let mut device = Authenticator::new(HERE, -7);
    let r = add_passkey(&mut bob, PASS, &mut device).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let secret = bob.post("/api/auth/2fa/setup", json!({})).await.json();
    let code = totp(secret["secret"].as_str().unwrap());
    let signed = sign_for(&mut bob, &device, "twofa").await;
    let with = json!({ "code": code, "signed": signed });
    let r = post_from(&mut bob, HERE, ENABLE, with).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let error = "turning on two-step verification takes the password";
    assert_eq!(r.json()["error"], error);
}

/// A later administrator, with nothing but a password: it signs in, for all
/// that is no matter of administrators, and gives no passkey.
#[tokio::test]
async fn a_password_alone_makes_no_administrator() {
    let env = setup();
    let (mut a, _) = admin_by_passkey(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let ben = new_user(&mut a, "ben").await;
    let r = a.post("/api/groups", json!({"name": "admins"})).await;
    let group = r.json()["id"].as_i64().unwrap();
    grant_admin(&mut a, ("group", group), ("system", None)).await;
    grant_admin(&mut a, ("user", ben), ("storage", Some(sid))).await;
    let mut signed_in = by_password(&env, "ben", PASS).await;
    let files = format!("/api/files?storage_id={sid}");
    let folder_rules = format!("/api/storages/{sid}/permissions");
    let r = signed_in.get(&folder_rules).await;
    assert_eq!(r.status, StatusCode::OK, "administrator of the storage");

    let members = format!("/api/groups/{group}/members");
    let r = a.post(&members, json!({ "user_id": ben })).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let mut later = by_password(&env, "ben", PASS).await;
    for c in [&mut signed_in, &mut later] {
        assert_eq!(me(c).await, told("needed", false));
        for uri in ["/api/users", "/api/audit", &files, &folder_rules] {
            assert_eq!(c.get(uri).await.status, StatusCode::FORBIDDEN, "{uri}");
        }
        let rule = json!({"principal_type": "user", "principal_id": ben, "grant": {"read": true},
                          "resource_type": "storage", "resource_id": sid, "is_deny": false});
        let r = c.post("/api/permissions", rule).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_eq!(
            r.json()["error"],
            "administrators need to sign in with a passkey"
        );
        let r = post_from(c, HERE, START, json!({ "password": PASS })).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_eq!(
            r.json()["error"],
            "administrators add a passkey with one they have, or with a one-time code"
        );
        // What everybody may do still works.
        let r = c.get("/api/auth/sessions").await;
        assert_eq!(r.status, StatusCode::OK);
    }
    assert_eq!(passkeys(&env, "ben"), 0);

    // Asked about somebody else: what they may do once signed in as they can.
    for (user, want) in [(1, true), (ben, false)] {
        let uri = format!("/api/permissions/effective?user_id={user}&resource_type=system");
        let set = a.get(&uri).await.json();
        assert_eq!(set["effective"]["admin"], want, "{set}");
    }
}

/// What a later administrator gets instead: a one-time code.
#[tokio::test]
async fn a_code_makes_the_first_passkey() {
    let env = setup();
    let (mut a, _) = admin_by_passkey(&env).await;
    let ben = new_user(&mut a, "ben").await;
    grant_admin(&mut a, ("user", ben), ("system", None)).await;
    let issue = |c: &_| filetag_server::auth::issue_code(c, ben, Some(1));
    let code = json!({ "code": env.db.write_tx_sync(|c| issue(c)).unwrap() });
    let mut c = Client::new(&env);
    let start = "/api/auth/passkey/code/start";
    let r = post_from(&mut c, HERE, start, code.clone()).await;
    let mut device = Authenticator::new(HERE, -7);
    let mut made = device.create(&r.json()["options"]);
    made["code"] = code["code"].clone();
    let r = post_from(&mut c, HERE, "/api/auth/passkey/code", made).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert_eq!(me(&mut c).await, told("yes", true));
    let r = passkey_login(&mut Client::new(&env), &device).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = Client::new(&env).login("ben", PASS).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

/// Asked for with the password while that was enough, made when it no longer is.
#[tokio::test]
async fn a_passkey_begun_before_is_refused_after() {
    for from in [policy::State::New, policy::State::Off] {
        let env = setup();
        set_state(&env, from);
        let mut thief = admin(&env).await;
        let with = json!({ "password": ADMIN_PASS });
        let options = post_from(&mut thief, HERE, START, with).await.json();
        let made = Authenticator::new(HERE, -7).create(&options);
        admin_by_passkey(&env).await;
        set_state(&env, policy::State::On);
        let r = post_from(&mut thief, HERE, LIST, made).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{from:?}");
        assert_eq!(passkeys(&env, "admin"), 1, "{from:?}");
        assert_eq!(me(&mut thief).await, told("needed", false), "{from:?}");
    }

    let env = setup();
    let (mut a, _) = admin_by_passkey(&env).await;
    let ben = new_user(&mut a, "ben").await;
    let mut c = by_password(&env, "ben", PASS).await;
    let with = json!({ "password": PASS });
    let options = post_from(&mut c, HERE, START, with).await.json();
    let made = Authenticator::new(HERE, -7).create(&options);
    grant_admin(&mut a, ("user", ben), ("system", None)).await;
    let r = post_from(&mut c, HERE, LIST, made).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(passkeys(&env, "ben"), 0);
    assert_eq!(me(&mut c).await, told("needed", false));
}

const NOT_CHECKED: &str = "the passkey could not be checked; try again";

/// In force, a further passkey takes one that is there, every time, and the
/// password does not help.
#[tokio::test]
async fn a_further_passkey_takes_one_there_is() {
    let env = setup_with(|c| c.login_max_fails = 1000);
    let mut old = admin(&env).await;
    let (mut a, device) = admin_by_passkey(&env).await;
    let ben = new_user(&mut a, "ben").await;
    let mut b = by_password(&env, "ben", PASS).await;
    let mut bens = Authenticator::new(HERE, -7);
    add_passkey(&mut b, PASS, &mut bens).await;
    grant_admin(&mut a, ("user", ben), ("system", None)).await;

    let r = post_from(&mut a, HERE, START, json!({ "password": ADMIN_PASS })).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "even in a proven session");
    let r = post_from(&mut a, HERE, START, json!({})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let to_sign_in = post_from(&mut a, HERE, "/api/auth/passkey/start", json!({})).await;
    let code = json!({ "for": "code", "user": 1 });
    let for_code = post_from(&mut a, HERE, SIGN, code).await;
    let elsewhere = sign_for(&mut old, &device, "add").await;
    let question = json!({ "for": "add" });
    let his = bens.get(&post_from(&mut a, HERE, SIGN, question).await.json());
    for (what, signed) in [
        ("to sign in", device.get(&to_sign_in.json())),
        ("for a code", device.get(&for_code.json())),
        ("to turn it on", sign_for(&mut a, &device, "turnon").await),
        ("in another session", elsewhere),
        ("somebody else's", his),
        ("asked by him", sign_for(&mut b, &bens, "add").await),
    ] {
        let mut with = json!({ "signed": signed });
        with["password"] = ADMIN_PASS.into();
        let r = post_from(&mut a, HERE, START, with).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}");
        assert_eq!(r.json()["error"], NOT_CHECKED, "{what}");
    }

    let signed = sign_for(&mut a, &device, "add").await;
    let options = start_signed(&mut a, signed.clone()).await;
    assert_eq!(options.status, StatusCode::OK, "{}", options.json());
    assert_eq!(options.json()["excludeCredentials"][0]["id"], signed["id"]);
    let r = start_signed(&mut a, signed).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "once");
    let mut second = Authenticator::new(HERE, -7);
    let made = second.create(&options.json());
    let r = post_from(&mut b, HERE, LIST, made.clone()).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "of another account");
    let r = post_from(&mut a, HERE, LIST, made).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    assert_eq!(passkeys(&env, "admin"), 2);
    let mut c = Client::new(&env);
    assert_eq!(passkey_login(&mut c, &second).await.status, StatusCode::OK);
    assert_eq!(me(&mut c).await, told("yes", true));

    // One from before that has proven nothing does so in this way.
    assert_eq!(me(&mut old).await, told("needed", false));
    let signed = sign_for(&mut old, &device, "add").await;
    let options = start_signed(&mut old, signed).await.json();
    assert_eq!(me(&mut old).await, told("needed", false), "not yet");
    let made = Authenticator::new(HERE, -7).create(&options);
    post_from(&mut old, HERE, LIST, made).await;
    assert_eq!(me(&mut old).await, told("yes", true));
}

/// Where the password is what it takes, a passkey is not enough: changing the
/// password would not stop whoever has planted one.
#[tokio::test]
async fn a_signature_does_not_replace_the_password_of_others() {
    let env = setup();
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    let mut device = Authenticator::new(HERE, -7);
    add_passkey(&mut a, ADMIN_PASS, &mut device).await;
    new_user(&mut a, "bob").await;
    let mut b = by_password(&env, "bob", PASS).await;
    let mut bobs = Authenticator::new(HERE, -7);
    add_passkey(&mut b, PASS, &mut bobs).await;
    let refused = async |c: &mut Client, device: &Authenticator| {
        let signed = sign_for(c, device, "add").await;
        let r = start_signed(c, signed).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.json()["error"], "adding a passkey takes the password");
    };
    refused(&mut a, &device).await;
    set_state(&env, policy::State::On);
    refused(&mut b, &bobs).await;
}

/// Without any passkey left there is nothing proven, should it come into force
/// or the account become an administrator.
#[tokio::test]
async fn the_proof_goes_with_the_last_passkey() {
    let env = setup();
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    for _ in 0..2 {
        add_passkey(&mut a, ADMIN_PASS, &mut Authenticator::new(HERE, -7)).await;
    }
    let list = a.get(LIST).await.json();
    for (i, left) in [(0, told("yes", true)), (1, told("needed", false))] {
        set_state(&env, policy::State::Off);
        let r = a.delete(&format!("{LIST}/{}", list[i]["id"])).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
        set_state(&env, policy::State::On);
        assert_eq!(me(&mut a).await, left);
    }
}

/// The button: takes a system administrator, and their own passkey for this.
#[tokio::test]
async fn turning_it_on_takes_a_signature() {
    let env = setup_with(|c| c.login_max_fails = 1000);
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let mut device = Authenticator::new(HERE, -7);
    let (ben, bob) = (new_user(&mut a, "ben").await, new_user(&mut a, "bob").await);
    grant_admin(&mut a, ("user", ben), ("system", None)).await;
    grant_admin(&mut a, ("user", bob), ("storage", Some(sid))).await;

    let r = post_from(&mut a, HERE, SIGN, json!({ "for": "turnon" })).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "no passkey yet");
    add_passkey(&mut a, ADMIN_PASS, &mut device).await;
    let mut unproven = by_password(&env, "admin", ADMIN_PASS).await;
    let (mut b, mut bens) = (
        by_password(&env, "ben", PASS).await,
        Authenticator::new(HERE, -7),
    );
    add_passkey(&mut b, PASS, &mut bens).await;
    let (mut bobs, mut o) = (
        Authenticator::new(HERE, -7),
        by_password(&env, "bob", PASS).await,
    );
    add_passkey(&mut o, PASS, &mut bobs).await;

    for body in [json!({}), json!({ "password": ADMIN_PASS })] {
        let r = post_from(&mut a, HERE, POLICY, body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }
    let question = json!({ "for": "turnon" });
    let his = bens.get(&post_from(&mut a, HERE, SIGN, question).await.json());
    for (what, signed) in [
        (
            "for another passkey",
            sign_for(&mut a, &device, "add").await,
        ),
        (
            "in another session",
            sign_for(&mut unproven, &device, "turnon").await,
        ),
        ("somebody else's", his),
        ("asked by him", sign_for(&mut b, &bens, "turnon").await),
    ] {
        let r = post_from(&mut a, HERE, POLICY, signed).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}");
        assert_eq!(r.json()["error"], NOT_CHECKED, "{what}");
    }
    let signed = sign_for(&mut o, &bobs, "turnon").await;
    let r = post_from(&mut o, HERE, POLICY, signed).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "of a storage only");
    let signed = sign_for(&mut a, &device, "turnon").await;
    let r = post_from(&mut Client::new(&env), HERE, POLICY, signed).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(a.get(POLICY).await.json()["state"], "off");
    assert_eq!(state(&env), policy::State::Off);

    // Any session will do, as the passkey signs; and that one is proven then.
    let signed = sign_for(&mut unproven, &device, "turnon").await;
    let r = post_from(&mut unproven, HERE, POLICY, signed).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(state(&env), policy::State::On);
    assert_eq!(me(&mut unproven).await, told("yes", true));
    assert_eq!(unproven.get(POLICY).await.json()["state"], "on");
    let log = &unproven.get("/api/audit?limit=1").await.json()[0];
    let entry = (&log["action"], &log["user_id"]);
    assert_eq!(entry, (&json!("admin.passkey"), &json!(1)));
    let r = Client::new(&env).login("admin", ADMIN_PASS).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

/// What counted when the request was let in no longer does when it is written.
#[tokio::test]
async fn turning_it_on_too_late() {
    for sql in [
        "DELETE FROM permissions WHERE principal_id=?",
        "UPDATE user_sessions SET revoked_at=CURRENT_TIMESTAMP WHERE user_id=?",
    ] {
        let env = setup();
        passkeys_optional(&env);
        let mut a = admin(&env).await;
        let mut device = Authenticator::new(HERE, -7);
        add_passkey(&mut a, ADMIN_PASS, &mut device).await;
        let signed = sign_for(&mut a, &device, "turnon").await;
        let signed = serde_json::from_value(signed).unwrap();
        let auth = &env.state.auth;
        let by = auth.jwt().verify(&a.cookies["ft_access"]).unwrap();
        env.db.write_sync(|c| Ok(c.execute(sql, [1i64])?)).unwrap();
        assert!(auth.turn_on_policy(HERE, &by, signed).await.is_err());
        assert_eq!(state(&env), policy::State::Off, "{sql}");
    }
}

/// Ordinary users, also those with `admin` on a storage, notice nothing.
#[tokio::test]
async fn for_everybody_else_nothing_changes() {
    let env = setup();
    let (mut a, _) = admin_by_passkey(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let eve = new_user(&mut a, "eve").await;
    for (name, admin) in [("bob", false), ("stef", true)] {
        let id = new_user(&mut a, name).await;
        if admin {
            grant_admin(&mut a, ("user", id), ("storage", Some(sid))).await;
        }
        let mut device = Authenticator::new(HERE, -7);
        let mut c = by_password(&env, name, PASS).await;
        let r = add_passkey(&mut c, PASS, &mut device).await;
        assert_eq!(r.status, StatusCode::CREATED);
        let mut by_passkey = Client::new(&env);
        passkey_login(&mut by_passkey, &device).await;
        let mut c = by_password(&env, name, PASS).await;
        for c in [&mut c, &mut by_passkey] {
            assert_eq!(me(c).await, told("no", false));
            let rule = json!({"principal_type": "user", "principal_id": eve,
                              "grant": {"read": true}, "resource_type": "storage",
                              "resource_id": sid, "is_deny": false});
            let r = c.post("/api/permissions", rule).await;
            let want = match admin {
                true => StatusCode::CREATED,
                false => StatusCode::FORBIDDEN,
            };
            assert_eq!(r.status, want, "{name}");
        }
        // Down to none.
        let id_of = c.get(LIST).await.json()[0]["id"].clone();
        let r = c.delete(&format!("{LIST}/{id_of}")).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
        let r = add_passkey(&mut c, PASS, &mut Authenticator::new(HERE, -7)).await;
        assert_eq!(r.status, StatusCode::CREATED);
        let reset = json!({"password": "password-2"});
        let r = a.put(&format!("/api/users/{id}"), reset).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
        assert_eq!(passkeys(&env, name), 0);
        by_password(&env, name, "password-2").await;
    }
}

/// A passkey is both factors. Whoever does not need one needs the other still.
#[tokio::test]
async fn two_step_verification_is_for_the_others() {
    let env = setup_with(|c| c.require_admin_2fa = true);
    let mut a = admin(&env).await;
    assert_eq!(me(&mut a).await, told("first", false));
    let (mut a, _) = admin_by_passkey(&env).await;
    let page = a.get("/api/auth/me").await.json();
    assert_eq!(
        (&page["is_admin"], &page["admin_needs_2fa"]),
        (&json!(true), &json!(false))
    );
    let sid = storage(&mut a, &env.root).await;
    let stef = new_user(&mut a, "stef").await;
    grant_admin(&mut a, ("user", stef), ("storage", Some(sid))).await;
    let mut c = by_password(&env, "stef", PASS).await;
    let page = c.get("/api/auth/me").await.json();
    assert_eq!(page["admin_needs_2fa"], true);
    let uri = format!("/api/storages/{sid}/permissions");
    assert_eq!(c.get(&uri).await.status, StatusCode::FORBIDDEN);
}

/// Whatever is taken away, an administrator who can sign in is left.
#[tokio::test]
async fn the_last_passkey_stays() {
    let env = setup();
    passkeys_optional(&env);
    let mut a = admin(&env).await;
    let ben = new_user(&mut a, "ben").await;
    let rule = grant_admin(&mut a, ("user", ben), ("system", None)).await;
    let mut device = Authenticator::new(HERE, -7);
    let mut elsewhere = Authenticator::new(LOCAL, -7);
    // Not in force, there may be none.
    add_passkey(&mut a, ADMIN_PASS, &mut device).await;
    let id = a.get(LIST).await.json()[0]["id"].clone();
    let r = a.delete(&format!("{LIST}/{id}")).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    for d in [&mut device, &mut elsewhere] {
        let r = add_passkey(&mut a, ADMIN_PASS, d).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    set_state(&env, policy::State::On);

    let list = a.get(LIST).await.json();
    let uri = |i: usize| format!("{LIST}/{}", list[i]["id"]);
    assert_eq!(a.delete(&uri(1)).await.status, StatusCode::NO_CONTENT);
    let from = [("host", "localhost:8080"), ("origin", LOCAL)];
    for from in [&[][..], &from] {
        let r = a.req(Method::DELETE, &uri(0), None, from).await;
        assert_eq!(r.status, StatusCode::CONFLICT);
        assert_eq!(
            r.json()["error"],
            "an administrator needs at least one passkey"
        );
    }

    // Ben is an administrator too, but could not sign in as one.
    let own = "/api/users/1";
    for reset in [
        json!({"password": "brand-new-pass"}),
        json!({"reset_2fa": true}),
    ] {
        let r = a.put(own, reset).await;
        assert_eq!(r.status, StatusCode::CONFLICT);
        assert_eq!(
            r.json()["error"],
            "at least one active system administrator with a passkey must remain"
        );
    }
    assert_eq!(passkeys(&env, "admin"), 1);
    let rules = a.get("/api/permissions").await.json();
    let mine = rules.as_array().unwrap().iter();
    let mine = mine.filter(|r| r["principal_id"] == 1).map(|r| &r["id"]);
    for id in mine {
        let r = a.delete(&format!("/api/permissions/{id}")).await;
        assert_eq!(r.status, StatusCode::CONFLICT);
    }

    // With one of his own he could: then it is allowed, and so is resetting
    // the password of an administrator.
    set_state(&env, policy::State::Off);
    let mut b = by_password(&env, "ben", PASS).await;
    let mut his = Authenticator::new(HERE, -7);
    add_passkey(&mut b, PASS, &mut his).await;
    set_state(&env, policy::State::On);
    let r = b.put(own, json!({"password": "brand-new-pass"})).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let mut a = by_password(&env, "admin", "brand-new-pass").await;
    assert_eq!(me(&mut a).await, told("needed", false));
    let r = b.delete(&format!("/api/permissions/{rule}")).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
}

/// Many forget `COOKIE_SECURE`; the session of an administrator is worth more
/// than others.
#[tokio::test]
async fn cookies_of_a_proven_session_are_for_https_only() {
    let secure = |r: &Resp| {
        let set = r.headers.get_all("set-cookie").iter();
        let set = set.map(|v| v.to_str().unwrap().contains("Secure"));
        let set: Vec<bool> = set.collect();
        assert_eq!(set.len(), 2, "access and refresh");
        assert_eq!(set[0], set[1]);
        set[0]
    };
    let env = setup();
    let (mut a, _) = admin_by_passkey(&env).await;
    new_user(&mut a, "bob").await;
    let mut b = by_password(&env, "bob", PASS).await;
    let (mut here, mut local) = (Authenticator::new(HERE, -7), Authenticator::new(LOCAL, -7));
    add_passkey(&mut b, PASS, &mut here).await;
    add_passkey(&mut b, PASS, &mut local).await;
    let refresh = "/api/auth/refresh";
    let change = |from: &str, to: &str| json!({ "current": from, "new": to });

    let mut c = Client::new(&env);
    assert!(secure(&passkey_login(&mut c, &here).await));
    assert!(secure(&post_from(&mut c, HERE, refresh, json!({})).await));
    let new = change(PASS, "password-2");
    assert!(secure(
        &post_from(&mut c, HERE, "/api/auth/password", new).await
    ));
    assert!(secure(&post_from(&mut c, HERE, refresh, json!({})).await));

    let mut c = Client::new(&env);
    assert!(!secure(&passkey_login(&mut c, &local).await));

    let mut c = Client::new(&env);
    let login = json!({"username": "bob", "password": "password-2"});
    assert!(!secure(
        &post_from(&mut c, HERE, "/api/auth/login", login).await
    ));
    assert!(!secure(&post_from(&mut c, HERE, refresh, json!({})).await));
    let new = change("password-2", "password-3");
    assert!(!secure(
        &post_from(&mut c, HERE, "/api/auth/password", new).await
    ));
}

/// Changing the password neither takes the proof nor gives one, nor makes it
/// younger.
#[tokio::test]
async fn a_new_password_keeps_the_proof() {
    let env = setup();
    let mut unproven = admin(&env).await;
    let (mut a, _) = admin_by_passkey(&env).await;
    let then = "2026-01-02 03:04:05";
    let sql = "UPDATE user_sessions SET passkey_at=? WHERE passkey_at IS NOT NULL";
    env.db.write_sync(|c| Ok(c.execute(sql, [then])?)).unwrap();
    let change = json!({"current": ADMIN_PASS, "new": "brand-new-pass"});
    let r = a.post("/api/auth/password", change).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(me(&mut a).await, told("yes", true));
    let r = a.post("/api/auth/refresh", json!({})).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let sql = "SELECT passkey_at FROM user_sessions WHERE revoked_at IS NULL";
    let at: Option<String> = env
        .db
        .read_sync(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(at.as_deref(), Some(then));
    let r = a.post("/api/groups", json!({"name": "crew"})).await;
    assert_eq!(r.json()["error"], CONFIRM);
    assert_eq!(
        unproven.get("/api/auth/me").await.status,
        StatusCode::UNAUTHORIZED
    );

    let env = setup();
    let mut unproven = admin(&env).await;
    admin_by_passkey(&env).await;
    let change = json!({"current": ADMIN_PASS, "new": "brand-new-pass"});
    let r = unproven.post("/api/auth/password", change).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(me(&mut unproven).await, told("needed", false));
}

/// An administrator with a passkey, from before there was all this.
#[tokio::test]
async fn an_upgrade_changes_nothing() {
    use filetag_server::{auth, config::Config, crypto, db::Db};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let hash = auth::hash_password(ADMIN_PASS).unwrap();
    let before = [
        include_str!("../src/db/migrations/0001_init.sql"),
        include_str!("../src/db/migrations/0002_fts.sql"),
        include_str!("../src/db/migrations/0003_tag_governance.sql"),
        include_str!("../src/db/migrations/0004_scan_and_2fa.sql"),
        include_str!("../src/db/migrations/0005_session_cutoff.sql"),
        include_str!("../src/db/migrations/0006_user_sessions.sql"),
        include_str!("../src/db/migrations/0007_missing_index.sql"),
        include_str!("../src/db/migrations/0008_transcode.sql"),
        include_str!("../src/db/migrations/0009_indexes.sql"),
        include_str!("../src/db/migrations/0010_tag_rules.sql"),
        include_str!("../src/db/migrations/0011_passkeys.sql"),
    ];
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(&format!(
        "{}
         INSERT INTO users(id,username,email,password_hash) VALUES (1,'admin','a@x','{hash}');
         INSERT INTO permissions(principal_type,principal_id,resource_type,can_admin,is_deny)
           VALUES ('user',1,'system',TRUE,FALSE);
         INSERT INTO user_passkeys(user_id,credential_id,algorithm,public_key,origin,
                                   backup_eligible,sign_count,name)
           VALUES (1,'id',-7,'key','{HERE}',TRUE,0,'phone');
         PRAGMA user_version={};",
        before.join("\n"),
        before.len()
    ))
    .unwrap();
    drop(raw);
    let keys = crypto::KeyRing::new(&crypto::generate_key(), &[]).unwrap();
    let cfg = Config::for_tests(dir.path());
    let db = Db::open(&path).unwrap();
    let state = filetag_server::api::AppState::new(cfg, db, keys, &[7; 32]).unwrap();
    assert!(!state.bootstrap("admin", "", ADMIN_PASS).unwrap());
    let is = state.db.read_sync(policy::state).unwrap();
    assert_eq!(is, policy::State::Off);
    let r = state.auth.login("admin", ADMIN_PASS, "10.0.0.1").await;
    assert!(matches!(r, Ok(auth::LoginOutcome::Tokens { .. })));
}

/// All routes that change something, as `api/mod.rs` has them.
fn changing_routes() -> BTreeSet<(&'static str, &'static str)> {
    let mut found = BTreeSet::new();
    let source = include_str!("../src/api/mod.rs");
    let part_of_a_name = |c: char| c.is_alphanumeric() || c == '_';
    for route in source.split(".route(").skip(1) {
        let path = route.split('"').nth(1).unwrap();
        for method in ["post", "put", "patch", "delete", "any"] {
            let call = format!("{method}(");
            let mut calls = route.match_indices(&call);
            if calls.any(|(at, _)| !route[..at].ends_with(part_of_a_name)) {
                found.insert((method, path));
            }
        }
    }
    found
}

/// Which changes ask for the passkey again once the proof is old. A new
/// endpoint fails this test until it is in the table: with `true` and
/// `require_fresh`, or with `false` and without it.
#[tokio::test]
async fn important_changes_take_a_fresh_proof() {
    let env = setup();
    let (mut a, _) = admin_by_passkey(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let other = json!({"name": "other", "root_path": env.root});
    let other = a.post("/api/storages", other).await.json()["id"].clone();
    let bob = new_user(&mut a, "bob").await;
    let eve = new_user(&mut a, "eve").await;
    let rule = json!({"files": true, "folders": true, "test": "contains", "text": "pic",
                      "field_value_id": 201});
    env.db
        .write_sync(|c| {
            Ok(c.execute_batch(&format!(
                "INSERT INTO user_passkeys(id,user_id,credential_id,algorithm,public_key,origin,
                                           backup_eligible,sign_count,name)
                   VALUES (101,1,'other',-7,'key','{HERE}',TRUE,0,'old phone');
                 INSERT INTO groups(id,name) VALUES (101,'crew');
                 INSERT INTO user_groups(user_id,group_id) VALUES ({bob},101);
                 INSERT INTO permissions(id,principal_type,principal_id,resource_type,resource_id,
                                         can_read,is_deny)
                   VALUES (101,'user',{bob},'storage',{sid},TRUE,FALSE);
                 INSERT INTO files(id,storage_id,path,is_dir,path_status) VALUES
                   (101,{sid},'gone.zip',FALSE,'missing'),(102,{sid},'lost.zip',FALSE,'missing'),
                   (103,{sid},'GameA/readme.txt',FALSE,'ok'),(104,{sid},'GameA/',TRUE,'ok');
                 INSERT INTO field_types(id,name,allow_multi) VALUES
                   (101,'one',TRUE),(102,'two',TRUE);
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES
                   (201,101,'x','/201/'),(202,101,'y','/202/'),(203,101,'z','/203/');
                 INSERT INTO field_value_aliases(id,field_value_id,alias) VALUES (101,201,'ex');"
            ))?)
        })
        .unwrap();
    let made = a.post("/api/tag-rules", rule.clone()).await.json()["id"].clone();
    let (other, made) = (other.as_i64().unwrap(), made.as_i64().unwrap());
    let tag = json!({"path": "GameA/", "field_type_id": 101, "field_value_id": 201});
    let batch = json!({"targets": [{"storage_id": sid, "path": "GameA/"}],
                       "apply": [{"field_type_id": 101, "field_value_id": 201}]});
    let grant = json!({"principal_type": "user", "principal_id": eve, "resource_type": "storage",
                       "resource_id": sid, "grant": {"read": true}});
    let code = json!({"code": "000000"});
    let new_passkey = json!({"name": "n", "client_data": "", "attestation": "", "code": ""});
    let signed = json!({"id": "", "client_data": "", "authenticator_data": "", "signature": "",
                        "user_handle": ""});
    let picture = "GameA/art/pic.png";
    let none = Value::Null;

    // In the order they are sent. Each finds what it needs, so that only the
    // proof can be missing.
    #[rustfmt::skip]
    let table: Vec<(&str, &str, Vec<i64>, Value, bool)> = vec![
        // tags, fields, values, covers
        ("post", "/field-types", vec![], json!({"name": "new"}), false),
        ("put", "/field-types/{id}", vec![101], json!({"name": "1"}), false),
        ("delete", "/field-types/{id}", vec![102], none.clone(), false),
        ("post", "/field-values", vec![], json!({"field_type_id": 101, "value": "new"}), false),
        ("put", "/field-values/{id}", vec![202], json!({"value": "why"}), false),
        ("post", "/field-values/{id}/aliases", vec![201], json!({"alias": "iks"}), false),
        ("delete", "/field-values/{id}/aliases/{aid}", vec![201, 101], none.clone(), false),
        ("post", "/field-values/{id}/merge", vec![202], json!({"target_id": 201}), false),
        ("delete", "/field-values/{id}", vec![203], none.clone(), false),
        ("post", "/tags/batch", vec![], batch, false),
        ("post", "/storages/{id}/tags", vec![sid], tag.clone(), false),
        ("post", "/files/{id}/fields", vec![103], tag, false),
        ("delete", "/files/{id}/fields/{ftid}", vec![103, 101], none.clone(), false),
        ("post", "/tag-rules/preview", vec![], rule.clone(), false),
        ("post", "/tag-rules", vec![], rule, false),
        ("post", "/tag-rules/{id}/apply", vec![made], none.clone(), false),
        ("delete", "/tag-rules/{id}", vec![made], none.clone(), false),
        ("put", "/files/{id}/thumbnail", vec![104], json!({"thumbnail_path": picture}), false),
        ("put", "/storages/{id}/cover", vec![sid], json!({"folder": "GameA/"}), false),
        ("post", "/storages/{id}/zip", vec![sid], json!({"paths": ["GameA/"]}), false),
        // users, groups, rights
        ("post", "/users", vec![], json!({"username": "ann", "password": PASS}), true),
        ("put", "/users/{id}", vec![bob], json!({"is_active": false}), true),
        ("post", "/groups", vec![], json!({"name": "new"}), true),
        ("post", "/groups/{id}/members", vec![101], json!({"user_id": eve}), true),
        ("delete", "/groups/{id}/members/{uid}", vec![101, bob], none.clone(), true),
        ("post", "/permissions", vec![], grant, true),
        ("delete", "/permissions/{id}", vec![101], none.clone(), true),
        ("delete", "/groups/{id}", vec![101], none.clone(), true),
        ("delete", "/users/{id}", vec![bob], none.clone(), true),
        // These take a signature of their own each time.
        ("post", "/users/{id}/passkey-code", vec![eve], signed.clone(), false),
        ("post", "/admin-passkey", vec![], signed.clone(), false),
        // storages and what is missing there
        ("post", "/storages", vec![], json!({"name": "new", "root_path": env.root}), true),
        ("put", "/storages/{id}", vec![sid], json!({"name": "renamed"}), true),
        ("put", "/storages/{id}/root", vec![sid], json!({"root_path": env.root}), true),
        ("delete", "/storages/{id}", vec![other], none.clone(), true),
        ("post", "/files/{id}/relink", vec![101], json!({"path": "GameA/bundle.zip"}), true),
        ("post", "/storages/{id}/missing/forget", vec![sid], json!({"ids": [102]}), true),
        // the database; what it takes to move is in tests/database.rs
        ("post", "/database/check", vec![], json!({"kind": "sqlite"}), false),
        ("post", "/database/move", vec![], json!({"database": {"kind": "sqlite"}}), true),
        // one's own account
        ("put", "/auth/passkeys/{id}", vec![101], json!({"name": "phone"}), false),
        ("delete", "/auth/passkeys/{id}", vec![101], none.clone(), true),
        ("post", "/auth/passkeys/start", vec![], json!({"password": "wrong"}), false),
        ("post", "/auth/passkeys", vec![], new_passkey.clone(), false),
        ("post", "/auth/password", vec![], json!({"current": "wrong", "new": PASS}), false),
        ("post", "/auth/2fa/setup", vec![], none.clone(), false),
        ("post", "/auth/2fa/enable", vec![], code.clone(), false),
        ("post", "/auth/2fa/disable", vec![], code.clone(), false),
        ("delete", "/auth/sessions/{id}", vec![0], none.clone(), false),
        ("post", "/auth/sessions/revoke-others", vec![], none.clone(), false),
        // scans, last of what is in a storage: they go on in the background
        ("post", "/storages/{id}/scan", vec![sid], json!({}), false),
        ("post", "/storages/{id}/verify", vec![sid], json!({}), false),
        ("post", "/storages/{id}/scan/cancel", vec![sid], none.clone(), false),
        // signing in and out
        ("post", "/auth/login", vec![], json!({"username": "eve", "password": PASS}), false),
        ("post", "/auth/2fa/verify", vec![], code.clone(), false),
        ("post", "/auth/passkey/start", vec![], none.clone(), false),
        ("post", "/auth/passkey/login", vec![], signed.clone(), false),
        ("post", "/auth/passkey/sign/start", vec![], json!({"for": "session"}), false),
        ("post", "/auth/passkey/confirm", vec![], signed, false),
        ("post", "/auth/passkey/code/start", vec![], code, false),
        ("post", "/auth/passkey/code", vec![], new_passkey, false),
        ("post", "/auth/refresh", vec![], none.clone(), false),
        ("post", "/auth/logout", vec![], none, false),
    ];
    let decided: BTreeSet<_> = table.iter().map(|row| (row.0, row.1)).collect();
    let routes = changing_routes();
    let undecided: Vec<_> = decided.symmetric_difference(&routes).collect();
    assert!(
        undecided.is_empty(),
        "only here or in api/mod.rs: {undecided:?}"
    );

    let everything = async |a: &mut Client| {
        let missing = format!("storages/{sid}/missing");
        let mut seen = Vec::new();
        for what in [
            "users",
            "groups",
            "groups/101/members",
            "permissions",
            "storages",
            &missing,
            "auth/passkeys",
            "audit",
        ] {
            seen.push(a.get(&format!("/api/{what}")).await.json());
        }
        seen
    };
    for (method, path, ids, body, asks) in table {
        let mut uri = format!("/api{path}");
        for id in ids {
            let (start, rest) = uri.split_once('{').unwrap();
            uri = format!("{start}{id}{}", rest.split_once('}').unwrap().1);
        }
        let which = format!("{method} {uri}");
        let send = async |a: &Client| {
            // Not its cookies: some of these sign in as somebody else.
            let (app, cookies) = (a.app.clone(), a.cookies.clone());
            let method = Method::from_bytes(method.to_uppercase().as_bytes()).unwrap();
            let body = Some(body.clone()).filter(|b| !b.is_null());
            Client { app, cookies }.req(method, &uri, body, &[]).await
        };
        age_proof(&env);
        if asks {
            let before = everything(&mut a).await;
            let r = send(&a).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{which}");
            assert_eq!(r.json()["error"], CONFIRM, "{which}");
            assert_eq!(everything(&mut a).await, before, "{which}");
            proof_at(&env, clock::now());
        }
        let r = send(&a).await;
        let error = r.json()["error"].clone();
        assert_ne!(error, CONFIRM, "{which}");
        // It got as far as where it would have been asked.
        assert_ne!(error, "invalid request body", "{which}");
        let expected = r.status.is_success()
            || path.starts_with("/auth/")
            || [
                "/users/{id}/passkey-code",
                "/admin-passkey",
                "/database/move",
                "/storages/{id}/verify",
                "/storages/{id}/scan/cancel",
            ]
            .contains(&path);
        assert!(expected, "{which}: {} {error}", r.status);
    }
}

/// Only counting what would go changes nothing.
#[tokio::test]
async fn a_dry_run_asks_nothing() {
    let env = setup();
    let (mut a, _) = admin_by_passkey(&env).await;
    let sid = storage(&mut a, &env.root).await;
    age_proof(&env);
    let uri = format!("/api/storages/{sid}");
    let r = a.delete(&format!("{uri}?dry_run=1")).await;
    assert_eq!(r.status, StatusCode::OK);
    let count = json!({"all_unused": true, "dry_run": true});
    let r = a.post(&format!("{uri}/missing/forget"), count).await;
    assert_eq!(r.status, StatusCode::OK);
}

/// Not only missing items can be relinked, and their rules go along: that would
/// take a deny off a folder.
#[tokio::test]
async fn relinking_a_folder_with_a_rule_takes_a_fresh_proof() {
    let env = setup();
    let (mut a, _) = admin_by_passkey(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob = new_user(&mut a, "bob").await;
    let deny = json!({"principal_type": "user", "principal_id": bob, "resource_type": "file",
                      "storage_id": sid, "path": "GameA/", "grant": {"read": true},
                      "is_deny": true});
    let r = a.post("/api/permissions", deny).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let place = || {
        let sql = "SELECT f.id, f.path FROM files f JOIN permissions p
                   ON p.resource_type='file' AND p.resource_id=f.id AND p.is_deny";
        let row = |c: &filetag_server::db::Connection| {
            Ok(c.query_row(sql, [], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?)
        };
        env.db.read_sync(row).unwrap()
    };
    let (id, path) = place();
    assert_eq!(path, "GameA/");
    age_proof(&env);
    let relink = format!("/api/files/{id}/relink");
    let r = a.post(&relink, json!({"path": "GameB/"})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json()["error"], CONFIRM);
    assert_eq!(place(), (id, path));
}

#[tokio::test]
async fn a_proof_lasts_five_minutes() {
    let env = setup();
    let (mut a, _) = admin_by_passkey(&env).await;
    // To the second in `auth/users.rs`.
    for (i, (age, passes)) in [(290, true), (310, false), (-60, false), (0, true)]
        .into_iter()
        .enumerate()
    {
        proof_at(&env, clock::now() - Duration::seconds(age));
        let r = a
            .post("/api/groups", json!({"name": format!("g{i}")}))
            .await;
        assert_eq!(r.status == StatusCode::CREATED, passes, "{age}");
        assert_eq!(r.json()["error"] == CONFIRM, !passes, "{age}");
    }
}

/// What the page does when it is asked: the same session signs, for this, and
/// may go on for a while.
#[tokio::test]
async fn confirming_makes_the_proof_fresh() {
    let env = setup_with(|c| c.login_max_fails = 1000);
    let mut old = admin(&env).await;
    let (mut a, device) = admin_by_passkey(&env).await;
    let mut other = Client::new(&env);
    assert_eq!(
        passkey_login(&mut other, &device).await.status,
        StatusCode::OK
    );
    new_user(&mut a, "ben").await;
    let mut b = by_password(&env, "ben", PASS).await;
    let mut bens = Authenticator::new(HERE, -7);
    add_passkey(&mut b, PASS, &mut bens).await;
    age_proof(&env);
    let mut names = 0;
    let mut asked = async |c: &mut Client| {
        names += 1;
        let r = c.post("/api/groups", json!({"name": format!("g{names}")}));
        let r = r.await;
        let asked = r.json()["error"] == CONFIRM;
        assert_eq!(r.status == StatusCode::CREATED, !asked, "{}", r.json());
        asked
    };

    let question = json!({ "for": "session" });
    let his = bens.get(&post_from(&mut a, HERE, SIGN, question).await.json());
    let to_sign_in = post_from(&mut a, HERE, "/api/auth/passkey/start", json!({})).await;
    for (what, signed) in [
        ("to sign in", device.get(&to_sign_in.json())),
        (
            "for another passkey",
            sign_for(&mut a, &device, "add").await,
        ),
        (
            "in another session",
            sign_for(&mut other, &device, "session").await,
        ),
        ("somebody else's", his),
        ("asked by him", sign_for(&mut b, &bens, "session").await),
    ] {
        let r = post_from(&mut a, HERE, CONFIRMED, signed).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}");
        assert_eq!(r.json()["error"], NOT_CHECKED, "{what}");
    }
    assert!(asked(&mut a).await);

    let signed = sign_for(&mut a, &device, "session").await;
    assert!(asked(&mut a).await, "not yet");
    let r = post_from(&mut Client::new(&env), HERE, CONFIRMED, signed.clone()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // Nor is it good for anything else.
    let r = start_signed(&mut a, signed.clone()).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = post_from(&mut a, HERE, CONFIRMED, signed.clone()).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.json());
    assert!(!asked(&mut a).await);
    assert!(!asked(&mut a).await, "nor the next time");
    assert!(asked(&mut other).await, "each session for itself");
    age_proof(&env);
    let r = post_from(&mut a, HERE, CONFIRMED, signed).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "once");
    assert!(asked(&mut a).await);

    // One from before that had proven nothing has now.
    assert_eq!(me(&mut old).await, told("needed", false));
    let signed = sign_for(&mut old, &device, "session").await;
    let r = post_from(&mut old, HERE, CONFIRMED, signed).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(me(&mut old).await, told("yes", true));
    assert!(!asked(&mut old).await);
}

/// Neither where passkeys are not in force, nor anybody but a system
/// administrator, nor for something they may not do in any case.
#[tokio::test]
async fn nobody_else_is_asked() {
    for from in [policy::State::Off, policy::State::New] {
        let env = setup();
        set_state(&env, from);
        let mut a = admin(&env).await;
        let r = a.post("/api/groups", json!({"name": "crew"})).await;
        assert_eq!(r.status, StatusCode::CREATED, "{from:?}");
    }

    let env = setup();
    let mut unproven = admin(&env).await;
    let (mut a, _) = admin_by_passkey(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob = new_user(&mut a, "bob").await;
    let stef = new_user(&mut a, "stef").await;
    new_user(&mut a, "eve").await;
    let manage = json!({"principal_type": "user", "principal_id": bob, "resource_type": "system",
                        "grant": {"read": true, "manage": true}});
    let r = a.post("/api/permissions", manage).await;
    assert_eq!(r.status, StatusCode::CREATED);
    grant_admin(&mut a, ("user", stef), ("storage", Some(sid))).await;

    let mut b = by_password(&env, "bob", PASS).await;
    let new = json!({"name": "his", "root_path": env.root});
    let r = b.post("/api/storages", new).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let uri = format!("/api/storages/{sid}");
    let r = b.put(&uri, json!({"name": "renamed"})).await;
    assert_eq!(r.status, StatusCode::OK);
    let forget = json!({"all_unused": true});
    let r = b
        .post(&format!("{uri}/missing/forget"), forget.clone())
        .await;
    assert_eq!(r.status, StatusCode::OK);

    let mut s = by_password(&env, "stef", PASS).await;
    let rule = json!({"principal_type": "user", "principal_id": bob, "resource_type": "storage",
                      "resource_id": sid, "grant": {"read": true}});
    let r = s.post("/api/permissions", rule.clone()).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = s
        .delete(&format!("/api/permissions/{}", r.json()["id"]))
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);

    let mut eve = by_password(&env, "eve", PASS).await;
    // An administrator who has not proven a passkey has no such rights either.
    for c in [&mut eve, &mut unproven] {
        for (path, body) in [
            ("/api/groups", json!({"name": "crew"})),
            ("/api/storages", json!({"name": "x", "root_path": env.root})),
            (
                "/api/database/move",
                json!({"database": {"kind": "sqlite"}}),
            ),
            (&format!("{uri}/missing/forget"), forget.clone()),
        ] {
            let r = c.post(path, body).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
            assert_eq!(r.json()["error"], "forbidden", "{path}");
        }
        let r = c.post("/api/permissions", rule.clone()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_ne!(r.json()["error"], CONFIRM);
        assert_eq!(c.delete(&uri).await.json()["error"], "forbidden");
    }
    let r = s.delete(&uri).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
}
