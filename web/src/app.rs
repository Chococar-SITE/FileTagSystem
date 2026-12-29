//! App shell: session, shared vocabulary, notifications, routing.

use crate::api;
use crate::components::ConfirmDialog;
use crate::pages::sleep;
use crate::pages::{
    AccountPage, AdminPage, BrowserPage, CodePage, FirstPasskeyPage, FolderPlace, LoginPage,
    MissingPage, SearchPage, SearchPlace, SetupPage, TagsPage,
};
use crate::passkey;
use crate::places::{address, address_shown, Places};
use crate::util::query_param;
use filetag_shared::paths::file_name;
use filetag_shared::{is_site_address, AdminProof, FieldType, MeResponse, User, SETUP_REQUIRED};
use leptos::ev::{self, MouseEvent};
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::components::{Redirect, Route, Router, Routes, A};
use leptos_router::hooks::{use_location, use_url};
use leptos_router::{path, NavigateOptions};
use std::time::Duration;
use wasm_bindgen::JsValue;

/// Logged-in user (None → login page) and account flags from `/auth/me`.
#[derive(Clone, Copy)]
pub struct Session {
    pub user: RwSignal<Option<User>>,
    pub is_admin: RwSignal<bool>,
    pub twofa: RwSignal<bool>,
    /// Admin rights locked until 2FA is enabled (server policy).
    pub admin_needs_2fa: RwSignal<bool>,
    /// Whether administrators need a passkey, and what is missing.
    pub admin_passkey: RwSignal<AdminProof>,
    /// May edit the vocabulary and add storages.
    pub can_manage: RwSignal<bool>,
    /// Access-token lifetime in seconds.
    pub access_ttl: RwSignal<u64>,
    /// How long the access token had left, as far as this page knows.
    access_left: StoredValue<Option<Left>>,
}

/// A moment on both of the browser's clocks. Neither alone tells how long ago
/// it was: the one for the time of day is set back and forth, and the other
/// may stand still while the computer sleeps.
#[derive(Clone, Copy)]
struct Moment {
    wall: f64,
    steady: f64,
}

impl Moment {
    fn now() -> Self {
        let steady = window().performance().map_or(f64::NAN, |p| p.now());
        let wall = js_sys::Date::now();
        Moment { wall, steady }
    }

    /// Milliseconds since then: the longer of the two answers, as too early
    /// a renewal costs nothing. (`max` passes over a clock that is not there.)
    fn ago_ms(self) -> f64 {
        let now = Self::now();
        (now.wall - self.wall).max(now.steady - self.steady)
    }
}

/// The milliseconds an access token had left at a moment.
#[derive(Clone, Copy)]
struct Left {
    ms: f64,
    at: Moment,
}

impl Left {
    fn new(secs: u64) -> Self {
        let (ms, at) = (secs as f64 * 1000.0, Moment::now());
        Left { ms, at }
    }
}

/// Whether to renew an access token that lives `ttl_ms` and had `left_ms` of
/// them `ago_ms` ago: once two thirds of its life are over.
fn renewal_due(ttl_ms: f64, left_ms: f64, ago_ms: f64) -> bool {
    left_ms - ago_ms <= ttl_ms / 3.0
}

impl Session {
    /// Opens the app for the `user` who has just signed in, in whichever way,
    /// unless the browser refused the cookies: every request would then lead
    /// back to an empty login page.
    pub async fn signed_in(&self, user: Option<User>) -> Result<(), &'static str> {
        match api::me().await {
            // Before the user: they decide which page is the first.
            Ok(m) => self.set_flags(&m),
            Err(e) if e.status == 401 => {
                return Err(
                    "帳號驗證成功，但瀏覽器沒有保留登入狀態。網址開頭是 http:// 時最常這樣，\
                     請改用 https:// 的網址；已經是的話，請確認瀏覽器沒有封鎖 Cookie。",
                );
            }
            Err(_) => {}
        }
        self.user.set(user);
        Ok(())
    }

    pub fn sign_out(self, notice: Notice) {
        spawn_local(async move {
            match api::logout().await {
                Ok(()) => self.user.set(None),
                Err(e) if e.status == 401 => self.user.set(None),
                // Still signed in: showing the login page would hide that from
                // someone leaving a shared computer.
                Err(e) => notice.err(format!("登出失敗，您仍在登入狀態：{e}")),
            }
        });
    }

    /// The cookies are shared: another tab may have signed in as somebody else,
    /// for whom this one would act under the name it shows. Or what this one
    /// may do has changed, such as that administrators need a passkey now.
    async fn check_user(self) {
        let shown = move || self.user.with_untracked(|u| u.as_ref().map(|u| u.id));
        let Some(before) = shown() else { return };
        // A 401 leads to the login page; other errors say nothing about it.
        if let Ok(m) = api::me().await {
            if shown() != Some(before) {
                return;
            }
            match m.user.id == before {
                true => self.set_flags(&m),
                false => _ = window().location().reload(),
            }
        }
    }

    /// Re-reads `/auth/me` (after login, 2FA changes, …).
    pub fn refresh(&self) {
        let s = *self;
        spawn_local(async move {
            if let Ok(m) = api::me().await {
                s.set_flags(&m);
            }
        });
    }

    fn set_flags(&self, m: &MeResponse) {
        set_if_new(self.is_admin, m.is_admin);
        set_if_new(self.twofa, m.twofa_enabled);
        set_if_new(self.admin_needs_2fa, m.admin_needs_2fa);
        set_if_new(self.admin_passkey, m.admin_passkey);
        set_if_new(self.can_manage, m.can_manage);
        set_if_new(self.access_ttl, m.access_ttl_secs);
        // The token may be an old one: the page was loaded again, or opened in
        // another tab. A server that does not say how old is taken to have
        // issued it just now, once; every later answer would put the renewal
        // off again.
        let unknown = || self.access_left.with_value(Option::is_none);
        let left = m.access_left_secs;
        if let Some(secs) = left.or_else(|| unknown().then_some(m.access_ttl_secs)) {
            self.access_left.set_value(Some(Left::new(secs)));
        }
    }

    /// Renews the access token at two thirds of its life while signed in.
    /// API calls also renew on demand, but `<img>` / `<video>` requests cannot,
    /// so thumbnails would break once an idle page's token ran out.
    fn keep_alive(self) {
        spawn_local(async move {
            loop {
                sleep(5_000).await;
                let ttl_ms = self.access_ttl.get_untracked() as f64 * 1000.0;
                let signed_in = self.user.with_untracked(Option::is_some);
                // Not known before the first answer of `/auth/me`.
                let due =
                    |l: &Option<Left>| l.is_some_and(|l| renewal_due(ttl_ms, l.ms, l.at.ago_ms()));
                if signed_in && ttl_ms > 0.0 && self.access_left.with_value(due) {
                    match api::renew().await {
                        Ok(true) => {
                            let new = Left::new(self.access_ttl.get_untracked());
                            self.access_left.set_value(Some(new));
                            self.check_user().await;
                        }
                        Ok(false) => self.user.set(None),
                        Err(_) => {} // offline or busy: try again next round
                    }
                }
            }
        });
    }
}

/// A signal that is set is news even with the same value: what depends on it
/// would be drawn again, and forms lose what is typed there.
fn set_if_new<T: PartialEq + Send + Sync + 'static>(signal: RwSignal<T>, new: T) {
    signal.maybe_update(|now| {
        let changed = *now != new;
        *now = new;
        changed
    });
}

/// Field types, shared by every page; reloaded after vocabulary edits.
#[derive(Clone, Copy)]
pub struct Vocab {
    pub types: RwSignal<Vec<FieldType>>,
    /// Until then, that there are no types says nothing.
    pub loaded: RwSignal<bool>,
    /// Counts the reloads: only the newest one's answer is of use.
    turn: StoredValue<u32>,
}

impl Vocab {
    pub fn reload(&self) {
        let v = *self;
        let this = v.turn.get_value().wrapping_add(1);
        v.turn.set_value(this);
        spawn_local(async move {
            loop {
                let answer = api::field_types().await;
                if v.turn.get_value() != this {
                    break;
                }
                match answer {
                    Ok(t) => {
                        v.types.set(t);
                        v.loaded.set(true);
                        break;
                    }
                    Err(e) if e.status == 401 => break,
                    // Every page needs them, and nothing else asks again.
                    Err(_) => sleep(3_000).await,
                }
            }
        });
    }

    pub fn name_of(&self, id: i64) -> String {
        self.types.with(|ts| {
            ts.iter()
                .find(|t| t.id == id)
                .map(|t| t.name.clone())
                .unwrap_or_default()
        })
    }
}

/// A transient message at the bottom of the screen.
#[derive(Clone, Copy)]
pub struct Notice {
    msg: RwSignal<Option<(String, bool)>>,
    seq: RwSignal<u32>,
}

impl Notice {
    fn show(&self, text: String, error: bool) {
        self.msg.set(Some((text, error)));
        let seq = self.seq.get_untracked() + 1;
        self.seq.set(seq);
        let (msg, cur) = (self.msg, self.seq);
        set_timeout(
            move || {
                if cur.get_untracked() == seq {
                    msg.set(None);
                }
            },
            Duration::from_millis(if error { 6000 } else { 2500 }),
        );
    }
    pub fn ok(&self, text: impl Into<String>) {
        self.show(text.into(), false);
    }
    pub fn err(&self, e: impl std::fmt::Display) {
        self.show(e.to_string(), true);
    }
}

pub fn notice() -> Notice {
    expect_context::<Notice>()
}

pub fn vocab() -> Vocab {
    expect_context::<Vocab>()
}

#[component]
pub fn App() -> impl IntoView {
    let user = RwSignal::new(None::<User>);
    // For somebody who cannot sign in, so before the login page; and also for
    // somebody who is signed in, maybe as another user.
    let with_code = window().location().pathname().as_deref() == Ok("/passkey");
    let checked = RwSignal::new(with_code);
    let unreachable = RwSignal::new(None::<String>);
    let new_server = RwSignal::new(false);
    let session = Session {
        user,
        is_admin: RwSignal::new(false),
        twofa: RwSignal::new(false),
        admin_needs_2fa: RwSignal::new(false),
        admin_passkey: RwSignal::default(),
        can_manage: RwSignal::new(false),
        access_ttl: RwSignal::new(0),
        access_left: StoredValue::new(None),
    };
    let vocab = Vocab {
        types: RwSignal::new(Vec::new()),
        loaded: RwSignal::new(false),
        turn: StoredValue::new(0),
    };
    let notice = Notice {
        msg: RwSignal::new(None),
        seq: RwSignal::new(0),
    };
    provide_context(session);
    provide_context(vocab);
    provide_context(notice);
    // Before the router, which opens a page on the same event.
    provide_context(Places::<FolderPlace>::new());
    provide_context(Places::<SearchPlace>::new());

    api::set_on_unauthorized(move || user.set(None));
    spawn_local(async move {
        loop {
            match api::me().await {
                Ok(m) => {
                    session.set_flags(&m);
                    user.set(Some(m.user));
                    break;
                }
                Err(e) if e.status == 401 => break,
                Err(e) if e.message == SETUP_REQUIRED => {
                    new_server.set(true);
                    break;
                }
                // Says nothing about being signed in, so no login page either:
                // the server is restarting, or the network is down.
                Err(e) => unreachable.set(Some(e.to_string())),
            }
            sleep(3_000).await;
        }
        checked.set(true);
    });
    session.keep_alive();
    window_event_listener(ev::visibilitychange, move |_| {
        if !document().hidden() {
            spawn_local(session.check_user());
        }
    });
    // On login (user None → Some): load the vocabulary and the account flags.
    Effect::new(move |prev: Option<bool>| {
        let logged_in = user.with(Option::is_some);
        if logged_in && prev != Some(true) {
            vocab.reload();
            session.refresh();
        }
        if !logged_in {
            session.is_admin.set(false);
            session.can_manage.set(false);
            session.admin_passkey.set(AdminProof::No);
        }
        logged_in
    });
    let origin = window().location().origin().unwrap_or_default();
    let can_make = passkey::unavailable().is_none();
    // Until the page is loaded again.
    let skipped = RwSignal::new(false);
    let passkey_first = Memo::new(move |_| {
        user.with(Option::is_some)
            && asks_for_passkey_first(session.admin_passkey.get(), &origin, can_make)
            && !skipped.get()
    });

    view! {
        <Router>
            <Show when=move || checked.get() fallback=move || view! {
                <div class="center muted pad" role="status">
                    {move || unreachable.get().map_or_else(|| "載入中…".to_string(), |e| format!("{e}（自動重試中…）"))}
                </div>
            }>
                <Show when=move || user.get().is_some() && !with_code && !passkey_first.get() fallback=move || if with_code {
                    view! { <CodePage/> }.into_any()
                } else if passkey_first.get() {
                    view! { <FirstPasskeyPage skipped=skipped/> }.into_any()
                } else if new_server.get() {
                    view! { <SetupPage needed=new_server/> }.into_any()
                } else {
                    view! { <LoginPage/> }.into_any()
                }>
                    <NavBar/>
                    <main class="main" on:click:capture=one_click>
                        <PageTitle/>
                        <AddressBar/>
                        {move || session.admin_needs_2fa.get().then(|| view! {
                            <div class="card policy-banner">
                                "系統要求管理員先啟用兩步驟驗證，啟用後才能使用管理功能。"
                                <a href="/account">"前往啟用"</a>
                            </div>
                        })}
                        {move || (session.admin_passkey.get() == AdminProof::Needed).then(|| view! {
                            <div class="card policy-banner">
                                "系統管理員要用 Passkey 才能管理。已經有 Passkey：請登出，再用 Passkey 登入。\
                                 還沒有：請另一位系統管理員到「管理 → 使用者」給您一次性代碼，或在伺服器上執行 recover-admin。"
                            </div>
                        })}
                        <Routes fallback=|| view! { <p class="center muted">"找不到頁面"</p> }>
                            <Route path=path!("/") view=ToBrowser/>
                            <Route path=path!("/login") view=ToBrowser/>
                            <Route path=path!("/browser") view=BrowserPage/>
                            <Route path=path!("/search") view=SearchPage/>
                            <Route path=path!("/tags") view=TagsPage/>
                            <Route path=path!("/account") view=AccountPage/>
                            <Route path=path!("/missing") view=MissingPage/>
                            <Route path=path!("/admin") view=AdminPage/>
                        </Routes>
                    </main>
                    <ConfirmDialog/>
                </Show>
            </Show>
            // Always there: screen readers announce what changes in such an
            // element, not what comes with one.
            <div role="status">
                {move || notice.msg.get().map(|(m, err)| view! {
                    <div class="toast" class:toast-err=err>{m}</div>
                })}
            </div>
        </Router>
    }
}

/// In a new installation, an administrator who has signed in with the password
/// makes a passkey before anything else: that is what brings it into force that
/// administrators need one. Not at `localhost`, where everybody starts:
/// that passkey would work nowhere else.
fn asks_for_passkey_first(state: AdminProof, origin: &str, can_make: bool) -> bool {
    state == AdminProof::First && is_site_address(origin) && can_make
}

/// In place of the page it is for, or "back" would lead there and here again.
#[component]
fn ToBrowser() -> impl IntoView {
    let options = NavigateOptions {
        replace: true,
        ..Default::default()
    };
    view! { <Redirect path="/browser" options/> }
}

/// A double click counts as one. After the first the list may have changed,
/// and the second would revoke the next rule, or apply another tag, as well;
/// or it would send a form again that stays filled in. In a list of files it
/// would open something in the folder that the first has opened; the boxes
/// there may be ticked as fast as one likes.
fn one_click(ev: MouseEvent) {
    let target: web_sys::Element = event_target(&ev);
    if ev.detail() > 1
        && matches!(
            target.closest(
                ".actions button, [type=submit], .pick-item, .facet-item, .chip-x, \
                 .row-item :is(a, button)"
            ),
            Ok(Some(_))
        )
    {
        ev.prevent_default();
        ev.stop_propagation();
    }
}

/// Where we are: for the tab, the history and bookmarks, and as the heading
/// that screen readers look for.
#[component]
fn PageTitle() -> impl IntoView {
    let location = use_location();
    let title = Memo::new(move |_| {
        let name = match location.pathname.get().as_str() {
            "/browser" => {
                let path = location.search.with(|q| query_param(q, "p"));
                let path = path.unwrap_or_default();
                return match file_name(&path) {
                    "" => "瀏覽".to_string(),
                    folder => folder.to_string(),
                };
            }
            "/search" => "搜尋",
            "/tags" => "分類管理",
            "/account" => "我的帳號",
            "/missing" => "遺失的項目",
            "/admin" => "管理",
            _ => "找不到頁面",
        };
        name.to_string()
    });
    Effect::new(move |_| {
        let title = format!("{} · FileTag", title.get());
        // Later: the page being left would get this title in the history.
        set_timeout(move || document().set_title(&title), Duration::ZERO);
    });
    on_cleanup(|| document().set_title("FileTag"));
    view! { <h1 class="sr-only">{title}</h1> }
}

/// After "back" and then "forward", the router takes the page before for the one
/// open (`path_stack` in leptos_router 0.8) and, on the way there, leaves the
/// address as it is. A reload, or closing a preview, would lead elsewhere.
#[component]
fn AddressBar() -> impl IntoView {
    let url = use_url();
    Effect::new(move |_| {
        url.track();
        // Once the router is done.
        set_timeout(
            move || {
                let Some(open) = url.try_with_untracked(address) else {
                    return;
                };
                if open != address_shown() {
                    if let Ok(history) = window().history() {
                        let _ = history.push_state_with_url(&JsValue::NULL, "", Some(&open));
                    }
                }
            },
            Duration::ZERO,
        );
    });
}

#[component]
fn NavBar() -> impl IntoView {
    let session = expect_context::<Session>();
    let notice = notice();
    view! {
        <nav class="nav" aria-label="主選單">
            <span class="brand">"🏷 FileTag"</span>
            <A href="/browser">"瀏覽"</A>
            <A href="/search">"搜尋"</A>
            <A href="/tags">"分類管理"</A>
            <Show when=move || session.is_admin.get()>
                <A href="/admin">"管理"</A>
            </Show>
            <span class="spacer"></span>
            <A href="/account">{move || session.user.get().map(|u| format!("👤 {}", u.username)).unwrap_or_default()}</A>
            <button class="btn ghost" on:click=move |_| session.sign_out(notice)>"登出"</button>
        </nav>
    }
}

#[cfg(test)]
mod tests {
    use super::{asks_for_passkey_first, renewal_due};
    use filetag_shared::AdminProof::{First, Needed, No, Yes};

    #[test]
    fn renews_by_what_the_token_has_left() {
        let min = 60_000.0;
        // A new one: after two thirds of its life.
        assert!(!renewal_due(15.0 * min, 15.0 * min, 0.0));
        assert!(!renewal_due(15.0 * min, 15.0 * min, 9.9 * min));
        assert!(renewal_due(15.0 * min, 15.0 * min, 10.0 * min));
        // One that was nine minutes old when the page started.
        assert!(!renewal_due(15.0 * min, 6.0 * min, 0.9 * min));
        assert!(renewal_due(15.0 * min, 6.0 * min, min));
        // Nearly over, or over: at once.
        assert!(renewal_due(15.0 * min, 4.0 * min, 0.0));
        assert!(renewal_due(15.0 * min, 0.0, 0.0));
        assert!(renewal_due(15.0 * min, 6.0 * min, 600.0 * min));
    }

    #[test]
    fn the_passkey_comes_first_only_where_it_is_of_use() {
        let https = "https://files.example";
        assert!(asks_for_passkey_first(First, https, true));
        assert!(asks_for_passkey_first(
            First,
            "https://files.example:8443",
            true
        ));
        assert!(!asks_for_passkey_first(First, https, false));
        assert!(!asks_for_passkey_first(First, "https://localhost", true));
        assert!(!asks_for_passkey_first(
            First,
            "https://files.localhost",
            true
        ));
        assert!(!asks_for_passkey_first(
            First,
            "http://localhost:8080",
            true
        ));
        assert!(!asks_for_passkey_first(
            First,
            "http://files.example",
            false
        ));
        for state in [No, Needed, Yes] {
            assert!(!asks_for_passkey_first(state, https, true), "{state:?}");
        }
    }
}
