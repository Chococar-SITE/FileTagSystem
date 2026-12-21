//! Storage sources and the `files` table — the "remembered" rows. Listings
//! stay live via the provider; a `files` row exists only when an item is
//! scanned, tagged, given a thumbnail, or assigned a permission (§2.3, §5.9).

use crate::db::placeholders;
use crate::error::{Error, Result};
use crate::storage::{build_provider, FileInfo, Provider};
use filetag_shared::{FileEntry, FileRow, Storage};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use std::collections::HashMap;

// ── storage sources ──────────────────────────────────────────────────────────

pub fn create_storage(c: &Connection, name: &str, kind: &str, root: &str) -> Result<i64> {
    c.execute(
        "INSERT INTO storage_providers(name, type, root_path) VALUES (?,?,?)",
        params![name, kind, root],
    )?;
    Ok(c.last_insert_rowid())
}

fn storage_from_row(r: &Row) -> rusqlite::Result<Storage> {
    Ok(Storage {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        root_path: r.get(3)?,
        created_at: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
    })
}

pub fn list_storages(c: &Connection) -> Result<Vec<Storage>> {
    let mut st = c.prepare(
        "SELECT id, name, type, root_path, created_at FROM storage_providers ORDER BY id",
    )?;
    let rows = st.query_map([], storage_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get_storage(c: &Connection, id: i64) -> Result<Storage> {
    Ok(c.query_row(
        "SELECT id, name, type, root_path, created_at FROM storage_providers WHERE id=?",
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

/// Deletes a source. Files cascade via FK, but permission rows (polymorphic,
/// no FK) are cleaned in the same transaction (§4.3).
pub fn delete_storage(c: &mut Connection, id: i64) -> Result<()> {
    let tx = c.transaction()?;
    tx.execute(
        "DELETE FROM permissions WHERE resource_type='file' AND resource_id IN (SELECT id FROM files WHERE storage_id=?)",
        [id],
    )?;
    tx.execute(
        "DELETE FROM permissions WHERE resource_type='storage' AND resource_id=?",
        [id],
    )?;
    if tx.execute("DELETE FROM storage_providers WHERE id=?", [id])? == 0 {
        return Err(Error::NotFound);
    }
    tx.commit()?;
    Ok(())
}

/// A live provider for a source.
pub fn provider(c: &Connection, storage_id: i64) -> Result<Box<dyn Provider>> {
    let st = get_storage(c, storage_id)?;
    build_provider(&st.kind, &st.root_path)
}

// ── files ────────────────────────────────────────────────────────────────────

/// Ensures a `files` row exists for the item, returning its id (§5.9). Call it
/// inside the same transaction as the write that needs the id.
pub fn materialize(c: &Connection, storage_id: i64, fi: &FileInfo) -> Result<i64> {
    let size = if fi.is_dir { None } else { Some(fi.size) };
    let modified = fi.modified.map(|t| t.to_rfc3339());
    c.execute(
        "INSERT INTO files(storage_id, path, is_dir, size_bytes, modified_at_fs)
         VALUES (?,?,?,?,?) ON CONFLICT(storage_id, path) DO NOTHING",
        params![storage_id, fi.path, fi.is_dir, size, modified],
    )?;
    Ok(c.query_row(
        "SELECT id FROM files WHERE storage_id=? AND path=?",
        params![storage_id, fi.path],
        |r| r.get(0),
    )?)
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

/// Rows flagged `missing` by a scan/verify (§5.8).
pub fn list_missing(c: &Connection, storage_id: i64) -> Result<Vec<FileRow>> {
    let mut st = c.prepare(&format!(
        "{FILES_SELECT} WHERE storage_id=? AND path_status='missing' ORDER BY path"
    ))?;
    let rows = st.query_map([storage_id], file_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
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

/// Lists a directory live and LEFT-JOINs existing `files` rows in one batch
/// query (§5.9, §6.3.6). Tags are filled in by the caller.
pub fn list_children(c: &Connection, storage_id: i64, rel: &str) -> Result<Vec<FileEntry>> {
    let entries = provider(c, storage_id)?.list_dir(rel)?;
    let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    let known = files_by_paths(c, storage_id, &paths)?;
    Ok(entries
        .into_iter()
        .map(|e| {
            let row = known.get(&e.path);
            FileEntry {
                size_bytes: if e.is_dir { None } else { Some(e.size) },
                modified_at_fs: e.modified.map(|t| t.to_rfc3339()),
                id: row.map(|r| r.0),
                thumbnail_path: row.and_then(|r| r.1.clone()),
                tags: Vec::new(),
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
        let args = std::iter::once(rusqlite::types::Value::Integer(storage_id)).chain(
            chunk
                .iter()
                .map(|p| rusqlite::types::Value::Text((*p).to_string())),
        );
        let mut rows = st.query(params_from_iter(args))?;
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

    #[test]
    fn materialize_is_idempotent_and_listing_joins() {
        let (dir, db) = test_db();
        let root = dir.path().join("lib");
        std::fs::create_dir_all(root.join("A")).unwrap();
        std::fs::write(root.join("b.txt"), b"hi").unwrap();
        db.write_sync(|c| {
            let sid = create_storage(c, "s", "local", root.to_str().unwrap())?;
            let fi = provider(c, sid)?.stat("A")?;
            let a = materialize(c, sid, &fi)?;
            let b = materialize(c, sid, &fi)?;
            assert_eq!(a, b);
            let kids = list_children(c, sid, "")?;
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
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES ('user',1,'file',5,1);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES ('user',1,'storage',1,1);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES ('user',1,'system',NULL,1);",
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
