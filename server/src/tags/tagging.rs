//! Applying values to items, and resolving inherited tags (§4.2, §5.6, §5.9).

use super::vocab::{breadcrumbs, get_value};
use crate::catalog::{id_list, materialize, materialize_all};
use crate::db::placeholders;
use crate::db::{params, params_from_iter, Connection, Param};
use crate::error::{Error, Result};
use crate::storage::FileInfo;
use filetag_shared::paths::ancestor_paths;
use filetag_shared::{EffectiveField, FieldRef, TagChip};
use std::collections::{BTreeMap, HashMap};

/// Applies a value to a materialized item. The field type is taken from the
/// value itself; a caller-supplied `ft` that disagrees is rejected, so a value
/// can never be filed under the wrong field. Single-value fields replace the
/// previous value (§4.1).
pub fn apply(c: &Connection, file_id: i64, ft: Option<i64>, value_id: i64) -> Result<()> {
    apply_to(c, &id_list(&[file_id]), ft, value_id)
}

/// [`apply`] for all `files` (see [`id_list`]) at once.
fn apply_to(c: &Connection, files: &str, ft: Option<i64>, value_id: i64) -> Result<()> {
    let v = get_value(c, value_id).map_err(|e| match e {
        Error::NotFound => Error::invalid("unknown field value"),
        e => e,
    })?;
    if ft.is_some_and(|ft| ft != v.field_type_id) {
        return Err(Error::invalid("value does not belong to this field type"));
    }
    let allow_multi: bool = c.query_row(
        "SELECT allow_multi FROM field_types WHERE id=?",
        [v.field_type_id],
        |r| r.get(0),
    )?;
    if !allow_multi {
        c.execute(
            "DELETE FROM file_fields WHERE field_type_id=? AND field_value_id<>?
               AND file_id IN (SELECT value FROM json_each(?))",
            params![v.field_type_id, value_id, files],
        )?;
    }
    // `f.*` is the id: the column has another name in PostgreSQL. Each counts
    // once, or that refuses to update it. The tag is now a person's.
    c.execute(
        "INSERT INTO file_fields(file_id, field_type_id, field_value_id)
         SELECT f.*, ?, ? FROM (SELECT value FROM json_each(?)) AS f GROUP BY 1
         ON CONFLICT(file_id, field_type_id, field_value_id) DO UPDATE SET by_rule=FALSE",
        params![v.field_type_id, value_id, files],
    )?;
    Ok(())
}

/// Materializes the item if needed, then applies (§5.9). Run inside a tx.
pub fn apply_by_path(
    c: &Connection,
    storage_id: i64,
    fi: &FileInfo,
    ft: Option<i64>,
    value_id: i64,
) -> Result<i64> {
    let file_id = materialize(c, storage_id, fi)?;
    apply(c, file_id, ft, value_id)?;
    Ok(file_id)
}

/// Removes every value of one field from an item.
pub fn remove_field(c: &Connection, file_id: i64, ft: i64) -> Result<usize> {
    Ok(c.execute(
        "DELETE FROM file_fields WHERE file_id=? AND field_type_id=?",
        params![file_id, ft],
    )?)
}

/// Removes a single value (for multi-value fields).
pub fn remove_value(c: &Connection, file_id: i64, ft: i64, value_id: i64) -> Result<usize> {
    Ok(c.execute(
        "DELETE FROM file_fields WHERE file_id=? AND field_type_id=? AND field_value_id=?",
        params![file_id, ft, value_id],
    )?)
}

/// One target of a batch operation.
pub struct BatchOp {
    pub storage_id: i64,
    pub fi: FileInfo,
}

/// Applies/removes across many targets (§5.11), returning their ids. How many
/// statements that takes depends on the changes, not on the number of targets:
/// nothing else can be written meanwhile. Run inside a transaction.
pub fn batch(
    c: &Connection,
    ops: &[BatchOp],
    apply_refs: &[FieldRef],
    remove_fields: &[i64],
    remove_values: &[FieldRef],
) -> Result<Vec<i64>> {
    let mut by_storage: BTreeMap<i64, Vec<&FileInfo>> = BTreeMap::new();
    for op in ops {
        by_storage.entry(op.storage_id).or_default().push(&op.fi);
    }
    let mut ids = Vec::with_capacity(ops.len());
    for (sid, items) in by_storage {
        ids.extend(materialize_all(c, sid, &items)?);
    }
    let files = id_list(&ids);
    c.execute(
        "DELETE FROM file_fields WHERE file_id IN (SELECT value FROM json_each(?))
           AND field_type_id IN (SELECT value FROM json_each(?))",
        [&files, &id_list(remove_fields)],
    )?;
    for r in remove_values {
        c.execute(
            "DELETE FROM file_fields WHERE field_type_id=? AND field_value_id=?
               AND file_id IN (SELECT value FROM json_each(?))",
            params![r.field_type_id, r.field_value_id, files],
        )?;
    }
    for r in apply_refs {
        apply_to(c, &files, Some(r.field_type_id), r.field_value_id)?;
    }
    Ok(ids)
}

pub(super) struct AppliedRow {
    pub(super) ft: i64,
    ft_name: String,
    pub(super) value_id: i64,
    value: String,
    value_path: String,
    pub(super) src_path: String,
}

/// All applications on any of `paths` in one storage (one query, chunked).
pub(super) fn applied_on(
    c: &Connection,
    storage_id: i64,
    paths: &[&str],
) -> Result<Vec<AppliedRow>> {
    let mut out = Vec::new();
    for chunk in paths.chunks(500) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT ff.field_type_id, ft.name, ff.field_value_id, fv.value, fv.path, f.path
             FROM file_fields ff
             JOIN files f ON f.id = ff.file_id
             JOIN field_values fv ON fv.id = ff.field_value_id
             JOIN field_types ft ON ft.id = ff.field_type_id
             WHERE f.storage_id=? AND f.path IN ({})",
            placeholders(chunk.len())
        );
        let args = std::iter::once(storage_id.value()).chain(chunk.iter().map(Param::value));
        let mut st = c.prepare(&sql)?;
        let mut rows = st.query(args.collect::<Vec<_>>())?;
        while let Some(r) = rows.next()? {
            out.push(AppliedRow {
                ft: r.get(0)?,
                ft_name: r.get(1)?,
                value_id: r.get(2)?,
                value: r.get(3)?,
                value_path: r.get(4)?,
                src_path: r.get(5)?,
            });
        }
    }
    Ok(out)
}

/// Resolves `path`'s tags from `rows`, the applications on it and on its
/// ancestors, nearest first: for each field the nearest tagged level wins and
/// stops the walk (§4.2); every value at that level is returned, so multi-value
/// fields stay whole.
fn resolve_for<'r>(
    path: &str,
    rows: impl Iterator<Item = &'r AppliedRow>,
    crumbs: &HashMap<String, Vec<String>>,
) -> Vec<EffectiveField> {
    let mut nearest: Vec<(i64, &str)> = Vec::new();
    let mut out = Vec::new();
    for r in rows {
        match nearest.iter().find(|(ft, _)| *ft == r.ft) {
            Some((_, level)) if *level != r.src_path => continue,
            Some(_) => {}
            None => nearest.push((r.ft, &r.src_path)),
        }
        out.push(EffectiveField {
            field_type_id: r.ft,
            field_type_name: r.ft_name.clone(),
            value_id: r.value_id,
            value: r.value.clone(),
            source_path: r.src_path.clone(),
            inherited: r.src_path != path,
            breadcrumb: crumbs.get(&r.value_path).cloned().unwrap_or_default(),
        });
    }
    out.sort_by(|a, b| {
        a.field_type_id
            .cmp(&b.field_type_id)
            .then_with(|| a.breadcrumb.cmp(&b.breadcrumb))
    });
    out
}

/// An item's effective tags: its own plus those inherited from the nearest
/// tagged ancestor, computed from the path (no `parent_id` chain, §4.2).
pub fn effective_fields(
    c: &Connection,
    storage_id: i64,
    path: &str,
) -> Result<Vec<EffectiveField>> {
    let mut of = effective_fields_batch(c, storage_id, &[path])?;
    Ok(of.pop().unwrap_or_default())
}

/// Effective tags for many items of one storage — e.g. a directory listing —
/// in the order of `paths`, using the union of their ancestor paths in a single
/// batch, so the cost does not grow with N queries per item (§5.6).
pub fn effective_fields_batch(
    c: &Connection,
    storage_id: i64,
    paths: &[&str],
) -> Result<Vec<Vec<EffectiveField>>> {
    let mut union: Vec<&str> = paths.iter().flat_map(|p| ancestor_paths(p)).collect();
    union.sort_unstable();
    union.dedup();
    let rows = applied_on(c, storage_id, &union)?;
    let crumbs = breadcrumbs(c, rows.iter().map(|r| r.value_path.as_str()))?;
    let mut by_src: HashMap<&str, Vec<&AppliedRow>> = HashMap::new();
    for r in &rows {
        by_src.entry(r.src_path.as_str()).or_default().push(r);
    }
    let of = |p: &&str| {
        let levels = ancestor_paths(p).filter_map(|a| by_src.get(a));
        resolve_for(p, levels.flatten().copied(), &crumbs)
    };
    Ok(paths.iter().map(of).collect())
}

/// [`effective_fields_batch`] as compact chips.
pub fn effective_chips_batch(
    c: &Connection,
    storage_id: i64,
    paths: &[&str],
) -> Result<Vec<Vec<TagChip>>> {
    let all = effective_fields_batch(c, storage_id, paths)?;
    let chips = |fields: Vec<_>| fields.into_iter().map(TagChip::from).collect();
    Ok(all.into_iter().map(chips).collect())
}

/// Tags applied directly to each file id (search result cards, §5.7).
pub fn direct_chips(c: &Connection, file_ids: &[i64]) -> Result<HashMap<i64, Vec<TagChip>>> {
    let mut raw: Vec<(i64, AppliedRow)> = Vec::new();
    for chunk in file_ids.chunks(500) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT ff.file_id, ff.field_type_id, ft.name, ff.field_value_id, fv.value, fv.path
             FROM file_fields ff
             JOIN field_values fv ON fv.id = ff.field_value_id
             JOIN field_types ft ON ft.id = ff.field_type_id
             WHERE ff.file_id IN ({})",
            placeholders(chunk.len())
        );
        let mut st = c.prepare(&sql)?;
        let mut rows = st.query(params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            raw.push((
                r.get(0)?,
                AppliedRow {
                    ft: r.get(1)?,
                    ft_name: r.get(2)?,
                    value_id: r.get(3)?,
                    value: r.get(4)?,
                    value_path: r.get(5)?,
                    src_path: String::new(),
                },
            ));
        }
    }
    let crumbs = breadcrumbs(c, raw.iter().map(|(_, r)| r.value_path.as_str()))?;
    let mut out: HashMap<i64, Vec<TagChip>> = HashMap::new();
    for (fid, r) in raw {
        out.entry(fid).or_default().push(TagChip {
            field_type_id: r.ft,
            field_type_name: r.ft_name,
            value_id: r.value_id,
            value: r.value,
            breadcrumb: crumbs.get(&r.value_path).cloned().unwrap_or_default(),
            inherited: false,
        });
    }
    for chips in out.values_mut() {
        chips.sort_by(|a, b| {
            a.field_type_id
                .cmp(&b.field_type_id)
                .then_with(|| a.breadcrumb.cmp(&b.breadcrumb))
        });
    }
    Ok(out)
}
