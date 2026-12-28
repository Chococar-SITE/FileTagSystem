//! Authorization (§6.3). Permissions inherit down the resource chain
//! (file → parent folders → storage → system); the most specific level that
//! mentions an action decides it; a deny beats a grant on the same level;
//! `admin` is a fallback grant; silence means deny. The whole chain is fetched
//! with ONE query (§6.3.5) and decided in memory.

use crate::auth::policy;
use crate::db::placeholders;
use crate::db::{params, params_from_iter, Connection};
use crate::error::{Error, Result};
use crate::models::{Action, PermSet, Permission, PrincipalType, ResourceType};
use crate::storage::FileInfo;
use rusqlite::types::Value;
use rusqlite::OptionalExtension;
use std::collections::HashMap;

/// One permission row relevant to a target.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub resource_type: ResourceType,
    /// For file rows: the (ancestor) file path; otherwise empty.
    pub path: String,
    pub grant: PermSet,
    pub is_deny: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Undecided,
    Allow,
    Deny,
}

/// More specific sorts first: file rows (longer path = closer), storage, system.
fn specificity(r: &Row) -> (u8, usize) {
    match r.resource_type {
        ResourceType::File => (3, r.path.len()),
        ResourceType::Storage => (2, 0),
        ResourceType::System => (1, 0),
    }
}

/// The rules that apply to one item, gone through once for every action. They
/// are neither copied nor sorted: a folder may hold 20,000 files.
trait Rules<'r>: Iterator<Item = &'r Row> + Clone {}
impl<'r, T: Iterator<Item = &'r Row> + Clone> Rules<'r> for T {}

fn resolve_action<'r>(rows: impl Rules<'r>, action: Action) -> Decision {
    let mut decided = ((0, 0), Decision::Undecided);
    for r in rows.filter(|r| r.grant.has(action)) {
        let level = specificity(r);
        if r.is_deny && level >= decided.0 {
            decided = (level, Decision::Deny);
        } else if level > decided.0 {
            decided = (level, Decision::Allow);
        }
    }
    decided.1
}

/// Decides one action. Undecided actions fall back to `admin` (except admin).
fn check<'r>(rows: impl Rules<'r>, action: Action) -> bool {
    match resolve_action(rows.clone(), action) {
        Decision::Allow => true,
        Decision::Deny => false,
        Decision::Undecided => {
            action != Action::Admin && resolve_action(rows, Action::Admin) == Decision::Allow
        }
    }
}

/// Do the rules say no, rather than nothing? As in [`check`], what they say
/// about `admin` counts where they do not mention the action.
fn refuses<'r>(rows: impl Rules<'r>, action: Action) -> bool {
    match resolve_action(rows.clone(), action) {
        Decision::Allow => false,
        Decision::Deny => true,
        Decision::Undecided => resolve_action(rows, Action::Admin) == Decision::Deny,
    }
}

fn set_of(may: impl Fn(Action) -> bool) -> PermSet {
    PermSet {
        read: may(Action::Read),
        write_meta: may(Action::WriteMeta),
        write_file: may(Action::WriteFile),
        transcode: may(Action::Transcode),
        manage: may(Action::Manage),
        admin: may(Action::Admin),
    }
}

/// The resolved set across all actions (§8.8).
fn effective<'r>(rows: impl Rules<'r>) -> PermSet {
    set_of(|a| check(rows.clone(), a))
}

/// The condition for the rules `p` of a user and their groups, and its values.
fn principals(user: i64, groups: &[i64]) -> (String, Vec<Value>) {
    let mut sql = String::from("(p.principal_type='user' AND p.principal_id=?)");
    if !groups.is_empty() {
        sql.push_str(&format!(
            " OR (p.principal_type='group' AND p.principal_id IN ({}))",
            placeholders(groups.len())
        ));
    }
    let ids = std::iter::once(&user).chain(groups);
    (sql, ids.map(|id| Value::Integer(*id)).collect())
}

/// Does the subject have `admin` anywhere: a grant not denied in the same place?
pub fn admin_somewhere(c: &Connection, user: i64, groups: &[i64]) -> Result<bool> {
    let (principal, args) = principals(user, groups);
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM permissions p WHERE ({principal}) AND p.can_admin
                        GROUP BY p.resource_type, p.resource_id
                        HAVING COUNT(CASE WHEN p.is_deny THEN 1 END) = 0)"
    );
    Ok(c.query_row(&sql, params_from_iter(args), |r| r.get(0))?)
}

/// An item whose rules are to change.
#[derive(Clone, Copy)]
pub struct At<'a> {
    pub path: &'a str,
    /// [`FileInfo::real`], as far as it is known.
    pub real: Option<&'a str>,
    /// [`FileInfo::via`], likewise.
    pub via: &'a [String],
}

/// A user's permission rules for one storage, loaded with ONE query (§6.3.5)
/// and then decided in memory — cheap enough to check every search hit.
pub struct Resolver {
    rows: Vec<Row>,
}

impl Resolver {
    /// Rules for the subject's principals on system, the storage, and every
    /// remembered item of that storage.
    pub fn load(c: &Connection, user: i64, groups: &[i64], storage_id: i64) -> Result<Self> {
        let (principal, mut args) = principals(user, groups);
        args.insert(0, Value::Integer(storage_id));
        args.push(Value::Integer(storage_id));
        let sql = format!(
            "SELECT p.resource_type, COALESCE(f.path, ''),
                    p.can_read, p.can_write_meta, p.can_write_file, p.can_manage, p.can_admin, p.is_deny,
                    p.can_transcode
             FROM permissions p
             LEFT JOIN files f ON p.resource_type='file' AND f.id=p.resource_id AND f.storage_id=?
             WHERE ({principal})
               AND ( p.resource_type='system'
                  OR (p.resource_type='storage' AND p.resource_id=?)
                  OR (p.resource_type='file' AND f.id IS NOT NULL) )"
        );
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(args), |r| {
            let rt: String = r.get(0)?;
            Ok(Row {
                resource_type: ResourceType::parse(&rt).unwrap_or(ResourceType::System),
                path: r.get(1)?,
                grant: PermSet {
                    read: r.get(2)?,
                    write_meta: r.get(3)?,
                    write_file: r.get(4)?,
                    manage: r.get(5)?,
                    admin: r.get(6)?,
                    transcode: r.get(8)?,
                },
                is_deny: r.get(7)?,
            })
        })?;
        Ok(Resolver {
            rows: rows.collect::<rusqlite::Result<_>>()?,
        })
    }

    /// Without what `admin` grants; what it denies still counts.
    pub fn without_admin(mut self) -> Self {
        for r in self.rows.iter_mut().filter(|r| !r.is_deny) {
            r.grant.admin = false;
        }
        self
    }

    /// Does a rule apply to `target`? A rule on a folder (path ending in `/`,
    /// or `""` for the storage's root) covers everything below it; a rule on a
    /// file covers only that file — a rule on `a.txt` must not leak onto
    /// `a.txt.bak`.
    fn applies(row: &Row, target: &str) -> bool {
        match row.resource_type {
            ResourceType::File => {
                let folder = row.path.is_empty() || row.path.ends_with('/');
                row.path == target || (folder && target.starts_with(&row.path))
            }
            _ => true,
        }
    }

    /// The few of the subject's rules that apply to `target`.
    fn rows_for(&self, target: &str) -> Vec<&Row> {
        let rows = self.rows.iter();
        rows.filter(|r| Self::applies(r, target)).collect()
    }

    pub fn check(&self, target: &str, action: Action) -> bool {
        check(self.rows_for(target).into_iter(), action)
    }

    pub fn effective(&self, target: &str) -> PermSet {
        effective(self.rows_for(target).into_iter())
    }

    /// Would handing `set` on `target` to somebody give them nothing the
    /// subject lacks? `admin` stands for every action (see [`check`]), and a
    /// right on a folder reaches the places in it where the subject's own end.
    /// If a symlink leads to the target, only what is refused where it really
    /// is counts there, and where the links on the way are, as in
    /// [`check_item`](Self::check_item).
    fn may_hand_out(&self, target: At, set: &PermSet) -> bool {
        let given = |a: &Action| set.admin || set.has(*a);
        let covers = |path: &str| {
            let mine = self.effective(path);
            Action::ALL.into_iter().filter(given).all(|a| mine.has(a))
        };
        let open = |path: &str| {
            let there = self.rows_for(path);
            let mut given = Action::ALL.into_iter().filter(given);
            !given.any(|a| refuses(there.iter().copied(), a))
        };
        self.throughout(target.path, covers)
            && target.real.is_none_or(|r| self.throughout(r, open))
            && target.via.iter().all(|v| open(v))
    }

    /// Does `ok` hold for `target` and, in a folder, wherever a rule of the
    /// subject changes something?
    pub fn throughout(&self, target: &str, ok: impl Fn(&str) -> bool) -> bool {
        let folder = target.is_empty() || target.ends_with('/');
        let inside = |r: &&Row| {
            folder && r.resource_type == ResourceType::File && r.path.starts_with(target)
        };
        ok(target) && self.rows.iter().filter(inside).all(|r| ok(&r.path))
    }

    /// [`is_system_admin`], from the rules that are here.
    pub fn system_admin(&self) -> bool {
        let system = |r: &&Row| r.resource_type == ResourceType::System;
        check(self.rows.iter().filter(system), Action::Admin)
    }

    /// May the subject take the rule `p` off the item `at`? Lifting a deny
    /// hands the denied actions back, so it is limited like a grant (§6.3.1):
    /// nobody but a system admin may lift one that restricts themselves. And a
    /// system admin may do so even where a rule denies them `admin`.
    pub fn may_drop(&self, p: &Permission, at: At) -> bool {
        self.system_admin()
            || self.check(at.path, Action::Admin) && (!p.is_deny || self.may_hand_out(at, &p.grant))
    }

    /// May the subject take the rule `p` from one item to another? As if they
    /// revoked it there and granted it here (see [`revoke`] and [`grant`]).
    pub fn may_move(&self, p: &Permission, from: At, to: At) -> bool {
        let new = self.effective(to.path);
        let covered = p.is_deny
            || new.covers(&p.grant) && (self.may_hand_out(to, &p.grant) || self.system_admin());
        self.may_drop(p, from) && new.admin && covered
    }

    /// Does the way to something readable lead through folder `dir` (`""` =
    /// the storage root)? A right on `A/B/` alone would be useless if its
    /// owner could not find `A/` in the first place.
    pub fn leads_to_readable(&self, dir: &str) -> bool {
        if !(dir.is_empty() || dir.ends_with('/')) {
            return false;
        }
        self.rows.iter().any(|r| {
            r.resource_type == ResourceType::File
                && !r.is_deny
                && (r.grant.read || r.grant.admin)
                && r.path.len() > dir.len()
                && r.path.starts_with(dir)
                && self.check(&r.path, Action::Read)
        })
    }

    /// May the subject know that `target` exists? True for what they can read
    /// and for the folders on the way there.
    pub fn can_see(&self, target: &str) -> bool {
        self.check(target, Action::Read) || self.leads_to_readable(target)
    }

    /// [`check`](Self::check) for an item on disk: a symlink opens nothing
    /// that is refused where it leads, or where another link on the way is. If
    /// the rules there say nothing, those for the link decide, so that links
    /// can share a selection.
    pub fn check_item(&self, fi: &FileInfo, action: Action) -> bool {
        let refused = |real: &str| refuses(self.rows_for(real).into_iter(), action);
        self.check(&fi.path, action) && !fi.real_places().any(refused)
    }

    /// [`check`](Self::check) for a path that the subject names. Anywhere but
    /// at the storage's root, which is always there, every action takes `read`
    /// as well: whether there is something at a path is not to be learned
    /// without it.
    pub fn check_named(&self, target: &str, action: Action) -> bool {
        self.check(target, action) && (target.is_empty() || self.check(target, Action::Read))
    }

    /// [`check_named`](Self::check_named) for an item on disk.
    pub fn check_named_item(&self, fi: &FileInfo, action: Action) -> bool {
        self.check_item(fi, action) && (fi.path.is_empty() || self.check_item(fi, Action::Read))
    }

    /// [`can_see`](Self::can_see) for an item on disk.
    pub fn can_see_item(&self, fi: &FileInfo) -> bool {
        let hidden = |real: &str| {
            refuses(self.rows_for(real).into_iter(), Action::Read) && !self.leads_to_readable(real)
        };
        self.can_see(&fi.path) && !fi.real_places().any(hidden)
    }

    /// [`effective`](Self::effective) for an item on disk.
    pub fn effective_item(&self, fi: &FileInfo) -> PermSet {
        fi.real_places()
            .fold(self.effective(&fi.path), |set, real| {
                let there = self.rows_for(real);
                set.and(&set_of(|a| !refuses(there.iter().copied(), a)))
            })
    }
}

pub fn resolve(
    c: &Connection,
    user: i64,
    groups: &[i64],
    storage_id: i64,
    target: &str,
    action: Action,
) -> Result<bool> {
    Ok(Resolver::load(c, user, groups, storage_id)?.check(target, action))
}

// ── administration ───────────────────────────────────────────────────────────

fn insert(c: &Connection, p: &Permission) -> Result<i64> {
    Ok(c.insert(
        "INSERT INTO permissions(principal_type, principal_id, resource_type, resource_id,
            can_read, can_write_meta, can_write_file, can_manage, can_admin, is_deny, can_transcode)
         VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        params![
            p.principal_type.as_str(),
            p.principal_id,
            p.resource_type.as_str(),
            p.resource_id,
            p.grant.read,
            p.grant.write_meta,
            p.grant.write_file,
            p.grant.manage,
            p.grant.admin,
            p.is_deny,
            p.grant.transcode
        ],
    )?)
}

/// Inserts with NO authorization check — bootstrap/seed only.
pub fn grant_raw(c: &Connection, p: &Permission) -> Result<i64> {
    insert(c, p)
}

/// (storage id, path) used to resolve permissions for a permission's resource.
pub fn resource_context(c: &Connection, p: &Permission) -> Result<(i64, String)> {
    let bad = || Error::invalid("invalid resource");
    match p.resource_type {
        ResourceType::System => Ok((0, String::new())),
        ResourceType::Storage => {
            let id = p.resource_id.ok_or_else(bad)?;
            c.query_row("SELECT id FROM storage_providers WHERE id=?", [id], |_| {
                Ok(())
            })
            .optional()?
            .ok_or_else(bad)?;
            Ok((id, String::new()))
        }
        ResourceType::File => {
            let id = p.resource_id.ok_or_else(bad)?;
            c.query_row("SELECT storage_id, path FROM files WHERE id=?", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?
            .ok_or_else(bad)
        }
    }
}

/// The item at `path`, to which a rule belongs, as it was `found` on disk
/// before the transaction. If it has moved since, that says nothing about it.
fn as_found<'a>(path: &'a str, found: Option<At<'a>>) -> Result<At<'a>> {
    match found {
        None => Ok(At {
            path,
            real: None,
            via: &[],
        }),
        Some(at) if at.path == path => Ok(at),
        Some(_) => Err(Error::NotFound),
    }
}

/// Inserts a permission on behalf of `granter`, enforcing anti-escalation
/// (§6.3.1, §6.4): the granter needs `admin` on the target, and a grant (not a
/// deny) may not exceed the granter's own effective permissions, there or (but
/// for a system admin) further down or where a symlink leads: for that an item
/// has to be looked up and `found` before.
pub fn grant(
    c: &Connection,
    granter: i64,
    granter_groups: &[i64],
    p: &Permission,
    found: Option<At>,
) -> Result<i64> {
    if p.resource_type == ResourceType::System && p.resource_id.is_some() {
        return Err(Error::invalid("invalid resource"));
    }
    let (sid, path) = resource_context(c, p)?;
    let at = as_found(&path, found)?;
    let rules = Resolver::load(c, granter, granter_groups, sid)?;
    let mine = rules.effective(&path);
    if !mine.admin {
        return Err(Error::forbidden());
    }
    let within = mine.covers(&p.grant)
        && (rules.may_hand_out(at, &p.grant)
            || resolve(c, granter, granter_groups, 0, "", Action::Admin)?);
    if !p.is_deny && !within {
        return Err(Error::Forbidden(
            "cannot grant permissions beyond your own".into(),
        ));
    }
    let id = insert(c, p)?;
    if p.is_deny && p.grant.admin && p.resource_type == ResourceType::System {
        ensure_admin_remains(c)?;
    }
    Ok(id)
}

/// Looks up the resource a permission row targets, for authorizing revocation.
pub fn permission_target(c: &Connection, id: i64) -> Result<Permission> {
    Ok(c.query_row(
        "SELECT id, principal_type, principal_id, resource_type, resource_id,
                can_read, can_write_meta, can_write_file, can_manage, can_admin, is_deny, can_transcode
         FROM permissions WHERE id=?",
        [id],
        perm_from_row,
    )?)
}

/// Revokes a permission. The revoker needs `admin` on the row's resource or on
/// the system, and for a deny a bit more (see [`Resolver::may_drop`]); `found`
/// is as for [`grant`].
pub fn revoke(
    c: &Connection,
    revoker: i64,
    groups: &[i64],
    id: i64,
    found: Option<At>,
) -> Result<Permission> {
    let p = permission_target(c, id)?;
    let (sid, path) = resource_context(c, &p).unwrap_or((0, String::new()));
    let at = as_found(&path, found)?;
    let rules = Resolver::load(c, revoker, groups, sid)?;
    if !rules.may_drop(&p, at) {
        return Err(match rules.check(&path, Action::Admin) {
            true => {
                Error::Forbidden("cannot lift a restriction beyond your own permissions".into())
            }
            false => Error::forbidden(),
        });
    }
    c.execute("DELETE FROM permissions WHERE id=?", [id])?;
    ensure_admin_remains(c)?;
    Ok(p)
}

/// Does `uid` have `admin` for the whole system, directly or through a group?
pub fn is_system_admin(c: &Connection, uid: i64) -> Result<bool> {
    let groups = crate::auth::user_group_ids(c, uid)?;
    resolve(c, uid, &groups, 0, "", Action::Admin)
}

/// The active system administrators.
pub fn system_admins(c: &Connection) -> Result<Vec<i64>> {
    let users: Vec<i64> = {
        let mut st = c.prepare(
            "SELECT u.id FROM users u WHERE u.is_active AND EXISTS (
               SELECT 1 FROM permissions p WHERE p.resource_type='system' AND p.can_admin AND NOT p.is_deny
                 AND ((p.principal_type='user' AND p.principal_id=u.id)
                   OR (p.principal_type='group' AND p.principal_id IN
                        (SELECT group_id FROM user_groups WHERE user_id=u.id))))",
        )?;
        let rows = st.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut admins = Vec::new();
    for u in users {
        if is_system_admin(c, u)? {
            admins.push(u);
        }
    }
    Ok(admins)
}

/// Fails (so the caller's transaction rolls back) when no active account
/// would be left with system `admin`: nobody could undo that from the UI.
/// Where it takes a passkey, only those who have one count. Call it after every
/// change that can take the right, or the passkey, away.
pub fn ensure_admin_remains(c: &Connection) -> Result<()> {
    let by_passkey = policy::in_force(c)?;
    for u in system_admins(c)? {
        if !by_passkey || policy::has_passkey(c, u)? {
            return Ok(());
        }
    }
    Err(Error::conflict(if by_passkey {
        "at least one active system administrator with a passkey must remain"
    } else {
        "at least one active system administrator must remain"
    }))
}

fn perm_from_row(r: &crate::db::Row) -> rusqlite::Result<Permission> {
    let pt: String = r.get(1)?;
    let rt: String = r.get(3)?;
    Ok(Permission {
        id: r.get(0)?,
        principal_type: PrincipalType::parse(&pt).unwrap_or(PrincipalType::User),
        principal_id: r.get(2)?,
        resource_type: ResourceType::parse(&rt).unwrap_or(ResourceType::System),
        resource_id: r.get(4)?,
        grant: PermSet {
            read: r.get(5)?,
            write_meta: r.get(6)?,
            write_file: r.get(7)?,
            manage: r.get(8)?,
            admin: r.get(9)?,
            transcode: r.get("can_transcode")?,
        },
        is_deny: r.get(10)?,
    })
}

/// The rules on any of the files `ids`, with whom and what they are for.
pub fn list_files(c: &Connection, ids: &[i64]) -> Result<Vec<Permission>> {
    let mut st = c.prepare(
        "SELECT id, principal_type, principal_id, resource_type, resource_id,
                can_read, can_write_meta, can_write_file, can_manage, can_admin, is_deny, can_transcode
         FROM permissions WHERE resource_type='file' AND resource_id IN (SELECT value FROM json_each(?))",
    )?;
    let rows = st.query_map([crate::catalog::id_list(ids)], perm_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The names of the users and groups that `rules` are about.
pub fn principal_names(
    c: &Connection,
    rules: &[Permission],
) -> Result<HashMap<(PrincipalType, i64), String>> {
    let ids: Vec<i64> = rules.iter().map(|p| p.principal_id).collect();
    let ids = crate::catalog::id_list(&ids);
    let mut st = c.prepare(
        "SELECT TRUE, id, username FROM users WHERE id IN (SELECT value FROM json_each(?))
         UNION ALL SELECT FALSE, id, name FROM groups WHERE id IN (SELECT value FROM json_each(?))",
    )?;
    let rows = st.query_map([&ids, &ids], |r| {
        let kind = match r.get(0)? {
            true => PrincipalType::User,
            false => PrincipalType::Group,
        };
        Ok(((kind, r.get(1)?), r.get(2)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Permission rows on one resource.
pub fn list_resource(
    c: &Connection,
    rt: ResourceType,
    resource_id: Option<i64>,
) -> Result<Vec<Permission>> {
    let mut st = c.prepare(
        "SELECT id, principal_type, principal_id, resource_type, resource_id,
                can_read, can_write_meta, can_write_file, can_manage, can_admin, is_deny, can_transcode
         FROM permissions WHERE resource_type=? AND resource_id IS NOT DISTINCT FROM ? ORDER BY id",
    )?;
    let rows = st.query_map(params![rt.as_str(), resource_id], perm_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Every permission row (optionally one resource) with readable labels.
pub fn list_views(
    c: &Connection,
    rt: Option<ResourceType>,
    resource_id: Option<i64>,
) -> Result<Vec<filetag_shared::PermissionView>> {
    let mut st = c.prepare(
        "SELECT p.id, p.principal_type, p.principal_id, p.resource_type, p.resource_id,
                p.can_read, p.can_write_meta, p.can_write_file, p.can_manage, p.can_admin, p.is_deny,
                CASE p.principal_type WHEN 'user' THEN u.username ELSE g.name END,
                CASE p.resource_type
                  WHEN 'system' THEN '系統'
                  WHEN 'storage' THEN s.name
                  ELSE fs.name || ':' || CASE f.path WHEN '' THEN '/' ELSE f.path END END,
                p.can_transcode AS can_transcode
         FROM permissions p
         LEFT JOIN users u ON p.principal_type='user' AND u.id=p.principal_id
         LEFT JOIN groups g ON p.principal_type='group' AND g.id=p.principal_id
         LEFT JOIN storage_providers s ON p.resource_type='storage' AND s.id=p.resource_id
         LEFT JOIN files f ON p.resource_type='file' AND f.id=p.resource_id
         LEFT JOIN storage_providers fs ON fs.id=f.storage_id
         WHERE (p.resource_type=?1 OR ?1 IS NULL) AND (p.resource_id=?2 OR ?2 IS NULL)
         ORDER BY p.resource_type, p.resource_id, p.id",
    )?;
    let rows = st.query_map(params![rt.map(|r| r.as_str()), resource_id], |r| {
        Ok(filetag_shared::PermissionView {
            permission: perm_from_row(r)?,
            principal_name: r
                .get::<_, Option<String>>(11)?
                .unwrap_or_else(|| "（已刪除）".into()),
            resource_label: r
                .get::<_, Option<String>>(12)?
                .unwrap_or_else(|| "（已刪除）".into()),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;

    fn g(rt: ResourceType, path: &str, s: PermSet) -> Row {
        Row {
            resource_type: rt,
            path: path.into(),
            grant: s,
            is_deny: false,
        }
    }
    fn d(rt: ResourceType, path: &str, s: PermSet) -> Row {
        Row {
            resource_type: rt,
            path: path.into(),
            grant: s,
            is_deny: true,
        }
    }
    const READ: PermSet = PermSet {
        read: true,
        write_meta: false,
        write_file: false,
        transcode: false,
        manage: false,
        admin: false,
    };
    const ADMIN: PermSet = PermSet {
        read: false,
        write_meta: false,
        write_file: false,
        transcode: false,
        manage: false,
        admin: true,
    };

    #[test]
    fn default_deny() {
        assert!(!check([].iter(), Action::Read));
    }

    #[test]
    fn system_grant_only_that_action() {
        let rows = [g(ResourceType::System, "", READ)];
        assert!(check(rows.iter(), Action::Read));
        assert!(!check(rows.iter(), Action::WriteFile));
    }

    #[test]
    fn specific_deny_beats_broader_grant() {
        let rows = [
            g(ResourceType::Storage, "", READ),
            d(ResourceType::File, "a/b/", READ),
        ];
        assert!(!check(rows.iter(), Action::Read));
    }

    #[test]
    fn same_level_deny_wins() {
        let rows = [
            g(ResourceType::File, "a/b/", READ),
            d(ResourceType::File, "a/b/", READ),
        ];
        assert!(!check(rows.iter(), Action::Read));
    }

    #[test]
    fn more_specific_grant_beats_broader_deny() {
        let rows = [
            d(ResourceType::File, "a/", READ),
            g(ResourceType::File, "a/b/", READ),
        ];
        assert!(check(rows.iter(), Action::Read));
    }

    #[test]
    fn admin_fallback_and_explicit_deny() {
        let rows = [g(ResourceType::System, "", ADMIN)];
        for a in Action::ALL {
            assert!(check(rows.iter(), a));
        }
        let rows = [
            g(ResourceType::Storage, "", ADMIN),
            d(
                ResourceType::File,
                "a/",
                PermSet {
                    manage: true,
                    ..Default::default()
                },
            ),
        ];
        assert!(!check(rows.iter(), Action::Manage));
        assert!(check(rows.iter(), Action::Read));
        let rows = [g(ResourceType::System, "", READ)];
        assert!(!check(rows.iter(), Action::Admin));
    }

    #[test]
    fn a_named_path_takes_read_but_for_the_root() {
        let manage = PermSet {
            manage: true,
            ..Default::default()
        };
        let rules = Resolver {
            rows: vec![
                g(ResourceType::Storage, "", manage),
                g(ResourceType::File, "a/", READ),
            ],
        };
        assert!(rules.check("b/", Action::Manage));
        assert!(!rules.check_named("b/", Action::Manage));
        assert!(rules.check_named("a/x", Action::Manage));
        assert!(rules.check_named("", Action::Manage));
        assert!(!rules.check_named("", Action::WriteMeta));
    }

    /// Every place that symlinks lead through counts, as far as it refuses.
    #[test]
    fn a_refusal_on_the_way_through_links_counts() {
        let item = |real: &str, via: &[&str]| FileInfo {
            path: "Public/l1/l2/".into(),
            is_dir: true,
            size: 0,
            modified: None,
            real: Some(real.into()),
            via: via.iter().map(|v| v.to_string()).collect(),
        };
        let rules = Resolver {
            rows: vec![
                g(ResourceType::File, "Public/", ADMIN),
                d(ResourceType::File, "Mid/", READ),
                g(ResourceType::File, "Mid/open/", READ),
            ],
        };
        let at = item("Archive/", &[]);
        assert!(rules.check_item(&at, Action::Read) && rules.can_see_item(&at));
        assert!(rules.effective_item(&at).read);
        for refused in [item("Archive/", &["Mid/l2/"]), item("Mid/x/", &[])] {
            assert!(!rules.check_item(&refused, Action::Read));
            assert!(!rules.can_see_item(&refused));
            let set = rules.effective_item(&refused);
            assert!(!set.read && set.manage);
            assert!(rules.check_item(&refused, Action::Manage));
        }
        // A closer rule decides there, as anywhere.
        let open = item("Archive/", &["Mid/open/l2/"]);
        assert!(rules.check_item(&open, Action::Read));
        let hand_out = |via: &[String]| {
            let (path, real) = ("Public/l1/l2/", Some("Archive/"));
            rules.may_hand_out(At { path, real, via }, &READ)
        };
        assert!(hand_out(&[]) && hand_out(&open.via));
        assert!(!hand_out(&["Mid/l2/".to_string()]));
    }

    fn seed(c: &Connection) {
        c.execute_batch(
            "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
             INSERT INTO files(id,storage_id,path,is_dir) VALUES (10,1,'a/',TRUE),(11,1,'a/b/',TRUE),(12,1,'ab/',TRUE);",
        )
        .unwrap();
    }

    #[test]
    fn chain_query_matches_prefix_with_slash() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            seed(c);
            grant_raw(
                c,
                &Permission {
                    id: 0,
                    principal_type: PrincipalType::User,
                    principal_id: 7,
                    resource_type: ResourceType::File,
                    resource_id: Some(10),
                    grant: READ,
                    is_deny: false,
                },
            )?;
            assert!(resolve(c, 7, &[], 1, "a/b/c.txt", Action::Read)?);
            // "ab/" must not inherit from "a/"
            assert!(!resolve(c, 7, &[], 1, "ab/x", Action::Read)?);
            // a LIKE wildcard in the target must not widen the match
            assert!(!resolve(c, 7, &[], 1, "%", Action::Read)?);
            // a rule on a FILE covers only that file, not same-prefix names
            c.execute(
                "INSERT INTO files(id,storage_id,path,is_dir) VALUES (20,1,'a.txt',FALSE)",
                [],
            )?;
            grant_raw(
                c,
                &Permission {
                    id: 0,
                    principal_type: PrincipalType::User,
                    principal_id: 8,
                    resource_type: ResourceType::File,
                    resource_id: Some(20),
                    grant: READ,
                    is_deny: false,
                },
            )?;
            assert!(resolve(c, 8, &[], 1, "a.txt", Action::Read)?);
            assert!(!resolve(c, 8, &[], 1, "a.txt.bak", Action::Read)?);
            assert!(!resolve(c, 8, &[], 1, "a.txt/x", Action::Read)?);
            let r = Resolver::load(c, 7, &[], 1)?;
            assert!(r.check("a/b/c.txt", Action::Read) && !r.check("ab/x", Action::Read));
            // other storage
            assert!(!resolve(c, 7, &[], 2, "a/b/", Action::Read)?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn group_membership_counts() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            seed(c);
            grant_raw(
                c,
                &Permission {
                    id: 0,
                    principal_type: PrincipalType::Group,
                    principal_id: 3,
                    resource_type: ResourceType::Storage,
                    resource_id: Some(1),
                    grant: READ,
                    is_deny: false,
                },
            )?;
            assert!(resolve(c, 7, &[3], 1, "a/", Action::Read)?);
            assert!(!resolve(c, 7, &[4], 1, "a/", Action::Read)?);
            Ok(())
        })
        .unwrap();
    }

    fn p(
        principal: i64,
        rt: ResourceType,
        rid: Option<i64>,
        grant: PermSet,
        deny: bool,
    ) -> Permission {
        Permission {
            id: 0,
            principal_type: PrincipalType::User,
            principal_id: principal,
            resource_type: rt,
            resource_id: rid,
            grant,
            is_deny: deny,
        }
    }

    #[test]
    fn grant_requires_admin_and_no_overgrant() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            seed(c);
            grant_raw(
                c,
                &p(
                    10,
                    ResourceType::Storage,
                    Some(1),
                    PermSet {
                        manage: true,
                        ..Default::default()
                    },
                    false,
                ),
            )?;
            let r = grant(
                c,
                10,
                &[],
                &p(20, ResourceType::Storage, Some(1), READ, false),
                None,
            );
            assert!(matches!(r, Err(Error::Forbidden(_))));

            grant_raw(c, &p(11, ResourceType::Storage, Some(1), ADMIN, false))?;
            grant_raw(
                c,
                &p(
                    11,
                    ResourceType::Storage,
                    Some(1),
                    PermSet {
                        write_file: true,
                        ..Default::default()
                    },
                    true,
                ),
            )?;
            let over = grant(
                c,
                11,
                &[],
                &p(
                    20,
                    ResourceType::Storage,
                    Some(1),
                    PermSet {
                        write_file: true,
                        ..Default::default()
                    },
                    false,
                ),
                None,
            );
            assert!(matches!(over, Err(Error::Forbidden(m)) if m.contains("beyond")));
            assert!(
                grant(
                    c,
                    11,
                    &[],
                    &p(20, ResourceType::Storage, Some(1), READ, false),
                    None
                )? > 0
            );
            // a missing resource is a bad request, not a silent success
            assert!(matches!(
                grant(
                    c,
                    11,
                    &[],
                    &p(20, ResourceType::Storage, Some(99), READ, false),
                    None
                ),
                Err(Error::Invalid(_))
            ));
            Ok(())
        })
        .unwrap();
    }

    /// The root folder's path is `""`, without the slash other folders end in;
    /// a rule on it covers the whole storage all the same.
    #[test]
    fn a_rule_on_the_root_folder_covers_everything() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            seed(c);
            let root = "INSERT INTO files(id,storage_id,path,is_dir) VALUES (13,1,'',TRUE)";
            c.execute(root, [])?;
            let read = |path: &str| resolve(c, 7, &[], 1, path, Action::Read);
            grant_raw(c, &p(7, ResourceType::Storage, Some(1), READ, false))?;
            assert!(read("a/b/c.txt")?);
            grant_raw(c, &p(7, ResourceType::File, Some(13), READ, true))?;
            for path in ["", "a/", "a/b/c.txt", "z.txt"] {
                assert!(!read(path)?, "{path:?}");
            }
            // and what is nearer still wins
            grant_raw(c, &p(7, ResourceType::File, Some(11), READ, false))?;
            assert!(read("a/b/c.txt")?);
            assert!(!read("a/")?);
            Ok(())
        })
        .unwrap();
    }

    /// `admin` gives every right that nothing denies, and a right on a folder
    /// covers what is below it: neither may lead past the granter's own.
    #[test]
    fn a_grant_ends_where_the_granters_rights_do() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            seed(c);
            let storage = |who, grant, deny| p(who, ResourceType::Storage, Some(1), grant, deny);
            let file = |who, id, grant, deny| p(who, ResourceType::File, Some(id), grant, deny);
            let beyond = |r| matches!(r, Err(Error::Forbidden(m)) if m.contains("beyond"));
            grant_raw(c, &storage(10, ADMIN, false))?;
            grant_raw(c, &file(10, 11, READ, true))?; // a/b/
            for over in [
                storage(20, ADMIN, false),
                storage(20, READ, false),
                file(20, 10, READ, false),
                file(20, 11, ADMIN, false),
            ] {
                assert!(beyond(grant(c, 10, &[], &over, None)), "{over:?}");
            }
            for fine in [
                storage(20, READ, true),
                file(20, 12, ADMIN, false),
                file(20, 12, READ, false),
                storage(
                    20,
                    PermSet {
                        manage: true,
                        ..Default::default()
                    },
                    false,
                ),
            ] {
                assert!(grant(c, 10, &[], &fine, None).is_ok(), "{fine:?}");
            }
            // lifting a deny is limited in the same way
            let deny = grant_raw(c, &storage(20, READ, true))?;
            assert!(matches!(
                revoke(c, 10, &[], deny, None),
                Err(Error::Forbidden(_))
            ));

            // not so a system admin, who can lift the deny anyway
            grant_raw(c, &p(1, ResourceType::System, None, ADMIN, false))?;
            grant_raw(c, &file(1, 11, READ, true))?;
            assert!(grant(c, 1, &[], &storage(21, ADMIN, false), None).is_ok());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn revoking_requires_admin_and_no_lifting_beyond_ones_own() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            seed(c);
            let storage = |who, grant, deny| p(who, ResourceType::Storage, Some(1), grant, deny);
            grant_raw(c, &p(1, ResourceType::System, None, ADMIN, false))?;
            let root = "INSERT INTO users(id,username,email,password_hash) VALUES (1,'root','','')";
            c.execute(root, [])?;
            grant_raw(c, &storage(10, ADMIN, false))?;
            grant_raw(c, &storage(11, READ, false))?;
            let given = grant_raw(c, &storage(20, READ, false))?;
            let denied = grant_raw(c, &p(10, ResourceType::File, Some(10), READ, true))?;
            let forbidden = |r| matches!(r, Err(Error::Forbidden(_)));
            assert!(forbidden(revoke(c, 11, &[], given, None)), "a reader");
            assert!(
                forbidden(revoke(c, 10, &[], denied, None)),
                "their own deny"
            );
            assert_eq!(revoke(c, 10, &[], given, None)?.principal_id, 20);
            assert_eq!(revoke(c, 1, &[], denied, None)?.principal_id, 10);
            // Whoever administers only this place can deny a system admin
            // `admin` there, but not keep them from taking that back.
            let own = grant(c, 10, &[], &storage(1, ADMIN, true), None)?;
            assert!(!resolve(c, 1, &[], 1, "a/", Action::Admin)?);
            assert_eq!(revoke(c, 1, &[], own, None)?.principal_id, 1);
            assert!(resolve(c, 1, &[], 1, "a/", Action::Admin)?);
            // Those denied it on the system itself are no system admins.
            grant_raw(c, &p(2, ResourceType::System, None, ADMIN, false))?;
            grant_raw(c, &p(2, ResourceType::System, None, ADMIN, true))?;
            let given = grant_raw(c, &storage(20, READ, false))?;
            assert!(forbidden(revoke(c, 2, &[], given, None)));
            Ok(())
        })
        .unwrap();
    }
}
