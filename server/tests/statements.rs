//! Changes to many items must not take a statement for each: with the database
//! on another machine every one is waited for, and meanwhile nobody else can
//! write, not even to sign in. Runs only with `TEST_DATABASE_URL`: a proxy in
//! front of PostgreSQL counts the statements.

mod common;

use axum::http::StatusCode;
use common::*;
use filetag_server::db::{Db, Target};
use filetag_server::ingest::Ingestor;
use filetag_server::relink::relink;
use filetag_server::storage::FileInfo;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const ITEMS: usize = 1200;
/// Signing in and looking up rights included.
const FEW: usize = 50;

/// Passes on what a client of PostgreSQL sends, counting its statements.
fn count(mut from: TcpStream, mut to: TcpStream, n: &AtomicUsize) -> std::io::Result<()> {
    // A letter for the kind (which the first message lacks), and the length
    // of the rest, itself included.
    let mut head = 4;
    loop {
        let mut message = vec![0; head];
        from.read_exact(&mut message)?;
        let len = u32::from_be_bytes(message[head - 4..].try_into().unwrap());
        if matches!(message[0], b'E' | b'Q') {
            n.fetch_add(1, Ordering::Relaxed);
        }
        message.resize(head - 4 + len as usize, 0);
        from.read_exact(&mut message[head..])?;
        to.write_all(&message)?;
        head = 5;
    }
}

/// The database of `db`, by way of a proxy that counts in `n`.
fn counted(db: &Db, url: &str, n: &Arc<AtomicUsize>) -> Db {
    let name: String = db
        .read_sync(|c| {
            let sql = "SELECT CAST(current_database() AS TEXT)";
            Ok(c.query_row(sql, [], |r| r.get(0))?)
        })
        .unwrap();
    let mut url = url::Url::parse(url).unwrap();
    let server = (
        url.host_str().unwrap().to_string(),
        url.port().unwrap_or(5432),
    );
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    url.set_host(Some("127.0.0.1")).unwrap();
    url.set_port(Some(proxy.local_addr().unwrap().port()))
        .unwrap();
    url.set_path(&name);
    let n = n.clone();
    std::thread::spawn(move || {
        for client in proxy.incoming() {
            let client = client.unwrap();
            let server = TcpStream::connect(&server).unwrap();
            for side in [&client, &server] {
                side.set_nodelay(true).unwrap();
            }
            let mut back = (server.try_clone().unwrap(), client.try_clone().unwrap());
            std::thread::spawn(move || std::io::copy(&mut back.0, &mut back.1));
            let n = n.clone();
            std::thread::spawn(move || {
                let to = server.try_clone().unwrap();
                let _ = count(client, to, &n);
                let _ = server.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    Db::connect(Target::parse(url.as_str()).unwrap(), false).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn large_changes_take_few_statements() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let n = Arc::new(AtomicUsize::new(0));
    let env = setup_state(|_| {}, |s| s.db = counted(&s.db, &url, &n));
    let few = |what: &str| {
        let n = n.swap(0, Ordering::Relaxed);
        assert!(0 < n && n < FEW, "{what}: {n} statements");
    };
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let lib = std::path::Path::new(&env.root);
    for i in 0..ITEMS {
        std::fs::write(lib.join(format!("GameB/{i}.txt")), b"").unwrap();
    }
    env.db
        .write_sync(|c| {
            // Everything in GameB/ was in Old/; some of it is known there too.
            Ok(c.execute_batch(&format!(
                "INSERT INTO field_types(id,name,allow_multi) VALUES (1,'one',FALSE),(2,'many',TRUE);
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'a','/1/'),(2,2,'b','/2/');
                 INSERT INTO files(id,storage_id,path,is_dir,last_scanned) VALUES (1000000,{sid},'Old/',TRUE,'2020');
                 INSERT INTO files(storage_id,path,is_dir,last_scanned)
                   SELECT {sid}, 'Old/' || i || '.txt', FALSE, '2020' FROM generate_series(1,{ITEMS}) AS i;
                 INSERT INTO files(storage_id,path,is_dir,path_status)
                   SELECT {sid}, 'Gone/' || i || '/', TRUE, 'missing' FROM generate_series(1,{ITEMS}) AS i;
                 INSERT INTO files(storage_id,path,is_dir,path_status)
                   SELECT {sid}, 'Gone/' || i || '/x', FALSE, 'missing' FROM generate_series(1,{ITEMS}) AS i;
                 INSERT INTO file_fields(file_id,field_type_id,field_value_id) SELECT id, 2, 2 FROM files WHERE storage_id={sid};"
            ))?)
        })
        .unwrap();
    n.store(0, Ordering::Relaxed);

    let targets: Vec<Value> = (0..ITEMS / 2)
        .map(|i| json!({"storage_id": sid, "path": format!("GameB/{i}.txt")}))
        .collect();
    let both = json!([{"field_type_id": 1, "field_value_id": 1},
        {"field_type_id": 2, "field_value_id": 2}]);
    let body = json!({"targets": targets, "apply": both});
    let r = a.post("/api/tags/batch", body).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    few("tagging");

    let scan = Ingestor::new(&counted(&env.db, &url, &n), sid, "Old/").finish(&[], Ok);
    assert!(scan.is_ok());
    few("marking as missing");

    let missing = format!("/api/storages/{sid}/missing");
    let m = a.get(&missing).await.json();
    assert_eq!(m["total"], ITEMS * 3);
    few("listing what is missing");

    let user = json!({"username": "bob", "password": "password-1"});
    let bob_id = a.post("/api/users", user).await.json()["id"].clone();
    let rule = json!({"principal_type": "user", "principal_id": bob_id, "grant": {"read": true},
        "resource_type": "file", "storage_id": sid, "path": "GameB/"});
    let r = a.post("/api/permissions", rule).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    n.store(0, Ordering::Relaxed);
    let filter = "filters[0][field_type_id]=2&filters[0][field_value_id]=2";
    let r = bob.get(&format!("/api/search?limit=10&{filter}")).await;
    assert_eq!(r.json()["results"].as_array().unwrap().len(), 10);
    few("searching past what is hidden");

    let gone: Vec<i64> = env
        .db
        .read_sync(|c| {
            let mut st = c.prepare("SELECT id FROM files WHERE path LIKE 'Gone/%'")?;
            let ids = st.query_map([], |r| r.get(0))?;
            Ok(ids.collect::<rusqlite::Result<_>>()?)
        })
        .unwrap();
    let r = a
        .post(&format!("{missing}/forget"), json!({ "ids": gone }))
        .await;
    assert_eq!(r.json()["count"], ITEMS * 2);
    few("forgetting");
    let late = env.db.write_sync(|c| {
        c.execute_batch(&format!(
            "INSERT INTO files(storage_id,path,is_dir,path_status)
               SELECT {sid}, 'Late/' || i, FALSE, 'missing' FROM generate_series(1,{ITEMS}) AS i;
             INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read)
               SELECT 'user', {bob_id}, 'file', id, TRUE FROM files WHERE path LIKE 'Late/%';"
        ))?;
        Ok(c.insert(
            "INSERT INTO files(storage_id,path,is_dir,path_status) VALUES (?,'Late/',TRUE,'missing')",
            [sid],
        )?)
    });
    n.store(0, Ordering::Relaxed);
    let body = json!({"ids": [late.unwrap()], "below": true});
    let r = a.post(&format!("{missing}/forget"), body).await;
    assert_eq!(r.json()["count"], ITEMS + 1);
    few("forgetting a folder");

    let to = FileInfo {
        path: "GameB/".into(),
        is_dir: true,
        size: 0,
        modified: None,
        real: None,
        via: Vec::new(),
    };
    // Not the request: that starts a scan, too.
    let db = counted(&env.db, &url, &n);
    let moved = db.write_tx_sync(|c| relink(c, 1_000_000, &to, &|_, _| true, &|_, _, _| true));
    assert_eq!(moved.unwrap(), ITEMS + 1);
    few("relinking");
}
