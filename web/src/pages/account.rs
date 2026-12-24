//! The signed-in user's own account: password, two-step verification, passkeys
//! and signed-in devices.

use crate::api;
use crate::app::{notice, Session};
use crate::focus::{focus_in, focus_lost, focus_on, pass_focus};
use crate::latest::latest;
use crate::pages::admin_passkey::works_here;
use crate::pages::sleep;
use crate::passkey::{self, Failed, WhileHere};
use filetag_shared::{
    AdminProof, PasskeyInfo, PasskeyStart, SessionInfo, SignFor, TwoFaEnable, TwoFaSetup,
};
use leptos::ev::{MouseEvent, SubmitEvent};
use leptos::prelude::*;
use leptos::task::spawn_local;
use serde_json::Value;

#[component]
pub fn AccountPage() -> impl IntoView {
    let session = expect_context::<Session>();
    // Raised when devices were signed out, to list them again.
    let devices = RwSignal::new(0u32);
    view! {
        <div class="page">
            <h2>"我的帳號"</h2>
            {move || session.user.get().map(|u| view! {
                <div class="card">
                    <p><b>{u.username}</b>" "<span class="muted">{u.email}</span></p>
                    {move || session.is_admin.get().then(|| view! { <span class="badge">"系統管理員"</span> })}
                </div>
            })}
            <PasswordCard devices=devices/>
            <TwoFaCard/>
            <PasskeysCard devices=devices/>
            <SessionsCard devices=devices/>
        </div>
    }
}

#[component]
fn PasswordCard(devices: RwSignal<u32>) -> impl IntoView {
    let notice = notice();
    let current = RwSignal::new(String::new());
    let new = RwSignal::new(String::new());
    let confirm = RwSignal::new(String::new());
    let submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        if new.get_untracked() != confirm.get_untracked() {
            notice.err("兩次輸入的新密碼不一致");
            return;
        }
        spawn_local(async move {
            match api::change_password(&current.get_untracked(), &new.get_untracked()).await {
                Ok(()) => {
                    notice.ok("密碼已更新；其他裝置上的登入已登出");
                    current.set(String::new());
                    new.set(String::new());
                    confirm.set(String::new());
                    devices.update(|v| *v += 1);
                }
                Err(e) => notice.err(e),
            }
        });
    };
    view! {
        <form class="card stack narrow" on:submit=submit>
            <h3>"變更密碼"</h3>
            <label>"目前密碼"<input type="password" autocomplete="current-password" required
                prop:value=move || current.get() on:input=move |ev| current.set(event_target_value(&ev))/></label>
            <label>"新密碼（至少 8 個字元）"<input type="password" autocomplete="new-password" required minlength="8"
                prop:value=move || new.get() on:input=move |ev| new.set(event_target_value(&ev))/></label>
            <label>"再輸入一次"<input type="password" autocomplete="new-password" required
                prop:value=move || confirm.get() on:input=move |ev| confirm.set(event_target_value(&ev))/></label>
            <div><button class="btn primary" type="submit">"更新密碼"</button></div>
        </form>
    }
}

#[component]
fn TwoFaCard() -> impl IntoView {
    let session = expect_context::<Session>();
    let notice = notice();
    let setup = RwSignal::new(None::<TwoFaSetup>);
    let backup = RwSignal::new(Vec::<String>::new());
    let code = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let here = WhileHere::new();
    // They sign in without the password, and may not know it any more.
    let or_passkey = move || session.admin_passkey.get() == AdminProof::Yes;

    let start = move |_| {
        spawn_local(async move {
            match api::twofa_setup().await {
                Ok(s) => setup.set(Some(s)),
                Err(e) => notice.err(e),
            }
        })
    };
    let enable = move |ev: SubmitEvent| {
        ev.prevent_default();
        let mut with = TwoFaEnable {
            code: code.get_untracked().trim().into(),
            password: password.get_untracked(),
            signed: None,
        };
        let signal = here.with_value(WhileHere::signal);
        spawn_local(async move {
            if with.password.is_empty() {
                let signed = match api::ask_to_sign(&SignFor::TwoFa).await {
                    Ok(question) => passkey::sign(&question, signal).await,
                    Err(e) => return notice.err(e),
                };
                match signed {
                    Ok(signed) => with.signed = Some(signed),
                    Err(Failed::Because(why)) => return notice.err(why),
                    Err(Failed::Cancelled) => return,
                }
            }
            match api::twofa_enable(&with).await {
                Ok(b) => {
                    backup.set(b.backup_codes);
                    setup.set(None);
                    code.set(String::new());
                    password.set(String::new());
                    session.twofa.set(true);
                    session.refresh(); // may unlock admin rights (REQUIRE_ADMIN_2FA)
                    notice.ok("已啟用兩步驟驗證");
                }
                Err(e) if e.message == "invalid code" => {
                    notice.err("驗證碼不正確，請確認手機時間正確後再試")
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let disable = move |ev: SubmitEvent| {
        ev.prevent_default();
        spawn_local(async move {
            match api::twofa_disable(code.get_untracked().trim()).await {
                Ok(()) => {
                    code.set(String::new());
                    backup.set(Vec::new());
                    session.twofa.set(false);
                    session.refresh();
                    notice.ok("已停用兩步驟驗證");
                }
                Err(e) if e.status == 400 => notice.err("驗證碼不正確"),
                Err(e) => notice.err(e),
            }
        })
    };
    // Backup codes have letters, so no numeric keyboard where one may be typed.
    let code_input = move |mode: &'static str, hint: &'static str| {
        view! {
            <input inputmode=mode autocomplete="one-time-code" autocapitalize="none" required placeholder=hint
                prop:value=move || code.get() on:input=move |ev| code.set(event_target_value(&ev))/>
        }
    };

    view! {
        <div class="card stack narrow">
            <h3>"兩步驟驗證"</h3>
            {move || (!backup.get().is_empty()).then(|| view! {
                <div class="confirm ok-box">
                    <p><b>"備用碼（只會顯示這一次）"</b>"：手機遺失時，每組可代替驗證碼登入一次。請抄下或存到密碼管理器。"</p>
                    <ul class="codes">{backup.get().into_iter().map(|c| view! { <li><code>{c}</code></li> }).collect_view()}</ul>
                    <button class="btn" on:click=move |_| backup.set(Vec::new())>"我已保存"</button>
                </div>
            })}
            {move || if session.twofa.get() {
                view! {
                    <p>"狀態："<span class="badge on">"已啟用"</span></p>
                    <form class="row" on:submit=disable>
                        {code_input("text", "驗證碼或備用碼")}
                        <button class="btn danger" type="submit">"停用"</button>
                    </form>
                    <p class="hint">"停用需要輸入目前的驗證碼或一組備用碼。"</p>
                }.into_any()
            } else if let Some(s) = setup.get() {
                let grouped = s.secret.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(" ");
                view! {
                    <ol class="steps">
                        <li>"用驗證器 App（Google Authenticator、1Password、Authy…）掃描 QR code，"
                            "或手動輸入金鑰："<code class="secret">{grouped}</code></li>
                        <li>"輸入目前密碼與 App 顯示的 6 位數驗證碼完成啟用。"
                            {move || or_passkey().then_some("不記得密碼就留空，改以 Passkey 確認。")}</li>
                    </ol>
                    <QrCode data=s.otpauth_url.clone()/>
                    <p class="small"><a href=s.otpauth_url.clone()>"在此裝置的驗證器中開啟"</a></p>
                    <form class="row" on:submit=enable>
                        <input type="password" autocomplete="current-password" aria-label="目前密碼" placeholder="目前密碼"
                            required=move || !or_passkey()
                            prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev))/>
                        {code_input("numeric", "6 位數驗證碼")}
                        <button class="btn primary" type="submit">"啟用"</button>
                        <button class="btn ghost" type="button" on:click=move |_| { setup.set(None); password.set(String::new()) }>"取消"</button>
                    </form>
                }.into_any()
            } else {
                view! {
                    <p>"狀態："<span class="badge">"未啟用"</span></p>
                    <p class="hint">"啟用後，登入時除了密碼還需要手機上的驗證碼。啟用時要輸入目前密碼"
                        {move || if or_passkey() {
                            "，或以 Passkey 確認。"
                        } else {
                            "：以第三方登入建立、沒有密碼的帳號，要先請管理員設定密碼。"
                        }}</p>
                    <div><button class="btn primary" on:click=start>"設定兩步驟驗證"</button></div>
                }.into_any()
            }}
        </div>
    }
}

/// Renders a QR code as SVG elements (no HTML injection involved).
#[component]
fn QrCode(data: String) -> impl IntoView {
    let Ok(code) = qrcode::QrCode::new(data.as_bytes()) else {
        return ().into_any();
    };
    let w = code.width();
    let colors = code.to_colors();
    let quiet = 4;
    let size = w + quiet * 2;
    let rects = colors
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == qrcode::Color::Dark)
        .map(|(i, _)| {
            let (x, y) = (i % w + quiet, i / w + quiet);
            view! { <rect x=x.to_string() y=y.to_string() width="1" height="1"/> }
        })
        .collect_view();
    view! {
        <svg class="qr" viewBox=format!("0 0 {size} {size}") role="img" aria-label="2FA QR code" shape-rendering="crispEdges">
            <rect width=size.to_string() height=size.to_string() fill="#fff"/>
            <g fill="#000">{rects}</g>
        </svg>
    }
    .into_any()
}

/// Makes a passkey for the account that is signed in; then `made`. `failed`
/// hears of an attempt that led to none, and whether that was in the browser.
/// Where administrators need a passkey, one they have takes the place of the
/// password. That is a step of its own: browsers may want a click for each.
#[component]
pub(super) fn PasskeyForm(made: Callback<()>, failed: Callback<bool>) -> impl IntoView {
    let session = expect_context::<Session>();
    let notice = notice();
    let device = window().navigator().user_agent().ok();
    let name = RwSignal::new(device_label(device.as_deref()));
    let password = RwSignal::new(String::new());
    let code = RwSignal::new(String::new());
    let with_passkey = move || session.admin_passkey.get() == AdminProof::Yes;
    // What to ask the browser for, once that has been confirmed.
    let confirmed = RwSignal::new(None::<Value>);
    let busy = RwSignal::new(false);
    let here = WhileHere::new();
    let confirm = move || {
        busy.set(true);
        let signal = here.with_value(WhileHere::signal);
        spawn_local(async move {
            let done = async {
                let question = api::ask_to_sign(&SignFor::Add).await?;
                Ok(match passkey::sign(&question, signal).await {
                    Ok(signed) => {
                        let signed = Some(signed);
                        let who = PasskeyStart {
                            signed,
                            ..Default::default()
                        };
                        Ok(api::ask_for_new_passkey(&who).await?)
                    }
                    Err(failed) => Err(failed),
                })
            };
            let done: api::ApiResult<_> = done.await;
            // The page is gone.
            if busy.try_set(false).is_some() {
                return;
            }
            match done {
                Ok(Ok(question)) => confirmed.set(Some(question)),
                Ok(Err(Failed::Because(why))) => notice.err(why),
                Ok(Err(Failed::Cancelled)) => {}
                Err(e) => notice.err(e),
            }
            // The button could not keep the focus while it was off.
            sleep(0).await;
            if focus_lost() {
                focus_on(".passkeys .narrow .primary");
            }
        });
    };
    let add = move |ev: SubmitEvent| {
        ev.prevent_default();
        let ready = confirmed.get_untracked();
        if untrack(with_passkey) && ready.is_none() {
            return confirm();
        }
        busy.set(true);
        let who = PasskeyStart {
            password: password.get_untracked(),
            code: code.get_untracked().trim().into(),
            signed: None,
        };
        let (name, signal) = (name.get_untracked(), here.with_value(WhileHere::signal));
        spawn_local(async move {
            let done = async {
                let question = match ready {
                    Some(question) => question,
                    None => api::ask_for_new_passkey(&who).await?,
                };
                // Used up, whatever comes now.
                let _ = code.try_set(String::new());
                Ok(match passkey::make(&question, name, signal).await {
                    Ok(new) => Ok(api::add_passkey(&new).await?),
                    Err(failed) => Err(failed),
                })
            };
            let done: api::ApiResult<_> = done.await;
            let _ = busy.try_set(false);
            // Still good after an attempt that ended in the browser.
            if !matches!(done, Ok(Err(_))) {
                let _ = confirmed.try_set(None);
            }
            match done {
                Ok(Ok(())) => {
                    notice.ok("已新增 Passkey，下次可以用它登入");
                    let _ = password.try_set(String::new());
                    // Administrators may need one from now on (§6.5).
                    session.refresh();
                    made.try_run(());
                }
                Ok(Err(why)) => {
                    if let Failed::Because(why) = why {
                        notice.err(why);
                    }
                    failed.try_run(true);
                }
                Err(e) => {
                    notice.err(e);
                    failed.try_run(false);
                }
            }
        });
    };
    view! {
        <form class="stack narrow" on:submit=add>
            <label>"名稱（方便之後辨認）"<input required maxlength="200"
                prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev))/></label>
            <Show when=move || !with_passkey()>
                <label>"目前密碼"<input type="password" autocomplete="current-password" required
                    prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev))/></label>
                {move || session.twofa.get().then(|| view! {
                    <label>"兩步驟驗證碼（或備用碼）"<input autocomplete="one-time-code" autocapitalize="none" required
                        prop:value=move || code.get() on:input=move |ev| code.set(event_target_value(&ev))/></label>
                })}
                <p class="hint">"以第三方登入建立、沒有密碼的帳號，要先請管理員設定密碼。"</p>
            </Show>
            <p class="hint" role="status">{move || confirmed.with(Option::is_some).then_some(
                "已確認。現在建立新的 Passkey，瀏覽器會問要放在哪個裝置。")}</p>
            <div><button class="btn primary" type="submit" disabled=move || busy.get()>
                {move || match (busy.get(), with_passkey(), confirmed.with(Option::is_some)) {
                    (true, ..) => "請依瀏覽器的指示操作…",
                    (_, false, _) => "新增 Passkey",
                    (_, true, false) => "以 Passkey 確認",
                    (_, true, true) => "建立新的 Passkey",
                }}
            </button></div>
        </form>
    }
}

#[component]
fn PasskeysCard(devices: RwSignal<u32>) -> impl IntoView {
    let session = expect_context::<Session>();
    let notice = notice();
    let version = RwSignal::new(0u32);
    let answer = latest(
        || (),
        version,
        move |()| async move { api::passkeys().await.map_err(|e| notice.err(e)) },
    );
    let list = Memo::new(move |old: Option<&Vec<PasskeyInfo>>| match answer.get() {
        Some(Ok(new)) => new,
        _ => old.cloned().unwrap_or_default(),
    });
    // There is none here to confirm a further one with.
    let not_from_here = move || {
        session.admin_passkey.get() == AdminProof::Yes
            && list.with(|l| !l.is_empty() && !works_here(l))
    };
    view! {
        <div class="card stack passkeys">
            <h3 tabindex="-1">"Passkey"</h3>
            <p class="hint">"用手機、電腦或密碼管理器裡的 Passkey 登入，以指紋、臉部或 PIN 確認是您本人，"
                "不必輸入密碼與驗證碼；"
                {move || if session.admin_passkey.get() == AdminProof::Yes {
                    "系統管理員只能這樣登入，密碼不行。"
                } else {
                    "密碼仍然可以登入。"
                }}</p>
            <p class="hint">"看到不認得的 Passkey，請變更密碼並移除它（移除時會登出其他裝置）；只變更密碼或登出其他裝置，它仍然能登入。"</p>
            <Show when=move || !list.with(Vec::is_empty)>
                <table class="table">
                    <thead><tr><th>"名稱"</th><th>"適用網址"</th><th>"新增（UTC）"</th><th>"最後使用（UTC）"</th><th></th></tr></thead>
                    <tbody>
                        <For each=move || list.get() key=|p| p.id let(p)>
                            <PasskeyRow p=p version=version devices=devices/>
                        </For>
                    </tbody>
                </table>
            </Show>
            {move || (session.admin_passkey.get() == AdminProof::Yes && list.with(Vec::len) == 1).then(|| view! {
                <p><b>"只有一個 Passkey，裝置遺失就進不來了。請在另一個裝置再新增一個。"</b></p>
            })}
            {match passkey::unavailable() {
                Some(why) => view! { <p>{why}</p> }.into_any(),
                None => view! {
                    <Show when=not_from_here>
                        <p>"要新增這個網址的 Passkey，請在您已經有 Passkey 的網址，到「管理 → 使用者」為自己發出一次性代碼。"</p>
                    </Show>
                    // The banner says what to do instead.
                    <Show when=move || session.admin_passkey.get() != AdminProof::Needed && !not_from_here()>
                        <PasskeyForm made=Callback::new(move |()| { version.try_update(|v| *v += 1); }) failed=Callback::new(|_| ())/>
                    </Show>
                }.into_any(),
            }}
        </div>
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Ask {
    Name,
    Remove,
}

#[component]
fn PasskeyRow(p: PasskeyInfo, version: RwSignal<u32>, devices: RwSignal<u32>) -> impl IntoView {
    let notice = notice();
    let id = p.id;
    let name = RwSignal::new(p.name.clone());
    let typed = RwSignal::new(p.name);
    let asking = RwSignal::new(None::<Ask>);
    // As in the list of users: each question takes the button pressed away.
    let cell = NodeRef::<leptos::html::Td>::new();
    Effect::new(move |before: Option<Option<Ask>>| {
        let now = asking.get();
        let css = match (now, before.flatten()) {
            (Some(Ask::Name), _) => "input",
            (Some(Ask::Remove), _) => ".ghost",
            (None, Some(Ask::Name)) => "button",
            (None, Some(Ask::Remove)) => ".danger",
            (None, None) => return now,
        };
        request_animation_frame(move || {
            if let Some(cell) = cell.try_get_untracked().flatten() {
                focus_in(&cell, css);
            }
        });
        now
    });
    let rename = move |ev: SubmitEvent| {
        ev.prevent_default();
        let new = typed.get_untracked().trim().to_string();
        spawn_local(async move {
            match api::rename_passkey(id, &new).await {
                Ok(()) => {
                    let _ = name.try_set(new);
                    let _ = asking.try_set(None);
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let remove = move |ev: MouseEvent| {
        pass_focus(&ev, ".passkeys .danger", ".passkeys h3");
        spawn_local(async move {
            match api::remove_passkey(id).await {
                Ok(()) => {
                    notice.ok("已移除 Passkey，並登出其他裝置");
                    version.try_update(|v| *v += 1);
                    devices.try_update(|v| *v += 1);
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let ask_name = move |_| {
        typed.set(name.get_untracked());
        asking.set(Some(Ask::Name));
    };
    view! {
        <tr>
            <td>{name}</td>
            <td class="small">{p.origin}</td>
            <td class="small">{p.created_at}</td>
            <td class="small">{p.last_used_at.unwrap_or_else(|| "尚未使用".into())}</td>
            <td class="actions" node_ref=cell>
                {move || match asking.get() {
                    Some(Ask::Name) => view! {
                        <form class="row" on:submit=rename>
                            <input aria-label="新名稱" required maxlength="200"
                                prop:value=move || typed.get() on:input=move |ev| typed.set(event_target_value(&ev))/>
                            <button class="btn small primary" type="submit">"確定"</button>
                            <button class="btn small ghost" type="button" on:click=move |_| asking.set(None)>"取消"</button>
                        </form>
                    }.into_any(),
                    Some(Ask::Remove) => view! {
                        <span class="row">"不能再用它登入，其他裝置也會登出。"
                            <button class="btn small danger" on:click=remove>"確定移除"</button>
                            <button class="btn small ghost" on:click=move |_| asking.set(None)>"取消"</button></span>
                    }.into_any(),
                    None => view! {
                        <button class="btn small" aria-label=move || format!("重新命名：{}", name.get()) on:click=ask_name>"重新命名"</button>
                        <button class="btn small danger" aria-label=move || format!("移除：{}", name.get())
                            on:click=move |_| asking.set(Some(Ask::Remove))>"移除"</button>
                    }.into_any(),
                }}
            </td>
        </tr>
    }
}

/// "Chrome · Windows" from a User-Agent string (best effort, display only).
pub(super) fn device_label(ua: Option<&str>) -> String {
    let ua = ua.unwrap_or("");
    let browser = if ua.contains("Edg/") {
        "Edge"
    } else if ua.contains("Firefox/") {
        "Firefox"
    } else if ua.contains("Chrome/") || ua.contains("CriOS/") {
        "Chrome"
    } else if ua.contains("Safari/") {
        "Safari"
    } else {
        ""
    };
    let os = if ua.contains("iPhone") || ua.contains("iPad") {
        "iOS"
    } else if ua.contains("Android") {
        "Android"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Mac OS X") || ua.contains("Macintosh") {
        "macOS"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    match (browser, os) {
        ("", "") if ua.is_empty() => "未知裝置".to_string(),
        ("", "") => ua.chars().take(40).collect(),
        (b, "") => b.to_string(),
        ("", o) => o.to_string(),
        (b, o) => format!("{b} · {o}"),
    }
}

#[component]
fn SessionsCard(devices: RwSignal<u32>) -> impl IntoView {
    let notice = notice();
    let answer = latest(
        || (),
        devices,
        move |()| async move { api::sessions().await.map_err(|e| notice.err(e)) },
    );
    let list = Memo::new(move |old: Option<&Vec<SessionInfo>>| match answer.get() {
        Some(Ok(new)) => new,
        _ => old.cloned().unwrap_or_default(),
    });
    let load = move || devices.update(|v| *v += 1);
    let sign_out = move |id: String| {
        spawn_local(async move {
            match api::revoke_session(&id).await {
                Ok(()) => {
                    notice.ok("已登出該裝置");
                    load();
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let others = move |_| {
        spawn_local(async move {
            match api::revoke_other_sessions().await {
                Ok(r) => {
                    notice.ok(format!("已登出其他 {} 台裝置", r.count));
                    load();
                }
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <div class="card stack">
            <h3>"已登入的裝置"</h3>
            <p class="hint">"列出目前仍能使用的登入（時間為 UTC）。看到不認得的裝置，請變更密碼（會登出其他所有裝置），並移除上面不認得的 Passkey。"</p>
            <table class="table">
                <thead><tr><th>"裝置"</th><th>"IP"</th><th>"最後使用"</th><th>"登入時間"</th><th></th></tr></thead>
                <tbody>
                    {move || list.get().into_iter().map(|s| {
                        let id = s.id.clone();
                        view! {
                            <tr>
                                <td>
                                    {device_label(s.user_agent.as_deref())}
                                    {s.current.then(|| view! { " " <span class="badge">"目前這台"</span> })}
                                </td>
                                <td class="nowrap small">{s.ip.clone().unwrap_or_default()}</td>
                                <td class="nowrap small">{s.last_seen_at.clone()}</td>
                                <td class="nowrap small">{s.created_at.clone()}</td>
                                <td>{(!s.current).then(|| view! {
                                    <button class="btn small" on:click=move |_| sign_out(id.clone())>"登出"</button>
                                })}</td>
                            </tr>
                        }
                    }).collect_view()}
                </tbody>
            </table>
            <div><button class="btn" on:click=others
                disabled=move || list.get().iter().all(|s| s.current)>"登出其他所有裝置"</button></div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::device_label;

    #[test]
    fn labels_common_browsers() {
        let chrome_win = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36";
        assert_eq!(device_label(Some(chrome_win)), "Chrome · Windows");
        let safari_ios = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
        assert_eq!(device_label(Some(safari_ios)), "Safari · iOS");
        assert_eq!(device_label(None), "未知裝置");
    }
}
