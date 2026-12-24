//! Where the focus goes on when the page takes away what had it. Otherwise the
//! keyboard would start again at the top, and a screen reader say nothing.

use crate::pages::sleep;
use leptos::ev::MouseEvent;
use leptos::prelude::*;
use leptos::task::spawn_local;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement};

pub fn focus_on(css: &str) {
    if let Some(page) = document().document_element() {
        focus_in(&page, css);
    }
}

/// The first match in this element.
pub fn focus_in(el: &Element, css: &str) {
    if let Ok(Some(el)) = el.query_selector(css) {
        let _ = el.unchecked_into::<HtmlElement>().focus();
    }
}

/// The match with this number, from 0 on, once the page is drawn.
pub fn focus_nth(css: &'static str, n: usize) {
    request_animation_frame(move || {
        let all = document().query_selector_all(css).ok();
        if let Some(el) = all.and_then(|all| all.item(n as u32)) {
            let _ = el.unchecked_into::<HtmlElement>().focus();
        }
    });
}

/// Nothing has the focus.
pub fn focus_lost() -> bool {
    document()
        .active_element()
        .is_none_or(|e| e.tag_name() == "BODY")
}

/// Calls `then` once the clicked button is gone and has taken the focus along;
/// not if it stays, as when the server refuses.
pub fn when_gone(ev: &MouseEvent, then: impl FnOnce() + 'static) {
    let button: HtmlElement = event_target(ev);
    spawn_local(async move {
        let mut rounds = 100;
        while rounds > 0 {
            if !button.is_connected() {
                if focus_lost() {
                    then();
                }
                return;
            }
            // Confirming with the passkey takes as long as it takes.
            if !matches!(document().query_selector(".confirm-passkey"), Ok(Some(_))) {
                rounds -= 1;
            }
            sleep(50).await;
        }
    });
}

/// For a click on one of the buttons `css` that takes the button away: the
/// focus goes to the one in its place then, the last one, or else to `or`.
pub fn pass_focus(ev: &MouseEvent, css: &'static str, or: &'static str) {
    let all = move || {
        let found = document().query_selector_all(css).ok();
        let found = found.into_iter();
        found.flat_map(|l| (0..l.length()).filter_map(move |i| l.item(i)))
    };
    let button: web_sys::Node = event_target(ev);
    let at = all().position(|b| b == button).unwrap_or_default();
    when_gone(ev, move || {
        let now: Vec<_> = all().collect();
        match now.get(at).or(now.last()) {
            Some(b) => {
                let _ = b.unchecked_ref::<HtmlElement>().focus();
            }
            None => focus_on(or),
        }
    });
}
