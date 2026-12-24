use crate::api;
use crate::app::Session;
use crate::focus::{focus_lost, focus_on};
use crate::pages::sleep;
use crate::passkey::{self, Failed, WhileHere};
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::{use_navigate, use_query_map};
use leptos_router::NavigateOptions;

#[component]
pub fn LoginPage() -> impl IntoView {
    let session = expect_context::<Session>();
    let query = use_query_map();
    let navigate = use_navigate();
    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let code = RwSignal::new(String::new());
    let twofa = RwSignal::new(query.with_untracked(|q| q.get("twofa").is_some()));
    let code_input = NodeRef::<leptos::html::Input>::new();
    // Not `on_load`, which is for once and panics when, after starting over, the
    // code is asked for again.
    Effect::new(move |_| code_input.get().map(|el| el.focus()));
    let busy = RwSignal::new(false);
    let error = RwSignal::new(query.with_untracked(|q| match q.get("error").as_deref() {
        Some("email_unverified") => Some("此第三方帳號的 Email 尚未驗證，無法登入。".to_string()),
        Some("no_account") => Some("此第三方帳號沒有對應的本系統帳號，請聯絡管理員。".to_string()),
        Some(_) => Some("第三方登入失敗，請再試一次。".to_string()),
        None => None,
    }));
    let providers = LocalResource::new(|| async { api::providers().await.unwrap_or_default() });

    let submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        busy.set(true);
        error.set(None);
        let second_step = twofa.get_untracked();
        spawn_local(async move {
            let res = if second_step {
                api::verify_2fa(code.get_untracked().trim()).await
            } else {
                api::login(username.get_untracked().trim(), &password.get_untracked()).await
            };
            match res {
                Ok(r) if r.twofa_required => twofa.set(true),
                Ok(r) => {
                    if let Err(e) = session.signed_in(r.user).await {
                        error.set(Some(e.into()));
                    }
                }
                // The same answer for a wrong code and for a sign-in started
                // too long ago; the way back below helps with the latter.
                Err(e) if e.status == 401 => error.set(Some(
                    if second_step {
                        "驗證碼錯誤，或等候太久。多試幾次仍不行的話，請重新登入。"
                    } else {
                        "帳號或密碼錯誤"
                    }
                    .into(),
                )),
                Err(e) => error.set(Some(e.to_string())),
            }
            busy.set(false);
        });
    };

    let passkey_note = RwSignal::new(false);
    let here = WhileHere::new();
    let with_passkey = move |_| {
        busy.set(true);
        error.set(None);
        passkey_note.set(false);
        let signal = here.with_value(WhileHere::signal);
        spawn_local(async move {
            let done = async {
                let question = api::ask_for_passkey().await?;
                let signed = match passkey::sign(&question, signal).await {
                    Ok(signed) => signed,
                    Err(failed) => return Ok(Err(failed)),
                };
                let user = api::login_with_passkey(&signed).await?.user;
                Ok(session.signed_in(user).await.map_err(Failed::Because))
            };
            let done: api::ApiResult<_> = done.await;
            // The page is gone.
            if busy.try_set(false).is_some() {
                return;
            }
            match done {
                Ok(Ok(())) => return,
                Ok(Err(Failed::Cancelled)) => passkey_note.set(true),
                Ok(Err(Failed::Because(why))) => error.set(Some(why.into())),
                Err(e) if e.status == 401 => error.set(Some(
                    "這個 Passkey 無法登入，可能已經移除或失效。請改用密碼登入。".into(),
                )),
                Err(e) => error.set(Some(e.to_string())),
            }
            // It could not keep the focus while it was off.
            sleep(0).await;
            if focus_lost() {
                focus_on(".login .passkey");
            }
        });
    };

    let start_over = move |_| {
        twofa.set(false);
        code.set(String::new());
        password.set(String::new());
        error.set(None);
        // Drop `?twofa=1` (from an OAuth sign-in), or a reload leads back.
        let replace = NavigateOptions {
            replace: true,
            ..Default::default()
        };
        navigate("/login", replace);
    };

    view! {
        <main class="login-wrap">
            <form class="card login" on:submit=submit>
                <h1>"🏷 FileTag"</h1>
                <p class="muted">"檔案標籤管理系統"</p>
                <Show
                    when=move || twofa.get()
                    fallback=move || view! {
                        <label>"帳號"<input autocomplete="username" autocapitalize="none" spellcheck="false" required
                            prop:value=move || username.get() on:input=move |ev| username.set(event_target_value(&ev))/></label>
                        <label>"密碼"<input type="password" autocomplete="current-password" required
                            prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev))/></label>
                    }
                >
                    <label>"兩步驟驗證碼（或備用碼）"
                        // Not inputmode="numeric": backup codes have letters.
                        <input autocomplete="one-time-code" autocapitalize="none" required node_ref=code_input
                            prop:value=move || code.get() on:input=move |ev| code.set(event_target_value(&ev))/>
                    </label>
                </Show>
                {move || error.get().map(|e| view! { <p class="error" role="alert">{e}</p> })}
                <button class="btn primary" type="submit" disabled=move || busy.get()>
                    {move || if busy.get() { "登入中…" } else { "登入" }}
                </button>
                {move || (passkey::unavailable().is_none() && !twofa.get()).then(|| view! {
                    <button class="btn passkey" type="button" disabled=move || busy.get() on:click=with_passkey>"使用 Passkey 登入"</button>
                    <p class="muted small" role="status">{move || passkey_note.get().then_some(
                        "沒有用 Passkey 登入。還沒有新增過的話，請用密碼登入，再到「我的帳號」新增。")}</p>
                })}
                {move || (providers.get().is_some_and(|p| p.admin_passkey) && !twofa.get()).then(|| view! {
                    <p class="muted small">{match passkey::unavailable() {
                        None => "系統管理員請用 Passkey 登入。有了 Passkey，密碼就不能再用。這個網址還沒有您的 Passkey 時，\
                                 請在原本的網址為自己發一次性代碼，或請另一位系統管理員給您，到本站的 /passkey 輸入；\
                                 都不行時，在伺服器上執行 recover-admin。",
                        Some(_) => "系統管理員只能在設定 Passkey 的網址（https）登入，這個網址不行。",
                    }}</p>
                })}
                {
                    let start_over = start_over.clone();
                    move || twofa.get().then(|| view! {
                        // Not while an answer is on its way, which would sign in after all.
                        <button class="btn ghost" type="button" disabled=move || busy.get() on:click=start_over.clone()>"← 改用其他帳號或重新登入"</button>
                    })
                }
                {move || {
                    let ps = providers.get().unwrap_or_default().providers;
                    (!ps.is_empty() && !twofa.get()).then(|| view! {
                        <div class="oauth">
                            <p class="muted small">"或使用"</p>
                            {ps.into_iter().map(|p| {
                                let label = match p.as_str() { "github" => "GitHub", "google" => "Google", o => o }.to_string();
                                view! { <a class="btn" rel="external" href=format!("/api/auth/oauth/{p}")>{label}</a> }
                            }).collect_view()}
                        </div>
                    })
                }}
            </form>
        </main>
    }
}
