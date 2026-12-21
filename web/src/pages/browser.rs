//! Alist-style live browsing with tags inline (§5.6, §5.9).

use super::sleep;
use crate::api;
use crate::app::{notice, vocab};
use crate::components::{Chip, ChipList, PreviewDrawer, TagPicker};
use crate::util::{browse_href, group_fields, union_chips};
use filetag_shared::paths::{file_name, format_size, parent_dir};
use filetag_shared::{BatchTagRequest, BatchTarget, FieldRef, FileEntry, TagChip, ValueHit};
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::{use_navigate, use_query_map};

fn is_image(path: &str) -> bool {
    let l = path.to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp", ".avif"]
        .iter()
        .any(|e| l.ends_with(e))
}

#[component]
pub fn BrowserPage() -> impl IntoView {
    let query = use_query_map();
    let navigate = use_navigate();
    let notice = notice();
    let storage =
        Memo::new(move |_| query.with(|q| q.get("s").and_then(|s| s.parse::<i64>().ok())));
    let path = Memo::new(move |_| query.with(|q| q.get("p").unwrap_or_default()));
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
                        navigate(&browse_href(first.id, ""), Default::default());
                    }
                }
            }
        });
    }
    let listing = LocalResource::new(move || {
        let (s, p) = (storage.get(), path.get());
        version.get();
        async move {
            match s {
                Some(s) => api::list_files(s, &p).await.map(Some),
                None => Ok(None),
            }
        }
    });
    // Leaving a directory clears selection and focus.
    Effect::new(move |_| {
        path.track();
        storage.track();
        selected.set(Vec::new());
        focus.set(None);
    });

    let go = {
        let navigate = navigate.clone();
        move |dir: String| {
            if let Some(s) = storage.get_untracked() {
                navigate(&browse_href(s, &dir), Default::default());
            }
        }
    };

    let scan = move |_| {
        let Some(s) = storage.get_untracked() else {
            return;
        };
        spawn_local(async move {
            if let Err(e) = api::scan(s).await {
                notice.err(e);
                return;
            }
            notice.ok("開始掃描…");
            loop {
                sleep(1000).await;
                match api::scan_status(s).await {
                    Ok(st) if st.state == "scanning" => continue,
                    Ok(st) if st.state == "done" => {
                        notice.ok(format!("掃描完成：{} 個項目", st.processed));
                        version.update(|v| *v += 1);
                        break;
                    }
                    Ok(st) => {
                        notice.err(format!("掃描結束：{}", st.state));
                        break;
                    }
                    Err(e) => {
                        notice.err(e);
                        break;
                    }
                }
            }
        });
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
                        <option value=s.id.to_string()>{s.name}</option>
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
                    <button class="btn ghost" on:click=scan title="重新掃描此儲存空間">"⟳ 掃描"</button>
                </Show>
            </div>

            {move || match storages.get() {
                Some(Ok(list)) if list.is_empty() => view! { <AddStorage on_added=Callback::new(move |_| version.update(|v| *v += 1))/> }.into_any(),
                _ => ().into_any(),
            }}

            <div class="browser-main">
                <div class="listing">
                    {
                        let go = go.clone();
                        move || match listing.get() {
                            None => view! { <p class="hint pad">"載入中…"</p> }.into_any(),
                            Some(Err(e)) => view! { <p class="error pad">{e.to_string()}</p> }.into_any(),
                            Some(Ok(None)) => view! { <p class="hint pad">"請先選擇儲存空間"</p> }.into_any(),
                            Some(Ok(Some(l))) if l.entries.is_empty() => view! { <p class="hint pad">"此資料夾是空的"</p> }.into_any(),
                            Some(Ok(Some(l))) => {
                                let sid = storage.get_untracked().unwrap_or_default();
                                l.entries.into_iter().map(|e| {
                                    let go = go.clone();
                                    view! { <Row entry=e sid=sid selected=selected focus=focus preview=preview go=Callback::new(go)/> }
                                }).collect_view().into_any()
                            }
                        }
                    }
                </div>
                {move || {
                    let sid = storage.get()?;
                    if !selected.get().is_empty() {
                        let entries = listing.get().and_then(|r| r.ok()).flatten().map(|l| l.entries).unwrap_or_default();
                        Some(view! { <BatchPanel sid=sid entries=entries selected=selected version=version/> }.into_any())
                    } else {
                        focus.get().map(|f| view! { <TagPanel sid=sid entry=f focus=focus version=version/> }.into_any())
                    }
                }}
            </div>
            <PreviewDrawer target=preview/>
        </div>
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
    let thumb_failed = RwSignal::new(!(entry.is_dir || is_image(&path)));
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
        move |_| {
            if e.is_dir {
                go.run(e.path.clone());
            } else {
                focus.set(Some(e.clone()));
            }
        }
    };
    let tag_btn = {
        let e = entry.clone();
        move |_| focus.set(Some(e.clone()))
    };
    let pv = {
        let p = path.clone();
        move |_| preview.set(Some((sid, p.clone())))
    };
    let thumb = api::thumb_url(sid, &path);
    let is_dir = entry.is_dir;
    view! {
        <div class="row-item" class:selected=is_sel_row class:focused=is_focus>
            <input type="checkbox" prop:checked=is_sel on:change=toggle aria-label=format!("選取 {name}")/>
            <span class="thumb">
                {move || if thumb_failed.get() {
                    view! { <span class="icon">{if is_dir { "📁" } else { "📄" }}</span> }.into_any()
                } else {
                    view! { <img src=thumb.clone() loading="lazy" alt="" on:error=move |_| thumb_failed.set(true)/> }.into_any()
                }}
            </span>
            <button class="name link" on:click=open title=if is_dir { "開啟資料夾" } else { "查看標籤" }>{name.clone()}</button>
            <ChipList chips=entry.tags.clone() compact=true/>
            <span class="spacer"></span>
            <span class="muted small">{entry.size_bytes.map(format_size).unwrap_or_default()}</span>
            {(!is_dir).then(|| view! { <button class="icon-btn" title="預覽" on:click=pv>"👁"</button> })}
            <button class="icon-btn" title="標籤" on:click=tag_btn>"🏷"</button>
        </div>
    }
}

/// Effective tags of one item, grouped by field; add / remove direct values.
#[component]
fn TagPanel(
    sid: i64,
    entry: FileEntry,
    focus: RwSignal<Option<FileEntry>>,
    version: RwSignal<u32>,
) -> impl IntoView {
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
    let refresh = move || {
        local.update(|v| *v += 1);
        version.update(|v| *v += 1);
    };
    let add = {
        let p = path.clone();
        Callback::new(move |h: ValueHit| {
            let p = p.clone();
            spawn_local(async move {
                match api::tag_path(sid, &p, h.value.field_type_id, h.value.id).await {
                    Ok(_) => {
                        notice.ok(format!("已套用 {}：{}", h.field_type_name, h.value.value));
                        refresh();
                    }
                    Err(e) => notice.err(e),
                }
            });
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
        <aside class="side">
            <header class="side-head">
                <h3 title=path.clone()>{if entry.is_dir { "📁 " } else { "📄 " }}{file_name(&path).to_string()}</h3>
                <button class="btn ghost" on:click=move |_| focus.set(None) aria-label="關閉">"×"</button>
            </header>
            <section>
                <h4>"標籤"</h4>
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
                                        let on_remove = (!inherited).then(|| Callback::new(move |_| remove(ft, vid)));
                                        match on_remove {
                                            Some(cb) => view! { <Chip chip=v.chip() on_remove=cb/> }.into_any(),
                                            None => view! { <Chip chip=v.chip()/> }.into_any(),
                                        }
                                    }).collect_view()}
                                </div>
                                {src.map(|s| view! {
                                    <p class="hint small">"繼承自 "<a href=browse_href(sid, &parent_dir(&s))>{if s.is_empty() { "/".to_string() } else { s.clone() }}</a>
                                    "；在這裡套用同欄位的值即可覆蓋。"</p>
                                })}
                            </div>
                        }
                    }).collect_view().into_any(),
                }}
            </section>
            <section>
                <h4>"新增標籤"</h4>
                <TagPicker on_pick=add/>
            </section>
        </aside>
    }
}

/// Apply to / remove from every selected item in one transaction (§5.11).
#[component]
fn BatchPanel(
    sid: i64,
    entries: Vec<FileEntry>,
    selected: RwSignal<Vec<String>>,
    version: RwSignal<u32>,
) -> impl IntoView {
    let notice = notice();
    let sel = selected.get_untracked();
    let chips: Vec<TagChip> = union_chips(
        entries
            .iter()
            .filter(|e| sel.contains(&e.path))
            .map(|e| &e.tags),
    );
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
                Ok(()) => {
                    notice.ok(msg);
                    version.update(|v| *v += 1);
                }
                Err(e) => notice.err(e),
            }
        });
    };
    let apply = Callback::new(move |h: ValueHit| {
        let n = selected.get_untracked().len();
        run(
            BatchTagRequest {
                targets: targets(),
                apply: vec![FieldRef {
                    field_type_id: h.value.field_type_id,
                    field_value_id: h.value.id,
                }],
                ..Default::default()
            },
            format!("已為 {n} 個項目套用「{}」", h.value.value),
        );
    });
    view! {
        <aside class="side">
            <header class="side-head">
                <h3>{move || format!("已選 {} 項", selected.get().len())}</h3>
                <button class="btn ghost" on:click=move |_| selected.set(Vec::new())>"取消選取"</button>
            </header>
            <section>
                <h4>"批次套用"</h4>
                <TagPicker on_pick=apply action_label="套用到全部選取項目"/>
            </section>
            <section>
                <h4>"批次移除"</h4>
                {if chips.is_empty() {
                    view! { <p class="hint">"選取的項目沒有直接套用的標籤。"</p> }.into_any()
                } else {
                    view! {
                        <div class="chips">
                            {chips.into_iter().map(|c| {
                                let (ft, vid, label) = (c.field_type_id, c.value_id, c.value.clone());
                                let cb = Callback::new(move |_| {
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
                    let _ = api::scan(s.id).await;
                    on_added.run(());
                }
                Err(e) => notice.err(e),
            }
        });
    };
    view! {
        <form class="card setup" on:submit=submit>
            <h3>"新增儲存空間"</h3>
            <p class="hint">"指定伺服器上的一個資料夾作為檔案庫的根目錄。"</p>
            <label>"名稱"<input required prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev))/></label>
            <label>"根目錄路徑"<input required placeholder="/srv/library" prop:value=move || root.get() on:input=move |ev| root.set(event_target_value(&ev))/></label>
            <button class="btn primary" type="submit">"新增並掃描"</button>
        </form>
    }
}
