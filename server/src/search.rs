//! Search by tags and names (§5.3–§5.7, §5.14, §8.7).
//!
//! Conditions are AND-combined. A tag is *fuzzy* (the value plus its whole
//! subtree via the Materialized Path) or *strict* (that node only). By default only
//! items that carry a matching tag themselves are returned (§5.7); the opt-in
//! *inherit* mode also returns indexed items below a matching folder, judged by
//! their effective (nearest-wins) tags. Facets count values among the matches
//! for drill-down.

use crate::db::escape_like;
use crate::db::{params_from_iter, Connection};
use crate::error::{Error, Result};
use crate::tags::{
    breadcrumbs, effective_fields_batch, enrich_hits, query_values, FV_SELECT, MAX_NAME,
};
use filetag_shared::paths::{file_name, parse_path_ids};
use filetag_shared::{
    EffectiveField, Facet, FacetValue, Facets, SearchFilter, SearchQuery, ValueHit,
};
use rusqlite::types::Value;
use rusqlite::OptionalExtension;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub id: i64,
    pub storage_id: i64,
    pub path: String,
    pub is_dir: bool,
    pub thumbnail_path: Option<String>,
    /// Inherit mode: the ancestor whose tag made this item match.
    pub via: Option<String>,
    pub missing: bool,
}

/// Expands one filter to the value ids it matches.
pub fn expand(c: &Connection, f: &SearchFilter) -> Result<Vec<i64>> {
    let path: Option<String> = c
        .query_row(
            "SELECT path FROM field_values WHERE id=? AND field_type_id=?",
            [f.field_value_id, f.field_type_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    if f.strict {
        return Ok(vec![f.field_value_id]);
    }
    let mut st =
        c.prepare("SELECT id FROM field_values WHERE field_type_id=? AND path LIKE ? || '%'")?;
    let rows = st.query_map(crate::db::params![f.field_type_id, path], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The body of `IN (…)` for a list of any length, passed as ONE parameter: a
/// value may have tens of thousands of descendants, more than SQLite allows
/// bound parameters.
fn in_clause(ids: &[i64], args: &mut Vec<Value>) -> &'static str {
    let list: Vec<String> = ids.iter().map(i64::to_string).collect();
    args.push(Value::Text(format!("[{}]", list.join(","))));
    "SELECT value FROM json_each(?)"
}

/// The ids of the items that are `visible` and whose name (the last part of the
/// path) contains every word of `q.name`, without regard to case.
///
/// Compared here, since the databases know the two cases of ASCII letters only.
/// What is not visible is left out at once: whoever asks chooses the words, so
/// not even how many there are may show.
fn named(
    c: &Connection,
    q: &SearchQuery,
    visible: &mut dyn FnMut(i64, &str) -> bool,
) -> Result<Vec<i64>> {
    let name = q.name.to_uppercase();
    let words: BTreeSet<&str> = name.split_whitespace().collect();
    let within = q.storage_id.map_or("", |_| "WHERE storage_id = ?");
    let sql = format!("SELECT id, storage_id, path FROM files {within}");
    let mut st = c.prepare(&sql)?;
    let mut rows = st.query(params_from_iter(q.storage_id))?;
    let mut ids = Vec::new();
    while let Some(r) = rows.next()? {
        let path: String = r.get(2)?;
        let last = file_name(&path).to_uppercase();
        if words.iter().all(|w| last.contains(w)) && visible(r.get(1)?, &path) {
            ids.push(r.get(0)?);
        }
    }
    Ok(ids)
}

/// The ids of the items that may match, in order: those after `cursor`, at most
/// `limit` of them (`None`: all). With *inherit*, these are the tagged items
/// and all below them; nearest-wins overrides are checked afterwards
/// (`apply_overrides`).
///
/// Finding a few takes as long as finding all, so ask once. And ask for nothing
/// but ids: PostgreSQL cannot tell how many match, and with the rest of `files`
/// in the same statement it may compare every file with every match.
fn candidates(
    c: &Connection,
    q: &SearchQuery,
    sets: &[Vec<i64>],
    visible: &mut dyn FnMut(i64, &str) -> bool,
    limit: Option<i64>,
    cursor: i64,
) -> Result<Vec<i64>> {
    if sets.iter().any(Vec::is_empty) {
        return Ok(Vec::new());
    }
    // "Below a folder" is an index range on (storage_id, path): a folder `A/`
    // covers exactly the paths in ["A/", "A0") since '0' is the byte after '/',
    // and the root (`''`) covers all, up to the last path there is: no text is
    // greater than every other. A tagged file covers only itself.
    const BELOW: &str = "t.storage_id = a.storage_id AND t.path >= a.path AND t.path <
        CASE WHEN a.path = '' THEN
                  (SELECT max(m.path) || '0' FROM files m WHERE m.storage_id = a.storage_id)
             WHEN a.is_dir THEN substr(a.path, 1, length(a.path) - 1) || '0'
             ELSE a.path || '\u{1}' END";
    // For SQLite, `CROSS JOIN` also means: in this order. PostgreSQL cannot
    // tell how few items such a range holds, and would rather compare every
    // file with every tagged item. `OFFSET 0` keeps it from turning this back
    // into a plain join.
    let (id, below) = if !q.inherit {
        ("a.id", String::new())
    } else if c.is_postgres() {
        let all = format!("SELECT t.id FROM files t WHERE {BELOW} OFFSET 0");
        ("t.id", format!("CROSS JOIN LATERAL ({all}) AS t"))
    } else {
        ("t.id", format!("CROSS JOIN files t ON {BELOW}"))
    };
    let within = q.storage_id.map_or("", |_| "a.storage_id = ? AND");
    let mut args: Vec<Value> = Vec::new();
    let mut subs: Vec<String> = sets
        .iter()
        .map(|ids| {
            args.extend(q.storage_id.map(Value::Integer));
            let ids = in_clause(ids, &mut args);
            format!(
                "SELECT {id} FROM file_fields ff CROSS JOIN files a {below}
                 WHERE a.id = ff.file_id AND {within} ff.field_value_id IN ({ids})"
            )
        })
        .collect();
    if !q.name.is_empty() {
        let ids = in_clause(&named(c, q, visible)?, &mut args);
        subs.push(format!("SELECT f.id FROM files f WHERE f.id IN ({ids})"));
    }
    let mut sql = format!(
        "SELECT DISTINCT m.id FROM ({}) AS m WHERE m.id > ? ORDER BY m.id",
        subs.join(" INTERSECT ")
    );
    args.push(Value::Integer(cursor));
    if let Some(n) = limit {
        sql.push_str(" LIMIT ?");
        args.push(Value::Integer(n));
    }
    let mut st = c.prepare(&sql)?;
    let ids = st.query_map(params_from_iter(args), |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// The value ids that each filter matches, the most selective one first so
/// INTERSECT converges early (§5.4 C).
fn expand_all(c: &Connection, filters: &[SearchFilter]) -> Result<Vec<Vec<i64>>> {
    let mut sets: Vec<Vec<i64>> = filters
        .iter()
        .map(|f| expand(c, f))
        .collect::<Result<_>>()?;
    sets.sort_by_key(Vec::len);
    Ok(sets)
}

/// The largest page a search gives.
const LARGEST_PAGE: usize = 500;

/// How many hits in a row that are not `visible` one search skips at most: it
/// then returns what it has, and only finds out whether there is more.
const MAX_HIDDEN: usize = 10_000;

/// Searches; returns hits plus the keyset cursor for the next page.
/// `visible(storage_id, path)` decides which items may be found.
pub fn search(
    c: &Connection,
    q: &SearchQuery,
    visible: &mut dyn FnMut(i64, &str) -> bool,
) -> Result<(Vec<Hit>, Option<i64>)> {
    if q.is_empty() {
        return Err(Error::invalid("at least one filter is required"));
    }
    let limit = q.limit.and_then(|n| usize::try_from(n).ok());
    let limit = limit.filter(|n| (1..=LARGEST_PAGE).contains(n));
    let limit = limit.unwrap_or(50);
    let sets = expand_all(c, &q.filters)?;
    let most = MAX_HIDDEN + LARGEST_PAGE;
    let first = Some(most as i64);
    let ids = candidates(c, q, &sets, visible, first, q.cursor.unwrap_or(0))?;
    // Any of them may be not visible (or excluded by an override); go on until
    // the page is full and one more is found. Saying that there may be more
    // when it is not visible would tell what is called so.
    let (mut hits, mut done, mut size) = (Vec::new(), 0, limit + 1);
    while hits.len() <= limit && done < ids.len().min(MAX_HIDDEN) {
        let page = &ids[done..ids.len().min(done + size)];
        hits.extend(matches(c, page, &sets, q.inherit, visible)?);
        done += page.len();
        size = LARGEST_PAGE;
    }
    if hits.len() > limit {
        hits.truncate(limit);
        let next = hits.last().map(|h| h.id);
        return Ok((hits, next));
    }
    // Gave up, or that was all. Of what is left, only a match counts as more:
    // how many there are that the caller may not see is not theirs to know,
    // nor is the id of one. The next page starts at that match.
    let mut more = first_match(c, &ids[done..], &sets, q.inherit, visible)?;
    if more.is_none() && ids.len() == most {
        let rest = candidates(c, q, &sets, visible, None, ids[most - 1])?;
        more = first_match(c, &rest, &sets, q.inherit, visible)?;
    }
    Ok((hits, more.map(|id| id - 1)))
}

/// The first of the candidates `ids` that is visible and does match.
fn first_match(
    c: &Connection,
    ids: &[i64],
    sets: &[Vec<i64>],
    inherit: bool,
    visible: &mut dyn FnMut(i64, &str) -> bool,
) -> Result<Option<i64>> {
    for page in ids.chunks(LARGEST_PAGE) {
        if let Some(hit) = matches(c, page, sets, inherit, visible)?.first() {
            return Ok(Some(hit.id));
        }
    }
    Ok(None)
}

/// Those of the candidates `ids` that are visible and do match.
fn matches(
    c: &Connection,
    ids: &[i64],
    sets: &[Vec<i64>],
    inherit: bool,
    visible: &mut dyn FnMut(i64, &str) -> bool,
) -> Result<Vec<Hit>> {
    let mut args = Vec::new();
    let sql = format!(
        "SELECT f.id, f.storage_id, f.path, f.is_dir, f.thumbnail_path, f.path_status FROM files f
         WHERE f.id IN ({}) ORDER BY f.id",
        in_clause(ids, &mut args)
    );
    let mut st = c.prepare(&sql)?;
    let rows = st.query_map(params_from_iter(args), |r| {
        Ok(Hit {
            id: r.get(0)?,
            storage_id: r.get(1)?,
            path: r.get(2)?,
            is_dir: r.get::<_, Option<bool>>(3)?.unwrap_or(false),
            thumbnail_path: r.get(4)?,
            via: None,
            missing: r.get::<_, Option<String>>(5)?.as_deref() == Some("missing"),
        })
    })?;
    let mut hits: Vec<Hit> = rows.collect::<rusqlite::Result<_>>()?;
    hits.retain(|h| visible(h.storage_id, &h.path));
    if inherit && !sets.is_empty() {
        hits = apply_overrides(c, hits, sets)?;
    }
    Ok(hits)
}

/// The effective tags of each of `hits`.
fn effective_tags(c: &Connection, hits: &[Hit]) -> Result<Vec<Vec<EffectiveField>>> {
    let mut by_storage: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for (i, h) in hits.iter().enumerate() {
        by_storage.entry(h.storage_id).or_default().push(i);
    }
    let mut out = vec![Vec::new(); hits.len()];
    for (sid, at) in by_storage {
        let paths: Vec<&str> = at.iter().map(|&i| hits[i].path.as_str()).collect();
        for (i, fields) in at.iter().zip(effective_fields_batch(c, sid, &paths)?) {
            out[*i] = fields;
        }
    }
    Ok(out)
}

/// Inherit mode: keep a candidate only if its *effective* tags (nearest tagged
/// level wins per field) still satisfy every filter, so a subfolder that
/// overrides a single-value field no longer matches the parent's value.
fn apply_overrides(c: &Connection, hits: Vec<Hit>, sets: &[Vec<i64>]) -> Result<Vec<Hit>> {
    let effective = effective_tags(c, &hits)?;
    let sets: Vec<HashSet<i64>> = sets.iter().map(|s| s.iter().copied().collect()).collect();
    Ok(hits
        .into_iter()
        .zip(effective)
        .filter_map(|(mut h, fields)| {
            let mut via: Option<&str> = None;
            for set in &sets {
                let m = fields.iter().find(|f| set.contains(&f.value_id))?;
                if m.inherited && via.is_none_or(|v| m.source_path.len() > v.len()) {
                    via = Some(&m.source_path);
                }
            }
            h.via = via.map(str::to_string);
            Some(h)
        })
        .collect())
}

/// Facet counts among items matching the conditions (direct tags; effective
/// tags in inherit mode). With no conditions, counts cover every tagged item in
/// scope — a "browse by tag" entry point. Counts roll up the tree: a parent
/// value counts distinct items tagged with it or any descendant.
/// `visible(storage_id, path)` decides which items may be counted, so the
/// numbers never reveal items the caller cannot read.
pub fn facets(
    c: &Connection,
    q: &SearchQuery,
    per_field: usize,
    visible: &mut dyn FnMut(i64, &str) -> bool,
) -> Result<Facets> {
    if q.inherit && !q.is_empty() {
        return facets_inherited(c, q, per_field, visible);
    }
    let sets = expand_all(c, &q.filters)?;
    if sets.iter().any(Vec::is_empty) {
        return Ok(Facets::default());
    }
    let (mut args, mut within) = (Vec::new(), Vec::new());
    if !q.is_empty() {
        // Not one `IN (…)` for each: PostgreSQL would take seconds to plan that.
        let having = |ids: &Vec<i64>| {
            let ids = in_clause(ids, &mut args);
            format!("SELECT file_id FROM file_fields WHERE field_value_id IN ({ids})")
        };
        let mut subs: Vec<String> = sets.iter().map(having).collect();
        if !q.name.is_empty() {
            subs.push(in_clause(&named(c, q, visible)?, &mut args).into());
        }
        within.push(format!("ff.file_id IN ({})", subs.join(" INTERSECT ")));
    }
    if let Some(s) = q.storage_id {
        within.push("f.storage_id = ?".into());
        args.push(Value::Integer(s));
    }
    if within.is_empty() {
        within.push("TRUE".into());
    }
    let sql = format!(
        "SELECT ff.file_id, ff.field_type_id, ft.name, fv.path, f.storage_id, f.path
         FROM file_fields ff
         JOIN files f ON f.id = ff.file_id
         JOIN field_values fv ON fv.id = ff.field_value_id
         JOIN field_types ft ON ft.id = ff.field_type_id
         WHERE {}",
        within.join(" AND ")
    );
    let mut st = c.prepare(&sql)?;
    let mut rows = st.query(params_from_iter(args))?;
    let mut ft_names: BTreeMap<i64, String> = BTreeMap::new();
    let mut counts: HashMap<(i64, i64), HashSet<i64>> = HashMap::new();
    let mut allowed: HashMap<i64, bool> = HashMap::new();
    while let Some(r) = rows.next()? {
        let (fid, ft, name, path): (i64, i64, String, String) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        let (sid, fpath): (i64, String) = (r.get(4)?, r.get(5)?);
        if !*allowed.entry(fid).or_insert_with(|| visible(sid, &fpath)) {
            continue;
        }
        ft_names.insert(ft, name);
        for anc in parse_path_ids(&path) {
            counts.entry((ft, anc)).or_default().insert(fid);
        }
    }
    drop(rows);
    drop(st);
    Ok(Facets {
        fields: build_facets(c, ft_names, counts, per_field)?,
        only_first: None,
    })
}

/// Upper bound on items examined for inherited facets (keeps them interactive).
const INHERIT_FACET_CAP: usize = 5000;

/// Facets over the inherit-mode matches, counted from each item's EFFECTIVE
/// tags (nearest-wins), so values tagged on subfolders become drill-downs.
fn facets_inherited(
    c: &Connection,
    q: &SearchQuery,
    per_field: usize,
    visible: &mut dyn FnMut(i64, &str) -> bool,
) -> Result<Facets> {
    let sets = expand_all(c, &q.filters)?;
    let mut hits = Vec::new();
    // One more than are counted, to know whether that is all of them.
    for ids in candidates(c, q, &sets, visible, None, 0)?.chunks(INHERIT_FACET_CAP + 1) {
        hits.extend(matches(c, ids, &sets, true, visible)?);
        if hits.len() > INHERIT_FACET_CAP {
            break;
        }
    }
    let only_first = (hits.len() > INHERIT_FACET_CAP).then_some(INHERIT_FACET_CAP);
    hits.truncate(INHERIT_FACET_CAP);
    let mut ft_names: BTreeMap<i64, String> = BTreeMap::new();
    let mut applied: Vec<(i64, i64, i64)> = Vec::new(); // (item, field, value)
    for (h, fields) in hits.iter().zip(effective_tags(c, &hits)?) {
        for f in fields {
            applied.push((h.id, f.field_type_id, f.value_id));
            ft_names.insert(f.field_type_id, f.field_type_name);
        }
    }
    let ids: Vec<i64> = applied
        .iter()
        .map(|a| a.2)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let paths: HashMap<i64, String> = if ids.is_empty() {
        HashMap::new()
    } else {
        let mut a = Vec::new();
        let sql = format!("{FV_SELECT} WHERE id IN ({})", in_clause(&ids, &mut a));
        query_values(c, &sql, params_from_iter(a))?
            .into_iter()
            .map(|v| (v.id, v.path))
            .collect()
    };
    let mut counts: HashMap<(i64, i64), HashSet<i64>> = HashMap::new();
    for (item, ft, vid) in applied {
        for anc in paths
            .get(&vid)
            .map(|p| parse_path_ids(p))
            .unwrap_or_default()
        {
            counts.entry((ft, anc)).or_default().insert(item);
        }
    }
    Ok(Facets {
        fields: build_facets(c, ft_names, counts, per_field)?,
        only_first,
    })
}

fn build_facets(
    c: &Connection,
    ft_names: BTreeMap<i64, String>,
    counts: HashMap<(i64, i64), HashSet<i64>>,
    per_field: usize,
) -> Result<Vec<Facet>> {
    let ids: Vec<i64> = counts.keys().map(|(_, v)| *v).collect();
    let values: HashMap<i64, (String, String)> = if ids.is_empty() {
        HashMap::new()
    } else {
        let mut a = Vec::new();
        let sql = format!("{FV_SELECT} WHERE id IN ({})", in_clause(&ids, &mut a));
        query_values(c, &sql, params_from_iter(a))?
            .into_iter()
            .map(|v| (v.id, (v.value, v.path)))
            .collect()
    };
    let crumbs = breadcrumbs(c, values.values().map(|(_, p)| p.as_str()))?;

    let mut out: Vec<Facet> = ft_names
        .into_iter()
        .map(|(ft, name)| {
            let mut vals: Vec<FacetValue> = counts
                .iter()
                .filter(|((f, _), _)| *f == ft)
                .filter_map(|((_, vid), files)| {
                    let (label, path) = values.get(vid)?;
                    Some(FacetValue {
                        value_id: *vid,
                        value: label.clone(),
                        breadcrumb: crumbs.get(path).cloned().unwrap_or_default(),
                        count: files.len() as i64,
                    })
                })
                .collect();
            vals.sort_by(|a, b| {
                b.count
                    .cmp(&a.count)
                    .then_with(|| a.breadcrumb.cmp(&b.breadcrumb))
            });
            let more = vals.len().saturating_sub(per_field);
            vals.truncate(per_field);
            Facet {
                field_type_id: ft,
                field_type_name: name,
                values: vals,
                more,
            }
        })
        .collect();
    out.retain(|f| !f.values.is_empty());
    Ok(out)
}

/// Finds values whose label OR any alias contains `keyword` (§5.5). Three or
/// more characters use the FTS5 trigram index; shorter input falls back to an
/// escaped LIKE scan. Either way, all of it is in the one label or alias.
/// Results carry field name, breadcrumb and aliases.
pub fn search_values(
    c: &Connection,
    keyword: &str,
    ft: Option<i64>,
    limit: i64,
) -> Result<Vec<ValueHit>> {
    let keyword = keyword.trim();
    // No value has a NUL in it, and the database would call it an error. Nor is
    // any so long, but SQLite may take minutes to find that out.
    if keyword.is_empty() || keyword.contains('\0') || keyword.chars().count() > MAX_NAME {
        return Ok(Vec::new());
    }
    let limit = if (1..=200).contains(&limit) {
        limit
    } else {
        50
    };
    let mut args: Vec<Value> = Vec::new();
    let mut sql = format!("{FV_SELECT} fv WHERE TRUE");
    // PostgreSQL has no such index here: with it, the whole vocabulary (it is
    // words, not files) is looked through.
    let indexed = keyword.chars().count() >= 3 && !c.is_postgres();
    if indexed {
        // Quote as a phrase so FTS5 operators in user input are inert.
        args.push(Value::Text(format!("\"{}\"", keyword.replace('"', "\"\""))));
        sql.push_str(" AND fv.id IN (SELECT rowid FROM field_value_fts WHERE text MATCH ?)");
    }
    // The index has the value and its aliases as one text with spaces between
    // them, so words with a space are also found where one name ends and the
    // next begins: of what it finds, only those with it in one name count.
    if !indexed || keyword.contains(' ') {
        let like = format!("%{}%", escape_like(keyword));
        args.push(Value::Text(like.clone()));
        args.push(Value::Text(like));
        sql.push_str(
            " AND (fv.value LIKE ? ESCAPE '\\' OR EXISTS (
                SELECT 1 FROM field_value_aliases a WHERE a.field_value_id = fv.id AND a.alias LIKE ? ESCAPE '\\'))",
        );
    }
    if let Some(ft) = ft {
        sql.push_str(" AND fv.field_type_id = ?");
        args.push(Value::Integer(ft));
    }
    // Exact labels first, then exact aliases, shorter labels, alphabetical.
    sql.push_str(
        " ORDER BY (lower(fv.value) = lower(?)) DESC, EXISTS (
            SELECT 1 FROM field_value_aliases x WHERE x.field_value_id = fv.id AND lower(x.alias) = lower(?)) DESC,
          length(fv.value), fv.value LIMIT ?",
    );
    args.push(Value::Text(keyword.to_string()));
    args.push(Value::Text(keyword.to_string()));
    args.push(Value::Integer(limit));
    let values = query_values(c, &sql, params_from_iter(args))?;
    enrich_hits(c, values)
}
