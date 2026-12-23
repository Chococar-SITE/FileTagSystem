//! Storage sources and the `files` table — the "remembered" rows. Listings
//! stay live via the provider; a `files` row exists only when an item is
//! scanned, tagged, given a thumbnail, or assigned a permission (§2.3, §5.9).

use crate::db::placeholders;
use crate::db::{params, params_from_iter, Connection, Param, Row};
use crate::error::{Error, Result};
use crate::storage::{smb, FileInfo};
use filetag_shared::{FileEntry, FileRow, ScanSettings, Storage, StorageImpact};
use rusqlite::OptionalExtension;
use std::collections::HashMap;

// ── storage sources ──────────────────────────────────────────────────────────

pub fn create_storage(c: &Connection, name: &str, kind: &str, root: &str) -> Result<i64> {
    Ok(c.insert(
        "INSERT INTO storage_providers(name, type, root_path) VALUES (?,?,?)",
        params![name, kind, root],
    )?)
}

/// Columns read by [`storage_from_row`].
const STORAGE_COLS: &str = "id, name, type, root_path, created_at, config, last_scan_at";

fn storage_from_row(r: &Row) -> rusqlite::Result<Storage> {
    let config: Option<String> = r.get(5)?;
    Ok(Storage {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        root_path: r.get(3)?,
        created_at: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        scan: scan_settings_from(config.as_deref()),
        last_scan_at: r.get(6)?,
        smb: None,
    })
}

/// How to get at the files of a storage.
pub struct Source {
    pub kind: String,
    pub root_path: String,
    pub smb: Option<smb::Stored>,
}

pub fn get_source(c: &Connection, id: i64) -> Result<Source> {
    let sql = "SELECT type, root_path, config FROM storage_providers WHERE id=?";
    Ok(c.query_row(sql, [id], |r| {
        let config: Option<String> = r.get(2)?;
        Ok(Source {
            kind: r.get(0)?,
            root_path: r.get(1)?,
            smb: config_value(config.as_deref(), "smb"),
        })
    })?)
}

/// Scan settings live under `"scan"` in the JSON `config` column; anything
/// missing or unreadable falls back to the defaults.
fn scan_settings_from(config: Option<&str>) -> ScanSettings {
    config_value(config, "scan").unwrap_or_default()
}

fn config_value<T: serde::de::DeserializeOwned>(config: Option<&str>, key: &str) -> Option<T> {
    let config: serde_json::Value = serde_json::from_str(config?).ok()?;
    serde_json::from_value(config.get(key)?.clone()).ok()
}

/// Rejects settings that would break or bloat a scan.
pub fn validate_scan_settings(s: &ScanSettings) -> Result<ScanSettings> {
    let mut out = s.clone();
    out.exclude = s
        .exclude
        .iter()
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect();
    out.exclude.sort();
    out.exclude.dedup();
    if out.exclude.len() > 200 {
        return Err(Error::invalid("at most 200 excluded names"));
    }
    if out
        .exclude
        .iter()
        .any(|x| x.contains('/') || x.contains('\\') || x.chars().any(char::is_control))
    {
        return Err(Error::invalid("excluded entries are names, not paths"));
    }
    if out
        .rescan_hours
        .is_some_and(|h| !(1..=24 * 30).contains(&h))
    {
        return Err(Error::invalid("rescan interval must be 1–720 hours"));
    }
    if out.max_depth.is_some_and(|d| d > 1000) {
        return Err(Error::invalid("max depth too large"));
    }
    Ok(out)
}

pub fn set_scan_settings(c: &Connection, id: i64, settings: &ScanSettings) -> Result<()> {
    set_config(c, id, "scan", &validate_scan_settings(settings)?)
}

/// The share a storage of type `smb` is in, and its shown form as the root.
pub fn set_share(c: &Connection, id: i64, share: &smb::Stored) -> Result<()> {
    update_storage(c, id, None, Some(&smb::shown(&share.settings)))?;
    set_config(c, id, "smb", share)
}

/// Stores a value in the config object, keeping its other keys.
fn set_config(c: &Connection, id: i64, key: &str, value: &impl serde::Serialize) -> Result<()> {
    let cur: Option<String> = c.query_row(
        "SELECT config FROM storage_providers WHERE id=?",
        [id],
        |r| r.get(0),
    )?;
    let mut obj = cur
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    obj[key] = serde_json::to_value(value).map_err(Error::internal)?;
    c.execute(
        "UPDATE storage_providers SET config=? WHERE id=?",
        params![obj.to_string(), id],
    )?;
    Ok(())
}

/// Records completion of a full scan.
pub fn mark_scanned(c: &Connection, id: i64, at: &str) -> Result<()> {
    c.execute(
        "UPDATE storage_providers SET last_scan_at=? WHERE id=?",
        params![at, id],
    )?;
    Ok(())
}

/// What deleting a storage would discard (dry run).
pub fn storage_impact(c: &Connection, id: i64) -> Result<StorageImpact> {
    get_storage(c, id)?;
    let files = c.query_row("SELECT count(*) FROM files WHERE storage_id=?", [id], |r| {
        r.get(0)
    })?;
    let tagged = c.query_row(
        "SELECT count(DISTINCT ff.file_id) FROM file_fields ff JOIN files f ON f.id=ff.file_id WHERE f.storage_id=?",
        [id],
        |r| r.get(0),
    )?;
    let permissions = c.query_row(
        "SELECT count(*) FROM permissions
         WHERE (resource_type='storage' AND resource_id=?1)
            OR (resource_type='file' AND resource_id IN (SELECT id FROM files WHERE storage_id=?1))",
        [id],
        |r| r.get(0),
    )?;
    Ok(StorageImpact {
        files,
        tagged,
        permissions,
    })
}

pub fn list_storages(c: &Connection) -> Result<Vec<Storage>> {
    let mut st = c.prepare(&format!(
        "SELECT {STORAGE_COLS} FROM storage_providers ORDER BY id"
    ))?;
    let rows = st.query_map([], storage_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get_storage(c: &Connection, id: i64) -> Result<Storage> {
    Ok(c.query_row(
        &format!("SELECT {STORAGE_COLS} FROM storage_providers WHERE id=?"),
        [id],
        storage_from_row,
    )?)
}

/// Updates name and/or root path. Changing the root keeps relative file paths,
/// so every tag survives a library move (§5.8).
pub fn update_storage(
    c: &Connection,
    id: i64,
    name: Option<&str>,
    root: Option<&str>,
) -> Result<()> {
    let n = c.execute(
        "UPDATE storage_providers SET name=COALESCE(?, name), root_path=COALESCE(?, root_path) WHERE id=?",
        params![name, root, id],
    )?;
    if n == 0 {
        return Err(Error::NotFound);
    }
    Ok(())
}

/// Deletes a source. Files cascade via FK; permission rows (polymorphic, no
/// FK) are cleaned here (§4.3). Run inside a transaction.
pub fn delete_storage(c: &Connection, id: i64) -> Result<()> {
    c.execute(
        "DELETE FROM permissions WHERE resource_type='file' AND resource_id IN (SELECT id FROM files WHERE storage_id=?)",
        [id],
    )?;
    c.execute(
        "DELETE FROM permissions WHERE resource_type='storage' AND resource_id=?",
        [id],
    )?;
    if c.execute("DELETE FROM storage_providers WHERE id=?", [id])? == 0 {
        return Err(Error::NotFound);
    }
    Ok(())
}

// ── files ────────────────────────────────────────────────────────────────────

pub fn must_fit(c: &Connection, path: &str) -> Result<()> {
    if c.fits(path) {
        return Ok(());
    }
    Err(Error::invalid("the path is too long to be remembered"))
}

/// Any number of ids (or other numbers) as ONE parameter, for `IN (SELECT value FROM json_each(?))`.
pub fn id_list(ids: &[i64]) -> String {
    serde_json::json!(ids).to_string()
}

/// Ensures a `files` row exists for an item just seen on disk, returning its
/// id (§5.9). Call it inside the same transaction as the write that needs the id.
pub fn materialize(c: &Connection, storage_id: i64, fi: &FileInfo) -> Result<i64> {
    Ok(materialize_all(c, storage_id, &[fi])?[0])
}

/// [`materialize`] for many items of one storage, a few hundred at a time.
pub fn materialize_all(c: &Connection, storage_id: i64, items: &[&FileInfo]) -> Result<Vec<i64>> {
    let now = crate::clock::rfc3339_micros(crate::clock::now());
    for chunk in items.chunks(500) {
        let mut args = Vec::with_capacity(chunk.len() * 6);
        for fi in chunk {
            must_fit(c, &fi.path)?;
            args.extend([
                storage_id.value(),
                fi.path.value(),
                fi.is_dir.value(),
                (!fi.is_dir).then_some(fi.size).value(),
                fi.modified.map(crate::clock::rfc3339).value(),
                now.value(),
            ]);
        }
        let rows = vec!["(?,?,?,?,?,?)"; chunk.len()].join(",");
        c.execute(
            &format!(
                "INSERT INTO files(storage_id, path, is_dir, size_bytes, modified_at_fs, created_at)
                 VALUES {rows} ON CONFLICT(storage_id, path) DO NOTHING"
            ),
            args,
        )?;
    }
    let paths: Vec<&str> = items.iter().map(|fi| fi.path.as_str()).collect();
    let known = files_by_paths(c, storage_id, &paths)?;
    let id = |p| known.get(p).map(|(id, _)| *id).ok_or(Error::NotFound);
    let ids: Vec<i64> = paths.into_iter().map(id).collect::<Result<_>>()?;
    // Not `DO UPDATE` above: PostgreSQL refuses that if an item occurs twice.
    c.execute(
        "UPDATE files SET path_status='ok' WHERE path_status='missing'
           AND id IN (SELECT value FROM json_each(?))",
        [id_list(&ids)],
    )?;
    Ok(ids)
}

const FILES_SELECT: &str = "SELECT id, storage_id, path, is_dir, thumbnail_path, path_status,
    size_bytes, modified_at_fs, created_at_fs FROM files";

fn file_from_row(r: &Row) -> rusqlite::Result<FileRow> {
    Ok(FileRow {
        id: r.get(0)?,
        storage_id: r.get(1)?,
        path: r.get(2)?,
        is_dir: r.get::<_, Option<bool>>(3)?.unwrap_or(false),
        thumbnail_path: r.get(4)?,
        path_status: r
            .get::<_, Option<String>>(5)?
            .unwrap_or_else(|| "ok".into()),
        size_bytes: r.get(6)?,
        modified_at_fs: r.get(7)?,
        created_at_fs: r.get(8)?,
    })
}

pub fn get_file(c: &Connection, id: i64) -> Result<FileRow> {
    Ok(c.query_row(&format!("{FILES_SELECT} WHERE id=?"), [id], file_from_row)?)
}

pub fn get_file_by_path(c: &Connection, storage_id: i64, path: &str) -> Result<Option<FileRow>> {
    Ok(c.query_row(
        &format!("{FILES_SELECT} WHERE storage_id=? AND path=?"),
        params![storage_id, path],
        file_from_row,
    )
    .optional()?)
}

/// The given rows by id, in chunks well below SQLite's parameter limit.
pub fn files_by_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, FileRow>> {
    let mut out = HashMap::new();
    for chunk in ids.chunks(500) {
        let sql = format!("{FILES_SELECT} WHERE id IN ({})", placeholders(chunk.len()));
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(chunk), file_from_row)?;
        for r in rows {
            let r = r?;
            out.insert(r.id, r);
        }
    }
    Ok(out)
}

pub fn set_thumbnail(c: &Connection, file_id: i64, thumb: &str) -> Result<()> {
    if c.execute(
        "UPDATE files SET thumbnail_path=? WHERE id=?",
        params![thumb, file_id],
    )? == 0
    {
        return Err(Error::NotFound);
    }
    Ok(())
}

/// LEFT-JOINs a live directory listing with the remembered `files` rows in one
/// batch query (§5.9, §6.3.6). Tags and rights are filled in by the caller.
pub fn describe(c: &Connection, storage_id: i64, entries: Vec<FileInfo>) -> Result<Vec<FileEntry>> {
    let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    let known = files_by_paths(c, storage_id, &paths)?;
    Ok(entries
        .into_iter()
        .map(|e| {
            let row = known.get(&e.path);
            FileEntry {
                size_bytes: if e.is_dir { None } else { Some(e.size) },
                modified_at_fs: e.modified.map(crate::clock::rfc3339),
                id: row.map(|r| r.0),
                thumbnail_path: row.and_then(|r| r.1.clone()),
                tags: Vec::new(),
                can_tag: false,
                path: e.path,
                is_dir: e.is_dir,
            }
        })
        .collect())
}

fn files_by_paths(
    c: &Connection,
    storage_id: i64,
    paths: &[&str],
) -> Result<HashMap<String, (i64, Option<String>)>> {
    let mut out = HashMap::new();
    // Chunk to stay well below SQLite's bound-parameter limit.
    for chunk in paths.chunks(500) {
        let sql = format!(
            "SELECT id, path, thumbnail_path FROM files WHERE storage_id=? AND path IN ({})",
            placeholders(chunk.len())
        );
        let mut st = c.prepare(&sql)?;
        let args = std::iter::once(storage_id.value()).chain(chunk.iter().map(Param::value));
        let mut rows = st.query(args.collect::<Vec<_>>())?;
        while let Some(r) = rows.next()? {
            out.insert(r.get::<_, String>(1)?, (r.get(0)?, r.get(2)?));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;
    use crate::storage::{LocalProvider, Provider};

    #[test]
    fn materialize_is_idempotent_and_listing_joins() {
        let (dir, db) = test_db();
        let root = dir.path().join("lib");
        std::fs::create_dir_all(root.join("A")).unwrap();
        std::fs::write(root.join("b.txt"), b"hi").unwrap();
        db.write_sync(|c| {
            let sid = create_storage(c, "s", "local", root.to_str().unwrap())?;
            let prov = LocalProvider::new(&root)?;
            let fi = prov.stat("A")?;
            let a = materialize(c, sid, &fi)?;
            let b = materialize(c, sid, &fi)?;
            assert_eq!(a, b);
            let kids = describe(c, sid, prov.list_dir("")?)?;
            assert_eq!(kids.len(), 2);
            assert_eq!(kids[0].path, "A/");
            assert_eq!(kids[0].id, Some(a));
            assert_eq!(kids[1].id, None);
            assert_eq!(kids[1].size_bytes, Some(2));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn delete_storage_cleans_permissions() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO files(id,storage_id,path) VALUES (5,1,'a/');
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES ('user',1,'file',5,TRUE);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES ('user',1,'storage',1,TRUE);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES ('user',1,'system',NULL,TRUE);",
            )?;
            delete_storage(c, 1)?;
            let n: i64 = c.query_row("SELECT count(*) FROM permissions", [], |r| r.get(0))?;
            assert_eq!(n, 1);
            assert!(matches!(delete_storage(c, 1), Err(Error::NotFound)));
            Ok(())
        })
        .unwrap();
    }
}
