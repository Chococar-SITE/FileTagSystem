//! Picks a value to apply: type to search across every field (labels and
//! aliases, with breadcrumbs so same-named values are distinguishable), or
//! choose a field to browse its tree; can create a missing value in place.

use crate::api;
use crate::app::{notice, vocab, Session};
use crate::latest::latest;
use crate::util::crumb_label;
use filetag_shared::{FieldValue, TreeNode, ValueHit};
use leptos::ev::MouseEvent;
use leptos::html;
use leptos::prelude::*;
use leptos::task::spawn_local;

fn hit_from_node(n: &TreeNode, ft: i64, ft_name: &str, crumb: &[String]) -> ValueHit {
    let mut breadcrumb = crumb.to_vec();
    breadcrumb.push(n.value.clone());
    ValueHit {
        value: FieldValue {
            id: n.id,
            field_type_id: ft,
            parent_id: n.parent_id,
            value: n.value.clone(),
            path: String::new(),
        },
        field_type_name: ft_name.to_string(),
        breadcrumb,
        aliases: n.aliases.clone(),
    }
}

/// Below the hits of [`api::search_values`], when there are more.
pub fn more_hits() -> impl IntoView {
    view! { <li class="hint">"還有更多，請輸入更完整的關鍵字"</li> }
}

/// What is to be done with the value that is picked.
pub type Apply = Box<dyn FnOnce(ValueHit)>;

/// `on_pick` is asked at the click what that means: a new value takes a while to
/// create, and something else may be selected by then.
#[component]
pub fn TagPicker(
    on_pick: Callback<(), Apply>,
    #[prop(optional, into)] action_label: Option<String>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let vocab = vocab();
    let notice = notice();
    let field = RwSignal::new(None::<i64>);
    let query = RwSignal::new(String::new());
    let action = action_label.unwrap_or_else(|| "套用".into());

    let results = latest(
        move || (query.with(|q| q.trim().to_string()), field.get()),
        RwSignal::new(0),
        |(q, ft)| async move {
            if q.is_empty() {
                Ok((Vec::new(), false))
            } else {
                api::search_values(&q, ft).await
            }
        },
    );
    let version = RwSignal::new(0u32);
    let tree = latest(
        move || field.get(),
        version,
        |ft| async move {
            match ft {
                Some(ft) => api::tree(ft).await,
                None => Ok(Vec::new()),
            }
        },
    );

    let picker = NodeRef::<html::Div>::new();
    let input = NodeRef::<html::Input>::new();
    let picked = move |keyboard: bool| {
        // Even setting it to the same would draw the tree anew.
        if !query.with_untracked(String::is_empty) {
            query.set(String::new());
            // The hits go away. Into the field only from the keyboard: on a
            // phone, that would bring up the one on the screen.
            let _ = if keyboard {
                input.get_untracked().map(|e| e.focus())
            } else {
                picker.get_untracked().map(|e| e.focus())
            };
        }
    };
    let pick = move |h: ValueHit, keyboard: bool| {
        on_pick.run(())(h);
        picked(keyboard);
    };

    let create = move |ev: MouseEvent| {
        let keyboard = ev.detail() == 0;
        let (Some(ft), q) = (field.get_untracked(), query.get_untracked()) else {
            return;
        };
        let ft_name = vocab.name_of(ft);
        let apply = on_pick.run(());
        spawn_local(async move {
            match api::create_value(ft, None, q.trim()).await {
                Ok(v) => {
                    version.update(|v| *v += 1);
                    apply(ValueHit {
                        breadcrumb: vec![v.value.clone()],
                        value: v,
                        field_type_name: ft_name,
                        aliases: vec![],
                    });
                    // Otherwise the page is gone, or something else is being
                    // looked for by now.
                    if query.try_get_untracked().as_ref() == Some(&q) {
                        picked(keyboard);
                    }
                }
                Err(e) if e.status == 403 => notice.err("新增標籤值需要「分類管理」權限"),
                Err(e) => notice.err(e),
            }
        });
    };

    let description = move || {
        field.get().and_then(|id| {
            vocab.types.with(|ts| {
                ts.iter()
                    .find(|t| t.id == id)
                    .map(|t| t.description.clone())
            })
        })
    };

    view! {
        <div class="picker" tabindex="-1" node_ref=picker>
            <div class="row">
                <select
                    aria-label="欄位"
                    on:change=move |ev| field.set(event_target_value(&ev).parse().ok())
                    prop:value=move || field.get().map(|f| f.to_string()).unwrap_or_default()
                >
                    <option value="">"所有欄位"</option>
                    <For each=move || vocab.types.get() key=|t| t.id let(t)>
                        <option value=t.id.to_string()>{t.name.clone()}{if t.allow_multi { "（多選）" } else { "" }}</option>
                    </For>
                </select>
                <input
                    type="search"
                    node_ref=input
                    aria-label="輸入標籤或別名"
                    placeholder="輸入標籤或別名…"
                    prop:value=move || query.get()
                    on:input=move |ev| query.set(event_target_value(&ev))
                />
            </div>
            {move || description().filter(|d| !d.is_empty()).map(|d| view! { <p class="hint">"ℹ "{d}</p> })}
            {
                let action = action.clone();
                move || {
                let q = query.get();
                if q.trim().is_empty() {
                    // Browse mode: the chosen field's tree.
                    let Some(ft) = field.get() else {
                        return view! { <p class="hint">"選一個欄位瀏覽其標籤樹，或直接輸入關鍵字跨欄位搜尋。"</p> }.into_any();
                    };
                    let ft_name = vocab.name_of(ft);
                    let action = action.clone();
                    return match tree.get() {
                        None => view! { <p class="hint">"載入中…"</p> }.into_any(),
                        Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
                        Some(Ok(nodes)) if nodes.is_empty() => view! {
                            <p class="hint">{if session.can_manage.get() { "此欄位還沒有值；輸入名稱即可新增。" } else { "此欄位還沒有值。" }}</p>
                        }.into_any(),
                        Some(Ok(nodes)) => view! {
                            <PickTree nodes=nodes ft=ft ft_name=ft_name pick=Callback::new(move |h| pick(h, false)) action=action/>
                        }.into_any(),
                    };
                }
                let exact_exists = results.get().and_then(|r| r.ok()).map(|(hits, _)| {
                    hits.iter().any(|h| h.value.value.eq_ignore_ascii_case(q.trim()) && Some(h.value.field_type_id) == field.get())
                });
                let creatable = session.can_manage.get() && field.get().is_some() && exact_exists == Some(false);
                let create_label = move || format!("＋ 在「{}」新增「{}」", field.get().map(|f| vocab.name_of(f)).unwrap_or_default(), query.get().trim());
                let action = action.clone();
                view! {
                    <ul class="pick-list">
                        {move || match results.get() {
                            None => view! { <li class="hint">"搜尋中…"</li> }.into_any(),
                            Some(Err(e)) => view! { <li class="error">{e.to_string()}</li> }.into_any(),
                            Some(Ok((hits, _))) if hits.is_empty() => view! { <li class="hint">"沒有符合的標籤"</li> }.into_any(),
                            Some(Ok((hits, more))) => {
                                let action = action.clone();
                                let hits = hits.into_iter().map(|h| {
                                    let label = crumb_label(&h.breadcrumb, &h.value.value);
                                    let aliases = h.aliases.join("、");
                                    let field_name = h.field_type_name.clone();
                                    let action = action.clone();
                                    view! {
                                        <li>
                                            <button class="pick-item" on:click=move |ev| pick(h.clone(), ev.detail() == 0) title=action.clone()>
                                                <span class="chip-field">{field_name}</span>
                                                <span>{label}</span>
                                                {(!aliases.is_empty()).then(|| view! { <span class="muted small">" （別名："{aliases}"）"</span> })}
                                            </button>
                                        </li>
                                    }
                                }).collect_view();
                                view! { {hits}{more.then(more_hits)} }.into_any()
                            }
                        }}
                        {creatable.then(|| view! { <li><button class="pick-item create" on:click=create>{create_label}</button></li> })}
                    </ul>
                }.into_any()
            }}
        </div>
    }
}

/// Values in tree order, each with its level and, if known, how many items
/// carry it.
fn flatten(
    nodes: &[TreeNode],
    ft: i64,
    ft_name: &str,
    crumb: &[String],
    out: &mut Vec<(usize, Option<i64>, ValueHit)>,
) {
    for n in nodes {
        let hit = hit_from_node(n, ft, ft_name, crumb);
        let path = hit.breadcrumb.clone();
        out.push((crumb.len(), n.subtree, hit));
        flatten(&n.children, ft, ft_name, &path, out);
    }
}

/// A field's whole tree, drawn a page at a time.
#[component]
fn PickTree(
    nodes: Vec<TreeNode>,
    ft: i64,
    ft_name: String,
    pick: Callback<ValueHit>,
    action: String,
) -> impl IntoView {
    const PAGE: usize = 200;
    let mut all = Vec::new();
    flatten(&nodes, ft, &ft_name, &[], &mut all);
    let total = all.len();
    let all = StoredValue::new(all);
    let limit = RwSignal::new(PAGE);
    view! {
        <ul class="pick-tree">
            <For each=move || 0..limit.get().min(total) key=|i| *i let(i)>
                {
                    let (depth, items, hit) = all.with_value(|a| a[i].clone());
                    let label = hit.value.value.clone();
                    view! {
                        <li style:--depth=depth.to_string()>
                            <button class="pick-item" title=action.clone() on:click=move |_| pick.run(hit.clone())>
                                {label}{items.map(|n| view! { <span class="muted small">{format!(" {n}")}</span> })}
                            </button>
                        </li>
                    }
                }
            </For>
            {move || (limit.get() < total).then(|| view! {
                <li style:--depth="0"><button class="pick-item create" on:click=move |_| limit.update(|n| *n += PAGE)>
                    {format!("顯示更多（還有 {} 個；輸入文字可直接搜尋）", total - limit.get())}
                </button></li>
            })}
        </ul>
    }
}
