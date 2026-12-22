//! Preview drawer (§9). Everything is untrusted: text is shown as a text
//! node (never HTML); PDFs and media come from the sandboxed raw endpoint.

use crate::api;
use filetag_shared::paths::{file_name, format_size};
use leptos::prelude::*;

#[component]
pub fn PreviewDrawer(target: RwSignal<Option<(i64, String)>>) -> impl IntoView {
    let info = LocalResource::new(move || {
        let t = target.get();
        async move {
            match t {
                Some((s, p)) => api::preview_info(s, &p).await.map(Some),
                None => Ok(None),
            }
        }
    });
    let on_key = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" {
            target.set(None);
        }
    });
    on_cleanup(move || on_key.remove());
    // The browser says it cannot show the image or play the file.
    let unplayable = RwSignal::new(false);
    let body = move || {
        let (sid, path) = target.get()?;
        unplayable.set(false);
        let raw = api::raw_url(sid, &path);
        Some(match info.get() {
            None => view! { <p class="hint">"載入中…"</p> }.into_any(),
            Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
            Some(Ok(None)) => ().into_any(),
            Some(Ok(Some(i))) => {
                let meta = format!("{} · {}", i.mime, format_size(i.size));
                let content = match i.kind.as_str() {
                    "image" => view! {
                        <img class="pv-media" src=raw.clone() alt="" on:error=move |_| unplayable.set(true)/>
                    }
                    .into_any(),
                    "video" => view! {
                        <video class="pv-media" controls src=raw.clone() on:error=move |_| unplayable.set(true)></video>
                    }
                    .into_any(),
                    "audio" => {
                        view! { <audio controls src=raw.clone() on:error=move |_| unplayable.set(true)></audio> }
                            .into_any()
                    }
                    "pdf" => {
                        view! { <iframe class="pv-frame" src=raw.clone() title="PDF"></iframe> }
                            .into_any()
                    }
                    "text" => view! { <TextPreview sid=sid path=path.clone()/> }.into_any(),
                    "archive" if i.archive_supported => {
                        view! { <ArchivePreview sid=sid path=path.clone()/> }.into_any()
                    }
                    _ => view! { <p class="hint">"此格式無法線上預覽。"</p> }.into_any(),
                };
                view! {
                    <p class="muted small">{meta}</p>
                    {content}
                    {move || unplayable.get().then(|| view! { <p class="hint">"瀏覽器無法顯示這個檔案（可能是不支援的編碼，或檔案已損壞）。可以下載後用其他程式開啟。"</p> })}
                    <p><a class="btn" href=raw download=file_name(&path).to_string()>"下載"</a></p>
                }
                .into_any()
            }
        })
    };
    view! {
        <Show when=move || target.get().is_some()>
            <div class="overlay" on:click=move |_| target.set(None)></div>
            <aside class="drawer" role="dialog" aria-label="預覽">
                <header class="drawer-head">
                    <h3>{move || target.get().map(|(_, p)| file_name(&p).to_string()).unwrap_or_default()}</h3>
                    <button class="btn ghost" on:click=move |_| target.set(None) aria-label="關閉">"×"</button>
                </header>
                <div class="drawer-body">{body}</div>
            </aside>
        </Show>
    }
}

#[component]
fn TextPreview(sid: i64, path: String) -> impl IntoView {
    let text = LocalResource::new(move || {
        let p = path.clone();
        async move { api::preview_text(sid, &p).await }
    });
    move || match text.get() {
        None => view! { <p class="hint">"載入中…"</p> }.into_any(),
        Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
        Some(Ok(t)) => view! {
            <pre class="pv-text">{t.text}</pre>
            {t.truncated.then(|| view! { <p class="hint">"（僅顯示開頭部分）"</p> })}
        }
        .into_any(),
    }
}

#[component]
fn ArchivePreview(sid: i64, path: String) -> impl IntoView {
    let list = LocalResource::new(move || {
        let p = path.clone();
        async move { api::preview_archive(sid, &p).await }
    });
    move || {
        match list.get() {
        None => view! { <p class="hint">"載入中…"</p> }.into_any(),
        Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
        Some(Ok(l)) => view! {
            <ul class="pv-archive">
                {l.entries.into_iter().map(|e| view! {
                    <li>{if e.is_dir { "📁 " } else { "📄 " }}{e.name}
                        {(!e.is_dir).then(|| view! { <span class="muted small">" "{format_size(e.size as i64)}</span> })}
                    </li>
                }).collect_view()}
            </ul>
        }
        .into_any(),
    }
    }
}
