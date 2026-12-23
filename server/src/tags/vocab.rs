//! Field types, the value tree, and aliases.

use crate::db::placeholders;
use crate::db::{params, params_from_iter, Connection, Params, Row};
use crate::error::{Error, Result};
use filetag_shared::paths::natural_cmp;
use filetag_shared::paths::parse_path_ids;
use filetag_shared::{
    Alias, DryRun, FieldType, FieldTypeInput, FieldValue, TreeNode, Usage, ValueHit,
};
use rusqlite::types::Value;
use rusqlite::OptionalExtension;
use std::collections::{HashMap, HashSet};

/// Longest name of a field, value or alias.
pub const MAX_NAME: usize = 200;

/// Trims and validates a user-supplied label.
pub fn clean_label(s: &str, what: &str) -> Result<String> {
    let t = s.trim();
    if t.is_empty() {
        return Err(Error::invalid(format!("{what} required")));
    }
    if t.chars().count() > MAX_NAME {
        return Err(Error::invalid(format!("{what} too long")));
    }
    if t.chars().any(char::is_control) {
        return Err(Error::invalid(format!(
            "{what} contains control characters"
        )));
    }
    Ok(t.to_string())
}

// ── field types ──────────────────────────────────────────────────────────────

fn ft_from_row(r: &Row) -> rusqlite::Result<FieldType> {
    Ok(FieldType {
        id: r.get(0)?,
        name: r.get(1)?,
        allow_multi: r.get::<_, Option<bool>>(2)?.unwrap_or(false),
        description: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
    })
}

const FT_SELECT: &str = "SELECT id, name, allow_multi, description FROM field_types";

fn ft_name_taken(c: &Connection, name: &str, except: Option<i64>) -> Result<bool> {
    Ok(c.query_row(
        "SELECT 1 FROM field_types WHERE lower(name)=lower(?) AND id IS DISTINCT FROM ?",
        params![name, except],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

pub fn create_field_type(c: &Connection, input: &FieldTypeInput) -> Result<FieldType> {
    let name = clean_label(input.name.as_deref().unwrap_or(""), "name")?;
    if ft_name_taken(c, &name, None)? {
        return Err(Error::conflict(
            "a field type with this name already exists",
        ));
    }
    let desc = input
        .description
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let id = c.insert(
        "INSERT INTO field_types(name, allow_multi, description) VALUES (?,?,?)",
        params![name, input.allow_multi.unwrap_or(false), desc],
    )?;
    get_field_type(c, id)
}

pub fn list_field_types(c: &Connection) -> Result<Vec<FieldType>> {
    let mut st = c.prepare(&format!("{FT_SELECT} ORDER BY id"))?;
    let rows = st.query_map([], ft_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get_field_type(c: &Connection, id: i64) -> Result<FieldType> {
    Ok(c.query_row(&format!("{FT_SELECT} WHERE id=?"), [id], ft_from_row)?)
}

/// Partial update. Turning `allow_multi` off is refused while any item still
/// carries several values of the field (§4.1).
pub fn update_field_type(c: &Connection, id: i64, input: &FieldTypeInput) -> Result<FieldType> {
    let cur = get_field_type(c, id)?;
    let name = match &input.name {
        Some(n) => {
            let n = clean_label(n, "name")?;
            if ft_name_taken(c, &n, Some(id))? {
                return Err(Error::conflict(
                    "a field type with this name already exists",
                ));
            }
            n
        }
        None => cur.name,
    };
    let allow_multi = input.allow_multi.unwrap_or(cur.allow_multi);
    if !allow_multi && cur.allow_multi {
        let dupes: i64 = c.query_row(
            "SELECT count(*) FROM (SELECT file_id FROM file_fields WHERE field_type_id=? GROUP BY file_id HAVING count(*) > 1) AS several",
            [id],
            |r| r.get(0),
        )?;
        if dupes > 0 {
            return Err(Error::conflict(format!(
                "{dupes} item(s) still have several values for this field; remove extras first"
            )));
        }
    }
    let desc = input
        .description
        .as_deref()
        .map(str::trim)
        .map(str::to_string)
        .unwrap_or(cur.description);
    c.execute(
        "UPDATE field_types SET name=?, allow_multi=?, description=? WHERE id=?",
        params![name, allow_multi, desc, id],
    )?;
    let out = get_field_type(c, id)?;
    Ok(out)
}

/// Values and applications that deleting a field type would remove.
pub fn field_type_influence(c: &Connection, id: i64) -> Result<DryRun> {
    get_field_type(c, id)?;
    let values = c.query_row(
        "SELECT count(*) FROM field_values WHERE field_type_id=?",
        [id],
        |r| r.get(0),
    )?;
    let files = c.query_row(
        "SELECT count(DISTINCT file_id) FROM file_fields WHERE field_type_id=?",
        [id],
        |r| r.get(0),
    )?;
    let rules = c.query_row(
        "SELECT count(*) FROM tag_rules
         WHERE field_value_id IN (SELECT id FROM field_values WHERE field_type_id=?)",
        [id],
        |r| r.get(0),
    )?;
    Ok(DryRun {
        values,
        files,
        rules,
    })
}

/// Deletes a field type; values and applications cascade (§4.3).
pub fn delete_field_type(c: &Connection, id: i64) -> Result<()> {
    if c.execute("DELETE FROM field_types WHERE id=?", [id])? == 0 {
        return Err(Error::NotFound);
    }
    Ok(())
}

// ── values ───────────────────────────────────────────────────────────────────

pub(crate) fn fv_from_row(r: &Row) -> rusqlite::Result<FieldValue> {
    Ok(FieldValue {
        id: r.get(0)?,
        field_type_id: r.get(1)?,
        parent_id: r.get(2)?,
        value: r.get(3)?,
        path: r.get(4)?,
    })
}

pub(crate) const FV_SELECT: &str =
    "SELECT id, field_type_id, parent_id, value, path FROM field_values";

pub(crate) fn query_values(
    c: &Connection,
    sql: &str,
    args: impl Params,
) -> Result<Vec<FieldValue>> {
    let mut st = c.prepare(sql)?;
    let rows = st.query_map(args, fv_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get_value(c: &Connection, id: i64) -> Result<FieldValue> {
    Ok(c.query_row(&format!("{FV_SELECT} WHERE id=?"), [id], fv_from_row)?)
}

pub fn list_root_values(c: &Connection, ft: i64) -> Result<Vec<FieldValue>> {
    query_values(
        c,
        &format!("{FV_SELECT} WHERE field_type_id=? AND parent_id IS NULL ORDER BY value"),
        [ft],
    )
}

pub fn list_child_values(c: &Connection, parent: i64) -> Result<Vec<FieldValue>> {
    query_values(
        c,
        &format!("{FV_SELECT} WHERE parent_id=? ORDER BY value"),
        [parent],
    )
}

fn sibling_taken(
    c: &Connection,
    ft: i64,
    parent: Option<i64>,
    value: &str,
    except: Option<i64>,
) -> Result<bool> {
    Ok(c.query_row(
        "SELECT 1 FROM field_values
             WHERE field_type_id=? AND parent_id IS NOT DISTINCT FROM ? AND lower(value)=lower(?) AND id IS DISTINCT FROM ?",
        params![ft, parent, value, except],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

/// Inserts a value under `parent` (None = root); path = parent path + id + `/`.
/// Sibling names are unique (case-insensitive) so the tree stays unambiguous.
/// Levels a value tree may have. Far more than anyone can find their way
/// around in; without a limit, the nested JSON of a deep tree is refused by
/// every reader (serde_json stops at 128) and the page is gone.
const MAX_DEPTH: usize = 32;

fn too_deep() -> Error {
    Error::invalid("too many levels (at most 32)")
}

/// The level of the value with materialized path `path`, from 1.
fn depth(path: &str) -> usize {
    path.matches('/').count().saturating_sub(1)
}

pub fn create_value(
    c: &Connection,
    ft: i64,
    parent: Option<i64>,
    value: &str,
) -> Result<FieldValue> {
    let value = clean_label(value, "value")?;
    get_field_type(c, ft).map_err(|e| match e {
        Error::NotFound => Error::invalid("unknown field type"),
        e => e,
    })?;
    let parent_path = match parent {
        None => "/".to_string(),
        Some(pid) => {
            let p = get_value(c, pid).map_err(|e| match e {
                Error::NotFound => Error::invalid("unknown parent value"),
                e => e,
            })?;
            if p.field_type_id != ft {
                return Err(Error::invalid("parent is in a different field type"));
            }
            p.path
        }
    };
    if depth(&parent_path) >= MAX_DEPTH {
        return Err(too_deep());
    }
    if sibling_taken(c, ft, parent, &value, None)? {
        return Err(Error::conflict(
            "a value with this name already exists here",
        ));
    }
    let id = c.insert(
        "INSERT INTO field_values(field_type_id, parent_id, value, path) VALUES (?,?,?,'')",
        params![ft, parent, value],
    )?;
    let path = format!("{parent_path}{id}/");
    c.execute(
        "UPDATE field_values SET path=? WHERE id=?",
        params![path, id],
    )?;
    Ok(FieldValue {
        id,
        field_type_id: ft,
        parent_id: parent,
        value,
        path,
    })
}

pub fn rename_value(c: &Connection, id: i64, value: &str) -> Result<()> {
    let value = clean_label(value, "value")?;
    let cur = get_value(c, id)?;
    if sibling_taken(c, cur.field_type_id, cur.parent_id, &value, Some(id))? {
        return Err(Error::conflict(
            "a value with this name already exists here",
        ));
    }
    c.execute(
        "UPDATE field_values SET value=? WHERE id=?",
        params![value, id],
    )?;
    Ok(())
}

/// Reparents a value, rewriting its whole subtree's paths in one UPDATE (§5.4)
/// after the cycle check.
pub fn move_value(c: &Connection, id: i64, new_parent: Option<i64>) -> Result<()> {
    move_value_as(c, id, new_parent, None)
}

/// [`move_value`], giving it a new name on the way: only its future siblings
/// may object to that.
pub fn move_value_as(
    c: &Connection,
    id: i64,
    new_parent: Option<i64>,
    name: Option<&str>,
) -> Result<()> {
    let cur = get_value(c, id)?;
    let new_parent_path = match new_parent {
        None => "/".to_string(),
        Some(pid) => {
            let p = get_value(c, pid)?;
            if p.field_type_id != cur.field_type_id {
                return Err(Error::invalid("parent is in a different field type"));
            }
            p.path
        }
    };
    let new_path = format!("{new_parent_path}{id}/");
    if new_path == cur.path {
        return name.map_or(Ok(()), |n| rename_value(c, id, n));
    }
    let value = match name {
        Some(n) => clean_label(n, "value")?,
        None => cur.value,
    };
    // The new parent must not be the node itself or one of its descendants.
    if new_parent_path.starts_with(&cur.path) {
        return Err(Error::invalid("cannot move a value into its own subtree"));
    }
    // Trees from before the limit may still be made flatter.
    let below: i64 = c.query_row(
        "SELECT max(length(path) - length(replace(path, '/', ''))) - 1
         FROM field_values WHERE path LIKE ? || '%'",
        [&cur.path],
        |r| r.get(0),
    )?;
    let shift = depth(&new_path) as i64 - depth(&cur.path) as i64;
    if shift > 0 && below + shift > MAX_DEPTH as i64 {
        return Err(too_deep());
    }
    if sibling_taken(c, cur.field_type_id, new_parent, &value, Some(id))? {
        return Err(Error::conflict(
            "a value with this name already exists at the destination",
        ));
    }
    // Paths contain only digits and slashes, so LIKE has no stray wildcards.
    c.execute(
        "UPDATE field_values SET path = ? || substr(path, ?) WHERE path LIKE ? || '%'",
        params![new_path, cur.path.len() as i64 + 1, cur.path],
    )?;
    c.execute(
        "UPDATE field_values SET parent_id=?, value=? WHERE id=?",
        params![new_parent, value, id],
    )?;
    Ok(())
}

/// How many values and items deleting a value's subtree would affect (§5.11).
pub fn value_influence(c: &Connection, id: i64) -> Result<DryRun> {
    let path = get_value(c, id)?.path;
    let values = c.query_row(
        "SELECT count(*) FROM field_values WHERE path LIKE ? || '%'",
        [&path],
        |r| r.get(0),
    )?;
    let files = c.query_row(
        "SELECT count(DISTINCT file_id) FROM file_fields
         WHERE field_value_id IN (SELECT id FROM field_values WHERE path LIKE ? || '%')",
        [&path],
        |r| r.get(0),
    )?;
    let rules = c.query_row(
        "SELECT count(*) FROM tag_rules
         WHERE field_value_id IN (SELECT id FROM field_values WHERE path LIKE ? || '%')",
        [&path],
        |r| r.get(0),
    )?;
    Ok(DryRun {
        values,
        files,
        rules,
    })
}

/// Deletes a value and its subtree; aliases and applications cascade (§4.3).
pub fn delete_value(c: &Connection, id: i64) -> Result<()> {
    let path = get_value(c, id)?.path;
    c.execute("DELETE FROM field_values WHERE path LIKE ? || '%'", [&path])?;
    Ok(())
}

/// Label for every id (one query).
pub fn labels(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut out = HashMap::new();
    for chunk in ids.chunks(500) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT id, value FROM field_values WHERE id IN ({})",
            placeholders(chunk.len())
        );
        let mut st = c.prepare(&sql)?;
        let mut rows = st.query(params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            out.insert(r.get(0)?, r.get(1)?);
        }
    }
    Ok(out)
}

/// Root → node labels for each materialized path, resolved in one query.
pub fn breadcrumbs<'a>(
    c: &Connection,
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<HashMap<String, Vec<String>>> {
    // Many items may carry the same value.
    let paths: HashSet<&str> = paths.into_iter().collect();
    let mut ids: Vec<i64> = paths.iter().flat_map(|p| parse_path_ids(p)).collect();
    ids.sort_unstable();
    ids.dedup();
    let label = labels(c, &ids)?;
    Ok(paths
        .into_iter()
        .map(|p| {
            let crumb = parse_path_ids(p)
                .iter()
                .filter_map(|id| label.get(id).cloned())
                .collect();
            (p.to_string(), crumb)
        })
        .collect())
}

fn aliases_by_value(
    c: &Connection,
    sql_filter: &str,
    args: Vec<Value>,
) -> Result<HashMap<i64, Vec<String>>> {
    let sql = format!(
        "SELECT a.field_value_id, a.alias FROM field_value_aliases a
         JOIN field_values fv ON fv.id = a.field_value_id WHERE {sql_filter} ORDER BY a.alias"
    );
    let mut st = c.prepare(&sql)?;
    let mut rows = st.query(params_from_iter(args))?;
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    while let Some(r) = rows.next()? {
        out.entry(r.get(0)?).or_default().push(r.get(1)?);
    }
    Ok(out)
}

/// Adds field name, breadcrumb and aliases to values found by text search.
pub fn enrich_hits(c: &Connection, values: Vec<FieldValue>) -> Result<Vec<ValueHit>> {
    let crumbs = breadcrumbs(c, values.iter().map(|v| v.path.as_str()))?;
    let ft_names: HashMap<i64, String> = list_field_types(c)?
        .into_iter()
        .map(|f| (f.id, f.name))
        .collect();
    let ids: Vec<Value> = values.iter().map(|v| Value::Integer(v.id)).collect();
    let aliases = if ids.is_empty() {
        HashMap::new()
    } else {
        aliases_by_value(c, &format!("fv.id IN ({})", placeholders(ids.len())), ids)?
    };
    Ok(values
        .into_iter()
        .map(|v| ValueHit {
            field_type_name: ft_names.get(&v.field_type_id).cloned().unwrap_or_default(),
            breadcrumb: crumbs.get(&v.path).cloned().unwrap_or_default(),
            aliases: aliases.get(&v.id).cloned().unwrap_or_default(),
            value: v,
        })
        .collect())
}

/// The full value tree of a field type with aliases and, if `counts`, usage
/// (direct, and distinct items across the subtree), in three queries.
pub fn value_tree(c: &Connection, ft: i64, counts: bool) -> Result<Vec<TreeNode>> {
    get_field_type(c, ft)?;
    let mut values = query_values(c, &format!("{FV_SELECT} WHERE field_type_id=?"), [ft])?;
    values.sort_by(|a, b| natural_cmp(&a.value, &b.value));
    let aliases = aliases_by_value(c, "fv.field_type_id=?", vec![Value::Integer(ft)])?;

    // (value, file) applications → direct counts and subtree distinct-file sets.
    let path_of: HashMap<i64, &str> = values.iter().map(|v| (v.id, v.path.as_str())).collect();
    let mut direct: HashMap<i64, i64> = HashMap::new();
    let mut subtree: HashMap<i64, HashSet<i64>> = HashMap::new();
    if counts {
        let mut st =
            c.prepare("SELECT field_value_id, file_id FROM file_fields WHERE field_type_id=?")?;
        let mut rows = st.query([ft])?;
        while let Some(r) = rows.next()? {
            let (vid, fid): (i64, i64) = (r.get(0)?, r.get(1)?);
            *direct.entry(vid).or_default() += 1;
            if let Some(p) = path_of.get(&vid) {
                for anc in parse_path_ids(p) {
                    subtree.entry(anc).or_default().insert(fid);
                }
            }
        }
    }
    let usage = |id: i64| {
        counts.then(|| Usage {
            direct: direct.get(&id).copied().unwrap_or(0),
            subtree: subtree.get(&id).map_or(0, |s| s.len() as i64),
        })
    };

    let mut children: HashMap<Option<i64>, Vec<&FieldValue>> = HashMap::new();
    for v in &values {
        children.entry(v.parent_id).or_default().push(v);
    }
    fn build(
        parent: Option<i64>,
        children: &HashMap<Option<i64>, Vec<&FieldValue>>,
        aliases: &HashMap<i64, Vec<String>>,
        usage: &dyn Fn(i64) -> Option<Usage>,
    ) -> Vec<TreeNode> {
        children
            .get(&parent)
            .map(|vs| {
                vs.iter()
                    .map(|v| {
                        let used = usage(v.id);
                        TreeNode {
                            id: v.id,
                            parent_id: v.parent_id,
                            value: v.value.clone(),
                            aliases: aliases.get(&v.id).cloned().unwrap_or_default(),
                            direct: used.map(|u| u.direct),
                            subtree: used.map(|u| u.subtree),
                            children: build(Some(v.id), children, aliases, usage),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    Ok(build(None, &children, &aliases, &usage))
}

// ── aliases (§5.5) ───────────────────────────────────────────────────────────

pub fn list_aliases(c: &Connection, value_id: i64) -> Result<Vec<Alias>> {
    get_value(c, value_id)?;
    let mut st = c.prepare(
        "SELECT id, alias FROM field_value_aliases WHERE field_value_id=? ORDER BY alias",
    )?;
    let rows = st.query_map([value_id], |r| {
        Ok(Alias {
            id: r.get(0)?,
            alias: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn add_alias(c: &Connection, value_id: i64, alias: &str) -> Result<Alias> {
    let alias = clean_label(alias, "alias")?;
    let v = get_value(c, value_id)?;
    if v.value.eq_ignore_ascii_case(&alias) {
        return Err(Error::conflict("alias equals the value itself"));
    }
    let dup = c
        .query_row(
            "SELECT 1 FROM field_value_aliases WHERE field_value_id=? AND lower(alias)=lower(?)",
            params![value_id, alias],
            |_| Ok(()),
        )
        .optional()?;
    if dup.is_some() {
        return Err(Error::conflict("alias already exists"));
    }
    let id = c.insert(
        "INSERT INTO field_value_aliases(field_value_id, alias) VALUES (?,?)",
        params![value_id, alias],
    )?;
    Ok(Alias { id, alias })
}

/// Removes an alias, scoped to its value so ids from other values are refused.
pub fn delete_alias(c: &Connection, value_id: i64, alias_id: i64) -> Result<()> {
    if c.execute(
        "DELETE FROM field_value_aliases WHERE id=? AND field_value_id=?",
        params![alias_id, value_id],
    )? == 0
    {
        return Err(Error::NotFound);
    }
    Ok(())
}
