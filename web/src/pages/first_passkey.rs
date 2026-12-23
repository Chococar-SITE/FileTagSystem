//! What an administrator of a new installation sees first at its https address
//! (§6.5): a passkey, before anything else. Only the page asks for it. Until
//! there is one the password is as good as ever, so nothing is lost by passing.

use super::account::PasskeyForm;
use super::admin_passkey::{here, works_here};
use crate::api;
use crate::app::{notice, Session};
use filetag_shared::AdminPasskey;
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::use_navigate;

/// What it means that administrators sign in only with a passkey, for whoever
/// is about to bring that into force from this address. `admins`: all there are.
#[component]
pub fn WhatChanges(#[prop(into)] admins: Signal<Vec<AdminPasskey>>) -> impl IntoView {
    let session = expect_context::<Session>();
    let without = move || {
        let me = session.user.with(|u| u.as_ref().map(|u| u.id));
        let mut names = admins.get();
        names.retain(|a| Some(a.id) != me && !works_here(&a.passkeys));
        let names: Vec<_> = names.into_iter().map(|a| a.username).collect();
        (!names.is_empty()).then(|| names.join("、"))
    };
    view! {
        <p>"從現在起，系統管理員只能用 Passkey 登入，也才能管理本站。您的帳號只能在 "<b>{here()}</b>
            " 用 Passkey 登入；密碼、GitHub、Google，以及用 http 或 IP 位址開啟時都不行。\
             電視、舊平板等不能用 Passkey 的裝置，請另外建立一個一般帳號。"</p>
        {move || without().map(|names| view! {
            <p>"還沒有這個網址的 Passkey，之後需要您給一次性代碼的管理員："<b>{names}</b>"。"</p>
        })}
    }
}

#[component]
pub fn FirstPasskeyPage(skipped: RwSignal<bool>) -> impl IntoView {
    let session = expect_context::<Session>();
    let notice = notice();
    let navigate = use_navigate();
    // Whether the last attempt failed, and in the browser.
    let failed = RwSignal::new(None::<bool>);
    let admins = RwSignal::new(Vec::new());
    spawn_local(async move {
        // Without an answer it stays with the rest of the text.
        if let Ok(answer) = api::admin_passkeys().await {
            let _ = admins.try_set(answer.admins);
        }
    });
    let made = Callback::new(move |()| {
        navigate("/account", Default::default());
        skipped.set(true);
    });
    view! {
        <main class="wizard-wrap">
            <div class="card wizard">
                <h1>"先建立您的 Passkey"</h1>
                <WhatChanges admins=admins/>
                <PasskeyForm made=made failed=Callback::new(move |browser| failed.set(Some(browser)))/>
                <div role="status">
                    {move || (failed.get() == Some(true)).then_some(
                        "沒有建立 Passkey。可能的原因：瀏覽器不信任這個網站的憑證、裝置沒有設定螢幕鎖定或 PIN，或裝置太舊。\
                         可以改用手機或安全金鑰。")}
                </div>
                <div class="row">
                    <Show when=move || failed.get().is_some()>
                        <button class="btn" type="button" on:click=move |_| skipped.set(true)>"這次先略過"</button>
                    </Show>
                    <button class="btn ghost" type="button" on:click=move |_| session.sign_out(notice)>"登出"</button>
                </div>
            </div>
        </main>
    }
}
