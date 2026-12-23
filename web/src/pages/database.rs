//! Administration: the database in use, and moving to another one (§2.4).

use crate::api;
use crate::app::Session;
use crate::components::{DatabaseForm, DatabaseKind, PostgresFields};
use crate::pages::sleep;
use crate::util::{is_local_database, zh_error};
use filetag_shared::{AdminPasskey, DatabaseStatus, MoveRequest, MoveStatus};
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos::task::spawn_local;

#[component]
pub fn DatabaseTab() -> impl IntoView {
    let status = RwSignal::new(None::<DatabaseStatus>);
    let error = RwSignal::new(None::<String>);
    let follow = move || {
        spawn_local(async move {
            loop {
                let answer = api::database().await;
                // The tab may be gone by now.
                let Some(known) = status.try_with_untracked(Option::is_some) else {
                    break;
                };
                match answer {
                    Ok(mut s) => {
                        // Old news: this page now shows the database moved to.
                        if !known
                            && s.moving
                                .as_ref()
                                .is_some_and(|m| !m.running && m.error.is_none())
                        {
                            s.moving = None;
                        }
                        let running = s.moving.as_ref().is_some_and(|m| m.running);
                        status.set(Some(s));
                        if !running {
                            break;
                        }
                    }
                    // Moving goes on without us.
                    Err(_) if known => {}
                    Err(e) => {
                        error.set(Some(e.to_string()));
                        break;
                    }
                }
                sleep(1_000).await;
            }
        });
    };
    follow();
    let moving = Memo::new(move |_| status.get().and_then(|s| s.moving));
    let running = Memo::new(move |_| moving.get().is_some_and(|m| m.running));
    let current = Memo::new(move |_| status.get().map(|s| DatabaseStatus { moving: None, ..s }));
    let started = Callback::new(move |()| {
        status.update(|s| {
            if let Some(s) = s {
                s.moving = Some(MoveStatus {
                    running: true,
                    ..Default::default()
                });
            }
        });
        follow();
    });
    view! {
        {move || error.get().map(|e| view! { <p class="error" role="alert">{e}</p> })}
        {move || (status.with(Option::is_none) && error.with(Option::is_none)).then(|| view! { <p class="hint">"載入中…"</p> })}
        {move || current.get().map(|s| view! { <Current s=s/> })}
        <Show when=move || running.get()>
            <Moving m=Signal::derive(move || moving.get().unwrap_or_default())/>
        </Show>
        {move || moving.get().filter(|m| !m.running).map(|m| match m.error {
            None => view! {
                <div class="card ok-box" role="status">{format!("搬移完成，共 {} 筆資料，網站已經改用新的資料庫。舊的資料庫原封不動保留著。", m.total)}</div>
            }.into_any(),
            Some(e) => view! {
                <div class="card error" role="alert">{format!("搬移失敗，仍然使用原本的資料庫，資料沒有變動。{}", zh_error(&e))}</div>
            }.into_any(),
        })}
        // Made anew for another database, but not after a failure: the answers
        // are needed for the next try.
        {move || current.get().filter(|s| !s.fixed).map(|s| view! {
            <MoveForm from_postgres=s.postgres running=running started=started/>
        })}
    }
}

#[component]
fn Current(s: DatabaseStatus) -> impl IntoView {
    let exposed = s.postgres && !s.encrypted && !is_local_database(&s.place);
    view! {
        <div class="card stack">
            <h2>"目前使用的資料庫"</h2>
            <div class="row">
                {if s.postgres { "PostgreSQL" } else { "SQLite 檔案" }}
                <code class="place">{s.place}</code>
                {s.encrypted.then(|| view! { <span class="badge on">"連線已加密"</span> })}
            </div>
            {exposed.then(|| view! {
                <p class="warning">"⚠ 和資料庫伺服器的連線沒有加密：所有內容都以明文經過網路，途中的人可以看到並竄改。只適合可信任的私人網路。"</p>
            })}
            {s.fixed.then(|| view! {
                <p class="hint">"由環境變數 "<code>"DATABASE_URL"</code>" 指定，所以不能在這裡更換。請修改伺服器的環境變數，再重新啟動。"</p>
            })}
        </div>
    }
}

#[component]
fn Moving(m: Signal<MoveStatus>) -> impl IntoView {
    view! {
        <div class="card stack">
            <h2 id="moving">"正在搬移資料庫"</h2>
            // Without a value until it is known how much there is.
            <progress aria-labelledby="moving" max=move || m.get().total.max(1).to_string()
                value=move || Some(m.get()).filter(|m| m.total > 0).map(|m| m.done.to_string())></progress>
            <div class="count">{move || {
                let m = m.get();
                match m.total {
                    0 => "正在準備新的資料庫…".into(),
                    total if m.done == total => format!("已複製全部 {total} 筆資料，正在切換…"),
                    total => format!("已複製 {} / {total} 筆資料", m.done),
                }
            }}</div>
            <p class="hint">"期間網站可以瀏覽，但暫時不能修改。離開這個頁面不會中斷搬移。"</p>
        </div>
    }
}

#[component]
fn MoveForm(from_postgres: bool, running: Memo<bool>, started: Callback<()>) -> impl IntoView {
    let session = expect_context::<Session>();
    let f = DatabaseForm::new(!from_postgres);
    let password = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        if busy.get_untracked() {
            return;
        }
        let req = MoveRequest {
            password: password.get_untracked(),
            database: untrack(|| f.choice()),
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let answer = api::move_database(&req).await;
            // The tab may be gone by now.
            let _ = busy.try_set(false);
            match answer {
                Ok(()) => {
                    let _ = password.try_set(String::new());
                    started.try_run(());
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.to_string()));
                }
            }
        });
    };
    view! {
        <Show when=move || !running.get()>
            <form class="card stack fields" on:submit=submit>
                <h2>{if from_postgres { "搬到另一個資料庫" } else { "搬到 PostgreSQL" }}</h2>
                <ul class="bullets">
                    <li>"所有資料（帳號、權限、標籤、紀錄）都會複製過去，完成後網站自動改用新的資料庫，不必重新啟動或登入。"</li>
                    <li>"搬移期間網站可以瀏覽，但暫時不能修改。"</li>
                    <li>"舊的資料庫會原封不動保留。"</li>
                </ul>
                {from_postgres.then(|| view! { <DatabaseKind f=f/> })}
                <Show when=move || f.postgres.get()>
                    <PostgresFields f=f/>
                </Show>
                // Otherwise the passkey is asked for in its place.
                <Show when=move || session.admin_passkey.get() != AdminPasskey::Yes>
                    <label>"您在這個網站的密碼"<input type="password" autocomplete="current-password" required
                        prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev))/></label>
                </Show>
                {move || error.get().map(|e| view! { <p class="error" role="alert">{e}</p> })}
                // Not `disabled`: it could not get the focus back from the dialog.
                <div><button class="btn primary" type="submit" aria-disabled=move || busy.get().to_string()>"開始搬移"</button></div>
            </form>
        </Show>
    }
}
