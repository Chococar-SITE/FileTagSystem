//! Vocabulary governance (§5.11): merge duplicates, usage counts, unused values.

use super::vocab::{get_value, query_values, FV_SELECT};
use crate::db::{params, Connection};
use crate::error::{Error, Result};
use filetag_shared::paths::parse_path_ids;
use filetag_shared::{FieldValue, Usage};
use std::collections::HashSet;

/// Folds value `id` into `target`: applications are repointed (deduped, and
/// single-value fields keep one value), and so are rules; `id`'s aliases plus its own label
/// become aliases of `target`, then `id` is removed. `id` must be a leaf. Run
/// inside a transaction.
pub fn merge_value(c: &Connection, id: i64, target: i64) -> Result<()> {
    if id == target {
        return Err(Error::invalid("cannot merge a value into itself"));
    }
    let src = get_value(c, id)?;
    let dst = get_value(c, target)?;
    if src.field_type_id != dst.field_type_id {
        return Err(Error::invalid("values are in different field types"));
    }
    let kids: i64 = c.query_row(
        "SELECT count(*) FROM field_values WHERE parent_id=?",
        [id],
        |r| r.get(0),
    )?;
    if kids > 0 {
        return Err(Error::invalid(
            "cannot merge a value that has children; move or merge its children first",
        ));
    }
    c.execute(
        "UPDATE file_fields SET field_value_id=?1 WHERE field_value_id=?2
           AND NOT EXISTS (SELECT 1 FROM file_fields t
                           WHERE t.file_id=file_fields.file_id AND t.field_value_id=?1)",
        params![target, id],
    )?;
    c.execute("DELETE FROM file_fields WHERE field_value_id=?", [id])?;
    c.execute(
        "UPDATE tag_rules SET field_value_id=? WHERE field_value_id=?",
        params![target, id],
    )?;
    c.execute(
        "UPDATE field_value_aliases SET field_value_id=? WHERE field_value_id=?
           AND lower(alias) NOT IN (SELECT lower(alias) FROM field_value_aliases WHERE field_value_id=?)
           AND lower(alias) <> lower(?)",
        params![target, id, target, dst.value],
    )?;
    let has_label: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM field_value_aliases WHERE field_value_id=? AND lower(alias)=lower(?))",
        params![target, src.value],
        |r| r.get(0),
    )?;
    if !has_label && !src.value.eq_ignore_ascii_case(&dst.value) {
        c.execute(
            "INSERT INTO field_value_aliases(field_value_id, alias) VALUES (?,?)",
            params![target, src.value],
        )?;
    }
    c.execute("DELETE FROM field_values WHERE id=?", [id])?;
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
    let mut in_use: HashSet<i64> = HashSet::new();
    {
        let mut st = c.prepare(
            "SELECT DISTINCT fv.path FROM file_fields ff JOIN field_values fv ON fv.id = ff.field_value_id
             WHERE fv.field_type_id=?",
        )?;
        let mut rows = st.query([ft])?;
        while let Some(r) = rows.next()? {
            // the value itself and all its ancestors
            in_use.extend(parse_path_ids(&r.get::<_, String>(0)?));
        }
    }
    let mut all = query_values(
        c,
        &format!("{FV_SELECT} WHERE field_type_id=? ORDER BY value"),
        [ft],
    )?;
    all.retain(|v| !in_use.contains(&v.id));
    Ok(all)
}
