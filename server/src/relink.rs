//! Handling items a scan could not find (§5.8): list them with what would be
//! lost and a likely new location, forget them, or relink everything
//! remembered about them (tags, cover, permissions) to their new path.

use crate::catalog::{get_file, list_missing};
use crate::error::{Error, Result};
use crate::storage::FileInfo;
use crate::tags::direct_chips;
use filetag_shared::{MissingItem, MissingList};
use rusqlite::{params, Connection, OptionalExtension};

const LIST_CAP: usize = 500;

fn file_name(path: &str) -> &str {
    filetag_shared::paths::file_name(path)
}

/// Same name (and size, for files) among the storage's present items.
fn candidate(
    c: &Connection,
    storage_id: i64,
    path: &str,
    is_dir: bool,
    size: Option<i64>,
) -> Result<Option<String>> {
    let name = file_name(path);
    let (whole, suffix) = if is_dir {
        (format!("{name}/"), format!("/{name}/"))
    } else {
        (name.to_string(), format!("/{name}"))
    };
    Ok(c.query_row(
        "SELECT path FROM files
             WHERE storage_id=?1 AND path_status='ok' AND is_dir=?2 AND path<>?3
               AND (path=?4 OR substr(path, -length(?5))=?5)
               AND (?2 OR size_bytes IS ?6)
             ORDER BY last_scanned DESC LIMIT 1",
        params![storage_id, is_dir, path, whole, suffix, size],
        |r| r.get(0),
    )
    .optional()?)
}

/// A renamed folder has no same-named twin, so infer it from its contents:
/// each missing file below it that reappears elsewhere (same name and size)
/// implies where the folder went; the most common answer wins.
fn folder_candidate_by_contents(
    c: &Connection,
    storage_id: i64,
    dir: &str,
) -> Result<Option<String>> {
    let mut st = c.prepare(
        "SELECT path, size_bytes FROM files
         WHERE storage_id=?1 AND path_status='missing' AND is_dir=0
           AND substr(path, 1, length(?2))=?2
         LIMIT 20",
    )?;
    let children: Vec<(String, Option<i64>)> = st
        .query_map(params![storage_id, dir], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut votes: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (path, size) in children {
        let rel = &path[dir.len()..];
        if let Some(found) = candidate(c, storage_id, &path, false, size)? {
            if let Some(base) = found.strip_suffix(rel) {
                if base.ends_with('/') && base != dir {
                    *votes.entry(base.to_string()).or_default() += 1;
                }
            }
        }
    }
    Ok(votes
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(k, _)| k))
}

/// Missing rows, items carrying tags/permissions first, with candidates.
pub fn missing_items(c: &Connection, storage_id: i64) -> Result<MissingList> {
    let rows = list_missing(c, storage_id)?;
    let total = rows.len() as i64;
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let mut chips = direct_chips(c, &ids)?;
    let mut items = Vec::new();
    for f in rows {
        let permissions: i64 = c.query_row(
            "SELECT count(*) FROM permissions WHERE resource_type='file' AND resource_id=?",
            [f.id],
            |r| r.get(0),
        )?;
        items.push((chips.remove(&f.id).unwrap_or_default(), permissions, f));
    }
    // What matters most first: tagged / permissioned / with a cover.
    items.sort_by_key(|(t, p, f)| {
        (
            t.is_empty() && *p == 0 && f.thumbnail_path.is_none(),
            f.path.clone(),
        )
    });
    items.truncate(LIST_CAP);
    let mut out = Vec::with_capacity(items.len());
    for (tags, permissions, file) in items {
        let mut candidate = candidate(c, storage_id, &file.path, file.is_dir, file.size_bytes)?;
        if candidate.is_none() && file.is_dir {
            candidate = folder_candidate_by_contents(c, storage_id, &file.path)?;
        }
        out.push(MissingItem {
            file,
            tags,
            permissions,
            candidate,
        });
    }
    Ok(MissingList { total, items: out })
}

/// Deletes missing rows (their tags cascade; permission rows are removed in
/// same step). Only rows that are actually missing are touched. Run inside a
/// transaction.
pub fn forget(c: &Connection, storage_id: i64, ids: &[i64], all_unused: bool) -> Result<i64> {
    let mut targets: Vec<i64> = Vec::new();
    for id in ids {
        let ok: Option<i64> = c
            .query_row(
                "SELECT id FROM files WHERE id=? AND storage_id=? AND path_status='missing'",
                params![id, storage_id],
                |r| r.get(0),
            )
            .optional()?;
        targets.extend(ok);
    }
    if all_unused {
        let mut st = c.prepare(
            "SELECT f.id FROM files f WHERE f.storage_id=? AND f.path_status='missing' AND f.thumbnail_path IS NULL
               AND NOT EXISTS (SELECT 1 FROM file_fields ff WHERE ff.file_id=f.id)
               AND NOT EXISTS (SELECT 1 FROM permissions p WHERE p.resource_type='file' AND p.resource_id=f.id)",
        )?;
        let rows = st.query_map([storage_id], |r| r.get::<_, i64>(0))?;
        for r in rows {
            targets.push(r?);
        }
    }
    targets.sort_unstable();
    targets.dedup();
    for id in &targets {
        // parent_id cascades on delete; never let that take other rows along.
        c.execute("UPDATE files SET parent_id=NULL WHERE parent_id=?", [id])?;
        c.execute(
            "DELETE FROM permissions WHERE resource_type='file' AND resource_id=?",
            [id],
        )?;
        c.execute("DELETE FROM files WHERE id=?", [id])?;
    }
    if !targets.is_empty() {
        // Covers are stored as `file:<id>`, and SQLite reuses ids: a dangling
        // one would later show some unrelated new file.
        c.execute(
            "UPDATE files SET thumbnail_path=NULL WHERE thumbnail_path LIKE 'file:%'
               AND NOT EXISTS (SELECT 1 FROM files t WHERE t.id=CAST(substr(files.thumbnail_path, 6) AS INTEGER))",
            [],
        )?;
    }
    Ok(targets.len() as i64)
}

/// Moves the remembered item `file_id` (and, for a folder, everything
/// remembered below it) to `target`, an existing path of the same kind. Where
/// the new path already has a row, tags are merged without overriding the
/// row's own single-value fields, and permissions and covers are repointed.
/// Returns the number of rows moved or merged. Run inside a transaction.
pub fn relink(c: &Connection, file_id: i64, target: &FileInfo) -> Result<usize> {
    let old = get_file(c, file_id)?;
    if old.is_dir != target.is_dir {
        return Err(Error::invalid(
            "the new path must be the same kind (file or folder)",
        ));
    }
    if old.path == target.path {
        return Ok(0);
    }
    if old.is_dir && target.path.starts_with(&old.path) {
        return Err(Error::invalid("cannot move a folder into itself"));
    }
    let rows: Vec<(i64, String)> = if old.is_dir {
        let mut st = c.prepare(
            "SELECT id, path FROM files WHERE storage_id=? AND substr(path, 1, length(?2))=?2 ORDER BY length(path)",
        )?;
        let r = st.query_map(params![old.storage_id, old.path], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        r.collect::<rusqlite::Result<_>>()?
    } else {
        vec![(old.id, old.path.clone())]
    };
    let mut n = 0;
    for (id, path) in rows {
        let new_path = format!("{}{}", target.path, &path[old.path.len()..]);
        let existing: Option<i64> = c
            .query_row(
                "SELECT id FROM files WHERE storage_id=? AND path=?",
                params![old.storage_id, new_path],
                |r| r.get(0),
            )
            .optional()?;
        match existing {
            None => {
                let status = if id == old.id { "ok" } else { "missing" };
                c.execute(
                    "UPDATE files SET path=?, path_status=? WHERE id=?",
                    params![new_path, status, id],
                )?;
            }
            Some(tid) => {
                // Multi-value fields: add; single-value: keep the target's own value.
                c.execute(
                    "INSERT OR IGNORE INTO file_fields(file_id, field_type_id, field_value_id)
                     SELECT ?1, ff.field_type_id, ff.field_value_id FROM file_fields ff
                     JOIN field_types ft ON ft.id = ff.field_type_id
                     WHERE ff.file_id=?2
                       AND (ft.allow_multi OR NOT EXISTS
                            (SELECT 1 FROM file_fields t WHERE t.file_id=?1 AND t.field_type_id=ff.field_type_id))",
                    params![tid, id],
                )?;
                c.execute(
                    "UPDATE permissions SET resource_id=? WHERE resource_type='file' AND resource_id=?",
                    params![tid, id],
                )?;
                c.execute(
                    "UPDATE files SET thumbnail_path=COALESCE(thumbnail_path, (SELECT thumbnail_path FROM files WHERE id=?2)),
                                      path_status='ok'
                     WHERE id=?1",
                    params![tid, id],
                )?;
                c.execute(
                    "UPDATE files SET thumbnail_path=? WHERE thumbnail_path=?",
                    params![format!("file:{tid}"), format!("file:{id}")],
                )?;
                c.execute("UPDATE files SET parent_id=NULL WHERE parent_id=?", [id])?;
                c.execute("DELETE FROM files WHERE id=?", [id])?;
            }
        }
        n += 1;
    }
    Ok(n)
}

/// Sets or clears a folder's cover (`thumbnail_path = "file:<id>"`), lazily
/// materializing both rows (§5.9). Run inside a transaction.
pub fn set_cover(
    c: &Connection,
    storage_id: i64,
    folder: &FileInfo,
    image: Option<&FileInfo>,
) -> Result<()> {
    match image {
        Some(img) => {
            let fid = crate::catalog::materialize(c, storage_id, folder)?;
            let iid = crate::catalog::materialize(c, storage_id, img)?;
            crate::catalog::set_thumbnail(c, fid, &format!("file:{iid}"))?;
        }
        None => {
            c.execute(
                "UPDATE files SET thumbnail_path=NULL WHERE storage_id=? AND path=?",
                params![storage_id, folder.path],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;

    fn info(p: &str) -> FileInfo {
        FileInfo {
            path: p.into(),
            is_dir: p.ends_with('/'),
            size: 0,
            modified: None,
        }
    }

    #[test]
    fn relink_moves_rows_and_merges() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO field_types(id,name,allow_multi) VALUES (1,'作品',0),(2,'角色',1);
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'A','/1/'),(2,1,'B','/2/'),(3,2,'x','/3/'),(4,2,'y','/4/');
                 INSERT INTO files(id,storage_id,path,is_dir,path_status) VALUES
                   (10,1,'Old/',1,'missing'),(11,1,'Old/a.png',0,'missing'),(12,1,'Old/sub/',1,'missing'),
                   (20,1,'New/',1,'ok'),(21,1,'New/a.png',0,'ok'),(30,1,'Other/',1,'ok');
                 INSERT INTO file_fields VALUES (10,1,1),(10,2,3),(11,2,4),(20,1,2);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES ('user',5,'file',10,1);
                 UPDATE files SET thumbnail_path='file:11' WHERE id=30;",
            )?;
            // missing list: tagged first, with a same-name candidate
            let m = missing_items(c, 1)?;
            assert_eq!(m.total, 3);
            assert_eq!(m.items[0].file.path, "Old/");
            assert_eq!(m.items[0].permissions, 1);
            assert_eq!(m.items[1].candidate.as_deref(), Some("New/a.png"));
            // kind mismatch and self-nesting refused
            assert!(relink(c, 10, &info("New/a.png")).is_err());
            assert!(relink(c, 10, &info("Old/sub/x/")).is_err());

            assert_eq!(relink(c, 10, &info("New/"))?, 3);
            // single-value 作品 on New/ kept (B), multi 角色 merged in (x)
            let vals: Vec<i64> = c
                .prepare("SELECT field_value_id FROM file_fields WHERE file_id=20 ORDER BY 1")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            assert_eq!(vals, vec![2, 3]);
            // permission and cover repointed; merged rows gone; sub/ renamed
            let pr: i64 = c.query_row("SELECT resource_id FROM permissions", [], |r| r.get(0))?;
            assert_eq!(pr, 20);
            let cover: String = c.query_row("SELECT thumbnail_path FROM files WHERE id=30", [], |r| r.get(0))?;
            assert_eq!(cover, "file:21");
            let sub: String = c.query_row("SELECT path FROM files WHERE id=12", [], |r| r.get(0))?;
            assert_eq!(sub, "New/sub/");
            assert_eq!(missing_items(c, 1)?.total, 1); // New/sub/ awaits a rescan
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn forget_only_missing_and_unused() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO field_types(id,name) VALUES (1,'t');
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'v','/1/');
                 INSERT INTO files(id,storage_id,path,path_status) VALUES (1,1,'gone.txt','missing'),(2,1,'tagged.txt','missing'),(3,1,'here.txt','ok');
                 INSERT INTO file_fields VALUES (2,1,1);
                 INSERT INTO files(id,storage_id,path,is_dir,thumbnail_path) VALUES (8,1,'A/',1,'file:1'),(9,1,'B/',1,'file:3');",
            )?;
            assert_eq!(forget(c, 1, &[3], true)?, 1); // here.txt untouched; gone.txt removed
            assert_eq!(forget(c, 1, &[2], false)?, 1);
            let n: i64 = c.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
            assert_eq!(n, 3);
            // the cover that pointed at gone.txt is dropped, the other kept
            let covers: String = c.query_row(
                "SELECT group_concat(path || coalesce(thumbnail_path, '-')) FROM (SELECT * FROM files WHERE is_dir ORDER BY id)",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(covers, "A/-,B/file:3");
            Ok(())
        })
        .unwrap();
    }
}
