//! Vocabulary governance (§5.11): merge duplicates, usage counts, unused values.

use super::vocab::{get_value, query_values, FV_SELECT};
use crate::error::{Error, Result};
use filetag_shared::{FieldValue, Usage};
use rusqlite::{params, Connection};

/// Folds value `id` into `target`: applications are repointed (deduped, and
/// single-value fields keep one value), `id`'s aliases plus its own label
/// become aliases of `target`, then `id` is removed. `id` must be a leaf.
pub fn merge_value(c: &mut Connection, id: i64, target: i64) -> Result<()> {
    if id == target {
        return Err(Error::invalid("cannot merge a value into itself"));
    }
    let tx = c.transaction()?;
    let src = get_value(&tx, id)?;
    let dst = get_value(&tx, target)?;
    if src.field_type_id != dst.field_type_id {
        return Err(Error::invalid("values are in different field types"));
    }
    let kids: i64 = tx.query_row(
        "SELECT count(*) FROM field_values WHERE parent_id=?",
        [id],
        |r| r.get(0),
    )?;
    if kids > 0 {
        return Err(Error::invalid(
            "cannot merge a value that has children; move or merge its children first",
        ));
    }
    tx.execute(
        "UPDATE OR IGNORE file_fields SET field_value_id=? WHERE field_value_id=?",
        params![target, id],
    )?;
    tx.execute("DELETE FROM file_fields WHERE field_value_id=?", [id])?;
    tx.execute(
        "UPDATE field_value_aliases SET field_value_id=? WHERE field_value_id=?
           AND lower(alias) NOT IN (SELECT lower(alias) FROM field_value_aliases WHERE field_value_id=?)
           AND lower(alias) <> lower(?)",
        params![target, id, target, dst.value],
    )?;
    let has_label: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM field_value_aliases WHERE field_value_id=? AND lower(alias)=lower(?))",
        params![target, src.value],
        |r| r.get(0),
    )?;
    if !has_label && !src.value.eq_ignore_ascii_case(&dst.value) {
        tx.execute(
            "INSERT INTO field_value_aliases(field_value_id, alias) VALUES (?,?)",
            params![target, src.value],
        )?;
    }
    tx.execute("DELETE FROM field_values WHERE id=?", [id])?;
    tx.commit()?;
    Ok(())
}

/// Items carrying the value directly, and across its subtree (distinct).
pub fn value_usage(c: &Connection, id: i64) -> Result<Usage> {
    let path = get_value(c, id)?.path;
    let direct = c.query_row(
        "SELECT count(*) FROM file_fields WHERE field_value_id=?",
        [id],
        |r| r.get(0),
    )?;
    let subtree = c.query_row(
        "SELECT count(DISTINCT file_id) FROM file_fields
         WHERE field_value_id IN (SELECT id FROM field_values WHERE path LIKE ? || '%')",
        [&path],
        |r| r.get(0),
    )?;
    Ok(Usage { direct, subtree })
}

/// Values of a field that nothing uses, in their subtree either — safe to prune.
pub fn unused_values(c: &Connection, ft: i64) -> Result<Vec<FieldValue>> {
    query_values(
        c,
        &format!(
            "{FV_SELECT} fv WHERE field_type_id=?
               AND NOT EXISTS (SELECT 1 FROM file_fields ff JOIN field_values d ON d.id = ff.field_value_id
                               WHERE d.path LIKE fv.path || '%')
             ORDER BY value"
        ),
        [ft],
    )
}
