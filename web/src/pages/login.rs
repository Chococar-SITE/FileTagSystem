use crate::api;
use crate::app::Session;
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::use_query_map;

#[component]
pub fn LoginPage() -> impl IntoView {
    let session = expect_context::<Session>();
    let query = use_query_map();
    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let code = RwSignal::new(String::new());
    let twofa = RwSignal::new(query.with_untracked(|q| q.get("twofa").is_some()));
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
            busy.set(false);
            match res {
                Ok(r) if r.twofa_required => twofa.set(true),
                Ok(r) => session.user.set(r.user),
                Err(e) if e.status == 401 => error.set(Some(
                    if second_step {
                        "驗證碼錯誤"
                    } else {
                        "帳號或密碼錯誤"
                    }
                    .into(),
                )),
                Err(e) => error.set(Some(e.to_string())),
            }
        });
    };

    view! {
        <div class="login-wrap">
            <form class="card login" on:submit=submit>
                <h1>"🏷 FileTag"</h1>
                <p class="muted">"檔案標籤管理系統"</p>
                <Show
                    when=move || twofa.get()
                    fallback=move || view! {
                        <label>"帳號"<input autocomplete="username" required
                            prop:value=move || username.get() on:input=move |ev| username.set(event_target_value(&ev))/></label>
                        <label>"密碼"<input type="password" autocomplete="current-password" required
                            prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev))/></label>
                    }
                >
                    <label>"兩步驟驗證碼（或備用碼）"
                        <input inputmode="numeric" autocomplete="one-time-code" required
                            prop:value=move || code.get() on:input=move |ev| code.set(event_target_value(&ev))/>
                    </label>
                </Show>
                {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
                <button class="btn primary" type="submit" disabled=move || busy.get()>
                    {move || if busy.get() { "登入中…" } else { "登入" }}
                </button>
                {move || {
                    let ps = providers.get().unwrap_or_default();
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
        </div>
    }
}
