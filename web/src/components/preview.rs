//! Preview drawer (§9). Everything is untrusted: text is shown as a text
//! node (never HTML); PDFs and media come from the sandboxed raw endpoint.

use crate::api;
use crate::focus::{focus_lost, focus_on};
use crate::latest::latest;
use crate::player;
use crate::util::is_image;
use filetag_shared::paths::{file_name, format_size};
use filetag_shared::Transcode;
use leptos::ev::{self, MouseEvent, TouchEvent};
use leptos::html;
use leptos::prelude::*;
use leptos::task::spawn_local;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlMediaElement, HtmlVideoElement};

/// What the current entry of the browser's history shows in the preview. Each
/// preview has an entry of its own: "back" closes it, and only it.
fn recorded() -> Option<(i64, String)> {
    let state = window().history().ok()?.state().ok()?;
    serde_json::from_str(&state.as_string()?).ok()
}

fn record(shown: &(i64, String)) {
    let (Ok(history), Ok(state)) = (window().history(), serde_json::to_string(shown)) else {
        return;
    };
    let _ = match recorded() {
        Some(before) if before == *shown => Ok(()),
        // Going on to the next file is not another step.
        Some(_) => history.replace_state(&state.into(), ""),
        None => history.push_state(&state.into(), ""),
    };
}

/// Fetched ahead only up to this size: nobody asked for it yet, and it stays
/// in the browser's memory.
const AHEAD_LIMIT: i64 = 50 << 20;

/// The rest of a list that is loaded in pages.
#[derive(Clone, Copy)]
pub struct More {
    /// Where it begins; `None` once all is loaded.
    pub from: RwSignal<Option<i64>>,
    pub loading: RwSignal<bool>,
    pub load: Callback<i64>,
}

/// `files`: those of the list on the page that have a preview, in its order.
/// `on_close` gets the one seen last.
#[component]
pub fn PreviewDrawer(
    target: RwSignal<Option<(i64, String)>>,
    files: Memo<Vec<(i64, String)>>,
    on_close: Callback<(i64, String)>,
    #[prop(optional)] more: Option<More>,
) -> impl IntoView {
    let dialog = NodeRef::<html::Dialog>::new();
    // The page was reloaded, or returned to.
    target.set(recorded());
    Effect::new(move |_| target.with(|t| t.as_ref().map(record)));
    let popstate = window_event_listener(ev::popstate, move |_| {
        match (recorded(), dialog.get_untracked()) {
            (None, Some(d)) => d.close(),
            (shown, _) => target.set(shown),
        }
    });
    on_cleanup(move || popstate.remove());
    let info = latest(
        move || target.get(),
        RwSignal::new(0),
        |t| async move {
            match t {
                Some((s, p)) => api::preview_info(s, &p).await.map(Some),
                None => Ok(None),
            }
        },
    );
    // The browser says it cannot show the image or play the file.
    let unplayable = RwSignal::new(false);
    let at = Memo::new(move |_| {
        let shown = target.get()?;
        files.with(|f| f.iter().position(|f| *f == shown))
    });
    // The next picture, fetched once this one is there.
    let ahead = RwSignal::new(None::<(i64, String)>);
    let fetch_next = move |_| {
        let Some(at) = at.try_get_untracked().flatten() else {
            return;
        };
        let shown = target.get_untracked();
        let next = files.with_untracked(|f| f.get(at + 1).cloned());
        let Some((sid, path)) = next.filter(|(_, path)| is_image(path)) else {
            return;
        };
        spawn_local(async move {
            let info = api::preview_info(sid, &path).await;
            let small = info.is_ok_and(|i| i.size <= AHEAD_LIMIT);
            // Otherwise closed or at another file by now, or the page is gone.
            if small && target.try_get_untracked() == Some(shown) {
                ahead.set(Some((sid, path)));
            }
        });
    };
    let fetched = move || {
        ahead.get().map(|(sid, path)| {
            let img = NodeRef::<html::Img>::new();
            stop_loading(img);
            view! { <img hidden node_ref=img src=api::raw_url(sid, &path) alt=""/> }
        })
    };
    let body = move || {
        let shown = target.get()?;
        if ahead.with_untracked(|a| a.as_ref().is_some_and(|a| *a != shown)) {
            ahead.set(None);
        }
        let (sid, path) = shown;
        unplayable.set(false);
        let raw = api::raw_url(sid, &path);
        Some(match info.get() {
            None => view! { <p class="hint soon">"載入中…"</p> }.into_any(),
            Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
            Some(Ok(None)) => ().into_any(),
            Some(Ok(Some(i))) => {
                let meta = format!("{} · {}", i.mime, format_size(i.size));
                let content = match i.kind.as_str() {
                    "image" => {
                        let img = NodeRef::<html::Img>::new();
                        stop_loading(img);
                        view! {
                            <img class="pv-media" node_ref=img src=raw.clone() alt=""
                                on:load=fetch_next on:error=move |_| unplayable.set(true)/>
                        }
                        .into_any()
                    }
                    "video" => {
                        view! { <VideoPreview sid=sid path=path.clone() convert=i.transcode/> }
                            .into_any()
                    }
                    "audio" => {
                        let audio = NodeRef::<html::Audio>::new();
                        stop_loading(audio);
                        view! { <audio controls node_ref=audio src=raw.clone() on:error=move |_| unplayable.set(true)></audio> }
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
            <Drawer target=target dialog=dialog files=files at=at on_close=on_close more=more>
                {body}
                {fetched}
            </Drawer>
        </Show>
    }
}

/// The browser goes on loading what is no longer on the page, and has only a
/// few connections for all of it.
fn stop_loading<E>(node: NodeRef<E>)
where
    E: html::ElementType,
    E::Output: JsCast + Clone + 'static,
{
    on_cleanup(move || {
        if let Some(el) = node.try_get_untracked().flatten() {
            let el: Element = el.unchecked_into();
            let _ = el.remove_attribute("src");
            if let Some(media) = el.dyn_ref::<HtmlMediaElement>() {
                media.load();
            }
        }
    });
}

/// The event comes from one of these elements, or from inside one.
fn within(ev: &web_sys::Event, css: &str) -> bool {
    let target = ev.target().and_then(|t| t.dyn_into::<Element>().ok());
    target.is_some_and(|t| matches!(t.closest(css), Ok(Some(_))))
}

/// Being a modal `<dialog>`, it keeps the keyboard's focus inside, closes with
/// Escape and gives the focus back to the button that opened it.
#[component]
fn Drawer(
    target: RwSignal<Option<(i64, String)>>,
    dialog: NodeRef<html::Dialog>,
    files: Memo<Vec<(i64, String)>>,
    /// Where in `files` the one shown is.
    at: Memo<Option<usize>>,
    on_close: Callback<(i64, String)>,
    more: Option<More>,
    children: Children,
) -> impl IntoView {
    dialog.on_load(|d| {
        let _ = d.show_modal();
    });
    // Only `close` gives the focus back; the event then clears the target.
    let close = move || {
        if let Some(d) = dialog.get_untracked() {
            d.close();
        }
    };
    let closed = move |_| {
        // Not by "back": then its entry in the history is still to be left.
        if recorded().is_some() {
            let _ = window().history().and_then(|h| h.back());
        }
        // The page may be gone as well.
        if let Some(Some(seen)) = target.try_update(Option::take) {
            on_close.run(seen);
        }
    };
    // The dialog's parts cover all of it: a click on itself was one beside it.
    let beside = move |ev: MouseEvent| {
        if ev.target() == ev.current_target() {
            close();
        }
    };

    let count = move || files.with(Vec::len);
    let rest = move || more.and_then(|m| m.from.get());
    // At the last file loaded: goes on once there are more.
    let waiting = RwSignal::new(false);
    let failed = RwSignal::new(false);
    let step = move |forward: bool| {
        let Some(at) = at.get_untracked() else {
            return;
        };
        let to = if forward {
            Some(at + 1)
        } else {
            at.checked_sub(1)
        };
        let file = to.and_then(|to| files.with_untracked(|f| f.get(to).cloned()));
        failed.set(false);
        waiting.set(forward && file.is_none() && untrack(rest).is_some());
        if file.is_some() {
            target.set(file);
            // It may have been on something of the file before.
            request_animation_frame(|| {
                if focus_lost() {
                    focus_on(".drawer [autofocus]");
                }
            });
        }
    };
    // Remembers from where more was asked for: still there, it did not come.
    Effect::new(move |asked: Option<Option<i64>>| {
        let asked = asked.flatten();
        let more = more.filter(|_| waiting.get())?;
        if more.loading.get() {
            return asked;
        }
        if at.get().is_some_and(|at| at + 1 < count()) {
            step(true);
            return None;
        }
        let from = more.from.get();
        if from.is_none() || from == asked {
            waiting.set(false);
            failed.set(from.is_some());
            return None;
        }
        more.load.run(from?);
        from
    });
    let position = move || {
        let at = at.get()? + 1;
        let plus = if rest().is_some() { "+" } else { "" };
        let note = match (waiting.get(), failed.get()) {
            (true, _) => "，載入中…",
            (_, true) => "，無法載入更多，請再試一次",
            _ => "",
        };
        Some(format!("{at} / {}{plus}{note}", count()))
    };
    let first = move || at.get().is_none_or(|at| at == 0);
    let last = move || {
        at.get()
            .is_none_or(|at| at + 1 == count() && rest().is_none())
    };

    let keys = window_event_listener(ev::keydown, move |ev| {
        let forward = match ev.key().as_str() {
            "ArrowLeft" => false,
            "ArrowRight" => true,
            _ => return,
        };
        // With Alt it is the browser's "back".
        let other = ev.alt_key() || ev.ctrl_key() || ev.meta_key() || ev.shift_key();
        // There the keys scroll, wind or move the caret.
        let taken = within(&ev, "pre, video, audio, input, select, textarea");
        if !(other || taken || ev.repeat()) {
            step(forward);
        }
    });
    on_cleanup(move || keys.remove());

    // Where and when a single finger came down.
    let finger = StoredValue::new(None::<(i32, i32, f64)>);
    let touched = move |ev: TouchEvent| {
        let zoomed = window().visual_viewport().is_some_and(|v| v.scale() > 1.0);
        let alone = ev.touches().length() == 1 && !zoomed && !within(&ev, "video, audio");
        let touch = ev.touches().item(0).filter(|_| alone);
        finger.set_value(touch.map(|t| (t.client_x(), t.client_y(), ev.time_stamp())));
    };
    let lifted = move |ev: TouchEvent| {
        let from = finger.try_update_value(Option::take).flatten();
        if let (Some((x, y, since)), Some(t)) = (from, ev.changed_touches().item(0)) {
            let (dx, dy) = (t.client_x() - x, t.client_y() - y);
            // A slow one selects text.
            let quick = ev.time_stamp() - since < 600.0;
            if quick && dx.abs() > 60 && dx.abs() > 2 * dy.abs() {
                step(dx < 0);
            }
        }
    };
    // Not `disabled`: at either end the button would lose the focus.
    view! {
        <dialog class="drawer" aria-label="預覽" node_ref=dialog
            on:click=beside on:close=closed>
            <header class="drawer-head">
                <div class="drawer-title" role="status">
                    <h2>{move || target.get().map(|(_, p)| file_name(&p).to_string()).unwrap_or_default()}</h2>
                    <span class="muted small">{position}</span>
                </div>
                <button class="btn ghost" aria-disabled=move || first().to_string() on:click=move |_| step(false)
                    aria-label="上一個檔案" title="上一個檔案（←）">"‹"</button>
                <button class="btn ghost" aria-disabled=move || last().to_string() on:click=move |_| step(true)
                    aria-label="下一個檔案" title="下一個檔案（→）">"›"</button>
                <button class="btn ghost" on:click=move |_| close() aria-label="關閉" autofocus>"×"</button>
            </header>
            <div class="drawer-body" on:touchstart=touched on:touchend=lifted>{children()}</div>
        </dialog>
    }
}

/// The file itself if the browser can play it. If not, the server may convert
/// it — on request, since that keeps its GPU busy — for those with the right.
#[component]
fn VideoPreview(sid: i64, path: String, convert: Transcode) -> impl IntoView {
    let raw = api::raw_url(sid, &path);
    let url = StoredValue::new(api::video_url(sid, &path));
    let failed = RwSignal::new(false);
    let converting = RwSignal::new(false);
    let video = NodeRef::<html::Video>::new();
    stop_loading(video);
    // A video of an unknown kind plays as sound only, without any error.
    let loaded = move |ev| {
        let video: HtmlVideoElement = event_target(&ev);
        if video.video_width() == 0 {
            failed.set(true);
        }
    };
    let direct = move || {
        let raw = raw.clone();
        let explanation = match convert {
            Transcode::Allowed => "瀏覽器無法播放這部影片，可以改由伺服器轉檔播放。",
            Transcode::Denied => "瀏覽器無法播放這部影片，而您沒有「影片轉檔」權限，不能使用伺服器轉檔。可以向管理員申請，或下載後用其他程式開啟。",
            Transcode::Remote => "瀏覽器無法播放這部影片，而它在 NAS 上，不能由伺服器轉檔。可以下載後用其他程式開啟。",
            Transcode::Unavailable => "瀏覽器無法播放這部影片（可能是不支援的編碼，或檔案已損壞）。可以下載後用其他程式開啟。",
        };
        view! {
            <Show
                when=move || failed.get()
                fallback=move || view! {
                    <video class="pv-media" controls node_ref=video src=raw.clone() on:loadedmetadata=loaded on:error=move |_| failed.set(true)></video>
                }
            >
                <p class="hint">{explanation}</p>
            </Show>
            {(convert == Transcode::Allowed).then(|| view! {
                <p><button class="btn" class:primary=move || failed.get() on:click=move |_| converting.set(true)>
                    {move || if failed.get() { "▶ 由伺服器轉檔播放" } else { "沒有畫面或聲音？由伺服器轉檔播放" }}
                </button></p>
            })}
        }
    };
    move || {
        if converting.get() {
            view! { <Converted url=url.get_value()/> }.into_any()
        } else {
            direct().into_any()
        }
    }
}

#[component]
fn Converted(url: String) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    // Where to go on after an error.
    let position = StoredValue::new(0.0);
    let video = move || {
        if let Some(e) = error.get() {
            return view! {
                <p class="error">{e}</p>
                <p><button class="btn" on:click=move |_| error.set(None)>"重試"</button></p>
            }
            .into_any();
        }
        let node = NodeRef::<html::Video>::new();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        on_cleanup(move || stop.store(true, Ordering::Relaxed));
        let url = url.clone();
        node.on_load(move |video| {
            let start = position.get_value();
            spawn_local(async move {
                let played = player::play(video.clone(), url, start, stopped.clone());
                if let Err(e) = played.await {
                    if !stopped.load(Ordering::Relaxed) {
                        position.set_value(video.current_time());
                        error.set(Some(e));
                    }
                }
            });
        });
        view! {
            <video class="pv-media" controls node_ref=node></video>
            <p class="hint">"由伺服器轉檔播放（最高 1080p）。暫停過久會自動中斷，繼續播放時再接上。"</p>
        }
        .into_any()
    };
    video
}

#[component]
fn TextPreview(sid: i64, path: String) -> impl IntoView {
    let text = LocalResource::new(move || {
        let p = path.clone();
        async move { api::preview_text(sid, &p).await }
    });
    move || match text.get() {
        None => view! { <p class="hint soon">"載入中…"</p> }.into_any(),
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
    move || match list.get() {
        None => view! { <p class="hint soon">"載入中…"</p> }.into_any(),
        Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
        Some(Ok(l)) => {
            let shown = l.entries.len();
            let more =
                (l.total > shown).then(|| format!("（共 {} 項，僅顯示前 {shown} 項）", l.total));
            view! {
                <ul class="pv-archive">
                    {l.entries.into_iter().map(|e| view! {
                        <li>{if e.is_dir { "📁 " } else { "📄 " }}{e.name}
                            {(!e.is_dir).then(|| view! { <span class="muted small">" "{format_size(e.size as i64)}</span> })}
                        </li>
                    }).collect_view()}
                </ul>
                {more.map(|m| view! { <p class="hint">{m}</p> })}
            }
            .into_any()
        }
    }
}
