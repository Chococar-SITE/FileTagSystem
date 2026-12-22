//! Handling items a scan could not find (§5.8): list them with what would be
//! lost and a likely new location, forget them, or relink everything
//! remembered about them (tags, cover, permissions) to their new path.

use crate::catalog::{files_by_ids, get_file, id_list};
use crate::db::{params, Connection};
use crate::error::{Error, Result};
use crate::models::Action;
use crate::storage::FileInfo;
use crate::tags::direct_chips;
use filetag_shared::{FileRow, MissingItem, MissingList};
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

/// Collects candidates for every name in `wanted`, with one of `sizes` if they
/// are files, in ONE pass over the storage: looking each missing item up on
/// its own would read the whole table hundreds of times.
fn present_by_name(
    c: &Connection,
    storage_id: i64,
    wanted: &HashSet<String>,
    sizes: &[i64],
) -> Result<Present> {
    let mut best: HashMap<Identity, (Option<String>, String)> = HashMap::new();
    // The inner SELECT has PostgreSQL read the list once, not for every row.
    let mut st = c.prepare(
        "SELECT path, is_dir, size_bytes, last_scanned FROM files WHERE storage_id=? AND path_status='ok'
           AND (is_dir OR size_bytes IS NULL
                OR size_bytes IN (SELECT s.* FROM (SELECT value FROM json_each(?)) AS s))",
    )?;
    let mut rows = st.query(params![storage_id, id_list(sizes)])?;
    while let Some(r) = rows.next()? {
        let path = r.text(0)?;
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

/// Path and size of missing files, by the id of a missing folder above them.
type Below = HashMap<i64, Vec<(String, Option<i64>)>>;

/// For each of the missing folders `dirs`, the first 20 missing files below it.
fn missing_below(c: &Connection, dirs: &[i64]) -> Result<Below> {
    // `A/` covers exactly the paths in ["A/", "A0"): '0' is the byte after '/'.
    // The range ends earlier where there is a 21st.
    let mut st = c.prepare(
        "SELECT d.id, b.path, b.size_bytes FROM files d
         JOIN files b ON b.storage_id=d.storage_id AND b.path_status='missing' AND NOT b.is_dir
          AND b.path > d.path AND b.path < COALESCE(
              (SELECT x.path FROM files x
               WHERE x.storage_id=d.storage_id AND x.path_status='missing' AND NOT x.is_dir
                 AND x.path > d.path AND x.path < rtrim(d.path, '/') || '0'
               ORDER BY x.path LIMIT 1 OFFSET 20),
              rtrim(d.path, '/') || '0')
         WHERE d.id IN (SELECT value FROM json_each(?))",
    )?;
    let mut rows = st.query([id_list(dirs)])?;
    let mut out = Below::new();
    while let Some(r) = rows.next()? {
        let file = (r.get(1)?, r.get(2)?);
        out.entry(r.get(0)?).or_default().push(file);
    }
    Ok(out)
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

/// How many permission rules each item has; items without any are left out.
fn rule_counts(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, i64>> {
    let mut st = c.prepare(
        "SELECT resource_id, count(*) FROM permissions
         WHERE resource_type='file' AND resource_id IN (SELECT value FROM json_each(?))
         GROUP BY resource_id",
    )?;
    let rows = st.query_map([id_list(ids)], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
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
            if visible(r.text(1)?) {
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
    let mut rules = rule_counts(c, &ids)?;

    let dirs: Vec<i64> = files.values().filter(|f| f.is_dir).map(|f| f.id).collect();
    let below = missing_below(c, &dirs)?;
    let wanted: HashSet<String> = files
        .values()
        .map(|f| f.path.as_str())
        .chain(below.values().flatten().map(|(p, _)| p.as_str()))
        .map(|p| file_name(p).to_string())
        .collect();
    let sizes: Vec<i64> = files
        .values()
        .map(|f| f.size_bytes)
        .chain(below.values().flatten().map(|(_, size)| *size))
        .flatten()
        .collect();
    let present = if wanted.is_empty() {
        Present::new()
    } else {
        present_by_name(c, storage_id, &wanted, &sizes)?
    };

    let mut items = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(file) = files.remove(&id) else {
            continue;
        };
        let candidate = twin(&present, &file.path, file.is_dir, file.size_bytes)
            .cloned()
            .or_else(|| folder_by_contents(&present, &file.path, below.get(&id)?))
            .filter(|p| visible(p));
        items.push(MissingItem {
            tags: chips.remove(&id).unwrap_or_default(),
            permissions: rules.remove(&id).unwrap_or(0),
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
    let named: HashMap<i64, (String, bool)> = {
        let mut st = c.prepare(&format!(
            "SELECT f.id, f.path, {HAS_RULES} FROM files f
             WHERE f.id IN (SELECT value FROM json_each(?)) AND f.storage_id=? AND f.path_status='missing'"
        ))?;
        let rows = st.query_map(params![id_list(ids), storage_id], |r| {
            Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut targets: Vec<i64> = Vec::new();
    for id in ids {
        let Some((path, has_rules)) = named.get(id) else {
            continue;
        };
        if !may(path, Action::Manage) {
            return Err(Error::forbidden());
        }
        rules_need_admin(!has_rules || may(path, Action::Admin))?;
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
            if may(r.text(1)?, Action::Manage) {
                targets.push(r.get(0)?);
            }
        }
    }
    targets.sort_unstable();
    targets.dedup();
    if !targets.is_empty() {
        let gone = id_list(&targets);
        c.execute(
            "DELETE FROM permissions WHERE resource_type='file'
               AND resource_id IN (SELECT value FROM json_each(?))",
            [&gone],
        )?;
        delete_rows(c, &gone)?;
        // Covers are stored as `file:<id>`, and SQLite reuses ids: a dangling
        // one would later show some unrelated new file.
        c.execute(
            "UPDATE files SET thumbnail_path=NULL WHERE thumbnail_path IS NOT NULL AND thumbnail_path LIKE 'file:%'
               AND NOT EXISTS (SELECT 1 FROM files t WHERE t.id=CAST(substr(files.thumbnail_path, 6) AS BIGINT))",
            [],
        )?;
    }
    Ok(targets.len() as i64)
}

/// Deletes the rows `gone` (see [`id_list`]); their tags cascade.
fn delete_rows(c: &Connection, gone: &str) -> Result<()> {
    // parent_id cascades on delete; never let that take other rows along.
    c.execute(
        "UPDATE files SET parent_id=NULL WHERE parent_id IN (SELECT value FROM json_each(?))",
        [gone],
    )?;
    c.execute(
        "DELETE FROM files WHERE id IN (SELECT value FROM json_each(?))",
        [gone],
    )?;
    Ok(())
}

/// Moves the remembered item `file_id` (and, for a folder, everything
/// remembered below it) to `target`, an existing path of the same kind. Where
/// the new path already has a row, tags are merged without overriding the
/// row's own single-value fields, and permissions and covers are repointed.
/// Returns the number of rows moved or merged. Permission rules move only if
/// the caller is `admin` (of both places). However many rows there are, it takes
/// a dozen statements: nothing else can be written meanwhile. Run inside a
/// transaction.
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
    let rows = moving(c, &old, &target.path)?;
    rules_need_admin(admin || !rows.iter().any(|r| r.has_rules))?;
    let leaving: HashSet<i64> = rows.iter().map(|r| r.id).collect();
    let (mut merged, mut stay, mut renamed) = (Vec::new(), Vec::new(), Vec::new());
    for r in &rows {
        crate::catalog::must_fit(c, &r.new_path)?;
        // A row that itself moves away does not take up the path.
        match r.taken_by.filter(|t| !leaving.contains(t)) {
            Some(t) => {
                merged.push(r.id);
                stay.push(t);
            }
            None => renamed.push(r.id),
        }
    }
    if !merged.is_empty() {
        merge(c, &old.path, &target.path, &merged, &stay)?;
    }
    rename(c, &old.path, &target.path, &renamed)?;
    // The item itself was just seen there; what is below it, a scan will find.
    c.execute(
        "UPDATE files SET path_status='ok' WHERE storage_id=? AND path=?",
        params![old.storage_id, target.path],
    )?;
    Ok(rows.len())
}

/// A row that [`relink`] moves.
struct Moving {
    id: i64,
    new_path: String,
    /// The row that has this path already.
    taken_by: Option<i64>,
    has_rules: bool,
}

/// `old` and everything remembered below it, on the way to `target`.
fn moving(c: &Connection, old: &FileRow, target: &str) -> Result<Vec<Moving>> {
    let which = if old.is_dir {
        "f.storage_id=?3 AND substr(f.path, 1, length(?2))=?2"
    } else {
        "f.id=?3"
    };
    let mut st = c.prepare(&format!(
        "SELECT f.id, ?1 || substr(f.path, length(?2) + 1), t.id, {HAS_RULES} FROM files f
         LEFT JOIN files t ON t.storage_id=f.storage_id AND t.path=?1 || substr(f.path, length(?2) + 1)
         WHERE {which}"
    ))?;
    let from = if old.is_dir { old.storage_id } else { old.id };
    let rows = st.query_map(params![target, old.path, from], |r| {
        Ok(Moving {
            id: r.get(0)?,
            new_path: r.get(1)?,
            taken_by: r.get(2)?,
            has_rules: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Folds the rows `merged`, at or below `old`, into the rows `stay`, which have
/// the same place at or below `new`.
fn merge(c: &Connection, old: &str, new: &str, merged: &[i64], stay: &[i64]) -> Result<()> {
    const PAIRS: &str = "files f JOIN files t
        ON t.storage_id=f.storage_id AND t.path=?1 || substr(f.path, length(?2) + 1)";
    let gone = id_list(merged);
    // Multi-value fields: add; single-value: keep the target's own value.
    c.execute(
        &format!(
            "INSERT INTO file_fields(file_id, field_type_id, field_value_id)
             SELECT t.id, ff.field_type_id, ff.field_value_id FROM {PAIRS}
             JOIN file_fields ff ON ff.file_id=f.id
             JOIN field_types ft ON ft.id=ff.field_type_id
             WHERE f.id IN (SELECT value FROM json_each(?))
               AND (ft.allow_multi OR NOT EXISTS
                    (SELECT 1 FROM file_fields o WHERE o.file_id=t.id AND o.field_type_id=ff.field_type_id))
             ON CONFLICT DO NOTHING"
        ),
        params![new, old, gone],
    )?;
    c.execute(
        &format!(
            "UPDATE permissions SET resource_id=(SELECT t.id FROM {PAIRS} WHERE f.id=permissions.resource_id)
             WHERE resource_type='file' AND resource_id IN (SELECT value FROM json_each(?))"
        ),
        params![new, old, gone],
    )?;
    c.execute(
        "UPDATE files SET thumbnail_path=(SELECT f.thumbnail_path FROM files f
             WHERE f.storage_id=files.storage_id AND f.path=?1 || substr(files.path, length(?2) + 1))
         WHERE thumbnail_path IS NULL AND id IN (SELECT value FROM json_each(?))",
        params![old, new, id_list(stay)],
    )?;
    c.execute(
        &format!(
            "UPDATE files SET thumbnail_path=(SELECT 'file:' || t.id FROM {PAIRS}
                 WHERE f.id=CAST(substr(files.thumbnail_path, 6) AS BIGINT))
             WHERE thumbnail_path IN
                 (SELECT 'file:' || g.id FROM files g WHERE g.id IN (SELECT value FROM json_each(?)))"
        ),
        params![new, old, gone],
    )?;
    delete_rows(c, &gone)
}

/// Moves the rows `ids` from below `old` to below `new`, where nothing else has
/// their paths; that they are there remains to be seen.
fn rename(c: &Connection, old: &str, new: &str, ids: &[i64]) -> Result<()> {
    let ids = id_list(ids);
    let mut from = old.to_string();
    if old.starts_with(new) {
        // From `A/B/` to `A/`, one takes the path another is about to leave,
        // and the database minds the order. No path begins with a slash, so
        // that is where they all wait.
        c.execute(
            "UPDATE files SET path='/' || path WHERE id IN (SELECT value FROM json_each(?))",
            [&ids],
        )?;
        from.insert(0, '/');
    }
    c.execute(
        "UPDATE files SET path=?1 || substr(path, length(?2) + 1), path_status='missing'
         WHERE id IN (SELECT value FROM json_each(?))",
        params![new, from, ids],
    )?;
    Ok(())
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
                 INSERT INTO field_types(id,name,allow_multi) VALUES (1,'作品',FALSE),(2,'角色',TRUE);
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'A','/1/'),(2,1,'B','/2/'),(3,2,'x','/3/'),(4,2,'y','/4/');
                 INSERT INTO files(id,storage_id,path,is_dir,path_status) VALUES
                   (10,1,'Old/',TRUE,'missing'),(11,1,'Old/a.png',FALSE,'missing'),(12,1,'Old/sub/',TRUE,'missing'),
                   (20,1,'New/',TRUE,'ok'),(21,1,'New/a.png',FALSE,'ok'),(30,1,'Other/',TRUE,'ok');
                 INSERT INTO file_fields VALUES (10,1,1),(10,2,3),(11,2,4),(20,1,2);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES ('user',5,'file',10,TRUE);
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

    /// From `A/B/` to `A/`: some rows take the paths that others leave, some
    /// meet a row that is there already.
    #[test]
    fn a_folder_can_move_into_its_parents_place() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO field_types(id,name,allow_multi) VALUES (1,'one',FALSE),(2,'many',TRUE);
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'a','/1/'),(2,1,'b','/2/'),(3,2,'x','/3/'),(4,2,'y','/4/');
                 INSERT INTO files(id,storage_id,path,is_dir,path_status) VALUES
                   (10,1,'A/B/',TRUE,'missing'),(11,1,'A/B/B/',TRUE,'missing'),(12,1,'A/B/B/B/',TRUE,'missing'),
                   (13,1,'A/B/B/x.png',FALSE,'missing'),(14,1,'A/B/y.png',FALSE,'missing'),
                   (20,1,'A/',TRUE,'ok'),(21,1,'A/y.png',FALSE,'ok'),(22,1,'A/C/',TRUE,'ok');
                 INSERT INTO file_fields VALUES (10,1,1),(11,1,1),(14,1,1),(14,2,3),(21,1,2),(21,2,3),(21,2,4),(13,2,4);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES
                   ('user',1,'file',10,TRUE),('user',2,'file',14,TRUE),('user',3,'file',11,TRUE),('user',4,'storage',14,TRUE);
                 UPDATE files SET thumbnail_path='file:14' WHERE id IN (10,11,22);
                 UPDATE files SET thumbnail_path='file:13' WHERE id=12;
                 UPDATE files SET parent_id=14 WHERE id=13;",
            )?;
            assert!(relink(c, 10, &info("A/"), false).is_err(), "has rules");
            assert_eq!(relink(c, 10, &info("A/"), true)?, 5);
            let files = c
                .prepare("SELECT id, path, path_status, COALESCE(thumbnail_path, '') FROM files WHERE parent_id IS NULL ORDER BY path")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<(i64, String, String, String)>>>()?;
            let want = [
                (20, "A/", "ok", "file:21"),
                (11, "A/B/", "missing", "file:21"),
                (12, "A/B/B/", "missing", "file:13"),
                (13, "A/B/x.png", "missing", ""),
                (22, "A/C/", "ok", "file:21"),
                (21, "A/y.png", "ok", ""),
            ];
            assert_eq!(files, want.map(|(id, p, s, t)| (id, p.into(), s.into(), t.into())));
            let pairs = |sql: &str| -> Result<Vec<(i64, i64)>> {
                let mut st = c.prepare(sql)?;
                let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            };
            assert_eq!(
                pairs("SELECT file_id, field_value_id FROM file_fields ORDER BY 1, 2")?,
                [(11, 1), (13, 4), (20, 1), (21, 2), (21, 3), (21, 4)]
            );
            assert_eq!(
                pairs("SELECT principal_id, resource_id FROM permissions ORDER BY 1")?,
                [(1, 20), (2, 21), (3, 11), (4, 14)]
            );
            Ok(())
        })
        .unwrap();
    }

    /// The candidate of a renamed folder comes from the first 20 files below
    /// it, and only from those.
    #[test]
    fn some_files_below_a_folder_tell_where_it_went() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r'),(2,'t','local','/t');
                 INSERT INTO files(id,storage_id,path,is_dir,path_status) VALUES
                   (101,1,'Few/',TRUE,'missing'),(102,1,'Many/',TRUE,'missing'),(103,1,'Many/sub/',TRUE,'missing'),
                   (104,1,'None/',TRUE,'missing'),(105,1,'None0',FALSE,'missing');
                 INSERT INTO files(storage_id,path,is_dir,path_status,size_bytes) VALUES
                   (1,'Few/a',FALSE,'missing',1),(1,'New/a',FALSE,'ok',1),(1,'Else/sub/z',FALSE,'ok',9),
                   (1,'Many/sub/z',FALSE,'missing',9),(2,'None/a',FALSE,'missing',1);",
            )?;
            c.execute_many(
                "INSERT INTO files(storage_id,path,is_dir,path_status,size_bytes) VALUES (1,?,FALSE,'missing',5)",
                (0..20).map(|i| [format!("Many/{i:02}")]),
            )?;
            let folders = [101, 102, 103, 104];
            let below = missing_below(c, &folders)?;
            let count = |id| below.get(&id).map_or(0, Vec::len);
            assert_eq!(folders.map(count), [1, 20, 1, 0]);
            let m = missing_items(c, 1, &|_| true, false)?;
            let candidate = |id| {
                let item = m.items.iter().find(|i| i.file.id == id);
                item.and_then(|i| i.candidate.as_deref())
            };
            assert_eq!(
                folders.map(candidate),
                [Some("New/"), None, Some("Else/sub/"), None]
            );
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
                 INSERT INTO files(id,storage_id,path,is_dir,thumbnail_path) VALUES (8,1,'A/',TRUE,'file:1'),(9,1,'B/',TRUE,'file:3');",
            )?;
            let any = |_: &str, _: Action| true;
            assert_eq!(forget(c, 1, &[3], true, &any)?, 1); // here.txt untouched; gone.txt removed
            assert_eq!(forget(c, 1, &[2], false, &any)?, 1);
            let n: i64 = c.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
            assert_eq!(n, 3);
            // the cover that pointed at gone.txt is dropped, the other kept
            let covers = c
                .prepare("SELECT thumbnail_path FROM files WHERE is_dir ORDER BY id")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<Option<String>>>>()?;
            assert_eq!(covers, [None, Some("file:3".into())]);
            Ok(())
        })
        .unwrap();
    }
}
