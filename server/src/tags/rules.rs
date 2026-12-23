//! Rules that tag items by their names (§5.13): what a scan finds for the
//! first time, and on request what is known already.
//!
//! What people did stays: a rule only gives a value where that hides or
//! replaces none. It acts with the rights of whoever made it, looked up anew
//! for every portion of items, and never on what these may not read: numbers
//! would give that away.

use super::tagging::applied_on;
use super::vocab::{clean_label, enrich_hits, get_field_type, get_value, query_values, FV_SELECT};
use crate::audit;
use crate::auth::Principal;
use crate::catalog::{get_storage, id_list, list_storages};
use crate::db::{params, placeholders, Connection, Param, Row};
use crate::error::{Error, Result};
use crate::models::Action;
use crate::perm::Resolver;
use filetag_shared::paths::{ancestor_paths, file_name};
use filetag_shared::{NameTest, RuleMatch, RulePreview, TagRule, TagRuleInput};
use rusqlite::OptionalExtension;
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

const MAX_RULES: i64 = 200;

/// Items looked at in one go. Nobody else can write meanwhile.
const PORTION: i64 = 2000;

/// Matches a preview shows.
const SHOWN: usize = 10;

pub struct Rule {
    id: i64,
    /// `None` once the account is deleted.
    author: Option<i64>,
    pub input: TagRuleInput,
    field: i64,
    multi: bool,
    /// What names are compared with, in lower case.
    words: Vec<String>,
}

impl Rule {
    fn new(id: i64, author: Option<i64>, input: TagRuleInput, field: i64, multi: bool) -> Rule {
        let text = input.text.to_lowercase();
        let words = match input.test {
            NameTest::Extension => extensions(&text).map(|x| format!(".{x}")).collect(),
            _ => vec![text],
        };
        Rule {
            id,
            author,
            input,
            field,
            multi,
            words,
        }
    }

    /// Does it cover the item at `path`, whose `name` is given in lower case?
    fn matches(&self, path: &str, name: &str) -> bool {
        let (rule, folder) = (&self.input, &self.input.folder);
        let kind = match path.ends_with('/') {
            true => rule.folders,
            false => rule.files,
        };
        kind && path.len() > folder.len()
            && path.starts_with(folder)
            && self.words.iter().any(|w| match rule.test {
                NameTest::Contains => name.contains(w),
                NameTest::StartsWith => name.starts_with(w),
                NameTest::EndsWith => name.ends_with(w),
                NameTest::Extension => name.len() > w.len() && name.ends_with(w),
            })
    }
}

fn extensions(text: &str) -> impl Iterator<Item = &str> {
    text.split([',', '、', '，', ' '])
        .map(|x| x.trim().trim_start_matches('.'))
        .filter(|x| !x.is_empty())
}

/// The rule somebody wants, tidied up. That they may tag there is for the
/// caller to check, and that `folder` is one.
pub fn checked_rule(input: &TagRuleInput) -> Result<TagRuleInput> {
    let mut rule = input.clone();
    rule.text = clean_label(&input.text, "text")?;
    if rule.test == NameTest::Extension {
        rule.text = extensions(&rule.text).collect::<Vec<_>>().join(", ");
        if rule.text.is_empty() {
            return Err(Error::invalid("text required"));
        }
    }
    if !(rule.files || rule.folders) {
        return Err(Error::invalid("choose files, folders or both"));
    }
    if rule.storage_id.is_none() && !rule.folder.is_empty() {
        return Err(Error::invalid("a folder needs a storage"));
    }
    Ok(rule)
}

const RULES: &str = "SELECT r.id, r.user_id, r.storage_id, r.folder, r.on_files, r.on_folders,
        r.name_test, r.text, r.field_value_id, v.field_type_id, t.allow_multi
    FROM tag_rules r JOIN field_values v ON v.id=r.field_value_id
    JOIN field_types t ON t.id=v.field_type_id";

fn rule_from_row(r: &Row) -> rusqlite::Result<Rule> {
    let input = TagRuleInput {
        storage_id: r.get(2)?,
        folder: r.get(3)?,
        files: r.get(4)?,
        folders: r.get(5)?,
        test: NameTest::parse(r.text(6)?).unwrap_or_default(),
        text: r.get(7)?,
        field_value_id: r.get(8)?,
    };
    Ok(Rule::new(
        r.get(0)?,
        r.get(1)?,
        input,
        r.get(9)?,
        r.get(10)?,
    ))
}

pub fn list_rules(c: &Connection) -> Result<Vec<Rule>> {
    let mut st = c.prepare(&format!("{RULES} ORDER BY r.id"))?;
    let rows = st.query_map([], rule_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get_rule(c: &Connection, id: i64) -> Result<Rule> {
    Ok(c.query_row(&format!("{RULES} WHERE r.id=?"), [id], rule_from_row)?)
}

/// Saves a [`checked_rule`] that acts for `author`.
pub fn create_rule(c: &Connection, author: i64, rule: &TagRuleInput) -> Result<Rule> {
    let n: i64 = c.query_row("SELECT count(*) FROM tag_rules", [], |r| r.get(0))?;
    if n >= MAX_RULES {
        return Err(Error::conflict("too many rules (at most 200)"));
    }
    unsaved(c, rule)?;
    let id = c.insert(
        "INSERT INTO tag_rules(user_id, storage_id, folder, on_files, on_folders, name_test, text, field_value_id)
         VALUES (?,?,?,?,?,?,?,?)",
        params![
            author,
            rule.storage_id,
            rule.folder,
            rule.files,
            rule.folders,
            rule.test.as_str(),
            rule.text,
            rule.field_value_id
        ],
    )?;
    get_rule(c, id)
}

/// What it has tagged stays so.
pub fn delete_rule(c: &Connection, id: i64) -> Result<()> {
    c.execute("DELETE FROM tag_rules WHERE id=?", [id])?;
    Ok(())
}

/// `input` as a rule, to try it out.
fn unsaved(c: &Connection, input: &TagRuleInput) -> Result<Rule> {
    let value = get_value(c, input.field_value_id).map_err(|e| match e {
        Error::NotFound => Error::invalid("unknown field value"),
        e => e,
    })?;
    let multi = get_field_type(c, value.field_type_id)?.allow_multi;
    let input = input.clone();
    Ok(Rule::new(0, None, input, value.field_type_id, multi))
}

/// `rules` as people see them.
pub fn describe_rules(c: &Connection, rules: Vec<Rule>, require_2fa: bool) -> Result<Vec<TagRule>> {
    let values: Vec<i64> = rules.iter().map(|r| r.input.field_value_id).collect();
    let sql = format!("{FV_SELECT} WHERE id IN (SELECT value FROM json_each(?))");
    let values = enrich_hits(c, query_values(c, &sql, [id_list(&values)])?)?;
    let values: HashMap<i64, _> = values.into_iter().map(|v| (v.value.id, v)).collect();
    let storages = list_storages(c)?;
    let mut authors = Authors::new(c, require_2fa);
    rules
        .into_iter()
        .map(|r| {
            let storage = storages.iter().find(|s| Some(s.id) == r.input.storage_id);
            let value = values.get(&r.input.field_value_id);
            Ok(TagRule {
                id: r.id,
                works: authors
                    .rights(&r, r.input.storage_id.unwrap_or(0))?
                    .is_some(),
                storage_name: storage.map(|s| s.name.clone()),
                value: value.cloned().ok_or(Error::NotFound)?,
                rule: r.input,
            })
        })
        .collect()
}

/// May somebody with these rights have a rule tag what is at `path`? Without
/// `read`, counting what has the value would tell them what is there.
fn may_tag(rights: &Resolver, path: &str) -> bool {
    rights.check(path, Action::Read) && rights.check(path, Action::WriteMeta)
}

/// The rights of those who made the rules, as they are now.
struct Authors<'c> {
    c: &'c Connection,
    require_2fa: bool,
    known: HashMap<(i64, i64), Option<Rc<Resolver>>>,
}

impl<'c> Authors<'c> {
    fn new(c: &'c Connection, require_2fa: bool) -> Self {
        Authors {
            c,
            require_2fa,
            known: HashMap::new(),
        }
    }

    /// Those `rule` has in a storage; `None` if its author is gone, disabled,
    /// or may no longer make this rule.
    fn rights(&mut self, rule: &Rule, storage: i64) -> Result<Option<Rc<Resolver>>> {
        let Some(uid) = rule.author else {
            return Ok(None);
        };
        if !self.known.contains_key(&(uid, storage)) {
            let rights = self.look_up(uid, storage)?.map(Rc::new);
            self.known.insert((uid, storage), rights);
        }
        let rights = self.known[&(uid, storage)].clone();
        let place =
            |r: &Rc<Resolver>| rule.input.storage_id.is_none() || may_tag(r, &rule.input.folder);
        Ok(rights.filter(place))
    }

    fn look_up(&self, uid: i64, storage: i64) -> Result<Option<Resolver>> {
        let sql = "SELECT is_active FROM users WHERE id=?";
        let active = self.c.query_row(sql, [uid], |r| r.get(0)).optional()?;
        if active != Some(true) {
            return Ok(None);
        }
        let author = Principal::load(self.c, uid, self.require_2fa)?;
        if !author.rules(self.c, 0)?.check("", Action::Manage) {
            return Ok(None);
        }
        author.rules(self.c, storage).map(Some)
    }
}

/// An item: its id and path.
type Item = (i64, String);

/// A rule in one storage, and the rights it needs for each item.
type AtWork = (Rule, Vec<Rc<Resolver>>);

struct Hit<'r> {
    item: usize,
    rule: &'r Rule,
    /// It gets the value: that hides or replaces none.
    new: bool,
}

/// What `rules` find among `items`, which are sorted by path: folders come
/// before what they pass their tags on to. `above` are folders to be treated as
/// if they had been given what the rules give.
fn find<'r>(
    c: &Connection,
    storage: i64,
    items: &[Item],
    rules: &'r [AtWork],
    above: &[String],
) -> Result<Vec<Hit<'r>>> {
    let mut hits = Vec::new();
    for (item, (_, path)) in items.iter().enumerate() {
        let name = file_name(path).to_lowercase();
        for (rule, rights) in rules {
            if rule.matches(path, &name) && rights.iter().all(|r| may_tag(r, path)) {
                let new = false;
                hits.push(Hit { item, rule, new });
            }
        }
    }
    let path = |hit: &Hit| items[hit.item].1.as_str();
    let mut paths: Vec<&str> = hits.iter().flat_map(|h| ancestor_paths(path(h))).collect();
    paths.sort_unstable();
    paths.dedup();
    // Values by field and path.
    let mut there: HashMap<i64, HashMap<String, Vec<i64>>> = HashMap::new();
    for row in applied_on(c, storage, &paths)? {
        let of_field = there.entry(row.ft).or_default();
        of_field.entry(row.src_path).or_default().push(row.value_id);
    }
    for (rule, _) in rules {
        let of_field = there.entry(rule.field).or_default();
        for path in above {
            let values = of_field.entry(path.clone()).or_default();
            values.push(rule.input.field_value_id);
        }
    }
    for hit in &mut hits {
        let (path, value) = (path(hit), hit.rule.input.field_value_id);
        let of_field = there.entry(hit.rule.field).or_default();
        // As for people, the nearest level with the field is what counts.
        let nearest = ancestor_paths(path).find_map(|p| Some((p, of_field.get(p)?)));
        hit.new = match nearest {
            None => true,
            Some((at, values)) => at == path && hit.rule.multi && !values.contains(&value),
        };
        if hit.new {
            of_field.entry(path.into()).or_default().push(value);
        }
    }
    Ok(hits)
}

/// Rules at work, in one or more transactions: a scan, or one rule applied to
/// everything known. All of it is ONE entry in the audit log, which each
/// transaction brings up to date.
#[derive(Default)]
pub struct RuleRun {
    require_2fa: bool,
    /// Who asked for it; nobody if it is a scan.
    user: Option<i64>,
    entry: Option<i64>,
    pub count: i64,
    rules: BTreeSet<i64>,
}

impl RuleRun {
    pub fn new(require_2fa: bool, user: Option<i64>) -> Self {
        RuleRun {
            require_2fa,
            user,
            ..Default::default()
        }
    }

    fn tag(&mut self, c: &Connection, sid: i64, items: &[Item], rules: &[AtWork]) -> Result<()> {
        let mut hits = find(c, sid, items, rules, &[])?;
        hits.retain(|h| h.new);
        if hits.is_empty() {
            return Ok(());
        }
        let row = |h: &Hit| {
            let ids = [items[h.item].0, h.rule.field, h.rule.input.field_value_id];
            ids.map(|id| id.value()).to_vec()
        };
        c.execute_many(
            "INSERT INTO file_fields(file_id, field_type_id, field_value_id, by_rule)
             VALUES (?,?,?,TRUE) ON CONFLICT DO NOTHING",
            hits.iter().map(row),
        )?;
        self.count += hits.len() as i64;
        self.rules.extend(hits.iter().map(|h| h.rule.id));
        let detail = json!({"count": self.count, "rules": self.rules}).to_string();
        match self.entry {
            Some(id) => {
                let sql = "UPDATE audit_log SET detail=? WHERE id=?";
                c.execute(sql, params![detail, id])?;
            }
            None => {
                // The scanned storage, or the rule applied.
                let (of, id) = match self.user {
                    None => ("storage", sid),
                    Some(_) => ("tag_rule", hits[0].rule.id),
                };
                self.entry = Some(c.insert(
                    "INSERT INTO audit_log(user_id, action, resource_type, resource_id, detail)
                     VALUES (?,?,?,?,?)",
                    params![self.user, audit::TAG_RULE, of, id, detail],
                )?);
            }
        }
        Ok(())
    }

    /// Has the rules see to those of `paths` that the scan started at `start`
    /// has just found for the first time. Only then: a tag that somebody takes
    /// off again must not come back with the next scan.
    pub fn tag_found(
        &mut self,
        c: &Connection,
        sid: i64,
        start: &str,
        paths: &[&str],
    ) -> Result<()> {
        let mut st = c.prepare(&format!(
            "{RULES} WHERE r.storage_id IS NULL OR r.storage_id=? ORDER BY r.id"
        ))?;
        let rules = st.query_map([sid], rule_from_row)?;
        let mut authors = Authors::new(c, self.require_2fa);
        let mut at_work = Vec::new();
        for rule in rules.collect::<rusqlite::Result<Vec<_>>>()? {
            if let Some(rights) = authors.rights(&rule, sid)? {
                at_work.push((rule, vec![rights]));
            }
        }
        if at_work.is_empty() {
            return Ok(());
        }
        let mut found = Vec::new();
        for chunk in paths.chunks(500) {
            let mut st = c.prepare(&format!(
                "SELECT id, path FROM files WHERE storage_id=? AND created_at=? AND path IN ({})",
                placeholders(chunk.len())
            ))?;
            let args = [sid.value(), start.value()];
            let args = args.into_iter().chain(chunk.iter().map(Param::value));
            let rows = st.query_map(args.collect::<Vec<_>>(), |r| Ok((r.get(0)?, r.get(1)?)))?;
            found.extend(rows.collect::<rusqlite::Result<Vec<Item>>>()?);
        }
        found.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        self.tag(c, sid, &found, &at_work)
    }

    /// Applies a rule to the next portion of what is known, as far as `caller`
    /// may tag it, too; returns where to go on.
    pub fn tag_known(
        &mut self,
        c: &Connection,
        caller: &Principal,
        id: i64,
        at: Option<Place>,
    ) -> Result<Option<Place>> {
        let rule = get_rule(c, id)?;
        let Some((sid, items, next)) = known(c, &rule.input, at)? else {
            return Ok(None);
        };
        let Some(rights) = Authors::new(c, self.require_2fa).rights(&rule, sid)? else {
            return Err(Error::conflict(
                "nobody with the rights for it is behind this rule",
            ));
        };
        let rights = vec![rights, Rc::new(caller.rules(c, sid)?)];
        self.tag(c, sid, &items, &[(rule, rights)])?;
        Ok(next)
    }
}

/// How far a rule has come with the items known.
pub struct Place {
    storage: i64,
    path: String,
    /// The folders a preview would have tagged, of those the next item may be in.
    above: Vec<String>,
}

/// A storage, some of its items, and where to go on after them.
type Portion = (i64, Vec<Item>, Option<Place>);

/// The next items below the folder of `rule`, from `at` on (or from the
/// beginning). Only what a scan has found: it passes over links, and so do
/// rules, which could not tell what is denied where these lead.
fn known(c: &Connection, rule: &TagRuleInput, at: Option<Place>) -> Result<Option<Portion>> {
    let storage_after = |last: i64| -> Result<Option<Place>> {
        let next: Option<i64> = c.query_row(
            "SELECT min(id) FROM storage_providers WHERE id>? AND id=COALESCE(?, id)",
            params![last, rule.storage_id],
            |r| r.get(0),
        )?;
        Ok(next.map(|storage| Place {
            storage,
            path: rule.folder.clone(),
            above: Vec::new(),
        }))
    };
    let Some(at) = at.map_or_else(|| storage_after(0), |at| Ok(Some(at)))? else {
        return Ok(None);
    };
    let mut st = c.prepare(
        "SELECT id, path FROM files WHERE storage_id=? AND path>? AND path_status='ok'
           AND last_scanned IS NOT NULL ORDER BY path LIMIT ?",
    )?;
    let rows = st.query_map(params![at.storage, at.path, PORTION], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    let mut items = rows.collect::<rusqlite::Result<Vec<Item>>>()?;
    items.truncate(items.partition_point(|(_, path)| path.starts_with(&rule.folder)));
    let next = match items.last() {
        Some((_, path)) if items.len() as i64 == PORTION => Some(Place {
            path: path.clone(),
            ..at
        }),
        _ => storage_after(at.storage)?,
    };
    Ok(Some((at.storage, items, next)))
}

/// Adds to `sum` what the unsaved rule `input` would do for `caller` with the
/// next portion of what is known; returns where to go on.
pub fn preview_rule(
    c: &Connection,
    caller: &Principal,
    input: &TagRuleInput,
    mut at: Option<Place>,
    sum: &mut RulePreview,
) -> Result<Option<Place>> {
    let rule = unsaved(c, input)?;
    let above = at.as_mut().map(|at| std::mem::take(&mut at.above));
    let mut above = above.unwrap_or_default();
    let Some((sid, items, mut next)) = known(c, input, at)? else {
        return Ok(None);
    };
    let rules = [(rule, vec![Rc::new(caller.rules(c, sid)?)])];
    let hits = find(c, sid, &items, &rules, &above)?;
    sum.count += hits.len() as i64;
    sum.new += hits.iter().filter(|h| h.new).count() as i64;
    let room = SHOWN - sum.first.len();
    if room > 0 && !hits.is_empty() {
        let storage = get_storage(c, sid)?.name;
        sum.first.extend(hits.iter().take(room).map(|h| RuleMatch {
            storage: storage.clone(),
            path: items[h.item].1.clone(),
        }));
    }
    if let Some(next) = next.as_mut().filter(|next| next.storage == sid) {
        let new = hits.iter().filter(|h| h.new);
        above.extend(new.map(|h| items[h.item].1.clone()));
        above.retain(|p| p.ends_with('/') && next.path.starts_with(p));
        next.above = above;
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(test: NameTest, text: &str) -> Rule {
        let input = TagRuleInput {
            storage_id: Some(1),
            folder: "A/".into(),
            files: true,
            test,
            text: text.into(),
            ..Default::default()
        };
        Rule::new(0, None, checked_rule(&input).unwrap(), 0, false)
    }

    #[test]
    fn names_are_compared_whatever_their_case() {
        let hit = |r: &Rule, path: &str| r.matches(path, &file_name(path).to_lowercase());
        let r = rule(NameTest::Contains, "ÉT");
        assert!(hit(&r, "A/b/Un été.txt"));
        assert!(!hit(&r, "A/été/x.txt"), "a folder's name is not the file's");
        assert!(!hit(&r, "A/été/"), "files only");
        assert!(!hit(&r, "été.txt") && !hit(&r, "a/été.txt"), "elsewhere");
        assert!(hit(&rule(NameTest::StartsWith, "[漫画]"), "A/[漫画]x.zip"));
        assert!(!hit(&rule(NameTest::StartsWith, "x"), "A/[漫画]x.zip"));
        assert!(hit(&rule(NameTest::EndsWith, "_end.TXT"), "A/the_END.txt"));
        let r = rule(NameTest::Extension, ".CBZ，tar.gz zip");
        assert_eq!(r.input.text, "CBZ, tar.gz, zip");
        assert!(hit(&r, "A/x.cbz") && hit(&r, "A/x.Tar.Gz") && hit(&r, "A/x.y.zip"));
        assert!(!hit(&r, "A/xcbz") && !hit(&r, "A/.zip") && !hit(&r, "A/x.gz"));
    }

    /// Several folders, storages and portions come one after the other.
    #[test]
    fn everything_known_is_gone_through() {
        let (_d, db) = crate::db::test_db();
        let found = db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES
                   (1,'s','local','/r'),(2,'empty','local','/e'),(3,'t','local','/t');
                 INSERT INTO files(id,storage_id,path,is_dir,path_status,last_scanned) VALUES
                   (1,1,'A/',TRUE,'ok','2020'),(2,1,'A/x',FALSE,'ok','2020'),(3,1,'A-x',FALSE,'ok','2020'),
                   (4,1,'A/gone',FALSE,'missing','2020'),(5,1,'A/link/x',FALSE,'ok',NULL),
                   (6,1,'B/x',FALSE,'ok','2020'),(7,3,'A/x',FALSE,'ok','2020');",
            )?;
            let all = |input: &TagRuleInput| -> Result<Vec<i64>> {
                let (mut at, mut found) = (None, Vec::new());
                while let Some((_, items, next)) = known(c, input, at)? {
                    found.extend(items.iter().map(|i| i.0));
                    at = next;
                    if at.is_none() {
                        break;
                    }
                }
                Ok(found)
            };
            let anywhere = TagRuleInput::default();
            Ok((all(&rule(NameTest::Contains, "x").input)?, all(&anywhere)?))
        });
        assert_eq!(found.unwrap(), (vec![2], vec![3, 1, 2, 6, 7]));
    }
}
