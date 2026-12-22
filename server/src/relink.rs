//! Handling items a scan could not find (§5.8): list them with what would be
//! lost and a likely new location, forget them, or relink everything
//! remembered about them (tags, cover, permissions) to their new path.

use crate::catalog::{files_by_ids, get_file};
use crate::error::{Error, Result};
use crate::models::Action;
use crate::storage::FileInfo;
use crate::tags::direct_chips;
use filetag_shared::{MissingItem, MissingList};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

const LIST_CAP: usize = 500;

fn file_name(path: &str) -> &str {
    filetag_shared::paths::file_name(path)
}

/// Where present items are, by what identifies a moved one: kind, name and —
/// for files — size. Of several, the most recently scanned.
type Present = HashMap<Identity, String>;
/// Folder?, name, size (files only).
type Identity = (bool, String, Option<i64>);

/// Collects candidates for every name in `wanted` in ONE pass over the
/// storage: looking each missing item up on its own would read the whole
/// table hundreds of times.
fn present_by_name(c: &Connection, storage_id: i64, wanted: &HashSet<String>) -> Result<Present> {
    let mut best: HashMap<Identity, (Option<String>, String)> = HashMap::new();
    let mut st = c.prepare(
        "SELECT path, is_dir, size_bytes, last_scanned FROM files WHERE storage_id=? AND path_status='ok'",
    )?;
    let mut rows = st.query([storage_id])?;
    while let Some(r) = rows.next()? {
        let path = r.get_ref(0)?.as_str().map_err(Error::internal)?;
        let name = file_name(path);
        if !wanted.contains(name) {
            continue;
        }
        let is_dir = r.get::<_, Option<bool>>(1)?.unwrap_or(false);
        let size = if is_dir { None } else { r.get(2)? };
        let seen: Option<String> = r.get(3)?;
        let slot = best
            .entry((is_dir, name.to_string(), size))
            .or_insert_with(|| (seen.clone(), path.to_string()));
        if seen > slot.0 {
            *slot = (seen, path.to_string());
        }
    }
    Ok(best.into_iter().map(|(k, (_, p))| (k, p)).collect())
}

fn twin<'a>(
    present: &'a Present,
    path: &str,
    is_dir: bool,
    size: Option<i64>,
) -> Option<&'a String> {
    let size = if is_dir { None } else { size };
    present.get(&(is_dir, file_name(path).to_string(), size))
}

/// Up to 20 missing files below the missing folder `dir`.
fn missing_below(c: &Connection, storage_id: i64, dir: &str) -> Result<Vec<(String, Option<i64>)>> {
    // `A/` covers exactly the paths in ["A/", "A0"): '0' is the byte after '/'.
    let end = format!("{}0", dir.trim_end_matches('/'));
    let mut st = c.prepare_cached(
        "SELECT path, size_bytes FROM files
         WHERE storage_id=? AND path_status='missing' AND path > ? AND path < ? AND NOT is_dir
         LIMIT 20",
    )?;
    let rows = st.query_map(params![storage_id, dir, end], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A renamed folder has no same-named twin, so infer it from its contents:
/// each missing file below it that reappears elsewhere (same name and size)
/// implies where the folder went; the most common answer wins.
fn folder_by_contents(
    present: &Present,
    dir: &str,
    below: &[(String, Option<i64>)],
) -> Option<String> {
    let mut votes: HashMap<&str, usize> = HashMap::new();
    for (path, size) in below {
        let base = twin(present, path, false, *size)
            .and_then(|found| found.strip_suffix(&path[dir.len()..]))
            .filter(|b| b.ends_with('/') && *b != dir);
        if let Some(base) = base {
            *votes.entry(base).or_default() += 1;
        }
    }
    votes
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(k, _)| k.to_string())
}

/// Missing rows among those `visible`, items carrying tags, permissions or a
/// cover first, with candidates for where they went. `count_only` skips all
/// but the total.
pub fn missing_items(
    c: &Connection,
    storage_id: i64,
    visible: &dyn Fn(&str) -> bool,
    count_only: bool,
) -> Result<MissingList> {
    let mut ids: Vec<i64> = {
        let order = if count_only {
            ""
        } else {
            "ORDER BY f.thumbnail_path IS NULL
               AND NOT EXISTS (SELECT 1 FROM file_fields ff WHERE ff.file_id=f.id)
               AND NOT EXISTS (SELECT 1 FROM permissions p WHERE p.resource_type='file' AND p.resource_id=f.id),
             f.path"
        };
        let mut st = c.prepare(&format!(
            "SELECT f.id, f.path FROM files f WHERE f.storage_id=? AND f.path_status='missing' {order}"
        ))?;
        let mut rows = st.query([storage_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            if visible(r.get_ref(1)?.as_str().map_err(Error::internal)?) {
                out.push(r.get(0)?);
            }
        }
        out
    };
    let total = ids.len() as i64;
    if count_only {
        return Ok(MissingList {
            total,
            ..Default::default()
        });
    }
    ids.truncate(LIST_CAP);
    let mut files = files_by_ids(c, &ids)?;
    let mut chips = direct_chips(c, &ids)?;

    let mut below: HashMap<i64, Vec<(String, Option<i64>)>> = HashMap::new();
    for f in files.values().filter(|f| f.is_dir) {
        below.insert(f.id, missing_below(c, storage_id, &f.path)?);
    }
    let wanted: HashSet<String> = files
        .values()
        .map(|f| f.path.as_str())
        .chain(below.values().flatten().map(|(p, _)| p.as_str()))
        .map(|p| file_name(p).to_string())
        .collect();
    let present = if wanted.is_empty() {
        Present::new()
    } else {
        present_by_name(c, storage_id, &wanted)?
    };

    let mut items = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(file) = files.remove(&id) else {
            continue;
        };
        let permissions = c
            .prepare_cached(
                "SELECT count(*) FROM permissions WHERE resource_type='file' AND resource_id=?",
            )?
            .query_row([id], |r| r.get(0))?;
        let candidate = twin(&present, &file.path, file.is_dir, file.size_bytes)
            .cloned()
            .or_else(|| folder_by_contents(&present, &file.path, below.get(&id)?))
            .filter(|p| visible(p));
        items.push(MissingItem {
            tags: chips.remove(&id).unwrap_or_default(),
            permissions,
            candidate,
            file,
        });
    }
    Ok(MissingList { total, items })
}

/// Refuses to touch permission rules without `admin`. Moving or dropping a
/// rule changes who may do what, as much as granting or revoking one does.
fn rules_need_admin(admin: bool) -> Result<()> {
    if admin {
        return Ok(());
    }
    Err(Error::Forbidden(
        "this item has permission rules; only an administrator can move or forget it".into(),
    ))
}

const HAS_RULES: &str =
    "EXISTS (SELECT 1 FROM permissions p WHERE p.resource_type='file' AND p.resource_id=f.id)";

/// Deletes missing rows (their tags cascade; permission rows are removed in
/// the same step). Only rows that are actually missing are touched, and only
/// where `may(path, action)` allows it: `manage`, plus `admin` for rows with
/// permission rules. Run inside a transaction.
pub fn forget(
    c: &Connection,
    storage_id: i64,
    ids: &[i64],
    all_unused: bool,
    may: &dyn Fn(&str, Action) -> bool,
) -> Result<i64> {
    let mut targets: Vec<i64> = Vec::new();
    for id in ids {
        let row: Option<(String, bool)> = c
            .query_row(
                &format!(
                    "SELECT f.path, {HAS_RULES} FROM files f
                     WHERE f.id=? AND f.storage_id=? AND f.path_status='missing'"
                ),
                params![id, storage_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((path, has_rules)) = row else {
            continue;
        };
        if !may(&path, Action::Manage) {
            return Err(Error::forbidden());
        }
        rules_need_admin(!has_rules || may(&path, Action::Admin))?;
        targets.push(*id);
    }
    if all_unused {
        let mut st = c.prepare(&format!(
            "SELECT f.id, f.path FROM files f WHERE f.storage_id=? AND f.path_status='missing' AND f.thumbnail_path IS NULL
               AND NOT EXISTS (SELECT 1 FROM file_fields ff WHERE ff.file_id=f.id)
               AND NOT {HAS_RULES}",
        ))?;
        let mut rows = st.query([storage_id])?;
        while let Some(r) = rows.next()? {
            if may(
                r.get_ref(1)?.as_str().map_err(Error::internal)?,
                Action::Manage,
            ) {
                targets.push(r.get(0)?);
            }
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
/// Returns the number of rows moved or merged. Permission rules move only if
/// the caller is `admin` (of both places). Run inside a transaction.
pub fn relink(c: &Connection, file_id: i64, target: &FileInfo, admin: bool) -> Result<usize> {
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
    if !admin {
        let mut st = c.prepare("SELECT EXISTS (SELECT 1 FROM permissions WHERE resource_type='file' AND resource_id=?)")?;
        for (id, _) in &rows {
            rules_need_admin(!st.query_row([id], |r| r.get::<_, bool>(0))?)?;
        }
    }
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
                                      path_status=CASE WHEN ?3 THEN 'ok' ELSE path_status END
                     WHERE id=?1",
                    params![tid, id, id == old.id],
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
            let m = missing_items(c, 1, &|_| true, false)?;
            assert_eq!(m.total, 3);
            assert_eq!(m.items[0].file.path, "Old/");
            assert_eq!(m.items[0].permissions, 1);
            assert_eq!(m.items[1].candidate.as_deref(), Some("New/a.png"));
            // kind mismatch and self-nesting refused
            assert!(relink(c, 10, &info("New/a.png"), true).is_err());
            assert!(relink(c, 10, &info("Old/sub/x/"), true).is_err());

            assert_eq!(relink(c, 10, &info("New/"), true)?, 3);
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
            assert_eq!(missing_items(c, 1, &|_| true, false)?.total, 1); // New/sub/ awaits a rescan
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
            let any = |_: &str, _: Action| true;
            assert_eq!(forget(c, 1, &[3], true, &any)?, 1); // here.txt untouched; gone.txt removed
            assert_eq!(forget(c, 1, &[2], false, &any)?, 1);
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
