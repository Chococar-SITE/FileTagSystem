//! Asks for the passkey before an important action (§6.4): a session left open
//! must not be enough to change users, rights or storages.

use crate::api;
use crate::passkey::{self, Failed, WhileHere};
use js_sys::{Function, Promise};
use leptos::html;
use leptos::prelude::*;
use leptos::task::spawn_local;
use wasm_bindgen::JsValue;

/// One dialog for all requests that wait for it at the moment. Goes with the
/// signed-in user, and takes back what still waits then.
#[component]
pub fn ConfirmDialog() -> impl IntoView {
    // The answer they wait for, and what gives it.
    let waiting = RwSignal::new_local(None::<(Promise, Function)>);
    let ask = || {
        let mut give = JsValue::NULL;
        let answer = Promise::new(&mut |resolve, _| give = resolve.into());
        (answer, Function::from(give))
    };
    api::set_on_confirm(move || {
        let answer = waiting.try_update(|w| w.get_or_insert_with(ask).0.clone());
        // Nobody is signed in any more.
        answer.unwrap_or_else(|| Promise::resolve(&JsValue::FALSE))
    });
    let answered = move |yes: bool| {
        if let Some((_, give)) = waiting.try_update(Option::take).flatten() {
            let _ = give.call1(&JsValue::NULL, &yes.into());
        }
    };
    on_cleanup(move || answered(false));
    view! {
        <Show when=move || waiting.with(Option::is_some)>
            <Question answered=Callback::new(answered)/>
        </Show>
    }
}

/// Being a modal `<dialog>`, it keeps the keyboard's focus inside, closes with
/// Escape and gives the focus back to where it was.
#[component]
fn Question(answered: Callback<bool>) -> impl IntoView {
    let dialog = NodeRef::<html::Dialog>::new();
    dialog.on_load(|d| {
        let _ = d.show_modal();
    });
    // Only `close` gives the focus back; the event then answers.
    let close = move || {
        if let Some(d) = dialog.try_get_untracked().flatten() {
            d.close();
        }
    };
    let done = StoredValue::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let here = WhileHere::new();
    // Browsers may refuse the question without a click.
    let confirm = move |_| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let signal = here.with_value(WhileHere::signal);
        spawn_local(async move {
            let answer = async {
                let question = api::ask_to_confirm().await?;
                Ok(match passkey::sign(&question, signal).await {
                    Ok(signed) => Ok(api::confirm(&signed).await?),
                    Err(failed) => Err(failed),
                })
            };
            let answer: api::ApiResult<_> = answer.await;
            // Cancelled meanwhile.
            if busy.try_set(false).is_some() {
                return;
            }
            let why = match answer {
                Ok(Ok(())) => {
                    done.set_value(true);
                    return close();
                }
                Ok(Err(Failed::Cancelled)) => "沒有完成確認。請再試一次，或取消這項操作。".into(),
                Ok(Err(Failed::Because(why))) => why.into(),
                Err(e) => e.to_string(),
            };
            error.set(Some(why));
        });
    };
    // Not `disabled`: the button would lose the focus.
    view! {
        <dialog class="card stack confirm-passkey" aria-labelledby="confirm-passkey" node_ref=dialog
            on:close=move |_| answered.run(done.get_value())>
            <p id="confirm-passkey">"這項操作需要確認是您本人。確認後 5 分鐘內不會再問。"</p>
            {move || error.get().map(|e| view! { <p class="error" role="alert">{e}</p> })}
            <div class="row">
                <button class="btn primary" autofocus aria-disabled=move || busy.get().to_string() on:click=confirm>
                    {move || if busy.get() { "請依瀏覽器的指示操作…" } else { "以 Passkey 確認" }}
                </button>
                <button class="btn ghost" on:click=move |_| close()>"取消"</button>
            </div>
        </dialog>
    }
}
