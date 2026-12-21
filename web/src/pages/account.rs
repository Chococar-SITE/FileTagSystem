//! The signed-in user's own account: password and two-step verification.

use crate::api;
use crate::app::{notice, Session};
use filetag_shared::TwoFaSetup;
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos::task::spawn_local;

#[component]
pub fn AccountPage() -> impl IntoView {
    let session = expect_context::<Session>();
    view! {
        <div class="page">
            <h2>"我的帳號"</h2>
            {move || session.user.get().map(|u| view! {
                <div class="card">
                    <p><b>{u.username}</b>" "<span class="muted">{u.email}</span></p>
                    {move || session.is_admin.get().then(|| view! { <span class="badge">"系統管理員"</span> })}
                </div>
            })}
            <PasswordCard/>
            <TwoFaCard/>
        </div>
    }
}

#[component]
fn PasswordCard() -> impl IntoView {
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
        spawn_local(async move {
            match api::twofa_enable(code.get_untracked().trim()).await {
                Ok(b) => {
                    backup.set(b.backup_codes);
                    setup.set(None);
                    code.set(String::new());
                    session.twofa.set(true);
                    notice.ok("已啟用兩步驟驗證");
                }
                Err(e) if e.status == 400 => notice.err("驗證碼不正確，請確認手機時間正確後再試"),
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
                    notice.ok("已停用兩步驟驗證");
                }
                Err(e) if e.status == 400 => notice.err("驗證碼不正確"),
                Err(e) => notice.err(e),
            }
        })
    };
    let code_input = move || {
        view! {
            <input inputmode="numeric" autocomplete="one-time-code" required placeholder="6 位數驗證碼"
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
                        {code_input()}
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
                        <li>"輸入 App 顯示的 6 位數驗證碼完成啟用。"</li>
                    </ol>
                    <QrCode data=s.otpauth_url.clone()/>
                    <p class="small"><a href=s.otpauth_url.clone()>"在此裝置的驗證器中開啟"</a></p>
                    <form class="row" on:submit=enable>
                        {code_input()}
                        <button class="btn primary" type="submit">"啟用"</button>
                        <button class="btn ghost" type="button" on:click=move |_| setup.set(None)>"取消"</button>
                    </form>
                }.into_any()
            } else {
                view! {
                    <p>"狀態："<span class="badge">"未啟用"</span></p>
                    <p class="hint">"啟用後，登入時除了密碼還需要手機上的驗證碼。"</p>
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
