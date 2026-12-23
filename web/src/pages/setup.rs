//! The first start (§2.4): which database, and who is in charge.

use crate::api;
use crate::app::{notice, Session};
use crate::components::{DatabaseForm, DatabaseKind, PostgresFields};
use filetag_shared::{CreateUserRequest, SetupRequest};
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos::task::spawn_local;

/// `needed` is cleared once the server has been set up.
#[component]
pub fn SetupPage(needed: RwSignal<bool>) -> impl IntoView {
    let session = expect_context::<Session>();
    let notice = notice();
    let code = RwSignal::new(String::new());
    let database = DatabaseForm::new(false);
    let username = RwSignal::new(String::new());
    let email = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let confirm = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    // The database already has a site in it, with its own administrators.
    let taken_over = Memo::new(move |_| matches!(database.found.get(), Some(Ok(c)) if c.users > 0));

    let submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        let admin = (!taken_over.get_untracked()).then(|| CreateUserRequest {
            username: username.get_untracked().trim().into(),
            email: email.get_untracked(),
            password: password.get_untracked(),
        });
        if admin.is_some() && password.get_untracked() != confirm.get_untracked() {
            error.set(Some("兩次輸入的密碼不一致".into()));
            return;
        }
        let req = SetupRequest {
            code: code.get_untracked(),
            database: untrack(|| database.choice()),
            admin,
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let user = match (api::set_up(&req).await, &req.admin) {
                (Ok(()), Some(a)) => match api::login(&a.username, &a.password).await {
                    Ok(r) => r.user,
                    // There was a site in the database, which nobody had tested.
                    Err(e) if e.status == 401 => {
                        notice.ok("設定完成。資料庫裡已經有網站的資料，請用原本的帳號登入");
                        None
                    }
                    Err(e) => {
                        notice.err(e);
                        None
                    }
                },
                (Ok(()), None) => None,
                // Somebody else was faster, or the answer to the last try was lost.
                (Err(e), _) if e.status == 404 => {
                    notice.ok("這台伺服器已經設定好了，請登入");
                    None
                }
                (Err(e), _) => {
                    busy.set(false);
                    error.set(Some(e.to_string()));
                    return;
                }
            };
            if user.is_some() {
                if let Err(e) = session.signed_in(user).await {
                    notice.err(e);
                }
            }
            needed.set(false);
        });
    };

    view! {
        <main class="wizard-wrap">
            <form class="card wizard fields" on:submit=submit>
                <h1>"🏷 FileTag"</h1>
                <p class="muted">"這台伺服器是新的。填好以下項目就可以開始使用。"</p>
                <div>
                    <label>"設定碼"<input required autocomplete="off" autocapitalize="none" spellcheck="false" aria-describedby="code-hint"
                        prop:value=move || code.get() on:input=move |ev| code.set(event_target_value(&ev))/></label>
                    <p class="hint" id="code-hint">"用來確認您是伺服器的主人。伺服器啟動時會把它寫在紀錄裡（終端機的畫面上）；使用 Docker Compose 時，執行 "<code>"docker compose logs"</code>" 就能看到。"</p>
                </div>
                <DatabaseKind f=database/>
                <Show when=move || database.postgres.get()>
                    <PostgresFields f=database code=code/>
                </Show>
                <Show when=move || !taken_over.get()>
                    <fieldset class="stack">
                        <legend>"第一位管理員"</legend>
                        <label>"帳號"<input required maxlength="64" autocomplete="username" autocapitalize="none" spellcheck="false"
                            prop:value=move || username.get() on:input=move |ev| username.set(event_target_value(&ev))/></label>
                        <label>"Email（可留空）"<input type="email" autocomplete="email"
                            prop:value=move || email.get() on:input=move |ev| email.set(event_target_value(&ev))/></label>
                        <label>"密碼（至少 8 個字元）"<input type="password" autocomplete="new-password" required minlength="8"
                            prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev))/></label>
                        <label>"再輸入一次密碼"<input type="password" autocomplete="new-password" required
                            prop:value=move || confirm.get() on:input=move |ev| confirm.set(event_target_value(&ev))/></label>
                    </fieldset>
                </Show>
                {move || error.get().map(|e| view! { <p class="error" role="alert">{e}</p> })}
                <button class="btn primary" type="submit" disabled=move || busy.get()>
                    {move || if busy.get() { "設定中…" } else { "完成設定" }}
                </button>
                {move || busy.get().then(|| view! { <p class="hint" role="status">"正在準備資料庫，可能需要幾秒鐘。"</p> })}
            </form>
        </main>
    }
}
