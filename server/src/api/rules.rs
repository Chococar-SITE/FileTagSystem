//! Rules that tag items by their names (§5.13). They take system `manage`, like
//! the rest of the vocabulary, and the right to tag at the place they are for.

use super::error::ApiResult;
use super::extract::{Json, Principal};
use super::AppState;
use crate::audit;
use crate::auth::Claims;
use crate::db::Connection;
use crate::error::{Error, Result};
use crate::models::Action;
use crate::tags::{self, Rule, RuleRun};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use filetag_shared::{CountResponse, RulePreview, TagRule, TagRuleInput};
use serde_json::json;

/// The place is not to be named to those who may not know of it.
fn visible(c: &Connection, p: &Principal, rule: &TagRuleInput) -> Result<bool> {
    match rule.storage_id {
        Some(sid) => Ok(p.rules(c, sid)?.can_see(&rule.folder)),
        None => Ok(true),
    }
}

fn get_visible(c: &Connection, p: &Principal, id: i64) -> Result<Rule> {
    let rule = tags::get_rule(c, id)?;
    match visible(c, p, &rule.input)? {
        true => Ok(rule),
        false => Err(Error::NotFound),
    }
}

/// What the caller sent, if they may have such a rule.
async fn checked(state: &AppState, p: &Principal, input: &TagRuleInput) -> ApiResult<TagRuleInput> {
    p.require_system(state, Action::Manage).await?;
    let mut rule = tags::checked_rule(input)?;
    if let Some(sid) = rule.storage_id {
        // `read` first: what is there is not to be learned without it.
        state.stat_for(p, sid, &rule.folder, Action::Read).await?;
        let at = state
            .stat_for(p, sid, &rule.folder, Action::WriteMeta)
            .await?;
        if !at.is_dir && !at.path.is_empty() {
            return Err(Error::invalid("this is not a folder").into());
        }
        rule.folder = at.path;
    }
    Ok(rule)
}

pub async fn list(
    State(state): State<AppState>,
    p: Principal,
) -> ApiResult<axum::Json<Vec<TagRule>>> {
    p.require_system(&state, Action::Manage).await?;
    let require_2fa = state.cfg.require_admin_2fa;
    let rules = state
        .db
        .read(move |c| {
            let mut rules = Vec::new();
            for rule in tags::list_rules(c)? {
                if visible(c, &p, &rule.input)? {
                    rules.push(rule);
                }
            }
            tags::describe_rules(c, rules, require_2fa)
        })
        .await?;
    Ok(axum::Json(rules))
}

/// The caller as they are by now, if still signed in and allowed to manage the
/// vocabulary. Going through everything known takes a while, after waiting for
/// its turn: asked for every portion, as a ZIP download asks every few seconds
/// (§9.10).
fn still(c: &Connection, claims: &Claims, require_2fa: bool) -> Result<Principal> {
    let p = Principal::signed_in(c, claims, require_2fa)?;
    match p.rules(c, 0)?.check("", Action::Manage) {
        true => Ok(p),
        false => Err(Error::forbidden()),
    }
}

pub async fn preview(
    State(state): State<AppState>,
    p: Principal,
    claims: Claims,
    Json(input): Json<TagRuleInput>,
) -> ApiResult<axum::Json<RulePreview>> {
    let rule = checked(&state, &p, &input).await?;
    let require_2fa = state.cfg.require_admin_2fa;
    let _slot = state.rule_slot.acquire().await;
    let (mut at, mut sum) = (None, RulePreview::default());
    loop {
        let (claims, rule) = (claims.clone(), rule.clone());
        (at, sum) = state
            .db
            .read(move |c| {
                let p = still(c, &claims, require_2fa)?;
                Ok((tags::preview_rule(c, &p, &rule, at, &mut sum)?, sum))
            })
            .await?;
        if at.is_none() {
            return Ok(axum::Json(sum));
        }
    }
}

/// What the audit log says about a rule.
fn log(c: &Connection, uid: i64, action: &str, rule: Rule, require_2fa: bool) -> Result<TagRule> {
    let rule = tags::describe_rules(c, vec![rule], require_2fa)?.pop();
    let rule = rule.ok_or(Error::NotFound)?;
    let mut detail = json!(rule.rule);
    detail["storage"] = json!(rule.storage_name);
    detail["field"] = json!(rule.value.field_type_name);
    detail["value"] = json!(rule.value.breadcrumb.join(" / "));
    let (uid, id) = (Some(uid), Some(rule.id));
    audit::log(c, uid, action, Some("tag_rule"), id, Some(detail))?;
    Ok(rule)
}

pub async fn create(
    State(state): State<AppState>,
    p: Principal,
    Json(input): Json<TagRuleInput>,
) -> ApiResult<(StatusCode, axum::Json<TagRule>)> {
    let rule = checked(&state, &p, &input).await?;
    let (uid, require_2fa) = (p.user_id, state.cfg.require_admin_2fa);
    let rule = state
        .db
        .write_tx(move |c| {
            let rule = tags::create_rule(c, uid, &rule)?;
            log(c, uid, audit::TAG_RULE_CREATE, rule, require_2fa)
        })
        .await?;
    Ok((StatusCode::CREATED, axum::Json(rule)))
}

pub async fn remove(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    p.require_system(&state, Action::Manage).await?;
    let require_2fa = state.cfg.require_admin_2fa;
    state
        .db
        .write_tx(move |c| {
            let rule = get_visible(c, &p, id)?;
            log(c, p.user_id, audit::TAG_RULE_DELETE, rule, require_2fa)?;
            tags::delete_rule(c, id)
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Applies a rule to everything known, a portion at a time. Ends early if the
/// caller hangs up, or is signed out or loses the right to it meanwhile (see
/// [`still`]); what is done by then stays, and is in the audit log.
pub async fn apply(
    State(state): State<AppState>,
    p: Principal,
    claims: Claims,
    Path(id): Path<i64>,
) -> ApiResult<axum::Json<CountResponse>> {
    p.require_system(&state, Action::Manage).await?;
    let caller = p.clone();
    state
        .db
        .read(move |c| get_visible(c, &caller, id).map(drop))
        .await?;
    let require_2fa = state.cfg.require_admin_2fa;
    let _slot = state.rule_slot.acquire().await;
    let mut run = RuleRun::new(require_2fa, Some(p.user_id));
    let mut at = None;
    loop {
        let claims = claims.clone();
        (at, run) = state
            .db
            .write_tx(move |c| {
                let p = still(c, &claims, require_2fa)?;
                Ok((run.tag_known(c, &p, id, at)?, run))
            })
            .await?;
        if at.is_none() {
            return Ok(axum::Json(CountResponse { count: run.count }));
        }
    }
}
