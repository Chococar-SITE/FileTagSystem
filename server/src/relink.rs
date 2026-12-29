//! Handling items a scan could not find (§5.8): list them with what would be
//! lost and a likely new location, forget them, or relink everything
//! remembered about them (tags, cover, permissions) to their new path.

use crate::catalog::{files_by_ids, get_file, id_list};
use crate::clock::{self, Duration, OffsetDateTime};
use crate::db::{params, Connection, Row};
use crate::error::{Error, Result};
use crate::models::Permission;
use crate::perm::list_files;
use crate::storage::FileInfo;
use crate::tags::direct_chips;
use filetag_shared::paths::ancestor_paths;
use filetag_shared::{FileRow, MissingItem, MissingList};
use std::collections::{HashMap, HashSet};

const LIST_CAP: usize = 500;

/// Kind (folder?), size (files only), and the last names of a path: `c`, `b/c`
/// or `a/b/c`.
type Ending = (bool, Option<i64>, String);
/// The present items that may be a missing one, moved, by the endings the paths
/// have in common.
type Present = HashMap<Ending, Match>;

#[derive(Default)]
struct Match {
    /// Of several, the one remembered last: a scan found the others earlier,
    /// or just now as well.
    id: i64,
    path: String,
    count: usize,
    created: Option<OffsetDateTime>,
    /// `created` is the start of the scan that found it. In rows of versions
    /// before that it is when the row was written, in whole seconds.
    exact: bool,
}

/// Whether something was there already when the missing item was last seen, and
/// so is more likely a copy than the item itself.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Known {
    Before,
    Perhaps,
    Since,
}

impl Match {
    fn known(&self, seen: Option<OffsetDateTime>) -> Known {
        match (self.created, seen) {
            (Some(at), Some(seen)) if self.exact && at > seen => Known::Since,
            (Some(at), Some(seen)) if self.exact || at + Duration::SECOND <= seen => Known::Before,
            _ => Known::Perhaps,
        }
    }
}

/// The endings of `path`, shortest first.
fn endings(path: &str, is_dir: bool, size: Option<i64>) -> impl Iterator<Item = Ending> + '_ {
    let names = path.trim_end_matches('/');
    let starts = names.rmatch_indices('/').map(|(i, _)| i + 1);
    let size = size.filter(|_| !is_dir);
    starts
        .chain([0])
        .map(move |i| (is_dir, size, names[i..].to_string()))
}

/// Finds the present items for all of `wanted` in ONE pass over the storage:
/// looking each missing item up on its own would read the whole table hundreds
/// of times.
fn present_by_ending(
    c: &Connection,
    storage_id: i64,
    wanted: impl Iterator<Item = Ending>,
    sizes: &[i64],
) -> Result<Present> {
    let mut present: Present = wanted.map(|e| (e, Match::default())).collect();
    if present.is_empty() {
        return Ok(present);
    }
    let mut st = c.prepare(
        "SELECT id, path, is_dir, size_bytes, created_at FROM files WHERE storage_id=? AND path_status='ok'
           AND (is_dir OR size_bytes IS NULL OR size_bytes IN (SELECT value FROM json_each(?)))",
    )?;
    let mut rows = st.query(params![storage_id, id_list(sizes)])?;
    while let Some(r) = rows.next()? {
        let (id, path) = (r.get(0)?, r.text(1)?);
        let is_dir = r.get::<_, Option<bool>>(2)?.unwrap_or(false);
        let mut known = None;
        for ending in endings(path, is_dir, r.get(3)?) {
            let Some(m) = present.get_mut(&ending) else {
                break; // nor will a longer one be wanted
            };
            let (created, exact) = match known {
                Some(at) => at,
                None => {
                    let at = r.get::<_, Option<String>>(4)?.unwrap_or_default();
                    *known.insert((clock::parse(&at), at.contains('.')))
                }
            };
            m.count += 1;
            if (created, id) > (m.created, m.id) {
                (m.id, m.path) = (id, path.to_string());
                (m.created, m.exact) = (created, exact);
            }
        }
    }
    Ok(present)
}

/// A missing file.
struct Gone {
    path: String,
    size: Option<i64>,
    /// When it was last known to be there.
    seen: Option<OffsetDateTime>,
}

/// The present file with the name and size of a missing one; of several, one
/// that was not there before, and then the one whose path has most in common.
fn twin<'a>(present: &'a Present, gone: &Gone) -> Option<(&'a String, Known)> {
    endings(&gone.path, false, gone.size)
        .map_while(|e| present.get(&e).filter(|m| m.count > 0))
        .map(|m| (&m.path, m.known(gone.seen)))
        .max_by_key(|(_, known)| *known) // the last one of equals
}

/// The present folder with the name of the missing one, if there is only one
/// and it was not known before that.
fn same_name(present: &Present, dir: &FileRow, seen: Option<OffsetDateTime>) -> Option<String> {
    let found = present.get(&endings(&dir.path, true, None).next()?)?;
    let new = found.id > dir.id && found.known(seen) != Known::Before;
    (found.count == 1 && new).then(|| found.path.clone())
}

/// When each of the items `ids` was last known to be there.
fn last_seen(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, Option<OffsetDateTime>>> {
    let mut st = c.prepare(&format!(
        "SELECT id, {SEEN} FROM files WHERE id IN (SELECT value FROM json_each(?))"
    ))?;
    let rows = st.query_map([id_list(ids)], |r| Ok((r.get(0)?, seen_at(r, 1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Rows made for a tag were never scanned.
const SEEN: &str = "COALESCE(last_scanned, created_at)";

fn seen_at(r: &Row, column: usize) -> rusqlite::Result<Option<OffsetDateTime>> {
    let at: Option<String> = r.get(column)?;
    Ok(at.and_then(|at| clock::parse(&at)))
}

/// Missing files, by the missing folder above them.
type Below = HashMap<String, Vec<Gone>>;

/// For each of the missing folders `dirs`, the first 20 missing files below it.
/// Reads all missing files: how databases go about joining the two is not
/// predictable while so many have only just gone missing.
fn missing_below(c: &Connection, storage_id: i64, dirs: Vec<String>) -> Result<Below> {
    let mut out: Below = dirs.into_iter().map(|d| (d, Vec::new())).collect();
    if out.is_empty() {
        return Ok(out);
    }
    let mut st = c.prepare(&format!(
        "SELECT path, size_bytes, {SEEN} FROM files
         WHERE storage_id=? AND path_status='missing' AND NOT is_dir ORDER BY path"
    ))?;
    let mut rows = st.query([storage_id])?;
    while let Some(r) = rows.next()? {
        let path = r.text(0)?;
        for (i, _) in path.match_indices('/') {
            if let Some(files) = out.get_mut(&path[..=i]).filter(|f| f.len() < 20) {
                files.push(Gone {
                    path: path.to_string(),
                    size: r.get(1)?,
                    seen: seen_at(&r, 2)?,
                });
            }
        }
    }
    Ok(out)
}

/// Where a folder went, going by its contents: each missing file below it that
/// reappears elsewhere (same name and size) implies a place; the most common
/// answer wins. The folder's own name says less: many have a `Disc 1`.
fn folder_by_contents(present: &Present, dir: &str, below: &[Gone]) -> Option<String> {
    let mut votes: HashMap<&str, (usize, Known)> = HashMap::new();
    for gone in below {
        let Some((found, known)) = twin(present, gone) else {
            continue;
        };
        let base = found
            .strip_suffix(&gone.path[dir.len()..])
            .filter(|b| b.ends_with('/') && *b != dir);
        if let Some(base) = base {
            let (count, newest) = votes.entry(base).or_insert((0, known));
            *count += 1;
            *newest = known.max(*newest);
        }
    }
    votes
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(k, _)| k.to_string())
}

/// Missing items among those `visible` that carry tags, a cover or permission
/// rules, and the folders above them: to relink the folder relinks all of that.
/// True for those that have rules themselves.
fn laden(
    c: &Connection,
    storage_id: i64,
    visible: &dyn Fn(&str) -> bool,
) -> Result<HashMap<String, bool>> {
    let mut st = c.prepare(&format!(
        "SELECT f.path, {HAS_RULES} FROM files f WHERE f.storage_id=? AND f.path_status='missing'
           AND (f.thumbnail_path IS NOT NULL OR {HAS_RULES}
             OR EXISTS (SELECT 1 FROM file_fields ff WHERE ff.file_id=f.id))"
    ))?;
    let mut rows = st.query([storage_id])?;
    let mut out = HashMap::new();
    while let Some(r) = rows.next()? {
        let path = r.text(0)?;
        if !visible(path) {
            continue;
        }
        for path in ancestor_paths(path) {
            if out.contains_key(path) {
                break;
            }
            out.insert(path.to_string(), false);
        }
        if r.get(1)? {
            out.insert(path.to_string(), true);
        }
    }
    Ok(out)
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

/// Missing rows among those `visible`: first those with permission rules, which
/// protect nothing until they are relinked, then items carrying tags, rules or
/// a cover (themselves or somewhere below), then the rest; with candidates for where
/// they went. `count_only` skips all but the total.
pub fn missing_items(
    c: &Connection,
    storage_id: i64,
    visible: &dyn Fn(&str) -> bool,
    count_only: bool,
) -> Result<MissingList> {
    let laden = if count_only {
        HashMap::new()
    } else {
        laden(c, storage_id, visible)?
    };
    let (mut total, mut ids, mut lists) = (0, Vec::new(), [const { Vec::<i64>::new() }; 3]);
    {
        let order = if count_only { "" } else { "ORDER BY path" };
        let mut st = c.prepare(&format!(
            "SELECT id, path FROM files WHERE storage_id=? AND path_status='missing' {order}"
        ))?;
        let mut rows = st.query([storage_id])?;
        while let Some(r) = rows.next()? {
            let path = r.text(1)?;
            if !visible(path) {
                continue;
            }
            total += 1;
            let list = &mut lists[match laden.get(path) {
                Some(true) => 0,
                Some(false) => 1,
                None => 2,
            }];
            if list.len() < LIST_CAP {
                list.push(r.get(0)?);
            }
        }
    }
    if count_only {
        return Ok(MissingList {
            total,
            ..Default::default()
        });
    }
    ids.extend(lists.into_iter().flatten().take(LIST_CAP));
    let mut files = files_by_ids(c, &ids)?;
    let mut chips = direct_chips(c, &ids)?;
    let mut rules = rule_counts(c, &ids)?;
    let mut seen = last_seen(c, &ids)?;

    let dirs = files.values().filter(|f| f.is_dir);
    let below = missing_below(c, storage_id, dirs.map(|f| f.path.clone()).collect())?;
    let below_files = || below.values().flatten();
    let wanted = files
        .values()
        .flat_map(|f| endings(&f.path, f.is_dir, f.size_bytes))
        .chain(below_files().flat_map(|g| endings(&g.path, false, g.size)));
    let sizes: Vec<i64> = files
        .values()
        .map(|f| f.size_bytes)
        .chain(below_files().map(|g| g.size))
        .flatten()
        .collect();
    let present = present_by_ending(c, storage_id, wanted, &sizes)?;

    let mut items = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(file) = files.remove(&id) else {
            continue;
        };
        let seen = seen.remove(&id).flatten();
        let candidate = match below.get(&file.path) {
            Some(files) => folder_by_contents(&present, &file.path, files)
                .or_else(|| same_name(&present, &file, seen)),
            None => {
                let gone = Gone {
                    path: file.path.clone(),
                    size: file.size_bytes,
                    seen,
                };
                twin(&present, &gone).map(|(path, _)| path.clone())
            }
        };
        let tags = chips.remove(&id).unwrap_or_default();
        let permissions = rules.remove(&id).unwrap_or(0);
        items.push(MissingItem {
            only_below: laden.contains_key(&file.path)
                && tags.is_empty()
                && permissions == 0
                && file.thumbnail_path.is_none(),
            tags,
            permissions,
            candidate: candidate.filter(|p| visible(p)),
            file,
        });
    }
    Ok(MissingList {
        total,
        items,
        ..Default::default()
    })
}

/// Refuses to touch permission rules without the right to. Moving or dropping
/// a rule changes who may do what, as much as granting or revoking one does.
fn rules_need_admin(may: bool) -> Result<()> {
    if may {
        return Ok(());
    }
    Err(Error::Forbidden(
        "this item has permission rules; only an administrator can move or forget it".into(),
    ))
}

const HAS_RULES: &str =
    "EXISTS (SELECT 1 FROM permissions p WHERE p.resource_type='file' AND p.resource_id=f.id)";

/// Those of the rows `ids` that are missing: their paths by id.
pub fn missing_paths(c: &Connection, storage_id: i64, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut st = c.prepare(
        "SELECT id, path FROM files
         WHERE id IN (SELECT value FROM json_each(?)) AND storage_id=? AND path_status='missing'",
    )?;
    let rows = st.query_map(params![id_list(ids), storage_id], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Which rows [`forget`] deletes. Only rows that are actually missing, and only
/// where one `may_manage(path)`; each of their permission rules takes
/// `may_drop(rule, path)`. `below` adds the missing rows below the named
/// folders that it accepts itself, leaving out those that lack these rights.
/// `all_unused` adds those that carry nothing, themselves or below.
pub fn forgettable(
    c: &Connection,
    storage_id: i64,
    ids: &[i64],
    all_unused: bool,
    below: Option<&dyn Fn(&str) -> bool>,
    may_manage: &dyn Fn(&str) -> bool,
    may_drop: &dyn Fn(&Permission, &str) -> bool,
) -> Result<Vec<i64>> {
    let named = missing_paths(c, storage_id, ids)?;
    if !named.values().all(|path| may_manage(path)) {
        return Err(Error::forbidden());
    }
    let mut targets: Vec<i64> = named.keys().copied().collect();
    for rule in list_files(c, &targets)? {
        let path = rule.resource_id.and_then(|id| named.get(&id));
        rules_need_admin(may_drop(&rule, path.ok_or(Error::NotFound)?))?;
    }
    let laden = match all_unused {
        true => Some(laden(c, storage_id, &|_| true)?),
        false => None,
    };
    if laden.is_some() || below.is_some() {
        let dirs: HashSet<&str> = named.values().map(|p| &**p).collect();
        let in_named = |path: &str| {
            let mut above = path.match_indices('/').map(|(i, _)| &path[..=i]);
            above.any(|dir| dirs.contains(dir))
        };
        let mut inside: HashMap<i64, String> = HashMap::new();
        let mut st =
            c.prepare("SELECT id, path FROM files WHERE storage_id=? AND path_status='missing'")?;
        let mut rows = st.query([storage_id])?;
        while let Some(r) = rows.next()? {
            let (id, path) = (r.get(0)?, r.text(1)?);
            if named.contains_key(&id) || !may_manage(path) {
                continue;
            }
            if laden.as_ref().is_some_and(|l| !l.contains_key(path)) {
                targets.push(id);
            } else if below.is_some_and(|may| in_named(path) && may(path)) {
                inside.insert(id, path.to_string());
            }
        }
        let ids: Vec<i64> = inside.keys().copied().collect();
        for rule in list_files(c, &ids)? {
            let id = rule.resource_id.ok_or(Error::NotFound)?;
            if inside.get(&id).is_some_and(|path| !may_drop(&rule, path)) {
                inside.remove(&id);
            }
        }
        targets.extend(inside.into_keys());
    }
    Ok(targets)
}

/// Deletes the rows `targets` (see [`forgettable`]); their tags cascade, their
/// permission rules are removed in the same step. Run inside a transaction.
pub fn forget(c: &Connection, targets: &[i64]) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let gone = id_list(targets);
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
    Ok(())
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

/// The items `ids` are behind links, which scans, and so rules (§5.13), pass
/// over. Those that carry tags, a cover or permission rules, or are a cover, are
/// treated as never scanned; the others are not remembered (rule 6).
pub fn pass_over(c: &Connection, ids: &[i64]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut st = c.prepare(&format!(
        "SELECT id FROM files f WHERE f.id IN (SELECT value FROM json_each(?))
           AND f.thumbnail_path IS NULL AND NOT {HAS_RULES}
           AND NOT EXISTS (SELECT 1 FROM file_fields ff WHERE ff.file_id=f.id)
           AND 'file:' || f.id NOT IN
               (SELECT thumbnail_path FROM files WHERE thumbnail_path IS NOT NULL)"
    ))?;
    let bare = st.query_map([id_list(ids)], |r| r.get(0))?;
    delete_rows(c, &id_list(&bare.collect::<rusqlite::Result<Vec<_>>>()?))?;
    c.execute(
        "UPDATE files SET last_scanned=NULL WHERE id IN (SELECT value FROM json_each(?))",
        [id_list(ids)],
    )?;
    Ok(())
}

/// Moves the remembered item `file_id` (and, for a folder, everything
/// remembered below it) to `target`, an existing path of the same kind. Where
/// the new path already has a row, tags are merged without overriding the
/// row's own single-value fields, and permissions and covers are repointed.
/// Returns the number of rows moved or merged. The item, where it is now, takes
/// `may_take(from, to)`, and each permission rule that moves along
/// `may_move(rule, from, to)`. However many rows there are, it takes a dozen
/// statements: nothing else can be written meanwhile. Run inside a transaction.
pub fn relink(
    c: &Connection,
    file_id: i64,
    target: &FileInfo,
    may_take: &dyn Fn(&str, &str) -> bool,
    may_move: &dyn Fn(&Permission, &str, &str) -> bool,
) -> Result<usize> {
    let old = get_file(c, file_id)?;
    if !may_take(&old.path, &target.path) {
        return Err(Error::forbidden());
    }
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
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let rules = list_files(c, &ids)?;
    if !rules.is_empty() {
        let places: HashMap<i64, &str> = rows.iter().map(|r| (r.id, &*r.new_path)).collect();
        for rule in &rules {
            let to = rule.resource_id.and_then(|id| places.get(&id));
            let to = to.ok_or(Error::NotFound)?;
            let from = format!("{}{}", old.path, &to[target.path.len()..]);
            rules_need_admin(may_move(rule, &from, to))?;
        }
    }
    let leaving: HashSet<i64> = ids.into_iter().collect();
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
    // Also where no row is met: a scan of one folder remembers what is in it,
    // and not the folder itself.
    make_way(c, old.storage_id, target, &rows)?;
    if !merged.is_empty() {
        merge(c, &old.path, &target.path, &merged, &stay)?;
    }
    rename(c, &old.path, &target.path, &renamed)?;
    // Rules for the folder, or one below it, go along.
    if old.is_dir {
        c.execute(
            "UPDATE tag_rules SET folder=?1 || substr(folder, length(?2) + 1)
             WHERE storage_id=?3 AND substr(folder, 1, length(?2)) = ?2",
            params![target.path, old.path, old.storage_id],
        )?;
    }
    // The item itself was just seen there; what is below it is looked for later.
    c.execute(
        "UPDATE files SET path_status='ok' WHERE storage_id=? AND path=?",
        params![old.storage_id, target.path],
    )?;
    if target.real.is_some() {
        pass_over(c, &[renamed, stay].concat())?;
    }
    Ok(rows.len())
}

/// A row that [`relink`] moves.
struct Moving {
    id: i64,
    new_path: String,
    /// The row that has this path already.
    taken_by: Option<i64>,
}

/// `old` and everything remembered below it, on the way to `target`.
fn moving(c: &Connection, old: &FileRow, target: &str) -> Result<Vec<Moving>> {
    let which = if old.is_dir {
        "f.storage_id=?3 AND substr(f.path, 1, length(?2))=?2"
    } else {
        "f.id=?3"
    };
    let mut st = c.prepare(&format!(
        "SELECT f.id, ?1 || substr(f.path, length(?2) + 1), t.id FROM files f
         LEFT JOIN files t ON t.storage_id=f.storage_id AND t.path=?1 || substr(f.path, length(?2) + 1)
         WHERE {which}"
    ))?;
    let from = if old.is_dir { old.storage_id } else { old.id };
    let rows = st.query_map(params![target, old.path, from], |r| {
        Ok(Moving {
            id: r.get(0)?,
            new_path: r.get(1)?,
            taken_by: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A scan found the new place first, so rules (§5.13) may have tagged `target`
/// and what is in it. They did not know what is remembered about `rows`: their
/// tags go where one of these, or a folder it is in, has any in the same field.
/// That is so for an item that only the new place knows, too: it is in a folder
/// that now has a tag, which a rule would have left alone. Whether any of
/// `rows` meets a row there makes no difference. Reads the paths of the storage
/// once, as [`moving`] does, unless `rows` bring no tags at all.
fn make_way(c: &Connection, storage_id: i64, target: &FileInfo, rows: &[Moving]) -> Result<()> {
    let places: HashMap<i64, &str> = rows.iter().map(|r| (r.id, &*r.new_path)).collect();
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let mut st = c.prepare(
        "SELECT DISTINCT file_id, field_type_id FROM file_fields
         WHERE file_id IN (SELECT value FROM json_each(?))",
    )?;
    let tagged = st.query_map([id_list(&ids)], |r| Ok((places[&r.get(0)?], r.get(1)?)))?;
    let tagged = tagged.collect::<rusqlite::Result<HashSet<(&str, i64)>>>()?;
    if tagged.is_empty() {
        return Ok(());
    }
    let there = match target.is_dir {
        true => "substr(f.path, 1, length(?2)) = ?2",
        false => "f.path = ?2",
    };
    let mut st = c.prepare(&format!(
        "SELECT f.id, ff.field_type_id, f.path FROM file_fields ff JOIN files f ON f.id=ff.file_id
         WHERE ff.by_rule AND f.storage_id=?1 AND {there}"
    ))?;
    let mut gone: Vec<[i64; 2]> = Vec::new();
    let mut by_rule = st.query(params![storage_id, target.path])?;
    while let Some(r) = by_rule.next()? {
        let (id, field) = (r.get(0)?, r.get(1)?);
        // What moves keeps what it has.
        let stays = places.contains_key(&id);
        if !stays && ancestor_paths(r.text(2)?).any(|p| tagged.contains(&(p, field))) {
            gone.push([id, field]);
        }
    }
    drop(by_rule);
    c.execute_many(
        "DELETE FROM file_fields WHERE by_rule AND file_id=? AND field_type_id=?",
        gone,
    )?;
    Ok(())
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
            "INSERT INTO file_fields(file_id, field_type_id, field_value_id, by_rule)
             SELECT t.id, ff.field_type_id, ff.field_value_id, ff.by_rule FROM {PAIRS}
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
            real: None,
            via: Vec::new(),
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
                 INSERT INTO file_fields(file_id,field_type_id,field_value_id) VALUES (10,1,1),(10,2,3),(11,2,4),(20,1,2);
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
            assert!(relink(c, 10, &info("New/a.png"), &|_, _| true, &|_, _, _| true).is_err());
            assert!(relink(c, 10, &info("Old/sub/x/"), &|_, _| true, &|_, _, _| true).is_err());

            // not for whoever may not take it from the one place to the other
            let mine = |from: &str, to: &str| (from, to) != ("Old/", "New/");
            assert!(matches!(relink(c, 10, &info("New/"), &mine, &|_, _, _| true), Err(Error::Forbidden(_))));
            assert_eq!(relink(c, 10, &info("New/"), &|_, _| true, &|_, _, _| true)?, 3);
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
                 INSERT INTO file_fields(file_id,field_type_id,field_value_id) VALUES (10,1,1),(11,1,1),(14,1,1),(14,2,3),(21,1,2),(21,2,3),(21,2,4),(13,2,4);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read) VALUES
                   ('user',1,'file',10,TRUE),('user',2,'file',14,TRUE),('user',3,'file',11,TRUE),('user',4,'storage',14,TRUE);
                 UPDATE files SET thumbnail_path='file:14' WHERE id IN (10,11,22);
                 UPDATE files SET thumbnail_path='file:13' WHERE id=12;
                 UPDATE files SET parent_id=14 WHERE id=13;",
            )?;
            assert!(relink(c, 10, &info("A/"), &|_, _| true, &|_, _, _| false).is_err(), "has rules");
            assert_eq!(relink(c, 10, &info("A/"), &|_, _| true, &|_, _, _| true)?, 5);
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

    /// A scan of just the new folder remembers what is in it, and not the
    /// folder: no row is met there. What rules set gives way all the same.
    #[test]
    fn tags_of_rules_give_way_whether_or_not_the_new_folder_is_known() {
        let (_d, db) = test_db();
        let by_rule = |c: &Connection| -> Result<Vec<(String, i64)>> {
            let mut st = c.prepare(
                "SELECT f.path, ff.field_value_id FROM file_fields ff JOIN files f ON f.id=ff.file_id
                 WHERE ff.by_rule ORDER BY 1, 2",
            )?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        };
        for known in [true, false] {
            let left = db.write_tx_sync(|c| {
                for t in ["storage_providers", "field_types"] {
                    c.execute(&format!("DELETE FROM {t}"), [])?;
                }
                c.execute_batch(
                    "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                     INSERT INTO field_types(id,name,allow_multi) VALUES (1,'one',FALSE),(2,'many',TRUE);
                     INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'a','/1/'),(2,1,'b','/2/'),(3,2,'x','/3/'),(4,2,'y','/4/');
                     INSERT INTO files(id,storage_id,path,is_dir,path_status) VALUES
                       (10,1,'Old/',TRUE,'missing'),(11,1,'Old/a.txt',FALSE,'missing'),(12,1,'Old/sub/',TRUE,'missing'),
                       (20,1,'New/',TRUE,'ok'),(21,1,'New/b.txt',FALSE,'ok'),(22,1,'New/part/',TRUE,'ok'),
                       (23,1,'New/part/c.txt',FALSE,'ok'),(24,1,'New/sub2/d.txt',FALSE,'ok'),(25,1,'Newer/b.txt',FALSE,'ok'),
                       (30,1,'was.txt',FALSE,'missing');
                     INSERT INTO file_fields(file_id,field_type_id,field_value_id,by_rule) VALUES
                       (10,1,1,FALSE),(12,2,3,FALSE),(30,1,1,FALSE),
                       (21,1,2,TRUE),(21,2,4,TRUE),(22,1,2,TRUE),(23,2,4,TRUE),(24,1,2,TRUE),(25,1,2,TRUE);",
                )?;
                if !known {
                    c.execute("DELETE FROM files WHERE id=20", [])?;
                }
                assert_eq!(relink(c, 10, &info("New/"), &|_, _| true, &|_, _, _| true)?, 3);
                // A file that goes where nothing is known takes nothing away.
                assert_eq!(relink(c, 30, &info("New/is.txt"), &|_, _| true, &|_, _, _| true)?, 1);
                by_rule(c)
            });
            // `Old/` brought a value of the first field, `Old/sub/` one of the
            // second: nothing is below `New/sub/`.
            let want = [("New/b.txt", 4), ("New/part/c.txt", 4), ("Newer/b.txt", 2)];
            let want = want.map(|(p, v)| (p.to_string(), v));
            assert_eq!(left.unwrap(), want, "the new folder is known: {known}");
        }
    }

    /// Random moves. What neither moves nor has a row coming to its place keeps
    /// its tags, in whichever storage; only those of rules give way, and just
    /// below a folder that brings a tag in the same field.
    #[test]
    fn random_relinks_only_take_what_rules_set_below_what_is_remembered() {
        use rand::seq::IndexedRandom;
        use rand::{RngExt, SeedableRng};
        use std::collections::{BTreeMap, BTreeSet};
        type Tags = BTreeSet<(i64, i64, bool)>; // field, value, by a rule

        fn tags(c: &Connection) -> Result<BTreeMap<i64, Tags>> {
            let mut st = c.prepare(
                "SELECT file_id, field_type_id, field_value_id, by_rule FROM file_fields",
            )?;
            let mut rows = st.query([])?;
            let mut all: BTreeMap<i64, Tags> = BTreeMap::new();
            while let Some(r) = rows.next()? {
                let tag = (r.get(1)?, r.get(2)?, r.get(3)?);
                all.entry(r.get(0)?).or_default().insert(tag);
            }
            Ok(all)
        }

        let (_d, db) = test_db();
        let mut gave_way = 0;
        for seed in 0..150 {
            let rng = &mut rand::rngs::StdRng::seed_from_u64(seed);
            let n = db.write_tx_sync(|c| {
                for t in ["storage_providers", "field_types"] {
                    c.execute(&format!("DELETE FROM {t}"), [])?;
                }
                c.execute_batch(
                    "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r'),(2,'t','local','/t');
                     INSERT INTO field_types(id,name,allow_multi) VALUES (1,'one',FALSE),(2,'many',TRUE);
                     INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'a','/1/'),(2,1,'b','/2/'),(3,2,'x','/3/'),(4,2,'y','/4/');",
                )?;
                // A new name in one of the folders `paths`, or at the top.
                let path = |rng: &mut rand::rngs::StdRng, paths: &BTreeSet<String>, folder: bool| {
                    let folders: Vec<&String> = paths.iter().filter(|p| p.ends_with('/')).collect();
                    let at = folders.choose(rng).filter(|_| rng.random_bool(0.8));
                    let name = ["A", "B", "AB"].choose(rng).unwrap();
                    let end = if folder { "/" } else { "" };
                    format!("{}{name}{end}", at.map_or("", |p| p.as_str()))
                };
                let mut files: Vec<(i64, i64, String)> = Vec::new(); // id, storage, path
                for sid in [1, 2] {
                    let mut paths = BTreeSet::new();
                    for _ in 0..rng.random_range(4..30) {
                        let folder = rng.random_bool(0.5);
                        paths.insert(path(rng, &paths, folder));
                    }
                    for p in paths {
                        let sql = "INSERT INTO files(storage_id, path, is_dir, path_status) VALUES (?,?,?,'missing')";
                        let id = c.insert(sql, params![sid, p, p.ends_with('/')])?;
                        let one = [1, 2].choose(rng).filter(|_| rng.random_bool(0.4));
                        let many = [3, 4].into_iter().filter(|_| rng.random_bool(0.3));
                        let values: Vec<i64> = one.copied().into_iter().chain(many).collect();
                        for value in values {
                            let sql = "INSERT INTO file_fields(file_id, field_type_id, field_value_id, by_rule) VALUES (?,?,?,?)";
                            let field: i64 = if value < 3 { 1 } else { 2 };
                            c.execute(sql, params![id, field, value, rng.random_bool(0.6)])?;
                        }
                        files.push((id, sid, p));
                    }
                }
                let here: Vec<&(i64, i64, String)> = files.iter().filter(|f| f.1 == 1).collect();
                // Mostly folders: there is more to them.
                let folders: Vec<&(i64, i64, String)> =
                    here.iter().copied().filter(|f| f.2.ends_with('/')).collect();
                let pick = match rng.random_bool(0.8) && !folders.is_empty() {
                    true => &folders,
                    false => &here,
                };
                let (old, _, from) = (*pick.choose(rng).unwrap()).clone();
                let folder = from.ends_with('/');
                let paths: BTreeSet<String> = here.iter().map(|f| f.2.clone()).collect();
                let same: Vec<&String> = paths.iter().filter(|p| p.ends_with('/') == folder).collect();
                let to = match rng.random_bool(0.7) {
                    true => same.choose(rng).unwrap().to_string(),
                    false => path(rng, &paths, folder),
                };
                // A scan of one folder knows what is in it, and not the folder.
                if to != from && rng.random_bool(0.3) {
                    let sql = "DELETE FROM files WHERE storage_id=1 AND path=?";
                    c.execute(sql, [&to])?;
                    files.retain(|f| (f.1, &f.2) != (1, &to));
                }
                let before = tags(c)?;
                match relink(c, old, &info(&to), &|_, _| true, &|_, _, _| true) {
                    Ok(_) => {}
                    Err(Error::Invalid(_)) => return Ok(0),
                    Err(e) => return Err(e),
                }
                let after = tags(c)?;

                // Where the rows that move end up, and the fields they have.
                let moves = |f: &&(i64, i64, String)| match folder {
                    true => f.1 == 1 && f.2.starts_with(from.as_str()),
                    false => f.0 == old,
                };
                let moving: Vec<(i64, String)> = files
                    .iter()
                    .filter(moves)
                    .map(|f| (f.0, format!("{to}{}", &f.2[from.len()..])))
                    .collect();
                let moved = |id: i64| moving.iter().any(|m| m.0 == id);
                let met = |f: &(i64, i64, String)| f.1 == 1 && moving.iter().any(|m| m.1 == f.2);
                let brought: BTreeSet<(&str, i64)> = moving
                    .iter()
                    .flat_map(|(id, to)| before.get(id).into_iter().flatten().map(|t| (&**to, t.0)))
                    .collect();
                let mut n = 0;
                for f in files.iter().filter(|f| !moved(f.0) && !met(f)) {
                    let mut want = before.get(&f.0).cloned().unwrap_or_default();
                    if f.1 == 1 && f.2.starts_with(&to) {
                        let size = want.len();
                        want.retain(|(field, _, by_rule)| {
                            !(*by_rule && ancestor_paths(&f.2).any(|p| brought.contains(&(p, *field))))
                        });
                        n += size - want.len();
                    }
                    let got = after.get(&f.0).cloned().unwrap_or_default();
                    assert_eq!(got, want, "seed {seed}: {from} to {to}, {f:?}");
                }
                Ok(n)
            });
            gave_way += n.unwrap();
        }
        assert!(gave_way > 20, "{gave_way} tags gave way: too few to tell");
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
            let paths = ["Few/", "Many/", "Many/sub/", "None/"];
            let below = missing_below(c, 1, paths.map(String::from).to_vec())?;
            assert_eq!(paths.map(|p| below[p].len()), [1, 20, 1, 0]);
            let folders = [101, 102, 103, 104];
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
    fn rules_come_first() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO files(id,storage_id,path,is_dir,path_status,thumbnail_path) VALUES
                   (1,1,'a',FALSE,'missing',NULL),(2,1,'b',FALSE,'missing','x.png'),
                   (3,1,'c/',TRUE,'missing',NULL),(4,1,'c/d/',TRUE,'missing',NULL);
                 INSERT INTO permissions(principal_type,principal_id,resource_type,resource_id,can_read,is_deny)
                   VALUES ('user',1,'file',4,TRUE,TRUE);",
            )?;
            let m = missing_items(c, 1, &|_| true, false)?;
            let items = m.items.iter().map(|i| (i.file.id, i.permissions, i.only_below));
            assert_eq!(
                items.collect::<Vec<_>>(),
                [(4, 1, false), (2, 0, false), (3, 0, true), (1, 0, false)]
            );
            Ok(())
        })
        .unwrap();
    }

    fn forget_all(c: &Connection, ids: &[i64], all_unused: bool) -> Result<usize> {
        let gone = forgettable(c, 1, ids, all_unused, None, &|_| true, &|_, _| true)?;
        forget(c, &gone)?;
        Ok(gone.len())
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
                 INSERT INTO file_fields(file_id,field_type_id,field_value_id) VALUES (2,1,1);
                 INSERT INTO files(id,storage_id,path,is_dir,thumbnail_path) VALUES (8,1,'A/',TRUE,'file:1'),(9,1,'B/',TRUE,'file:3');",
            )?;
            assert_eq!(forget_all(c, &[3], true)?, 1); // here.txt untouched; gone.txt removed
            assert_eq!(forget_all(c, &[2], false)?, 1);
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

    /// Every parent folder has the same subfolders; one of them is renamed.
    #[test]
    fn a_moved_folder_is_told_by_its_contents_and_place() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO files(id,storage_id,path,is_dir,path_status,size_bytes) VALUES
                   (1,1,'X/',TRUE,'ok',NULL),(2,1,'X/Disc 1/',TRUE,'ok',NULL),(3,1,'X/Disc 1/a.flac',FALSE,'ok',1),
                   (4,1,'X/Disc 1/cover.jpg',FALSE,'ok',9),(5,1,'X/Empty/',TRUE,'ok',NULL),
                   (11,1,'Z/',TRUE,'missing',NULL),(12,1,'Z/Disc 1/',TRUE,'missing',NULL),(13,1,'Z/Disc 1/b.flac',FALSE,'missing',2),
                   (14,1,'Z/Disc 1/cover.jpg',FALSE,'missing',9),(15,1,'Z/Empty/',TRUE,'missing',NULL),
                   (16,1,'Z/Old/',TRUE,'missing',NULL),(17,1,'Z/New/',TRUE,'missing',NULL),
                   (21,1,'Z2/',TRUE,'ok',NULL),(22,1,'Z2/Disc 1/',TRUE,'ok',NULL),(23,1,'Z2/Disc 1/b.flac',FALSE,'ok',2),
                   (24,1,'Z2/Disc 1/cover.jpg',FALSE,'ok',9),(25,1,'Z2/Empty/',TRUE,'ok',NULL),
                   (26,1,'Z2/New/',TRUE,'ok',NULL),(6,1,'X/Old/',TRUE,'ok',NULL),
                   (31,1,'Y/',TRUE,'ok',NULL),(32,1,'Y/cover.jpg',FALSE,'ok',9);",
            )?;
            let m = missing_items(c, 1, &|_| true, false)?;
            let found: Vec<_> = m
                .items
                .iter()
                .map(|i| (i.file.path.as_str(), i.candidate.as_deref()))
                .collect();
            assert_eq!(
                found,
                [
                    ("Z/", Some("Z2/")),
                    ("Z/Disc 1/", Some("Z2/Disc 1/")),
                    ("Z/Disc 1/b.flac", Some("Z2/Disc 1/b.flac")),
                    // not the newer one in Y/, which has less in common
                    ("Z/Disc 1/cover.jpg", Some("Z2/Disc 1/cover.jpg")),
                    ("Z/Empty/", None), // there are two
                    ("Z/New/", Some("Z2/New/")),
                    ("Z/Old/", None), // X/Old/ was there before
                ]
            );
            Ok(())
        })
        .unwrap();
    }

    /// The folder comes before its many tagged files, and is not "unused".
    #[test]
    fn a_folder_counts_what_is_below_it() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO field_types(id,name) VALUES (1,'t');
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'v','/1/');
                 INSERT INTO files(id,storage_id,path,is_dir,path_status) VALUES
                   (1001,1,'A/',TRUE,'missing'),(1002,1,'Trip/',TRUE,'missing'),(1003,1,'Trip/none/',TRUE,'missing');",
            )?;
            c.execute_many(
                "INSERT INTO files(storage_id,path,is_dir,path_status) VALUES (1,?,FALSE,'missing')",
                (0..600).map(|i| [format!("Trip/{i:03}")]),
            )?;
            c.execute("INSERT INTO file_fields(file_id,field_type_id,field_value_id) SELECT id,1,1 FROM files WHERE NOT is_dir", [])?;
            let m = missing_items(c, 1, &|_| true, false)?;
            assert_eq!((m.total, m.items.len()), (603, LIST_CAP));
            assert_eq!(m.items[0].file.path, "Trip/");
            assert!(m.items[0].only_below && !m.items[1].only_below);
            // For who may not see the files there is nothing about it.
            let m = missing_items(c, 1, &|p| p.ends_with('/'), false)?;
            let shown = m.items.iter().map(|i| (i.file.id, i.only_below));
            assert_eq!(shown.collect::<Vec<_>>(), [(1001, false), (1002, false), (1003, false)]);

            assert_eq!(forget_all(c, &[], true)?, 2);
            assert_eq!(get_file(c, 1002)?.path, "Trip/");
            Ok(())
        })
        .unwrap();
    }
}
