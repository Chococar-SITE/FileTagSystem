//! `/passkey`: makes a passkey with a one-time code (§6.5) and signs in with it.
//! Reached with a link that has the code in its fragment, which browsers do not
//! send to anybody, or by typing the code.

use super::account::device_label;
use crate::api;
use crate::app::Session;
use crate::focus::{focus_lost, focus_on};
use crate::pages::sleep;
use crate::passkey::{self, Failed, WhileHere};
use filetag_shared::{PasskeyCodeStart, PasskeyCodeUse};
use leptos::ev::{self, SubmitEvent};
use leptos::prelude::*;
use leptos::task::spawn_local;
use wasm_bindgen::JsValue;

#[component]
pub fn CodePage() -> impl IntoView {
    let session = expect_context::<Session>();
    let code = RwSignal::new(String::new());
    let device = window().navigator().user_agent().ok();
    let name = RwSignal::new(device_label(device.as_deref()));
    // The code asked about, and the answer.
    let found = RwSignal::new(None::<(String, PasskeyCodeStart)>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let here = WhileHere::new();

    // Out of the address bar at once, for whoever looks at the screen. Another
    // link opened in this tab only changes the fragment.
    let from_link = move || {
        let fragment = window().location().hash().unwrap_or_default();
        if fragment.len() > 1 {
            if let Ok(history) = window().history() {
                let _ = history.replace_state_with_url(&JsValue::NULL, "", Some("/passkey"));
            }
            code.set(fragment[1..].into());
            found.set(None);
        }
    };
    from_link();
    let links = window_event_listener(ev::hashchange, move |_| from_link());
    on_cleanup(move || links.remove());

    // The button could not keep the focus while it was off, or is gone.
    let done = move |problem: Option<String>| {
        error.set(problem);
        busy.set(false);
        spawn_local(async {
            sleep(0).await;
            if focus_lost() {
                focus_on(".login input");
            }
        });
    };
    let ask = move |ev: SubmitEvent| {
        ev.prevent_default();
        busy.set(true);
        error.set(None);
        let asked = code.get_untracked();
        spawn_local(async move {
            let answer = api::ask_with_code(&asked).await;
            // Another link was opened in the meantime.
            if code.try_get_untracked().as_ref() != Some(&asked) {
                return done(None);
            }
            match answer {
                Ok(answer) => {
                    found.set(Some((asked, answer)));
                    done(None);
                }
                Err(e) => done(Some(e.to_string())),
            }
        });
    };
    let make = move |ev: SubmitEvent| {
        ev.prevent_default();
        let Some((used, about)) = found.get_untracked() else {
            return;
        };
        busy.set(true);
        error.set(None);
        let (name, signal) = (name.get_untracked(), here.with_value(WhileHere::signal));
        spawn_local(async move {
            let made = async {
                let new = match passkey::make(&about.options, name, signal).await {
                    Ok(new) => new,
                    Err(failed) => return Ok(Err(failed)),
                };
                let code = used.clone();
                let user = api::use_code(&PasskeyCodeUse { code, new }).await?.user;
                Ok(Ok(session.signed_in(user).await))
            };
            let made: api::ApiResult<_> = made.await;
            match made {
                // Loads the page again: somebody else may have been signed in.
                Ok(Ok(Ok(()))) => {
                    let _ = window().location().replace("/");
                }
                // Not offered again: another passkey would replace this one on
                // the device, and the server would not take it.
                Ok(Ok(Err(why))) => {
                    found.set(None);
                    code.update(|c| {
                        if *c == used {
                            c.clear();
                        }
                    });
                    done(Some(format!(
                        "Passkey 已經建立，代碼也用掉了，不必再建立一次。\
                         {why}然後到登入頁按「使用 Passkey 登入」。"
                    )));
                }
                Ok(Err(Failed::Cancelled)) => {
                    done(Some("沒有建立 Passkey。代碼還可以用，請再試一次。".into()))
                }
                Ok(Err(Failed::Because(why))) => done(Some(why.into())),
                Err(e) => {
                    // The browser's question may be too old: start over.
                    found.set(None);
                    done(Some(e.to_string()));
                }
            }
        });
    };

    let steps = move || {
        match found.get() {
        None => view! {
            <form class="stack" on:submit=ask>
                <label>"一次性代碼"
                    <input autocomplete="off" autocapitalize="none" spellcheck="false" required
                        prop:value=move || code.get() on:input=move |ev| code.set(event_target_value(&ev))/>
                </label>
                <button class="btn primary" type="submit" disabled=move || busy.get()>"繼續"</button>
            </form>
        }
        .into_any(),
        Some((_, about)) => {
            let who = about.username;
            let what = if about.adds {
                format!("為 {who} 再新增一個 Passkey，原有的都保留。")
            } else {
                format!("為 {who} 建立新的 Passkey。{who} 原有的 Passkey 會全部移除，所有裝置都會登出。")
            };
            view! {
                <form class="stack" on:submit=make>
                    <p id="what">{what}</p>
                    <label>"名稱（方便之後辨認）"
                        <input required maxlength="200" aria-describedby="what"
                            prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev))/>
                    </label>
                    <button class="btn primary" type="submit" disabled=move || busy.get()>
                        {move || if busy.get() { "請依瀏覽器的指示操作…" } else { "建立 Passkey" }}
                    </button>
                </form>
            }
            .into_any()
        }
    }
    };
    view! {
        <main class="login-wrap">
            <div class="card login">
                <h1>"用一次性代碼建立 Passkey"</h1>
                {match passkey::unavailable() {
                    Some(why) => view! { <p>{why}</p> }.into_any(),
                    None => view! {
                        {move || error.get().map(|e| view! { <p class="error" role="alert">{e}</p> })}
                        {steps}
                    }.into_any(),
                }}
            </div>
        </main>
    }
}
