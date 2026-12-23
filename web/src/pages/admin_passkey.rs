//! 管理 → 使用者: the passkeys of the system administrators, and the one-time
//! codes they give each other (§6.5).

use crate::api;
use crate::app::{notice, Session};
use crate::focus::{focus_in, focus_lost};
use crate::latest::latest;
use crate::pages::sleep;
use crate::passkey::{self, Failed, WhileHere};
use filetag_shared::{AdminPasskey, PasskeyInfo, SignFor};
use leptos::prelude::*;
use leptos::task::spawn_local;

fn here() -> String {
    window().location().origin().unwrap_or_default()
}

fn works_here(passkeys: &[PasskeyInfo]) -> bool {
    let here = here();
    passkeys.iter().any(|p| p.origin == here)
}

/// Asks again when `version` is raised.
#[component]
pub fn AdminPasskeysCard(version: RwSignal<u32>) -> impl IntoView {
    let session = expect_context::<Session>();
    let notice = notice();
    let answer = latest(
        || (),
        version,
        move |()| async move { api::admin_passkeys().await.map_err(|e| notice.err(e)) },
    );
    let list = Memo::new(move |old: Option<&Vec<AdminPasskey>>| match answer.get() {
        Some(Ok(new)) => new.admins,
        _ => old.cloned().unwrap_or_default(),
    });
    let me = Memo::new(move |_| session.user.with(|u| u.as_ref().map(|u| u.id)));
    // Whether there are buttons: they take a passkey of one's own.
    let ready = Memo::new(move |_| {
        let mine = |a: &AdminPasskey| Some(a.id) == me.get() && works_here(&a.passkeys);
        passkey::unavailable().is_none() && list.with(|l| l.iter().any(mine))
    });
    let why_not = move || {
        match passkey::unavailable() {
        Some(why) => view! { <p>{why}</p> }.into_any(),
        None => view! {
            <p>"要發出一次性代碼，請先到"<a href="/account">"「我的帳號」"</a>"新增這個網址的 Passkey。"</p>
        }
        .into_any(),
    }
    };
    view! {
        <Show when=move || !list.with(Vec::is_empty)>
            <section class="card stack admin-passkeys">
                <h3>"系統管理員的 Passkey"</h3>
                <p class="hint">"看到不認得的 Passkey，就發一次性代碼給本人：使用後原有的 Passkey 全部移除。"
                    "懷疑帳號正被別人使用時，請先「重設密碼」，會立刻登出並移除所有 Passkey。"</p>
                {move || (!ready.get()).then(why_not)}
                <ul>
                    <For each=move || list.get() key=|a| a.id let(a)>
                        <AdminRow is_me=me.get_untracked() == Some(a.id) a=a list=list ready=ready/>
                    </For>
                </ul>
            </section>
        </Show>
    }
}

#[derive(Clone, PartialEq)]
enum Step {
    Start,
    Ask,
    Code(String),
}

/// Stays while the list is read again, or a code would be gone before anybody
/// has written it down.
#[component]
fn AdminRow(
    a: AdminPasskey,
    is_me: bool,
    list: Memo<Vec<AdminPasskey>>,
    ready: Memo<bool>,
) -> impl IntoView {
    let (id, name) = (a.id, a.username);
    let passkeys = Memo::new(move |_| {
        let now = |l: &Vec<AdminPasskey>| Some(l.iter().find(|a| a.id == id)?.passkeys.clone());
        list.with(now).unwrap_or_default()
    });
    let step = RwSignal::new(Step::Start);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let here_still = WhileHere::new();
    // As in the list of users: each step takes the button pressed away.
    let row = NodeRef::<leptos::html::Li>::new();
    let focus = move |css: &'static str| {
        if let Some(row) = row.try_get_untracked().flatten() {
            focus_in(&row, css);
        }
    };
    Effect::new(move |before: Option<()>| {
        let css = step.with(|step| match step {
            Step::Start => "button",
            Step::Ask => ".ghost",
            Step::Code(_) => ".one-time",
        });
        if before.is_some() {
            request_animation_frame(move || focus(css));
        }
    });
    let confirm = move |_| {
        busy.set(true);
        error.set(None);
        let signal = here_still.with_value(WhileHere::signal);
        spawn_local(async move {
            let done = async {
                let question = api::ask_to_sign(&SignFor::Code { user: id }).await?;
                Ok(match passkey::sign(&question, signal).await {
                    Ok(signed) => Ok(api::make_code(id, &signed).await?.code),
                    Err(failed) => Err(failed),
                })
            };
            let done: api::ApiResult<_> = done.await;
            // The page is gone.
            if busy.try_set(false).is_some() {
                return;
            }
            error.set(Some(match done {
                Ok(Ok(code)) => return step.set(Step::Code(code)),
                Ok(Err(Failed::Cancelled)) => {
                    "沒有確認，也沒有發出代碼。請用您自己的 Passkey 再試一次。".into()
                }
                Ok(Err(Failed::Because(why))) => why.into(),
                Err(e) => e.to_string(),
            }));
            // It could not keep the focus while it was off.
            sleep(0).await;
            if focus_lost() {
                focus(".primary");
            }
        });
    };
    let cancel = move |_| {
        error.set(None);
        step.set(Step::Start);
    };
    let who = name.clone();
    let steps = move || {
        match step.get() {
        Step::Start => {
            let (text, label) = match is_me {
                true => ("在另一個網址或裝置新增", None),
                false => ("一次性代碼", Some(format!("一次性代碼：{who}"))),
            };
            view! { <div><button class="btn small" aria-label=label on:click=move |_| step.set(Step::Ask)>{text}</button></div> }
                .into_any()
        }
        Step::Ask => view! {
            <div class="row">
                <p>{match is_me {
                    true => "會產生一次性代碼：在那裡開啟本站的 /passkey 並輸入。原有的 Passkey 會保留。".to_string(),
                    false => format!("拿到代碼的人就能以 {who} 的身分管理本站。只在您當面或以電話確認是本人時才繼續。"),
                }}</p>
                <button class="btn small primary" disabled=move || busy.get() on:click=confirm>
                    {move || if busy.get() { "請依瀏覽器的指示操作…" } else { "以 Passkey 確認" }}
                </button>
                // Not while an answer is on its way, which would bring a code after all.
                <button class="btn small ghost" disabled=move || busy.get() on:click=cancel>"取消"</button>
                {move || error.get().map(|e| view! { <p class="error" role="alert">{e}</p> })}
            </div>
        }
        .into_any(),
        Step::Code(code) => view! {
            <div class="row">
                <p class="one-time" tabindex="-1"><code>{code}</code></p>
                <p>"30 分鐘內有效，只能用一次。"{match is_me {
                    true => "請在另一個網址或裝置開啟本站的 /passkey 輸入。".to_string(),
                    false => format!("請對方開啟 {}/passkey 輸入。", here()),
                }}</p>
                <button class="btn small" on:click=cancel>"關閉"</button>
            </div>
        }
        .into_any(),
    }
    };
    let none = move || {
        passkeys.with(|p| match passkey::unavailable() {
            _ if p.is_empty() => Some("沒有 Passkey"),
            None if !works_here(p) => Some("沒有這個網址的 Passkey"),
            _ => None,
        })
    };
    view! {
        <li class="stack" node_ref=row>
            <b>{name}{is_me.then_some(" （你）")}</b>
            <ul>
                <For each=move || passkeys.get() key=|p| p.clone() let(p)>
                    <li>{p.name}" "<span class="muted small">{p.origin}
                        {format!(" · 新增 {}（UTC） · ", p.created_at)}
                        {match p.last_used_at {
                            Some(at) => format!("最後使用 {at}（UTC）"),
                            None => "尚未使用".into(),
                        }}</span></li>
                </For>
                {move || none().map(|text| view! { <li class="muted small">{text}</li> })}
            </ul>
            {move || ready.get().then(|| steps.clone())}
        </li>
    }
}
