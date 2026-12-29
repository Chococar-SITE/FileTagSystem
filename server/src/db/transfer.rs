//! Copies everything from one database to another, whichever kind they are.

use super::{latest_version, params, params_from_iter, schema_version, Connection};
use crate::error::{Error, Result};
use rusqlite::types::Value;

/// A table: its name, how many of its first columns are the key, and all its
/// columns. Tables come after those they refer to.
type Table = (&'static str, usize, &'static str);

/// Everything but the full-text index, which SQLite keeps up to date itself.
/// A test compares this with what is really there.
const TABLES: &[Table] = &[
    ("storage_providers", 1, "id, name, type, root_path, config, created_at, last_scan_at"),
    ("files", 1, "id, storage_id, path, is_dir, parent_id, thumbnail_path, path_status, size_bytes, created_at_fs, modified_at_fs, last_scanned, created_at"),
    ("field_types", 1, "id, name, allow_multi, created_at, description"),
    ("field_values", 1, "id, field_type_id, parent_id, value, path, created_at"),
    ("file_fields", 3, "file_id, field_type_id, field_value_id, by_rule"),
    ("field_value_aliases", 1, "id, field_value_id, alias, created_at"),
    ("users", 1, "id, username, email, password_hash, is_active, created_at, session_epoch"),
    ("tag_rules", 1, "id, user_id, storage_id, folder, on_files, on_folders, name_test, text, field_value_id, created_at"),
    ("groups", 1, "id, name, created_at"),
    ("user_groups", 2, "user_id, group_id"),
    ("user_oauth", 1, "id, user_id, provider, provider_id, created_at"),
    ("user_2fa", 1, "id, user_id, totp_secret, is_enabled, created_at, last_used_step"),
    ("user_backup_codes", 1, "id, user_id, code_hash, used_at, created_at"),
    ("user_passkeys", 1, "id, user_id, credential_id, algorithm, public_key, origin, backup_eligible, sign_count, name, created_at, last_used_at"),
    ("passkey_codes", 1, "user_id, code_hash, issued_by, expires_at"),
    ("refresh_tokens", 1, "id, user_id, token_hash, family_id, expires_at, revoked_at, created_at"),
    ("user_sessions", 1, "id, user_id, created_at, last_seen_at, ip, user_agent, revoked_at, passkey_at"),
    ("permissions", 1, "id, principal_type, principal_id, resource_type, resource_id, can_read, can_write_meta, can_write_file, can_manage, can_admin, is_deny, created_at, can_transcode"),
    ("settings", 1, "name, value"),
    ("audit_log", 1, "id, user_id, action, resource_type, resource_id, detail, created_at"),
];

/// Tables whose ids are not given to another row once their row is gone
/// (`AUTOINCREMENT`): a copy goes on counting where the original was. A test
/// compares this with what is really there.
const NEVER_AGAIN: &[&str] = &["tag_rules"];

/// Rows held in memory at a time.
const PAGE: usize = 5000;

/// Rows done, and in total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub done: i64,
    pub total: i64,
}

fn count(c: &Connection, table: &str) -> Result<i64> {
    Ok(c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?)
}

/// Is there nothing in it but the tables themselves?
pub fn is_empty(c: &Connection) -> Result<bool> {
    for (table, ..) in TABLES {
        let any = format!("SELECT EXISTS (SELECT 1 FROM {table})");
        if c.query_row(&any, [], |r| r.get(0))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Copies everything in `from` to `target`, which must be empty. Either all of it
/// arrives, or nothing. Copied is what is in `from` at the start.
pub fn copy(from: &Connection, target: &mut Connection, step: impl Fn(Progress)) -> Result<()> {
    let from = &*from.snapshot()?;
    if schema_version(from)? != latest_version() || schema_version(target)? != latest_version() {
        return Err(Error::internal("the databases are not of the same version"));
    }
    let to = target.transaction()?;
    if !is_empty(&to)? {
        return Err(Error::conflict("the new database already has data in it"));
    }
    // An item or value may refer to one with a higher number.
    to.raw_batch(if to.is_postgres() {
        "SET CONSTRAINTS ALL DEFERRED"
    } else {
        "PRAGMA defer_foreign_keys = ON"
    })?;
    let mut progress = Progress { done: 0, total: 0 };
    for (table, ..) in TABLES {
        progress.total += count(from, table)?;
    }
    step(progress);
    for table in TABLES {
        let before = progress.done;
        copy_table(from, &to, *table, |rows| {
            progress.done += rows;
            step(progress);
        })
        .map_err(|e| match e {
            Error::Db(e) => Error::invalid(format!("database: copying {}: {e}", table.0)),
            e => e,
        })?;
        if count(&to, table.0)? != progress.done - before {
            return Err(Error::internal(format!(
                "copying {}: rows are missing",
                table.0
            )));
        }
    }
    if to.is_postgres() {
        // Those of `user_sessions` are random.
        let numbered = |t: &&Table| t.2.starts_with("id, ") && t.0 != "user_sessions";
        for (table, ..) in TABLES.iter().filter(numbered) {
            to.raw_batch(&format!(
                "SELECT setval(pg_get_serial_sequence('{table}', 'id'), max(id)) FROM {table}
                 HAVING max(id) IS NOT NULL"
            ))?;
        }
    }
    for table in NEVER_AGAIN {
        if let Some(last) = last_id(from, table)?.filter(|last| *last > 0) {
            count_on(&to, table, last)?;
        }
    }
    to.commit()?;
    if let Err(e) = target.execute_batch("ANALYZE") {
        tracing::warn!("cannot have the new database look at its data: {e}");
    }
    Ok(())
}

/// The highest id that `table` has ever given to a row, if it has given any.
fn last_id(c: &Connection, table: &str) -> Result<Option<i64>> {
    if !c.is_postgres() {
        let sql = "SELECT max(seq) FROM sqlite_sequence WHERE name=?";
        return Ok(c.query_row(sql, [table], |r| r.get(0))?);
    }
    let sql = format!("SELECT pg_get_serial_sequence('{table}', 'id')");
    let sequence: String = c.query_row(&sql, [], |r| r.get(0))?;
    let sql = format!("SELECT last_value, is_called FROM {sequence}");
    let (last, used): (i64, bool) = c.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(used.then_some(last))
}

/// Has `table`, with its rows copied, give no id up to `last` to a new row.
fn count_on(to: &Connection, table: &str, last: i64) -> Result<()> {
    if to.is_postgres() {
        to.raw_batch(&format!(
            "SELECT setval(pg_get_serial_sequence('{table}', 'id'),
                 GREATEST({last}, (SELECT COALESCE(max(id), 0) FROM {table})))"
        ))?;
        return Ok(());
    }
    // SQLite has counted up to the highest id among the rows, if there are any.
    to.execute(
        "UPDATE sqlite_sequence SET seq=?1 WHERE name=?2 AND seq<?1",
        params![last, table],
    )?;
    to.execute(
        "INSERT INTO sqlite_sequence(name, seq)
         SELECT ?2, ?1 WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name=?2)",
        params![last, table],
    )?;
    Ok(())
}

/// Removes what [`copy`] has copied to PostgreSQL.
pub fn clear(c: &Connection) -> Result<()> {
    let tables: Vec<_> = TABLES.iter().map(|t| t.0).collect();
    c.raw_batch(&format!("TRUNCATE {} RESTART IDENTITY", tables.join(", ")))?;
    Ok(())
}

fn copy_table(
    from: &Connection,
    to: &Connection,
    (table, key, columns): Table,
    mut copied: impl FnMut(i64),
) -> Result<()> {
    let names: Vec<&str> = columns.split(", ").collect();
    let marks = |n| super::placeholders(n);
    let insert = format!(
        "INSERT INTO {table}({columns}) VALUES ({})",
        marks(names.len())
    );
    let keys = names[..key].join(", ");
    let first = format!("SELECT {columns} FROM {table} ORDER BY {keys} LIMIT {PAGE}");
    let next = format!(
        "SELECT {columns} FROM {table} WHERE ({keys}) > ({}) ORDER BY {keys} LIMIT {PAGE}",
        marks(key)
    );
    let mut last: Option<Vec<Value>> = None;
    loop {
        let mut st = from.prepare(if last.is_some() { &next } else { &first })?;
        let rows = st.query_map(params_from_iter(last.iter().flatten()), |r| {
            (0..names.len()).map(|i| r.get(i)).collect()
        })?;
        let mut rows = rows.collect::<rusqlite::Result<Vec<Vec<Value>>>>()?;
        if table == "files" {
            refuse_long_paths(to, &rows)?;
        }
        if to.is_postgres() {
            // It has no way to store these, and SQLite let some in.
            for v in rows.iter_mut().flatten() {
                if let Value::Text(t) = v {
                    t.retain(|c| c != '\0');
                }
            }
        }
        let n = rows.len();
        last = rows.last().map(|r| r[..key].to_vec());
        to.execute_many(&insert, rows.into_iter().map(params_from_iter))?;
        copied(n as i64);
        if n < PAGE {
            return Ok(());
        }
    }
}

fn refuse_long_paths(to: &Connection, files: &[Vec<Value>]) -> Result<()> {
    for path in files.iter().filter_map(|r| r.get(2)) {
        if let Value::Text(path) = path {
            if !to.fits(path) {
                return Err(Error::conflict(format!(
                    "the path {path:?} is too long for PostgreSQL"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{params, test_db, Db};
    use std::collections::BTreeMap;

    /// Something in every table, some of it awkward.
    fn fill(db: &Db) {
        db.write_tx_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path,config) VALUES (3,'庫','local','/r','{}');
                 INSERT INTO field_types(id,name,allow_multi,description) VALUES (1,'作品',FALSE,'x'),(2,'角色',TRUE,'');
                 INSERT INTO field_values(id,field_type_id,parent_id,value,path) VALUES
                   (9,1,NULL,'root','/9/'),(4,1,9,'O''Neil \"?1\" %_','/9/4/'),(5,2,NULL,'🙂','/5/');
                 INSERT INTO field_value_aliases(id,field_value_id,alias) VALUES (7,4,'Doctor');
                 INSERT INTO users(id,username,email,password_hash,is_active,session_epoch) VALUES (2,'ann','a@x','h',TRUE,4),(6,'Ben','b@x','h',FALSE,0);
                 INSERT INTO tag_rules(id,user_id,storage_id,folder,on_files,on_folders,name_test,text,field_value_id) VALUES (3,2,3,'A/',TRUE,FALSE,'contains','x',4),(5,NULL,NULL,'',TRUE,TRUE,'extension','png',5);
                 INSERT INTO groups(id,name) VALUES (1,'g');
                 INSERT INTO user_groups VALUES (2,1),(6,1);
                 INSERT INTO user_oauth(user_id,provider,provider_id) VALUES (2,'github','1');
                 INSERT INTO user_2fa(user_id,totp_secret,is_enabled,last_used_step) VALUES (2,'k:c',TRUE,99);
                 INSERT INTO user_backup_codes(user_id,code_hash,used_at) VALUES (2,'c1',CURRENT_TIMESTAMP),(2,'c2',NULL);
                 INSERT INTO user_passkeys(user_id,credential_id,algorithm,public_key,origin,backup_eligible,sign_count,name) VALUES (2,'id',-7,'key','https://a.example',TRUE,4294967295,'手機');
                 INSERT INTO passkey_codes VALUES (2,'h',NULL,'2030-01-01 00:00:00'),(6,'i',2,'2030-01-01 00:00:00');
                 INSERT INTO refresh_tokens(user_id,token_hash,family_id,expires_at) VALUES (2,'t','fam','2030-01-01T00:00:00Z');
                 INSERT INTO user_sessions(id,user_id,ip,passkey_at) VALUES ('fam',2,'::1',CURRENT_TIMESTAMP);
                 INSERT INTO settings VALUES ('admin_passkey','new');
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read,is_deny) VALUES ('user',2,'system',NULL,TRUE,FALSE),('group',1,'storage',3,NULL,TRUE);
                 INSERT INTO audit_log(user_id,action,detail) VALUES (2,'login','{\"ip\":\"::1\"}'),(NULL,'x',NULL);
                 INSERT INTO files(id,storage_id,path,is_dir,parent_id,size_bytes) VALUES (20000,3,'A/',TRUE,NULL,NULL);",
            )?;
            // More than one page; children before their parent.
            let files = (1..=PAGE as i64 + 1).map(|i| {
                let size = (i % 2 == 0).then_some(i64::MAX - i);
                (i, format!("A/{i}\t名.txt"), size)
            });
            for (i, path, size) in files {
                c.execute(
                    "INSERT INTO files(id,storage_id,path,is_dir,parent_id,size_bytes,path_status) VALUES (?,3,?,NULL,20000,?,'missing')",
                    params![i, path, size],
                )?;
            }
            c.execute_batch("INSERT INTO file_fields VALUES (20000,1,4,FALSE),(1,2,5,TRUE)")?;
            Ok(())
        })
        .unwrap();
    }

    fn everything(c: &Connection) -> BTreeMap<&'static str, Vec<Vec<Value>>> {
        let all = |(table, _, columns): &Table| {
            let n = columns.split(", ").count();
            let sql = format!("SELECT {columns} FROM {table} ORDER BY {columns}");
            let mut st = c.prepare(&sql).unwrap();
            let rows = st.query_map([], |r| (0..n).map(|i| r.get(i)).collect());
            let rows = rows.unwrap().collect::<rusqlite::Result<_>>().unwrap();
            (*table, rows)
        };
        TABLES.iter().map(all).collect()
    }

    #[test]
    fn copies_are_complete_and_can_be_used() {
        let (dir, a) = test_db();
        fill(&a);
        // To a file, from it to a database like the first, and back.
        let file = dir.path().join("copy.db");
        a.read_sync(|c| crate::db::snapshot(c, &file)).unwrap();
        assert!(!dir.path().join("copy.db.tmp-wal").exists());
        let lite = Db::open(&file).unwrap();
        let (_dir, b) = test_db();
        let steps = std::cell::RefCell::new(Vec::new());
        b.write_sync(|to| lite.read_sync(|from| copy(from, to, |p| steps.borrow_mut().push(p))))
            .unwrap();
        let want = a.read_sync(|c| Ok(everything(c))).unwrap();
        assert!(want.values().all(|rows| !rows.is_empty()));
        for db in [&lite, &b] {
            let got = db.read_sync(|c| Ok(everything(c))).unwrap();
            for (table, rows) in &want {
                assert!(got[table] == *rows, "{table} differs");
            }
        }
        let steps = steps.into_inner();
        let total: usize = want.values().map(Vec::len).sum();
        let end = Progress {
            done: total as i64,
            total: total as i64,
        };
        assert_eq!(steps.last(), Some(&end));

        for db in [&lite, &b] {
            // New rows do not collide with the copied ones …
            let id = db
                .write_sync(|c| crate::catalog::create_storage(c, "new", "local", "/n"))
                .unwrap();
            assert_eq!(id, 4);
            // … and names are found.
            let hits = db
                .read_sync(|c| crate::search::search_values(c, "doct", None, 5))
                .unwrap();
            assert_eq!(hits.len(), 1);
        }
        // Nothing is ever overwritten.
        let again = b.write_sync(|to| lite.read_sync(|from| copy(from, to, |_| ())));
        assert!(matches!(again, Err(Error::Conflict(_))));
    }

    /// The number of a rule is not given to another one (§4.1), and a copy
    /// keeps to that: a page from before would delete or apply the new rule.
    #[test]
    fn a_copy_goes_on_counting_where_the_original_was() {
        let (dir, a) = test_db();
        a.write_sync(|c| {
            Ok(c.execute_batch(
                "INSERT INTO field_types(id,name,allow_multi) VALUES (1,'f',FALSE);
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'v','/1/');",
            )?)
        })
        .unwrap();
        let rule = |db: &Db| {
            let new =
                "INSERT INTO tag_rules(folder,on_files,on_folders,name_test,text,field_value_id)
                       VALUES ('',TRUE,TRUE,'contains','x',1)";
            db.write_sync(|c| Ok(c.insert(new, [])?)).unwrap()
        };
        let delete = |db: &Db, id: i64| {
            db.write_sync(|c| Ok(c.execute("DELETE FROM tag_rules WHERE id=?", [id])?))
                .unwrap();
        };
        let copy_of = |db: &Db| {
            let (dir, new) = test_db();
            new.write_sync(|to| db.read_sync(|from| copy(from, to, |_| ())))
                .unwrap();
            (dir, new)
        };
        let first = rule(&a);
        let last = [rule(&a), rule(&a)][1];
        delete(&a, last);
        // To a file and from it, as a database is moved, and to another.
        let file = dir.path().join("copy.db");
        a.read_sync(|c| crate::db::snapshot(c, &file)).unwrap();
        let lite = Db::open(&file).unwrap();
        let (_b, b) = copy_of(&lite);
        let (_c, c) = copy_of(&b);
        for (db, name) in [(&lite, "a file"), (&b, "from a file"), (&c, "a copy")] {
            assert_eq!(rule(db), last + 1, "{name}");
        }
        // With no rule left, too.
        for id in [first, first + 1, last + 1] {
            delete(&b, id);
        }
        let (_d, d) = copy_of(&b);
        assert_eq!(rule(&d), last + 2);
        assert_eq!(rule(&a), last + 1, "the original");

        // These are all the tables that say so.
        if !a.is_postgres() {
            let sql =
                "SELECT name FROM sqlite_master WHERE type='table' AND sql LIKE '%AUTOINCREMENT%'";
            let tables: Vec<String> = a
                .read_sync(|c| {
                    let mut st = c.prepare(sql)?;
                    let rows = st.query_map([], |r| r.get(0))?;
                    Ok(rows.collect::<rusqlite::Result<_>>()?)
                })
                .unwrap();
            assert_eq!(tables, NEVER_AGAIN);
        }
    }

    #[test]
    fn a_copy_can_be_removed_again() {
        let (_d, a) = test_db();
        fill(&a);
        let (_d2, b) = test_db();
        if !b.is_postgres() {
            return;
        }
        for _ in 0..2 {
            b.write_sync(|to| a.read_sync(|from| copy(from, to, |_| ())))
                .unwrap();
            b.write_sync(|c| clear(c)).unwrap();
            assert!(b.read_sync(is_empty).unwrap());
        }
    }

    #[test]
    fn nul_characters_do_not_stop_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let a = Db::open(&dir.path().join("a.db")).unwrap();
        a.write_sync(|c| crate::auth::create_group(c, "a\0b"))
            .unwrap();
        let (_d, b) = test_db();
        b.write_sync(|to| a.read_sync(|from| copy(from, to, |_| ())))
            .unwrap();
        let name: String = b
            .read_sync(|c| Ok(c.query_row("SELECT name FROM groups", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(name.replace('\0', ""), "ab");
    }

    #[test]
    fn a_failed_copy_leaves_nothing_behind() {
        let (_d, a) = test_db();
        fill(&a);
        let (_d2, b) = test_db();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            b.write_sync(|to| {
                a.read_sync(|from| copy(from, to, |p| assert!(p.done < p.total / 2, "stopped")))
            })
        }));
        assert!(r.is_err());
        assert!(b.read_sync(is_empty).unwrap());
        assert!(b.write_sync(|c| is_empty(c)).unwrap());
        // The one it was read from is not stuck in the middle of something.
        a.write_sync(|c| crate::catalog::create_storage(c, "new", "local", "/n"))
            .unwrap();
    }

    #[test]
    fn no_table_or_column_is_forgotten() {
        let (_d, db) = test_db();
        let sql = if db.is_postgres() {
            "SELECT CAST(table_name AS TEXT), CAST(column_name AS TEXT)
             FROM information_schema.columns WHERE table_schema='public'"
        } else {
            "SELECT m.name, c.name FROM sqlite_master m, pragma_table_info(m.name) c
             WHERE m.type='table'"
        };
        let mut real: Vec<(String, String)> = db
            .read_sync(|c| {
                let mut st = c.prepare(sql)?;
                let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        real.retain(|(t, _)| {
            !(t.starts_with("field_value_fts") || t.starts_with("sqlite_") || t == "schema_version")
        });
        let mut listed: Vec<(String, String)> = TABLES
            .iter()
            .flat_map(|(t, _, columns)| columns.split(", ").map(|c| (t.to_string(), c.into())))
            .collect();
        real.sort();
        listed.sort();
        assert_eq!(real, listed);
    }
}
