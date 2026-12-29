//! Search by tags and names (§5.3–§5.7, §5.14). The URL is the state, so every
//! search is linkable (chips elsewhere link here). Facets drive drill-down.

use crate::api;
use crate::app::{notice, vocab, Session};
use crate::components::{more_hits, ChipList, More, PreviewDrawer, StorageSelect, Thumb};
use crate::focus::{focus_nth, focus_on, pass_focus};
use crate::latest::latest;
use crate::places::{address, Places};
use crate::util::{browse_href, build_qs, crumb_label, search_query_from};
use filetag_shared::paths::{file_name, parent_dir};
use filetag_shared::{Facets, SearchFilter, SearchQuery, SearchResult};
use leptos::html;
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::{use_navigate, use_url};

const PAGE: usize = 60;
/// The most that the server gives at once.
const MOST: usize = 500;

/// How the results of a search were left.
pub struct SearchPlace {
    top: i32,
    shown: usize,
}

#[component]
pub fn SearchPage() -> impl IntoView {
    let url = use_url();
    let navigate = use_navigate();
    let notice = notice();
    let vocab = vocab();
    let q = Memo::new(move |_| url.with(|u| search_query_from(u.search())));
    let set_q = {
        let navigate = navigate.clone();
        move |mut nq: SearchQuery| {
            nq.cursor = None;
            nq.limit = None;
            navigate(
                &format!("/search?{}", build_qs(&nq.to_pairs())),
                Default::default(),
            );
        }
    };
    let add_filter = {
        let set_q = set_q.clone();
        move |ft: i64, vid: i64| {
            let mut nq = q.get_untracked();
            if !nq.filters.iter().any(|f| f.field_value_id == vid) {
                nq.filters.push(SearchFilter {
                    field_type_id: ft,
                    field_value_id: vid,
                    strict: false,
                });
            }
            set_q(nq);
            // The button goes away; the next one is found there.
            focus_on(".facets > summary");
        }
    };

    let storages = LocalResource::new(|| async { api::storages().await });
    // Labels for the active filter chips.
    let labels = LocalResource::new(move || {
        let fs = q.get().filters;
        async move {
            let mut out = Vec::new();
            for f in fs {
                out.push(api::get_value(f.field_value_id).await.ok());
            }
            out
        }
    });
    let facets = latest(
        move || q.get(),
        RwSignal::new(0),
        |q| async move { api::facets(&q).await },
    );

    let results = RwSignal::new(Vec::<SearchResult>::new());
    let next = RwSignal::new(None::<i64>);
    let loading = RwSignal::new(false);
    let failed = RwSignal::new(None::<String>);

    // The results scroll by themselves, on a phone together with the page.
    let page = NodeRef::<html::Div>::new();
    let list = NodeRef::<html::Section>::new();
    let top = StoredValue::new(0);
    let scroll_to = move |y: i32| {
        // The page may be gone by now.
        if let (Some(Some(page)), Some(Some(list))) =
            (page.try_get_untracked(), list.try_get_untracked())
        {
            page.set_scroll_top(y);
            list.set_scroll_top(y);
        }
    };
    let scrolled = move |ev| top.set_value(event_target::<web_sys::Element>(&ev).scroll_top());
    // What to load again, and where to scroll then.
    let return_to = StoredValue::new(None::<SearchPlace>);
    let places = expect_context::<Places<SearchPlace>>();
    let here = StoredValue::new(None::<String>);
    let leave = move || {
        let Some(search) = here.get_value() else {
            return;
        };
        let place = return_to.try_update_value(Option::take).flatten();
        let place = place.unwrap_or_else(|| SearchPlace {
            top: top.get_value(),
            shown: results.with_untracked(Vec::len),
        });
        places.leave(search, place);
    };
    on_cleanup(move || {
        leave();
        places.forget_return();
    });

    // Answers may overtake each other when conditions change quickly; only the
    // one to the latest question counts.
    let newest = StoredValue::new(0u32);
    let load = move |cursor: Option<i64>| {
        let turn = newest.get_value() + 1;
        newest.set_value(turn);
        let mut query = q.get_untracked();
        failed.set(None);
        if query.is_empty() {
            results.set(Vec::new());
            next.set(None);
            loading.set(false);
            return;
        }
        query.cursor = cursor;
        let before = return_to.with_value(|p| p.as_ref().map_or(0, |p| p.shown));
        loading.set(true);
        spawn_local(async move {
            let mut found = Vec::new();
            let answer = loop {
                let missing = before.max(PAGE) - found.len();
                query.limit = Some(missing.min(MOST) as i64);
                let answer = api::search(&query).await;
                if newest.try_get_value() != Some(turn) {
                    return; // outdated, or the page is gone
                }
                match answer {
                    Ok(r) => {
                        found.extend(r.results);
                        query.cursor = r.next_cursor;
                    }
                    Err(e) => break Err(e),
                }
                if query.cursor.is_none() || found.len() >= before.max(PAGE) {
                    break Ok(found);
                }
            };
            match answer {
                Ok(found) => {
                    if cursor.is_some() {
                        results.update(|v| v.extend(found));
                    } else {
                        results.set(found);
                    }
                    next.set(query.cursor);
                    if let Some(p) = return_to.try_update_value(Option::take).flatten() {
                        // Once they are there.
                        request_animation_frame(move || scroll_to(p.top));
                    }
                }
                Err(e) if cursor.is_some() => notice.err(e),
                // What is there answers the question before.
                Err(e) => {
                    results.set(Vec::new());
                    next.set(None);
                    failed.set(Some(e.to_string()));
                }
            }
            loading.set(false);
        });
    };
    // Another search starts at the top, unless "back" leads to where one was.
    Effect::new(move |_| {
        q.track();
        leave();
        let search = url.with_untracked(address);
        return_to.set_value(places.on_return(&search));
        here.set_value(Some(search));
        top.set_value(0);
        scroll_to(0);
        load(None);
    });

    // Keyword → value hits across all fields.
    let keyword = RwSignal::new(String::new());
    let hits = latest(
        move || keyword.with(|k| k.trim().to_string()),
        RwSignal::new(0),
        |k| async move {
            if k.is_empty() {
                Ok((Vec::new(), false))
            } else {
                api::search_values(&k, None).await
            }
        },
    );
    let preview = RwSignal::new(None::<(i64, String)>);
    let files = Memo::new(move |_| {
        results.with(|rs| {
            let files = rs.iter().filter(|r| previewable(r));
            files
                .map(|r| (r.storage_id, r.path.clone()))
                .collect::<Vec<_>>()
        })
    });
    let more = More {
        from: next,
        loading,
        load: Callback::new(move |from| load(Some(from))),
    };
    // The list goes to the file seen last, in the preview.
    let follow = Callback::new(move |seen| {
        if let Some(at) = files.with_untracked(|f| f.iter().position(|f| *f == seen)) {
            focus_nth(".result .preview-btn", at);
        }
    });

    // Looked for when it is sent: every search is a step in the history.
    let name = RwSignal::new(String::new());
    let searched = Memo::new(move |_| q.with(|q| q.name.clone()));
    Effect::new(move |_| name.set(searched.get()));
    let find_name = {
        let set_q = set_q.clone();
        move |ev: web_sys::SubmitEvent| {
            ev.prevent_default();
            let mut nq = q.get_untracked();
            let new = name.with_untracked(|n| n.trim().to_string());
            if nq.name != new {
                nq.name = new;
                set_q(nq);
            }
        }
    };
    // Of what is searched, the storages that the database knows little about.
    let unscanned = move || {
        let all = storages.get().and_then(Result::ok).unwrap_or_default();
        let only = q.with(|q| q.storage_id);
        let found = all
            .into_iter()
            .filter(|s| s.last_scan_at.is_none() && only.is_none_or(|id| id == s.id));
        let found: Vec<_> = found.map(|s| (s.id, format!("「{}」", s.name))).collect();
        (!found.is_empty()).then_some(found)
    };
    let session = expect_context::<Session>();

    // On a phone the results come below the facets: with a condition chosen
    // those are folded up, for the results to be seen.
    let narrow = || {
        let width = window().inner_width().ok().and_then(|w| w.as_f64());
        width.is_some_and(|w| w <= 760.)
    };
    let facet_box = NodeRef::<html::Details>::new();
    Effect::new(move |_| {
        let browsing = q.with(SearchQuery::is_empty);
        if let Some(d) = facet_box.get() {
            if narrow() {
                d.set_open(browsing);
            }
        }
    });

    view! {
        <div class="search" node_ref=page
            on:scroll=scrolled>
            <aside class="search-side">
                <form on:submit=find_name>
                    <h2>"找檔名"</h2>
                    <div class="row">
                        <input type="search" class="grow" aria-label="找檔名" aria-describedby="about-names"
                            placeholder="檔案或資料夾名稱的一部分" maxlength=SearchQuery::MAX_NAME.to_string()
                            prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev))/>
                        <button class="btn">"搜尋"</button>
                    </div>
                    <div id="about-names">
                        <p class="hint">"可輸入幾個詞，以空白分開。只找得到掃描過或貼過標籤的項目。"</p>
                        {move || unscanned().map(|found| view! {
                            <p class="hint">{found.iter().map(|s| s.1.as_str()).collect::<String>()}"還沒有完整掃描過，有些檔案會找不到。"
                                // The administrators' page is theirs alone; others
                                // who may scan do so in the storage itself.
                                {move || if session.is_admin.get() {
                                    view! { <a href="/admin?tab=storages">"前往掃描"</a> }.into_any()
                                } else if !session.can_manage.get() {
                                    "請管理員掃描。".into_any()
                                } else if let [(id, _)] = found[..] {
                                    view! { <a href=browse_href(id, "")>"前往掃描"</a> }.into_any()
                                } else {
                                    let links = found.iter().map(|(id, name)| view! { <a href=browse_href(*id, "")>{name.clone()}</a> });
                                    view! { "前往掃描：" {links.collect_view()} }.into_any()
                                }}
                            </p>
                        })}
                    </div>
                </form>
                <section>
                    <h2>"找標籤"</h2>
                    <input type="search" aria-label="找標籤" placeholder="例如：凱爾希、明日方舟…"
                        prop:value=move || keyword.get() on:input=move |ev| keyword.set(event_target_value(&ev))/>
                    <ul class="pick-list">
                        {
                            let add_filter = add_filter.clone();
                            move || match hits.get() {
                                _ if keyword.with(|k| k.trim().is_empty()) => ().into_any(),
                                None => view! { <li class="hint">"搜尋中…"</li> }.into_any(),
                                Some(Err(e)) => view! { <li class="error">{e.to_string()}</li> }.into_any(),
                                Some(Ok((hits, _))) if hits.is_empty() => view! { <li class="hint">"沒有符合的標籤"</li> }.into_any(),
                                Some(Ok((hits, more))) => {
                                    let hits = hits.into_iter().map(|h| {
                                        let (ft, vid) = (h.value.field_type_id, h.value.id);
                                        let add_filter = add_filter.clone();
                                        view! {
                                            <li><button class="pick-item" on:click=move |_| { add_filter(ft, vid); keyword.set(String::new()); }>
                                                <span class="chip-field">{h.field_type_name.clone()}</span>
                                                {crumb_label(&h.breadcrumb, &h.value.value)}
                                            </button></li>
                                        }
                                    }).collect_view();
                                    view! { {hits}{more.then(more_hits)} }.into_any()
                                }
                            }
                        }
                    </ul>
                </section>
                <section>
                    <h2>"條件"<span class="muted small">"（全部符合）"</span></h2>
                    {
                        let set_q = set_q.clone();
                        move || {
                            let query = q.get();
                            if query.is_empty() {
                                return view! { <p class="hint">"尚未選擇條件。可從上方搜尋，或點下方的分類。"</p> }.into_any();
                            }
                            let name = (!query.name.is_empty()).then(|| {
                                let label = format!("檔名：{}", query.name);
                                let set_q = set_q.clone();
                                view! {
                                    <div class="filter">
                                        <span class="grow">{label.clone()}</span>
                                        <button class="chip-x" title="移除條件" aria-label=format!("移除條件 {label}")
                                            on:click=move |ev| { pass_focus(&ev, ".filter .chip-x", ".facets > summary"); let mut nq = q.get_untracked(); nq.name.clear(); set_q(nq); }>"×"</button>
                                    </div>
                                }
                            });
                            // By id: they may still be those of the conditions before.
                            let lbls = labels.get().unwrap_or_default();
                            let tags = query.filters.iter().enumerate().map(|(i, f)| {
                                let label = lbls.iter().flatten().find(|h| h.value.id == f.field_value_id)
                                    .map(|h| format!("{}：{}", h.field_type_name, crumb_label(&h.breadcrumb, &h.value.value)))
                                    .unwrap_or_else(|| format!("{}：#{}", vocab.name_of(f.field_type_id), f.field_value_id));
                                let strict = f.strict;
                                let (set_a, set_b) = (set_q.clone(), set_q.clone());
                                view! {
                                    <div class="filter">
                                        <span class="grow">{label.clone()}</span>
                                        <button class="toggle" class:on=strict
                                            title="開：只找剛好是這個值；關：也包含它底下的子分類"
                                            on:click=move |_| { let mut nq = q.get_untracked(); nq.filters[i].strict = !strict; set_a(nq); }>
                                            {if strict { "僅此值" } else { "含子分類" }}
                                        </button>
                                        <button class="chip-x" title="移除條件" aria-label=format!("移除條件 {label}")
                                            on:click=move |ev| { pass_focus(&ev, ".filter .chip-x", ".facets > summary"); let mut nq = q.get_untracked(); nq.filters.remove(i); set_b(nq); }>"×"</button>
                                    </div>
                                }
                            }).collect_view();
                            view! { {name}{tags} }.into_any()
                        }
                    }
                    <label class="check">
                        <input type="checkbox" prop:checked=move || q.get().inherit
                            on:change={ let set_q = set_q.clone(); move |_| { let mut nq = q.get_untracked(); nq.inherit = !nq.inherit; set_q(nq); } }/>
                        "包含繼承（列出符合資料夾裡已索引的內容）"
                    </label>
                    <label>"儲存空間"
                        <StorageSelect storages=storages label="儲存空間" none="全部"
                            value=Signal::derive(move || q.get().storage_id)
                            on_pick=Callback::new({ let set_q = set_q.clone(); move |s| { let mut nq = q.get_untracked(); nq.storage_id = s; set_q(nq); } })/>
                    </label>
                </section>
                <details class="facets" node_ref=facet_box open>
                    <summary><h2>{move || if q.get().is_empty() { "依分類瀏覽" } else { "縮小範圍" }}</h2></summary>
                    {
                        let add_filter = add_filter.clone();
                        move || match facets.get() {
                            None => view! { <p class="hint">"載入中…"</p> }.into_any(),
                            Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
                            Some(Ok(fs)) if fs.fields.is_empty() => view! { <p class="hint">"沒有可用的分類"</p> }.into_any(),
                            Some(Ok(Facets { fields, only_first })) => {
                                let active: Vec<i64> = q.get_untracked().filters.iter().map(|f| f.field_value_id).collect();
                                let fields = fields.into_iter()
                                    .filter(|f| f.values.iter().any(|v| !active.contains(&v.value_id)))
                                    .map(|f| {
                                    let ft = f.field_type_id;
                                    let add_filter = add_filter.clone();
                                    let active = active.clone();
                                    view! {
                                        <details class="facet" open>
                                            <summary>{f.field_type_name}</summary>
                                            <ul>
                                                {f.values.into_iter().filter(|v| !active.contains(&v.value_id)).map(|v| {
                                                    let vid = v.value_id;
                                                    let add_filter = add_filter.clone();
                                                    view! {
                                                        <li><button class="facet-item" on:click=move |_| add_filter(ft, vid)>
                                                            <span class="grow">{crumb_label(&v.breadcrumb, &v.value)}</span>
                                                            <span class="count">{v.count}</span>
                                                        </button></li>
                                                    }
                                                }).collect_view()}
                                            </ul>
                                            {(f.more > 0).then(|| view! { <p class="hint small">{format!("還有 {} 個，可用上方的「找標籤」搜尋", f.more)}</p> })}
                                        </details>
                                    }
                                }).collect_view();
                                view! {
                                    {only_first.map(|n| view! { <p class="hint small">{format!("符合的項目太多，只統計前 {n} 項，可能有些分類沒有列出")}</p> })}
                                    {fields}
                                }.into_any()
                            }
                        }
                    }
                </details>
            </aside>
            <section class="results" node_ref=list
                on:scroll=scrolled>
                <p class="muted small" role="status">
                    {move || if q.get().is_empty() || failed.get().is_some() {
                        String::new()
                    } else if loading.get() {
                        "搜尋中…".into()
                    } else {
                        format!("{} 項{}", results.with(Vec::len), if next.get().is_some() { "以上" } else { "" })
                    }}
                </p>
                {move || failed.get().map(|e| view! {
                    <p class="error" role="alert">{e}" "
                        <button class="btn small" on:click=move |_| load(None)>"重試"</button></p>
                })}
                {move || {
                    if q.get().is_empty() {
                        return view! { <div class="empty">
                            <p>"輸入檔名，或選擇一個或多個標籤來搜尋。"</p>
                            <p class="hint">"不同欄位的條件會同時成立（AND），例如「作品＝明日方舟」且「角色＝凱爾希」。"</p>
                        </div> }.into_any();
                    }
                    let rs = results.get();
                    if rs.is_empty() && next.get().is_none() {
                        return (!loading.get() && failed.with(Option::is_none)).then(|| view! { <div class="empty"><p>"沒有符合的項目"</p>
                            {q.with(|q| !q.inherit && !q.filters.is_empty()).then(|| view! { <p class="hint">"資料夾裡的檔案只繼承標籤；可勾選「包含繼承」把它們也列出來。"</p> })}
                        </div> }).into_any();
                    }
                    view! {
                        <div class="grid">
                            {rs.into_iter().map(|r| view! { <Card r=r preview=preview/> }).collect_view()}
                        </div>
                        {move || next.get().map(|c| view! {
                            <p class="center"><button class="btn" disabled=move || loading.get() on:click=move |_| load(Some(c))>"載入更多"</button></p>
                        })}
                    }.into_any()
                }}
            </section>
            <PreviewDrawer target=preview files=files on_close=follow more=more/>
        </div>
    }
}

fn previewable(r: &SearchResult) -> bool {
    !r.is_dir && !r.missing
}

#[component]
fn Card(r: SearchResult, preview: RwSignal<Option<(i64, String)>>) -> impl IntoView {
    let thumb = api::thumb_url(r.storage_id, &r.path, r.thumbnail_path.as_deref());
    let can_manage = expect_context::<Session>().can_manage;
    let open_href = if r.is_dir && !r.missing {
        browse_href(r.storage_id, &r.path)
    } else {
        browse_href(r.storage_id, &parent_dir(&r.path))
    };
    let (sid, path, is_dir) = (r.storage_id, r.path.clone(), r.is_dir);
    view! {
        <div class="card result">
            // The name below is the same link.
            <a class="card-thumb" href=open_href.clone() tabindex="-1" aria-hidden="true">
                <Thumb src=Some(thumb) is_dir=is_dir big=true/>
            </a>
            <div class="card-body">
                <a class="card-name" href=open_href title=r.path.clone()>{file_name(&r.path).to_string()}</a>
                <p class="muted small ellipsis" title=r.path.clone()>{r.path.clone()}</p>
                {move || r.missing.then(|| if can_manage.get() {
                    view! { <p><a class="badge warn" href=format!("/missing?s={sid}") title="上次掃描找不到這個項目；它的標籤還在，可以重新對應或清除">"⚠ 遺失"</a></p> }.into_any()
                } else {
                    view! { <p><span class="badge warn" title="上次掃描找不到這個項目">"⚠ 遺失"</span></p> }.into_any()
                })}
                {r.via.clone().map(|v| view! { <p class="hint small">"繼承自 "{if v.is_empty() { "/".into() } else { v }}</p> })}
                <ChipList chips=r.tags.clone() compact=true/>
                {previewable(&r).then(|| view! { <button class="btn small preview-btn" on:click=move |_| preview.set(Some((sid, path.clone())))>"預覽"</button> })}
            </div>
        </div>
    }
}
