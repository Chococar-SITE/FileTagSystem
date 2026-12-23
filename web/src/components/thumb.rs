//! The small picture of an item, or an icon if it has none.

use leptos::html::Img;
use leptos::prelude::*;

#[component]
pub fn Thumb(src: Option<String>, is_dir: bool, #[prop(optional)] big: bool) -> impl IntoView {
    let failed = RwSignal::new(src.is_none());
    let img = NodeRef::<Img>::new();
    // The browser goes on loading a picture that is no longer on the page, and
    // the next folder has to wait for all of them.
    on_cleanup(move || {
        if let Some(img) = img.try_get_untracked().flatten() {
            let _ = img.remove_attribute("src");
        }
    });
    move || {
        if failed.get() {
            view! { <span class="icon" class:big=big>{if is_dir { "📁" } else { "📄" }}</span> }
                .into_any()
        } else {
            view! { <img node_ref=img src=src.clone() loading="lazy" alt="" on:error=move |_| failed.set(true)/> }
            .into_any()
        }
    }
}
