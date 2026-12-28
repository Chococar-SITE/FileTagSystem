//! Typed client for the REST API. Cookies carry the session (httpOnly, set by
//! the server); on a 401 the client rotates the refresh token once and retries.

use crate::util::enc;
use filetag_shared::*;
use gloo_net::http::{Request, RequestBuilder, Response};
use js_sys::{Array, Promise};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{future_to_promise, JsFuture};

#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let friendly = match (self.status, self.message.as_str()) {
            (403, "forbidden") => "權限不足".to_string(),
            (401, _) => "請重新登入".to_string(),
            (404, "not found") => "找不到項目".to_string(),
            (429, "rate limit exceeded") => "請求太頻繁，請稍後再試".to_string(),
            (0, _) => "連不上伺服器，請檢查網路後再試".to_string(),
            (s, m) if s >= 500 && ![MOVING, NOT_ANSWERING].contains(&m) => {
                "伺服器發生錯誤，請稍後再試".to_string()
            }
            (_, m) => crate::util::zh_error(m),
        };
        f.write_str(&friendly)
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

thread_local! {
    static ON_UNAUTHORIZED: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    static ON_CONFIRM: RefCell<Option<Box<dyn Fn() -> Promise>>> = const { RefCell::new(None) };
    /// The changes on their way to the server, and their answers to come.
    /// Clicking again because nothing seems to happen must not make a second
    /// storage, nor an error out of what has worked: both clicks get the same
    /// answer.
    static SENDING: RefCell<HashMap<String, Promise>> = RefCell::default();
    /// The renewal on its way, and its answer to come.
    static RENEWING: RefCell<Option<Promise>> = const { RefCell::new(None) };
}

/// Registers what to do when the session is gone (show the login page).
pub fn set_on_unauthorized(f: impl Fn() + 'static) {
    ON_UNAUTHORIZED.with(|c| *c.borrow_mut() = Some(Box::new(f)));
}

/// Registers what asks for the passkey before an important action; the promise
/// becomes `true` once the server has accepted it, `false` if cancelled.
pub fn set_on_confirm(f: impl Fn() -> Promise + 'static) {
    ON_CONFIRM.with(|c| *c.borrow_mut() = Some(Box::new(f)));
}

/// Asks for the passkey, or waits with those who have asked already.
async fn confirmed() -> bool {
    let asked = ON_CONFIRM.with(|c| c.borrow().as_ref().map(|f| f()));
    match asked {
        Some(answer) => JsFuture::from(answer).await.is_ok_and(|a| a.is_truthy()),
        None => false,
    }
}

#[derive(Clone, Copy, Debug)]
enum M {
    Get,
    Post,
    Put,
    Delete,
}

fn builder(m: M, url: &str) -> RequestBuilder {
    match m {
        M::Get => Request::get(url),
        M::Post => Request::post(url),
        M::Put => Request::put(url),
        M::Delete => Request::delete(url),
    }
}

fn net(e: impl std::fmt::Display) -> ApiError {
    ApiError {
        status: 0,
        message: e.to_string(),
    }
}

async fn send_once(m: M, url: &str, body: Option<&Value>) -> ApiResult<Response> {
    let b = builder(m, url).header("Accept", "application/json");
    let req = match body {
        Some(v) => b.json(v).map_err(net)?,
        None => b.build().map_err(net)?,
    };
    req.send().await.map_err(net)
}

const SIGN_START: &str = "/api/auth/passkey/sign/start";
const SIGN_CONFIRM: &str = "/api/auth/passkey/confirm";

/// Requests whose own 401 is the answer rather than an expired access token.
fn is_sign_in(url: &str) -> bool {
    [
        "/api/auth/login",
        "/api/auth/2fa/verify",
        "/api/auth/passkey/login",
        "/api/auth/refresh",
        "/api/auth/logout",
    ]
    .contains(&url)
}

/// Does this answer to a refresh say that there is no session? A page at the
/// http address of an https site has none: the browser keeps the cookies to
/// https, and the server takes no changes from there, not even this one.
fn no_session(e: &ApiError) -> bool {
    e.status == 401 || (e.status == 403 && e.message == HTTPS_ONLY)
}

/// Renews the access token from the refresh cookie. `Ok(false)`: the session
/// is over. Any other failure (rate limit, network) is an error and must not
/// be mistaken for one. Whoever calls while one is on its way gets its answer:
/// the server lets a refresh be repeated (other tabs do), but only from the
/// same address, and not all requests of a page need to leave by the same.
pub async fn renew() -> ApiResult<bool> {
    let answer = RENEWING.with(|r| {
        let start = || {
            future_to_promise(async {
                let r = renew_once().await;
                RENEWING.with(|r| r.borrow_mut().take());
                r.map(JsValue::from).map_err(thrown)
            })
        };
        r.borrow_mut().get_or_insert_with(start).clone()
    });
    let renewed = JsFuture::from(answer).await.map_err(caught)?;
    Ok(renewed.is_truthy())
}

async fn renew_once() -> ApiResult<bool> {
    let r = send_once(M::Post, "/api/auth/refresh", None).await?;
    match check(r).await {
        Ok(_) => Ok(true),
        Err(e) if no_session(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// An error as what a promise is rejected with (a promise carries JavaScript
/// values), and back.
fn thrown(e: ApiError) -> JsValue {
    Array::of2(&e.status.into(), &e.message.into()).into()
}

fn caught(e: JsValue) -> ApiError {
    let e: Array = e.unchecked_into();
    ApiError {
        status: e.get(0).as_f64().unwrap_or_default() as u16,
        message: e.get(1).as_string().unwrap_or_default(),
    }
}

/// Returns the text of the answer.
async fn send(m: M, url: &str, body: Option<Value>) -> ApiResult<String> {
    if matches!(m, M::Get) {
        return request(m, url, body).await;
    }
    let key = format!("{m:?} {url} {body:?}");
    let answer = SENDING.with(|s| {
        let mut sending = s.borrow_mut();
        let start = || {
            let (key, url) = (key.clone(), url.to_string());
            future_to_promise(async move {
                let r = request(m, &url, body).await;
                SENDING.with(|s| s.borrow_mut().remove(&key));
                r.map(JsValue::from).map_err(thrown)
            })
        };
        sending.entry(key.clone()).or_insert_with(start).clone()
    });
    JsFuture::from(answer)
        .await
        .map(|text| text.as_string().unwrap_or_default())
        .map_err(caught)
}

async fn request(m: M, url: &str, body: Option<Value>) -> ApiResult<String> {
    let once = async || send_once(m, url, body.as_ref()).await;
    retrying(url, once).await?.text().await.map_err(net)
}

/// Sends a request to `url`, and once more if the server first wants to see the
/// passkey and the user agrees.
async fn retrying(url: &str, once: impl AsyncFn() -> ApiResult<Response>) -> ApiResult<Response> {
    let answer = renewing(url, &once).await;
    // The dialog's own requests would wait for the dialog.
    let asks = matches!(&answer, Err(e) if e.status == 403 && e.message == CONFIRM)
        && ![SIGN_START, SIGN_CONFIRM].contains(&url);
    if !asks {
        return answer;
    }
    if !confirmed().await {
        return Err(ApiError {
            status: 403,
            message: "已取消，沒有做任何變更".into(),
        });
    }
    renewing(url, &once).await
}

/// Sends a request to `url`, and again with a new access token if the old one
/// has expired.
async fn renewing(url: &str, once: &impl AsyncFn() -> ApiResult<Response>) -> ApiResult<Response> {
    let res = once().await?;
    if res.status() == 401 && !is_sign_in(url) {
        if renew().await? {
            return check(once().await?).await;
        }
        ON_UNAUTHORIZED.with(|c| {
            if let Some(f) = c.borrow().as_ref() {
                f()
            }
        });
    }
    check(res).await
}

async fn check(res: Response) -> ApiResult<Response> {
    if res.ok() {
        return Ok(res);
    }
    let status = res.status();
    let message = res
        .json::<ErrorBody>()
        .await
        .map(|e| e.error)
        .unwrap_or_else(|_| res.status_text());
    Err(ApiError { status, message })
}

async fn json<T: DeserializeOwned>(m: M, url: &str, body: Option<Value>) -> ApiResult<T> {
    serde_json::from_str(&send(m, url, body).await?).map_err(net)
}

async fn empty(m: M, url: &str, body: Option<Value>) -> ApiResult<()> {
    send(m, url, body).await.map(|_| ())
}

fn to_value<T: Serialize>(v: &T) -> Option<Value> {
    serde_json::to_value(v).ok()
}

// ── auth ─────────────────────────────────────────────────────────────────────

pub async fn me() -> ApiResult<MeResponse> {
    json(M::Get, "/api/auth/me", None).await
}

pub async fn change_password(current: &str, new: &str) -> ApiResult<()> {
    let body = PasswordChange {
        current: current.into(),
        new: new.into(),
    };
    empty(M::Post, "/api/auth/password", to_value(&body)).await
}

pub async fn twofa_setup() -> ApiResult<TwoFaSetup> {
    json(M::Post, "/api/auth/2fa/setup", None).await
}

pub async fn twofa_enable(with: &TwoFaEnable) -> ApiResult<BackupCodes> {
    json(M::Post, "/api/auth/2fa/enable", to_value(with)).await
}

pub async fn twofa_disable(code: &str) -> ApiResult<()> {
    empty(
        M::Post,
        "/api/auth/2fa/disable",
        to_value(&CodeRequest { code: code.into() }),
    )
    .await
}

pub async fn login(username: &str, password: &str) -> ApiResult<LoginResponse> {
    let body = LoginRequest {
        username: username.into(),
        password: password.into(),
    };
    json(M::Post, "/api/auth/login", to_value(&body)).await
}

pub async fn verify_2fa(code: &str) -> ApiResult<LoginResponse> {
    json(
        M::Post,
        "/api/auth/2fa/verify",
        to_value(&CodeRequest { code: code.into() }),
    )
    .await
}

pub async fn logout() -> ApiResult<()> {
    empty(M::Post, "/api/auth/logout", None).await
}

/// What to ask the browser for, to sign in with a passkey.
pub async fn ask_for_passkey() -> ApiResult<Value> {
    json(M::Post, "/api/auth/passkey/start", None).await
}

pub async fn login_with_passkey(signed: &PasskeyAssertion) -> ApiResult<LoginResponse> {
    json(M::Post, "/api/auth/passkey/login", to_value(signed)).await
}

/// What to ask the browser for, to confirm that it is still the same person.
pub async fn ask_to_confirm() -> ApiResult<Value> {
    ask_to_sign(&SignFor::Session).await
}

pub async fn confirm(signed: &PasskeyAssertion) -> ApiResult<()> {
    empty(M::Post, SIGN_CONFIRM, to_value(signed)).await
}

/// What a one-time code is good for. Not signed in, like the next one.
pub async fn ask_with_code(code: &str) -> ApiResult<PasskeyCodeStart> {
    let body = CodeRequest { code: code.into() };
    json(M::Post, "/api/auth/passkey/code/start", to_value(&body)).await
}

/// Signs in as well.
pub async fn use_code(with: &PasskeyCodeUse) -> ApiResult<LoginResponse> {
    json(M::Post, "/api/auth/passkey/code", to_value(with)).await
}

/// What to ask the browser for, to agree to `what` with a passkey.
pub async fn ask_to_sign(what: &SignFor) -> ApiResult<Value> {
    json(M::Post, SIGN_START, to_value(what)).await
}

/// A one-time code for another administrator, or oneself.
pub async fn make_code(id: i64, signed: &PasskeyAssertion) -> ApiResult<PasskeyCode> {
    let url = format!("/api/users/{id}/passkey-code");
    json(M::Post, &url, to_value(signed)).await
}

pub async fn admin_passkeys() -> ApiResult<AdminPasskeys> {
    json(M::Get, "/api/admin-passkey", None).await
}

/// Administrators sign in only with a passkey from now on.
pub async fn need_admin_passkey(signed: &PasskeyAssertion) -> ApiResult<()> {
    empty(M::Post, "/api/admin-passkey", to_value(signed)).await
}

pub async fn passkeys() -> ApiResult<Vec<PasskeyInfo>> {
    json(M::Get, "/api/auth/passkeys", None).await
}

pub async fn ask_for_new_passkey(who: &PasskeyStart) -> ApiResult<Value> {
    json(M::Post, "/api/auth/passkeys/start", to_value(who)).await
}

pub async fn add_passkey(new: &NewPasskey) -> ApiResult<()> {
    empty(M::Post, "/api/auth/passkeys", to_value(new)).await
}

pub async fn rename_passkey(id: i64, name: &str) -> ApiResult<()> {
    let body = NameRequest { name: name.into() };
    empty(M::Put, &format!("/api/auth/passkeys/{id}"), to_value(&body)).await
}

pub async fn remove_passkey(id: i64) -> ApiResult<()> {
    empty(M::Delete, &format!("/api/auth/passkeys/{id}"), None).await
}

pub async fn sessions() -> ApiResult<Vec<SessionInfo>> {
    json(M::Get, "/api/auth/sessions", None).await
}

pub async fn revoke_session(id: &str) -> ApiResult<()> {
    empty(M::Delete, &format!("/api/auth/sessions/{id}"), None).await
}

pub async fn revoke_other_sessions() -> ApiResult<CountResponse> {
    json(M::Post, "/api/auth/sessions/revoke-others", None).await
}

pub async fn providers() -> ApiResult<ProvidersResponse> {
    json(M::Get, "/api/auth/providers", None).await
}

// ── storages / files ─────────────────────────────────────────────────────────

pub async fn storages() -> ApiResult<Vec<Storage>> {
    json(M::Get, "/api/storages", None).await
}

pub async fn create_storage(name: &str, root: &str) -> ApiResult<Storage> {
    json(
        M::Post,
        "/api/storages",
        Some(serde_json::json!({"name": name, "type": "local", "root_path": root})),
    )
    .await
}

/// Starts a scan of the whole storage, or of one folder.
pub async fn scan(storage: i64, path: Option<&str>) -> ApiResult<ScanStatus> {
    let body = ScanRequest {
        path: path.map(str::to_string),
    };
    json(
        M::Post,
        &format!("/api/storages/{storage}/scan"),
        to_value(&body),
    )
    .await
}

pub async fn cancel_scan(storage: i64) -> ApiResult<()> {
    empty(
        M::Post,
        &format!("/api/storages/{storage}/scan/cancel"),
        None,
    )
    .await
}

pub async fn update_storage(id: i64, input: &StorageInput) -> ApiResult<Storage> {
    json(M::Put, &format!("/api/storages/{id}"), to_value(input)).await
}

pub async fn create_storage_with(input: &StorageInput) -> ApiResult<Storage> {
    json(M::Post, "/api/storages", to_value(input)).await
}

pub async fn storage_impact(id: i64) -> ApiResult<StorageImpact> {
    json(M::Delete, &format!("/api/storages/{id}?dry_run=1"), None).await
}

pub async fn delete_storage(id: i64) -> ApiResult<()> {
    empty(M::Delete, &format!("/api/storages/{id}"), None).await
}

pub async fn missing(storage: i64) -> ApiResult<MissingList> {
    json(M::Get, &format!("/api/storages/{storage}/missing"), None).await
}

/// How many items are missing (cheap; for the badge).
pub async fn missing_count(storage: i64) -> ApiResult<i64> {
    let l: MissingList = json(
        M::Get,
        &format!("/api/storages/{storage}/missing?count=1"),
        None,
    )
    .await?;
    Ok(l.total)
}

pub async fn forget(storage: i64, what: &ForgetRequest) -> ApiResult<CountResponse> {
    json(
        M::Post,
        &format!("/api/storages/{storage}/missing/forget"),
        to_value(what),
    )
    .await
}

pub async fn relink(file_id: i64, path: &str) -> ApiResult<CountResponse> {
    json(
        M::Post,
        &format!("/api/files/{file_id}/relink"),
        to_value(&RelinkRequest { path: path.into() }),
    )
    .await
}

/// Sets (`Some(image)`) or clears (`None`) a folder's cover.
pub async fn set_cover(storage: i64, folder: &str, image: Option<&str>) -> ApiResult<()> {
    let body = CoverRequest {
        folder: folder.into(),
        image: image.map(str::to_string),
    };
    empty(
        M::Put,
        &format!("/api/storages/{storage}/cover"),
        to_value(&body),
    )
    .await
}

pub async fn scan_status(storage: i64) -> ApiResult<ScanStatus> {
    json(M::Get, &format!("/api/storages/{storage}/status"), None).await
}

pub async fn list_files(storage: i64, path: &str) -> ApiResult<FileListing> {
    json(
        M::Get,
        &format!("/api/files?storage_id={storage}&path={}", enc(path)),
        None,
    )
    .await
}

pub async fn effective_tags(storage: i64, path: &str) -> ApiResult<Vec<EffectiveField>> {
    json(
        M::Get,
        &format!("/api/storages/{storage}/tags?path={}", enc(path)),
        None,
    )
    .await
}

pub async fn tag_path(
    storage: i64,
    path: &str,
    ft: i64,
    value: i64,
) -> ApiResult<TagByPathResponse> {
    let body = TagByPathRequest {
        path: path.into(),
        field_type_id: ft,
        field_value_id: value,
    };
    json(
        M::Post,
        &format!("/api/storages/{storage}/tags"),
        to_value(&body),
    )
    .await
}

pub async fn batch(req: &BatchTagRequest) -> ApiResult<()> {
    empty(M::Post, "/api/tags/batch", to_value(req)).await
}

/// Removes one value from one item (works for indexed items by path).
pub async fn untag_path(storage: i64, path: &str, ft: i64, value: i64) -> ApiResult<()> {
    batch(&BatchTagRequest {
        targets: vec![BatchTarget {
            storage_id: storage,
            path: path.into(),
        }],
        remove_values: vec![FieldRef {
            field_type_id: ft,
            field_value_id: value,
        }],
        ..Default::default()
    })
    .await
}

/// Thumbnail URL; `version` (e.g. the row's cover reference) busts the
/// browser cache when a folder's cover changes.
pub fn thumb_url(storage: i64, path: &str, version: Option<&str>) -> String {
    let mut u = format!("/api/storages/{storage}/thumbnail?path={}", enc(path));
    if let Some(v) = version {
        u.push_str(&format!("&v={}", enc(v)));
    }
    u
}

pub fn raw_url(storage: i64, path: &str) -> String {
    format!("/api/storages/{storage}/raw?path={}", enc(path))
}

/// Prepares one ZIP archive of items in one folder; returns its address.
pub async fn zip(storage: i64, paths: Vec<String>) -> ApiResult<String> {
    let body = ZipRequest {
        paths,
        utc_offset: -js_sys::Date::new_0().get_timezone_offset() as i32,
    };
    let url = format!("/api/storages/{storage}/zip");
    let ready: ZipReady = json(M::Post, &url, to_value(&body)).await?;
    Ok(ready.url)
}

/// A video the server converts while sending it; see [`crate::player`].
pub fn video_url(storage: i64, path: &str) -> String {
    format!("/api/storages/{storage}/video?path={}", enc(path))
}

/// A response whose body is read bit by bit, until `signal` ends it.
pub async fn open_stream(url: &str, signal: &web_sys::AbortSignal) -> ApiResult<Response> {
    let once = async || {
        let req = Request::get(url).abort_signal(Some(signal));
        req.send().await.map_err(net)
    };
    retrying(url, once).await
}

pub async fn preview_info(storage: i64, path: &str) -> ApiResult<PreviewInfo> {
    json(
        M::Get,
        &format!("/api/storages/{storage}/preview?path={}", enc(path)),
        None,
    )
    .await
}

#[derive(serde::Deserialize, Clone, Debug, PartialEq)]
pub struct TextExcerpt {
    pub text: String,
    pub truncated: bool,
}

pub async fn preview_text(storage: i64, path: &str) -> ApiResult<TextExcerpt> {
    json(
        M::Get,
        &format!("/api/storages/{storage}/text?path={}", enc(path)),
        None,
    )
    .await
}

pub async fn preview_archive(storage: i64, path: &str) -> ApiResult<ArchiveListing> {
    json(
        M::Get,
        &format!("/api/storages/{storage}/archive?path={}", enc(path)),
        None,
    )
    .await
}

// ── vocabulary ───────────────────────────────────────────────────────────────

pub async fn field_types() -> ApiResult<Vec<FieldType>> {
    json(M::Get, "/api/field-types", None).await
}

pub async fn create_field_type(input: &FieldTypeInput) -> ApiResult<FieldType> {
    json(M::Post, "/api/field-types", to_value(input)).await
}

pub async fn update_field_type(id: i64, input: &FieldTypeInput) -> ApiResult<FieldType> {
    json(M::Put, &format!("/api/field-types/{id}"), to_value(input)).await
}

pub async fn field_type_dry_run(id: i64) -> ApiResult<DryRun> {
    json(M::Delete, &format!("/api/field-types/{id}?dry_run=1"), None).await
}

pub async fn delete_field_type(id: i64) -> ApiResult<()> {
    empty(M::Delete, &format!("/api/field-types/{id}"), None).await
}

pub async fn tree(ft: i64) -> ApiResult<Vec<TreeNode>> {
    json(M::Get, &format!("/api/field-types/{ft}/tree"), None).await
}

pub async fn create_value(ft: i64, parent: Option<i64>, value: &str) -> ApiResult<FieldValue> {
    let body = CreateValueRequest {
        field_type_id: ft,
        parent_id: parent,
        value: value.into(),
    };
    json(M::Post, "/api/field-values", to_value(&body)).await
}

pub async fn get_value(id: i64) -> ApiResult<ValueHit> {
    json(M::Get, &format!("/api/field-values/{id}"), None).await
}

pub async fn rename_value(id: i64, value: &str) -> ApiResult<FieldValue> {
    let body = UpdateValueRequest {
        value: Some(value.into()),
        ..Default::default()
    };
    json(M::Put, &format!("/api/field-values/{id}"), to_value(&body)).await
}

pub async fn move_value(id: i64, parent: Option<i64>) -> ApiResult<FieldValue> {
    let body = UpdateValueRequest {
        value: None,
        reparent: true,
        parent_id: parent,
    };
    json(M::Put, &format!("/api/field-values/{id}"), to_value(&body)).await
}

pub async fn value_dry_run(id: i64) -> ApiResult<DryRun> {
    json(
        M::Delete,
        &format!("/api/field-values/{id}?dry_run=1"),
        None,
    )
    .await
}

pub async fn delete_value(id: i64) -> ApiResult<()> {
    empty(M::Delete, &format!("/api/field-values/{id}"), None).await
}

pub async fn merge_value(id: i64, target: i64) -> ApiResult<()> {
    empty(
        M::Post,
        &format!("/api/field-values/{id}/merge"),
        to_value(&MergeRequest { target_id: target }),
    )
    .await
}

pub async fn aliases(id: i64) -> ApiResult<Vec<Alias>> {
    json(M::Get, &format!("/api/field-values/{id}/aliases"), None).await
}

pub async fn add_alias(id: i64, alias: &str) -> ApiResult<Alias> {
    json(
        M::Post,
        &format!("/api/field-values/{id}/aliases"),
        to_value(&AliasRequest {
            alias: alias.into(),
        }),
    )
    .await
}

pub async fn delete_alias(id: i64, alias_id: i64) -> ApiResult<()> {
    empty(
        M::Delete,
        &format!("/api/field-values/{id}/aliases/{alias_id}"),
        None,
    )
    .await
}

/// The values found, and whether there are more than these.
pub async fn search_values(q: &str, ft: Option<i64>) -> ApiResult<(Vec<ValueHit>, bool)> {
    const MOST: usize = 30;
    let mut url = format!("/api/field-values/search?limit={}&q={}", MOST + 1, enc(q));
    if let Some(ft) = ft {
        url.push_str(&format!("&field_type_id={ft}"));
    }
    let mut hits: Vec<ValueHit> = json(M::Get, &url, None).await?;
    let more = hits.len() > MOST;
    hits.truncate(MOST);
    Ok((hits, more))
}

pub async fn tag_rules() -> ApiResult<Vec<TagRule>> {
    json(M::Get, "/api/tag-rules", None).await
}

pub async fn preview_tag_rule(rule: &TagRuleInput) -> ApiResult<RulePreview> {
    json(M::Post, "/api/tag-rules/preview", to_value(rule)).await
}

pub async fn create_tag_rule(rule: &TagRuleInput) -> ApiResult<TagRule> {
    json(M::Post, "/api/tag-rules", to_value(rule)).await
}

pub async fn delete_tag_rule(id: i64) -> ApiResult<()> {
    empty(M::Delete, &format!("/api/tag-rules/{id}"), None).await
}

pub async fn apply_tag_rule(id: i64) -> ApiResult<CountResponse> {
    json(M::Post, &format!("/api/tag-rules/{id}/apply"), None).await
}

// ── administration ───────────────────────────────────────────────────────────

pub async fn users() -> ApiResult<Vec<User>> {
    json(M::Get, "/api/users", None).await
}

pub async fn create_user(req: &CreateUserRequest) -> ApiResult<IdResponse> {
    json(M::Post, "/api/users", to_value(req)).await
}

pub async fn update_user(id: i64, req: &UpdateUserRequest) -> ApiResult<()> {
    empty(M::Put, &format!("/api/users/{id}"), to_value(req)).await
}

pub async fn delete_user(id: i64) -> ApiResult<()> {
    empty(M::Delete, &format!("/api/users/{id}"), None).await
}

pub async fn groups() -> ApiResult<Vec<perm::Group>> {
    json(M::Get, "/api/groups", None).await
}

pub async fn create_group(name: &str) -> ApiResult<IdResponse> {
    json(
        M::Post,
        "/api/groups",
        to_value(&NameRequest { name: name.into() }),
    )
    .await
}

pub async fn delete_group(id: i64) -> ApiResult<()> {
    empty(M::Delete, &format!("/api/groups/{id}"), None).await
}

pub async fn group_members(id: i64) -> ApiResult<Vec<User>> {
    json(M::Get, &format!("/api/groups/{id}/members"), None).await
}

pub async fn add_member(group: i64, user: i64) -> ApiResult<()> {
    empty(
        M::Post,
        &format!("/api/groups/{group}/members"),
        to_value(&MemberRequest { user_id: user }),
    )
    .await
}

pub async fn remove_member(group: i64, user: i64) -> ApiResult<()> {
    empty(
        M::Delete,
        &format!("/api/groups/{group}/members/{user}"),
        None,
    )
    .await
}

pub async fn permissions() -> ApiResult<Vec<PermissionView>> {
    json(M::Get, "/api/permissions", None).await
}

pub async fn grant(req: &GrantRequest) -> ApiResult<IdResponse> {
    json(M::Post, "/api/permissions", to_value(req)).await
}

pub async fn revoke(id: i64) -> ApiResult<()> {
    empty(M::Delete, &format!("/api/permissions/{id}"), None).await
}

/// `resource_type` "system" | "storage" (id = storage) | "file" (id = files row).
pub async fn effective(
    user: i64,
    resource_type: &str,
    resource_id: Option<i64>,
) -> ApiResult<EffectiveResponse> {
    let mut url =
        format!("/api/permissions/effective?user_id={user}&resource_type={resource_type}");
    if let Some(id) = resource_id {
        url.push_str(&format!("&resource_id={id}"));
    }
    json(M::Get, &url, None).await
}

pub async fn effective_path(user: i64, storage: i64, path: &str) -> ApiResult<EffectiveResponse> {
    let url = format!(
        "/api/permissions/effective?user_id={user}&resource_type=file&storage_id={storage}&path={}",
        enc(path)
    );
    json(M::Get, &url, None).await
}

/// The newest entries, or the newest older than entry `before`.
pub async fn audit(limit: usize, before: Option<i64>) -> ApiResult<Vec<AuditEntry>> {
    let before = before.map(|id| format!("&before={id}")).unwrap_or_default();
    json(M::Get, &format!("/api/audit?limit={limit}{before}"), None).await
}

// ── database ─────────────────────────────────────────────────────────────────

/// For a server that has not been set up yet, like [`set_up`].
pub async fn check_for_setup(req: &SetupRequest) -> ApiResult<DatabaseCheck> {
    json(M::Post, "/api/setup/check", to_value(req)).await
}

pub async fn set_up(req: &SetupRequest) -> ApiResult<()> {
    empty(M::Post, "/api/setup", to_value(req)).await
}

pub async fn database() -> ApiResult<DatabaseStatus> {
    json(M::Get, "/api/database", None).await
}

pub async fn check_database(choice: &DatabaseChoice) -> ApiResult<DatabaseCheck> {
    json(M::Post, "/api/database/check", to_value(choice)).await
}

/// Only starts it; [`database`] tells how it goes.
pub async fn move_database(req: &MoveRequest) -> ApiResult<()> {
    empty(M::Post, "/api/database/move", to_value(req)).await
}

// ── search ───────────────────────────────────────────────────────────────────

pub async fn search(q: &SearchQuery) -> ApiResult<SearchResponse> {
    json(
        M::Get,
        &format!("/api/search?{}", crate::util::build_qs(&q.to_pairs())),
        None,
    )
    .await
}

pub async fn facets(q: &SearchQuery) -> ApiResult<Facets> {
    let mut q = q.clone();
    q.cursor = None;
    q.limit = Some(30);
    json(
        M::Get,
        &format!(
            "/api/search/facets?{}",
            crate::util::build_qs(&q.to_pairs())
        ),
        None,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the app asks before it shows anything: "no session" leads to the
    /// login page, any other failure to "cannot reach the server".
    #[test]
    fn answers_that_mean_no_session() {
        let answer = |status, message: &str| ApiError {
            status,
            message: message.into(),
        };
        assert!(no_session(&answer(401, "unauthorized")));
        // The page was opened with http://, where the cookies are not sent.
        assert!(no_session(&answer(403, HTTPS_ONLY)));
        for other in [
            answer(403, "cross-origin request refused"),
            answer(403, "forbidden"),
            answer(429, "rate limit exceeded"),
            answer(500, HTTPS_ONLY),
            answer(503, MOVING),
            answer(0, "offline"),
        ] {
            assert!(!no_session(&other), "{other}");
        }
    }
}
