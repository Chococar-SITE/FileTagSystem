//! Alist-style live browsing with tags inline (§5.6, §5.9).

use crate::api;
use crate::app::{notice, vocab, Session};
use crate::components::{Apply, Chip, ChipList, PreviewDrawer, ScanControl, TagPicker, Thumb};
use crate::focus::{focus_nth, focus_on, pass_focus};
use crate::latest::latest;
use crate::places::{address, Places};
use crate::util::{browse_href, group_fields, newest_first, query_param, union_chips};
use filetag_shared::paths::{file_name, format_size, parent_dir};
use filetag_shared::{BatchTagRequest, BatchTarget, FieldRef, FileEntry, FileListing, ValueHit};
use leptos::ev::MouseEvent;
use leptos::html;
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::{use_navigate, use_url};
use leptos_router::NavigateOptions;
use std::collections::HashSet;
use wasm_bindgen::JsCast;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Name,
    Modified,
    Size,
}

const SORTS: [(&str, Sort, &str); 3] = [
    ("name", Sort::Name, "名稱"),
    ("time", Sort::Modified, "最近修改"),
    ("size", Sort::Size, "由大到小"),
];

/// The day of an RFC 3339 time, where the user is.
fn local_date(rfc3339: &str) -> Option<String> {
    let d = js_sys::Date::new(&rfc3339.into());
    let day = format!(
        "{:04}-{:02}-{:02}",
        d.get_full_year(),
        d.get_month() + 1,
        d.get_date()
    );
    (!d.get_time().is_nan()).then_some(day)
}

/// What may have a thumbnail, and be a cover: pictures (not AVIF), PDFs and
/// videos, as `thumb_rank` in the server's `preview.rs` knows them.
#[rustfmt::skip]
fn has_picture(path: &str) -> bool {
    let name = file_name(path).to_ascii_lowercase();
    matches!(
        name.rsplit_once('.').map_or("", |(_, ext)| ext),
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "pdf"
            | "mp4" | "webm" | "mov" | "m4v" | "mkv" | "ogv" | "ogm" | "avi" | "divx" | "flv"
            | "f4v" | "wmv" | "asf" | "mpg" | "mpeg" | "m2v" | "vob" | "m2ts" | "mts" | "3gp"
            | "3g2" | "rm" | "rmvb"
    )
}

/// Has the browser download `url`, as if a link to it had been clicked.
fn save(url: &str) {
    if let Ok(link) = document().create_element("a") {
        let link: web_sys::HtmlElement = link.unchecked_into();
        let _ = link.set_attribute("href", url);
        let _ = link.set_attribute("download", "");
        link.click();
    }
}

/// How the list of a folder was left.
pub struct FolderPlace {
    top: i32,
    shown: usize,
    filter: String,
    sort: Sort,
}

#[component]
pub fn BrowserPage() -> impl IntoView {
    let url = use_url();
    let navigate = use_navigate();
    let session = expect_context::<Session>();
    let notice = notice();
    let storage = Memo::new(move |_| {
        url.with(|u| query_param(u.search(), "s"))
            .and_then(|s| s.parse::<i64>().ok())
    });
    let path = Memo::new(move |_| {
        url.with(|u| query_param(u.search(), "p"))
            .unwrap_or_default()
    });
    let version = RwSignal::new(0u32);
    let selected = RwSignal::new(Vec::<String>::new());
    let focus = RwSignal::new(None::<FileEntry>);
    let preview = RwSignal::new(None::<(i64, String)>);

    let storages = LocalResource::new(move || {
        version.get();
        async move { api::storages().await }
    });
    // Default to the first storage.
    {
        let navigate = navigate.clone();
        Effect::new(move |_| {
            if storage.get().is_none() {
                if let Some(Ok(list)) = storages.get() {
                    if let Some(first) = list.first() {
                        // In place of this page in the history, or "back" would
                        // lead here and straight on again. After a click on a
                        // link, the page before is still the one shown there.
                        let shown = window().location().pathname();
                        let options = NavigateOptions {
                            replace: shown.is_ok_and(|p| p == "/browser"),
                            ..Default::default()
                        };
                        navigate(&browse_href(first.id, ""), options);
                    }
                }
            }
        });
    }
    let listing = latest(
        move || (storage.get(), path.get()),
        version,
        |(s, p)| async move {
            match s {
                Some(s) => api::list_files(s, &p).await.map(Some),
                None => Ok(None),
            }
        },
    );
    // Big folders render in pages; a name filter narrows the list.
    const PAGE: usize = 300;
    let name_filter = RwSignal::new(String::new());
    let shown = RwSignal::new(PAGE);
    // Kept while moving between folders.
    let sort = RwSignal::new(Sort::Name);
    let filtered = Memo::new(move |_| {
        let q = name_filter.get().trim().to_lowercase();
        listing
            .get()
            .and_then(|r| r.ok())
            .flatten()
            .map(|l| {
                let mut v = l
                    .entries
                    .into_iter()
                    .filter(|e| q.is_empty() || file_name(&e.path).to_lowercase().contains(&q))
                    .collect::<Vec<_>>();
                // The server sorts by name, folders first; a stable sort
                // keeps that among equals.
                match sort.get() {
                    Sort::Name => {}
                    Sort::Modified => newest_first(&mut v),
                    Sort::Size => v.sort_by_key(|e| {
                        std::cmp::Reverse((e.is_dir, e.size_bytes.filter(|_| !e.is_dir)))
                    }),
                }
                v
            })
            .unwrap_or_default()
    });
    let files = Memo::new(move |_| {
        let sid = storage.get().unwrap_or_default();
        filtered.with(|f| {
            let files = f.iter().filter(|e| !e.is_dir);
            files.map(|e| (sid, e.path.clone())).collect::<Vec<_>>()
        })
    });
    // The list goes to the file seen last, in the preview.
    let follow = Callback::new(move |(_, path): (i64, String)| {
        let row = filtered.with_untracked(|f| f.iter().position(|e| e.path == path));
        if let Some(row) = row {
            if row >= shown.get_untracked() {
                shown.set((row / PAGE + 1) * PAGE);
            }
            focus_nth(".row-item [title=預覽]", row);
        }
    });
    // Which panel to show. Were it asked of `selected` itself, each tick would
    // draw the panel, with the field chosen in it, anew.
    let batch = Memo::new(move |_| selected.with(|s| !s.is_empty()));
    let visible_paths = move || {
        filtered.with(|f| {
            f.iter()
                .take(shown.get())
                .map(|e| e.path.clone())
                .collect::<Vec<_>>()
        })
    };
    let all_selected = move || {
        let v = visible_paths();
        !v.is_empty() && selected.with(|s| v.iter().all(|p| s.contains(p)))
    };
    let toggle_all = move |_| {
        let v = visible_paths();
        if all_selected() {
            selected.update(|s| s.retain(|p| !v.contains(p)));
        } else {
            selected.update(|s| {
                for p in v {
                    if !s.contains(&p) {
                        s.push(p);
                    }
                }
            });
        }
    };
    let downloading = RwSignal::new(false);
    // What is ticked, or else the whole folder.
    let download = move |_| {
        let Some(sid) = storage.get_untracked() else {
            return;
        };
        if downloading.get_untracked() {
            return;
        }
        let mut paths = selected.get_untracked();
        if paths.is_empty() {
            paths.push(path.get_untracked());
        }
        downloading.set(true);
        spawn_local(async move {
            match api::zip(sid, paths).await {
                Ok(url) => {
                    save(&url);
                    notice.ok("開始下載 ZIP");
                }
                Err(e) => notice.err(e),
            }
            downloading.try_set(false);
        });
    };
    let list = NodeRef::<html::Div>::new();
    let top = StoredValue::new(0);
    // Where to scroll once the rows are there.
    let return_to = StoredValue::new(None::<i32>);
    let places = expect_context::<Places<FolderPlace>>();
    let here = StoredValue::new(None::<String>);
    let leave = move || {
        let Some(folder) = here.get_value() else {
            return;
        };
        let place = FolderPlace {
            top: return_to.get_value().unwrap_or(top.get_value()),
            shown: shown.get_untracked(),
            filter: name_filter.get_untracked(),
            sort: sort.get_untracked(),
        };
        places.leave(folder, place);
    };
    on_cleanup(move || {
        leave();
        places.forget_return();
    });
    // Leaving a directory clears selection, focus and the filter, and starts
    // at the top of the next one, unless "back" leads to where one was.
    Effect::new(move |left: Option<()>| {
        storage.track();
        path.track();
        let folder = url.with_untracked(address);
        leave();
        let place = places.on_return(&folder);
        here.set_value(Some(folder));
        selected.set(Vec::new());
        focus.set(None);
        top.set_value(0);
        return_to.set_value(place.as_ref().map(|p| p.top));
        shown.set(place.as_ref().map_or(PAGE, |p| p.shown));
        if let Some(p) = &place {
            sort.set(p.sort);
        }
        name_filter.set(place.map(|p| p.filter).unwrap_or_default());
        if let Some(list) = list.get_untracked() {
            list.set_scroll_top(0);
            // The rows are about to go, and with them the place of someone
            // using the keyboard.
            if left.is_some() && list.contains(document().active_element().as_deref()) {
                let _ = list.focus();
            }
        }
    });

    Effect::new(move |_| {
        if listing.with(|l| matches!(l, Some(Ok(Some(_))))) {
            if let Some(y) = return_to.try_update_value(Option::take).flatten() {
                request_animation_frame(move || {
                    // The page may be gone by now.
                    if let Some(list) = list.try_get_untracked().flatten() {
                        list.set_scroll_top(y);
                    }
                });
            }
        }
    });

    // Other rows, or in another order: the place in the list means nothing now.
    let from_the_top = move || {
        shown.set(PAGE);
        if let Some(list) = list.get_untracked() {
            list.set_scroll_top(0);
        }
    };

    let go = {
        let navigate = navigate.clone();
        move |dir: String| {
            if let Some(s) = storage.get_untracked() {
                navigate(&browse_href(s, &dir), Default::default());
            }
        }
    };

    // What the user may do in this folder; nothing until the listing is in.
    let can = Memo::new(move |_| {
        listing
            .get()
            .and_then(|r| r.ok())
            .flatten()
            .map(|l| l.can)
            .unwrap_or_default()
    });
    // The open panel shows whether the item has a chosen cover; follow a change
    // of it. (Tags it loads itself — replacing the item for those would reset
    // the picker between two tags.)
    Effect::new(move |_| {
        if let Some(Ok(Some(l))) = listing.get() {
            let Some(open) = focus.get_untracked() else {
                return;
            };
            let fresh = l.entries.into_iter().find(|e| e.path == open.path);
            if fresh
                .as_ref()
                .is_some_and(|f| f.thumbnail_path != open.thumbnail_path)
            {
                focus.set(fresh);
            }
        }
    });

    // What is gone from the folder has no box to untick any more.
    Effect::new(move |_| {
        if let Some(Ok(Some(l))) = listing.get() {
            let there: HashSet<_> = l.entries.iter().map(|e| &e.path).collect();
            if selected.with_untracked(|s| s.iter().any(|p| !there.contains(p))) {
                selected.update(|s| s.retain(|p| there.contains(p)));
            }
        }
    });

    // Missing items of this storage (shown as a warning badge).
    let missing_total = latest(
        move || storage.get(),
        version,
        |s| async move {
            match s {
                Some(s) => api::missing_count(s).await.unwrap_or(0),
                None => 0,
            }
        },
    );

    // Without the button, reloading the page would be the only way on once the
    // server is back.
    let failed = move |e: &api::ApiError| {
        view! {
            <p class="error pad">{e.to_string()}" "
                <button class="btn small" on:click=move |_| version.update(|v| *v += 1)>"重試"</button></p>
        }
    };

    let crumbs = move || {
        let p = path.get();
        let parts: Vec<String> = p
            .trim_end_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let mut acc = String::new();
        parts
            .into_iter()
            .map(|part| {
                acc.push_str(&part);
                acc.push('/');
                (part, acc.clone())
            })
            .collect::<Vec<_>>()
    };

    view! {
        <div class="browser">
            <div class="toolbar">
                <select aria-label="儲存空間"
                    on:change={
                        let navigate = navigate.clone();
                        move |ev| if let Ok(id) = event_target_value(&ev).parse::<i64>() { navigate(&browse_href(id, ""), Default::default()) }
                    }
                    prop:value=move || storage.get().map(|s| s.to_string()).unwrap_or_default()
                >
                    {move || storages.get().and_then(|r| r.ok()).unwrap_or_default().into_iter().map(|s| view! {
                        // `selected`, not the select's value: the options arrive
                        // after it, and the first one would be shown instead.
                        <option value=s.id.to_string() prop:selected=move || storage.get() == Some(s.id)>{s.name}</option>
                    }).collect_view()}
                </select>
                <nav class="crumbs" aria-label="路徑">
                    <button class="link" on:click={ let go = go.clone(); move |_| go(String::new()) }>"根目錄"</button>
                    {
                        let go = go.clone();
                        move || crumbs().into_iter().map(|(name, target)| {
                            let go = go.clone();
                            view! { <span class="sep">"/"</span><button class="link" on:click=move |_| go(target.clone())>{name}</button> }
                        }).collect_view()
                    }
                </nav>
                <span class="spacer"></span>
                <Show when=move || storage.get().is_some()>
                    {move || {
                        let n = missing_total.get().unwrap_or(0);
                        let s = storage.get().unwrap_or_default();
                        (n > 0).then(|| view! {
                            <a class="badge warn" href=format!("/missing?s={s}") title="上次掃描找不到這些項目；它們的標籤還在">
                                {format!("⚠ {n} 個遺失")}
                            </a>
                        })
                    }}
                    <Show when=move || can.get().manage>
                        <ScanControl
                            sid=Signal::derive(move || storage.get().unwrap_or_default())
                            path=Signal::derive(move || path.get())
                            on_done=Callback::new(move |_| version.update(|v| *v += 1))
                        />
                    </Show>
                </Show>
            </div>

            {move || match storages.get() {
                Some(Ok(list)) if list.is_empty() && session.can_manage.get() => view! { <AddStorage on_added=Callback::new(move |_| version.update(|v| *v += 1))/> }.into_any(),
                // Without them no folder is asked for, whose error would be shown.
                Some(Err(e)) if storage.get().is_none() => failed(&e).into_any(),
                Some(Ok(list)) if list.is_empty() => view! { <div class="empty"><p>"目前沒有您可以瀏覽的內容。"</p><p class="hint">"請聯絡管理員授予儲存空間或資料夾的「讀取」權限。"</p></div> }.into_any(),
                _ => ().into_any(),
            }}

            <div class="browser-main">
                <div class="listing" node_ref=list tabindex="-1"
                    on:scroll=move |ev| top.set_value(event_target::<web_sys::Element>(&ev).scroll_top())>
                    <Show when=move || storage.get().is_some() && listing.with(|l| !matches!(l, Some(Err(_))))>
                        <div class="list-head">
                            <input type="checkbox" title="全選目前顯示的項目" aria-label="全選" prop:checked=all_selected on:change=toggle_all/>
                            <input type="search" class="list-filter" placeholder="篩選此資料夾…" aria-label="篩選此資料夾"
                                prop:value=move || name_filter.get()
                                on:input=move |ev| { name_filter.set(event_target_value(&ev)); from_the_top(); }/>
                            <select aria-label="排序" on:change=move |ev| {
                                let v = event_target_value(&ev);
                                sort.set(SORTS.iter().find(|s| s.0 == v).map_or(Sort::Name, |s| s.1));
                                from_the_top();
                            }>
                                {SORTS.map(|(key, s, label)| view! {
                                    <option value=key prop:selected=move || sort.get() == s>{label}</option>
                                }).collect_view()}
                            </select>
                            <span class="muted small" role="status">
                                {move || listing.with(Option::is_some).then(|| format!("{} 項", filtered.with(Vec::len)))}
                                {move || batch.get().then(|| view! { <span class="picked">{format!("，已選 {} 項", selected.with(Vec::len))}</span> })}
                            </span>
                            <button class="btn small" title="下載成一個 ZIP 檔" on:click=download>
                                {move || if batch.get() { "下載選取" } else { "下載資料夾" }}
                            </button>
                            // The panel comes after all rows: too far to tab to.
                            <Show when=move || batch.get()>
                                <button class="btn small picked" on:click=|_| focus_on(".side")>"批次標籤"</button>
                            </Show>
                        </div>
                    </Show>
                    {
                        let go = go.clone();
                        move || match listing.get() {
                            None => view! { <p class="hint pad soon">"載入中…"</p> }.into_any(),
                            Some(Err(e)) => failed(&e).into_any(),
                            Some(Ok(None)) => ().into_any(),
                            Some(Ok(Some(l))) if l.entries.is_empty() => view! { <p class="hint pad">"此資料夾是空的"</p> }.into_any(),
                            Some(Ok(Some(_))) => {
                                let sid = storage.get_untracked().unwrap_or_default();
                                let limit = shown.get();
                                let (rows, rest) = filtered.with(|all| (all.iter().take(limit).cloned().collect::<Vec<_>>(), all.len().saturating_sub(limit)));
                                if rows.is_empty() {
                                    return view! { <p class="hint pad">"沒有符合的項目"</p> }.into_any();
                                }
                                let go = go.clone();
                                view! {
                                    {rows.into_iter().map(|e| {
                                        let go = go.clone();
                                        view! { <Row entry=e sid=sid selected=selected focus=focus preview=preview go=Callback::new(go)/> }
                                    }).collect_view()}
                                    {(rest > 0).then(|| view! {
                                        <p class="center"><button class="btn" on:click=move |_| shown.update(|n| *n += PAGE)>
                                            {format!("顯示更多（還有 {rest} 項）")}
                                        </button></p>
                                    })}
                                }.into_any()
                            }
                        }
                    }
                </div>
                {move || {
                    let sid = storage.get()?;
                    if batch.get() {
                        Some(view! { <BatchPanel sid=sid listing=listing selected=selected version=version/> }.into_any())
                    } else {
                        focus.get().map(|f| {
                            // Setting a cover is a right on the folder that gets it.
                            let can_cover = if f.is_dir { f.can_tag } else { can.get().write_meta };
                            view! { <TagPanel sid=sid entry=f focus=focus version=version can_cover=can_cover/> }.into_any()
                        })
                    }
                }}
            </div>
            <PreviewDrawer target=preview files=files on_close=follow/>
        </div>
    }
}

/// The panel comes after all rows of the list: too far to tab to. A click with
/// the mouse (`detail` counts those) leaves the focus alone.
fn follow_to_panel(ev: &MouseEvent) {
    if ev.detail() == 0 {
        // Once it is there.
        request_animation_frame(|| focus_on(".side"));
    }
}

#[component]
fn Row(
    entry: FileEntry,
    sid: i64,
    selected: RwSignal<Vec<String>>,
    focus: RwSignal<Option<FileEntry>>,
    preview: RwSignal<Option<(i64, String)>>,
    go: Callback<String>,
) -> impl IntoView {
    let path = entry.path.clone();
    let name = file_name(&path).to_string();
    let is_sel = {
        let p = path.clone();
        move || selected.with(|s| s.contains(&p))
    };
    let is_sel_row = is_sel.clone();
    let toggle = {
        let p = path.clone();
        move |_| {
            selected.update(|s| {
                if let Some(i) = s.iter().position(|x| *x == p) {
                    s.remove(i);
                } else {
                    s.push(p.clone());
                }
            })
        }
    };
    let is_focus = {
        let p = path.clone();
        move || focus.with(|f| f.as_ref().is_some_and(|f| f.path == p))
    };
    let open = {
        let e = entry.clone();
        move |ev| {
            if e.is_dir {
                go.run(e.path.clone());
            } else {
                focus.set(Some(e.clone()));
                follow_to_panel(&ev);
            }
        }
    };
    let tag_btn = {
        let e = entry.clone();
        move |ev| {
            focus.set(Some(e.clone()));
            follow_to_panel(&ev);
        }
    };
    let pv = {
        let p = path.clone();
        move |_| preview.set(Some((sid, p.clone())))
    };
    let is_dir = entry.is_dir;
    let thumb = (is_dir || has_picture(&path))
        .then(|| api::thumb_url(sid, &path, entry.thumbnail_path.as_deref()));
    view! {
        <div class="row-item" class:selected=is_sel_row class:focused=is_focus>
            <input type="checkbox" prop:checked=is_sel on:change=toggle aria-label=format!("選取 {name}")/>
            <span class="thumb">
                <Thumb src=thumb is_dir=is_dir/>
            </span>
            <button class="name link" on:click=open title=if is_dir { "開啟資料夾" } else { "查看標籤" }>{name.clone()}</button>
            <ChipList chips=entry.tags.clone() compact=true/>
            <span class="spacer"></span>
            <span class="muted small nowrap">{entry.modified_at_fs.as_deref().and_then(local_date)}</span>
            <span class="muted small nowrap size">{entry.size_bytes.map(format_size).unwrap_or_default()}</span>
            <button class="icon-btn" class:none=is_dir title="預覽" aria-label=format!("預覽 {name}") on:click=pv>"👁"</button>
            <button class="icon-btn tag-btn" title="標籤" aria-label=format!("{name} 的標籤") on:click=tag_btn>"🏷"</button>
        </div>
    }
}

/// The buttons that remove a tag, in either panel.
const REMOVE: &str = ".side .chip-x";

/// Effective tags of one item, grouped by field; add / remove direct values.
#[component]
fn TagPanel(
    sid: i64,
    entry: FileEntry,
    focus: RwSignal<Option<FileEntry>>,
    version: RwSignal<u32>,
    can_cover: bool,
) -> impl IntoView {
    let can_edit = entry.can_tag;
    let notice = notice();
    let vocab = vocab();
    let path = entry.path.clone();
    let local = RwSignal::new(0u32);
    let fields = LocalResource::new({
        let p = path.clone();
        move || {
            local.get();
            let p = p.clone();
            async move { api::effective_tags(sid, &p).await }
        }
    });
    let close = move |ev: MouseEvent| {
        if ev.detail() == 0 {
            focus_on(".row-item.focused .tag-btn");
        }
        focus.set(None);
    };
    let refresh = move || {
        local.update(|v| *v += 1);
        version.update(|v| *v += 1);
    };
    let add = {
        let p = path.clone();
        Callback::new(move |()| -> Apply {
            let p = p.clone();
            Box::new(move |h: ValueHit| {
                spawn_local(async move {
                    match api::tag_path(sid, &p, h.value.field_type_id, h.value.id).await {
                        Ok(_) => {
                            notice.ok(format!("已套用 {}：{}", h.field_type_name, h.value.value));
                            refresh();
                        }
                        Err(e) => notice.err(e),
                    }
                })
            })
        })
    };
    let remove = {
        let p = path.clone();
        move |ft: i64, v: i64| {
            let p = p.clone();
            spawn_local(async move {
                match api::untag_path(sid, &p, ft, v).await {
                    Ok(_) => refresh(),
                    Err(e) => notice.err(e),
                }
            });
        }
    };
    view! {
        <aside class="side" tabindex="-1" aria-label="項目的標籤">
            <header class="side-head">
                <h2 title=path.clone()>{if entry.is_dir { "📁 " } else { "📄 " }}{file_name(&path).to_string()}</h2>
                <button class="btn ghost" on:click=close aria-label="關閉">"×"</button>
            </header>
            <section>
                <h3>"標籤"</h3>
                {move || match fields.get() {
                    None => view! { <p class="hint">"載入中…"</p> }.into_any(),
                    Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
                    Some(Ok(fs)) if fs.is_empty() => view! { <p class="hint">"尚無標籤。資料夾的標籤會自動套用到裡面的所有內容。"</p> }.into_any(),
                    Some(Ok(fs)) => group_fields(&fs).into_iter().map(|(ft, name, vals)| {
                        let multi = vocab.types.with(|t| t.iter().any(|t| t.id == ft && t.allow_multi));
                        let src = vals.iter().find(|v| v.inherited).map(|v| v.source_path.clone());
                        let remove = remove.clone();
                        view! {
                            <div class="field-group">
                                <div class="field-name">{name}{multi.then_some("（多選）")}</div>
                                <div class="chips">
                                    {vals.into_iter().map(|v| {
                                        let (ft, vid, inherited) = (v.field_type_id, v.value_id, v.inherited);
                                        let remove = remove.clone();
                                        let on_remove = (can_edit && !inherited).then(|| Callback::new(move |ev| { pass_focus(&ev, REMOVE, ".side"); remove(ft, vid) }));
                                        match on_remove {
                                            Some(cb) => view! { <Chip chip=v.chip() on_remove=cb/> }.into_any(),
                                            None => view! { <Chip chip=v.chip()/> }.into_any(),
                                        }
                                    }).collect_view()}
                                </div>
                                {src.map(|s| view! {
                                    <p class="hint small">"繼承自 "<a href=browse_href(sid, &parent_dir(&s))>{if s.is_empty() { "/".to_string() } else { s.clone() }}</a>
                                    {if can_edit { "；在這裡套用同欄位的值即可覆蓋。" } else { "" }}</p>
                                })}
                            </div>
                        }
                    }).collect_view().into_any(),
                }}
            </section>
            {can_edit.then(|| view! {
                <section>
                    <h3>"新增標籤"</h3>
                    <TagPicker on_pick=add/>
                </section>
            })}
            {can_cover.then(|| view! { <CoverActions sid=sid entry=entry.clone() version=version/> })}
        </aside>
    }
}

/// Apply to / remove from every selected item in one transaction (§5.11).
#[component]
fn BatchPanel(
    sid: i64,
    listing: RwSignal<Option<Result<Option<FileListing>, api::ApiError>>>,
    selected: RwSignal<Vec<String>>,
    version: RwSignal<u32>,
) -> impl IntoView {
    let notice = notice();
    let items = Memo::new(move |_| {
        let sel = selected.get();
        listing.with(|l| match l {
            Some(Ok(Some(l))) => (l.entries.iter())
                .filter(|e| sel.contains(&e.path))
                .cloned()
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
    });
    let refused = move || {
        items.with(|all| {
            let mut names = all.iter().filter(|e| !e.can_tag);
            let first: Vec<_> = names.by_ref().take(3).map(|e| file_name(&e.path)).collect();
            let more = names.count();
            (!first.is_empty()).then(|| {
                let first = first.join("、");
                let more = (more > 0).then(|| format!(" 等 {} 項", more + 3));
                format!(
                    "您沒有「編輯標籤」權限：{first}{}",
                    more.unwrap_or_default()
                )
            })
        })
    };
    let can_edit = Memo::new(move |_| items.with(|all| all.iter().all(|e| e.can_tag)));
    let targets = move || {
        selected
            .get_untracked()
            .into_iter()
            .map(|p| BatchTarget {
                storage_id: sid,
                path: p,
            })
            .collect::<Vec<_>>()
    };
    let run = move |req: BatchTagRequest, msg: String| {
        spawn_local(async move {
            match api::batch(&req).await {
                Ok(()) => notice.ok(msg),
                Err(e) => notice.err(e),
            }
            // After an error too: one of them may be gone from the disk.
            version.update(|v| *v += 1);
        });
    };
    let apply = Callback::new(move |()| -> Apply {
        let targets = targets();
        Box::new(move |h: ValueHit| {
            let n = targets.len();
            run(
                BatchTagRequest {
                    targets,
                    apply: vec![FieldRef {
                        field_type_id: h.value.field_type_id,
                        field_value_id: h.value.id,
                    }],
                    ..Default::default()
                },
                format!("已為 {n} 個項目套用「{}」", h.value.value),
            );
        })
    });
    let clear = move |ev: MouseEvent| {
        if ev.detail() == 0 {
            focus_on(".listing");
        }
        selected.set(Vec::new());
    };
    view! {
        <aside class="side" tabindex="-1" aria-label="已選項目的標籤">
            <header class="side-head">
                <h2>{move || format!("已選 {} 項", selected.with(Vec::len))}</h2>
                <button class="btn ghost" on:click=clear>"取消選取"</button>
            </header>
            {move || refused().map(|why| view! { <p class="hint">{why}</p> })}
            <section hidden=move || !can_edit.get()>
                <h3>"批次套用"</h3>
                <TagPicker on_pick=apply action_label="套用到全部選取項目"/>
            </section>
            <section hidden=move || !can_edit.get()>
                <h3>"批次移除"</h3>
                {move || {
                    let chips = items.with(|all| union_chips(all.iter().map(|e| &e.tags)));
                    if chips.is_empty() {
                        return view! { <p class="hint">"選取的項目沒有直接套用的標籤。"</p> }.into_any();
                    }
                    view! {
                        <div class="chips">
                            {chips.into_iter().map(|c| {
                                let (ft, vid, label) = (c.field_type_id, c.value_id, c.value.clone());
                                let cb = Callback::new(move |ev| {
                                    pass_focus(&ev, REMOVE, ".side");
                                    run(
                                        BatchTagRequest {
                                            targets: targets(),
                                            remove_values: vec![FieldRef { field_type_id: ft, field_value_id: vid }],
                                            ..Default::default()
                                        },
                                        format!("已移除「{label}」"),
                                    )
                                });
                                view! { <Chip chip=c on_remove=cb/> }
                            }).collect_view()}
                        </div>
                    }.into_any()
                }}
            </section>
        </aside>
    }
}

#[component]
fn AddStorage(on_added: Callback<()>) -> impl IntoView {
    let notice = notice();
    let name = RwSignal::new(String::new());
    let root = RwSignal::new(String::new());
    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        spawn_local(async move {
            match api::create_storage(name.get_untracked().trim(), root.get_untracked().trim())
                .await
            {
                Ok(s) => {
                    notice.ok(format!("已新增「{}」，開始掃描", s.name));
                    let _ = api::scan(s.id, None).await;
                    on_added.try_run(());
                }
                Err(e) => notice.err(e),
            }
        });
    };
    view! {
        <form class="card setup" on:submit=submit>
            <h2>"新增儲存空間"</h2>
            <p class="hint">"指定伺服器上的一個資料夾作為檔案庫的根目錄。"</p>
            <label>"名稱"<input required prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev))/></label>
            <label>"根目錄路徑"<input required placeholder="/srv/library" prop:value=move || root.get() on:input=move |ev| root.set(event_target_value(&ev))/></label>
            <button class="btn primary" type="submit">"新增並掃描"</button>
        </form>
    }
}

/// Folder covers (§5.7): a picture, PDF or video can become its folder's cover;
/// a folder with a chosen cover can go back to "first picture inside".
#[component]
fn CoverActions(sid: i64, entry: FileEntry, version: RwSignal<u32>) -> impl IntoView {
    let notice = notice();
    let parent = parent_dir(&entry.path);
    let run = move |folder: String, image: Option<String>, msg: &'static str| {
        spawn_local(async move {
            match api::set_cover(sid, &folder, image.as_deref()).await {
                Ok(()) => {
                    notice.ok(msg);
                    version.update(|v| *v += 1);
                }
                Err(e) => notice.err(e),
            }
        });
    };
    if !entry.is_dir && has_picture(&entry.path) && !parent.is_empty() {
        let (folder, image) = (parent.clone(), entry.path.clone());
        let label = format!("設為「{}」的封面", file_name(&parent));
        return view! {
            <section>
                <h3>"封面"</h3>
                <button class="btn" on:click=move |_| run(folder.clone(), Some(image.clone()), "已設為資料夾封面")>{label}</button>
            </section>
        }
        .into_any();
    }
    if entry.is_dir {
        let folder = entry.path.clone();
        let custom = entry.thumbnail_path.is_some();
        return view! {
            <section>
                <h3>"封面"</h3>
                {if custom {
                    view! { <button class="btn" on:click=move |_| run(folder.clone(), None, "已改回自動封面")>"清除指定的封面"</button> }.into_any()
                } else {
                    view! { <p class="hint">"目前自動使用資料夾內第一張圖片（沒有圖片時用 PDF 或影片）。打開其中一個檔案的標籤面板即可把它設為封面。"</p> }.into_any()
                }}
            </section>
        }
        .into_any();
    }
    ().into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_can_be_a_cover() {
        for path in ["a/b.JPG", "b.webp", "c.pdf", "d.mkv"] {
            assert!(has_picture(path), "{path}");
        }
        for path in ["a/b.avif", "B.AVIF", "jpg", "c.txt", "d.png/e"] {
            assert!(!has_picture(path), "{path}");
        }
    }
}
