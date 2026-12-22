//! Picks a value to apply: type to search across every field (labels and
//! aliases, with breadcrumbs so same-named values are distinguishable), or
//! choose a field to browse its tree; can create a missing value in place.

use crate::api;
use crate::app::{notice, vocab, Session};
use crate::util::crumb_label;
use filetag_shared::{FieldValue, TreeNode, ValueHit};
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

#[component]
pub fn TagPicker(
    on_pick: Callback<ValueHit>,
    #[prop(optional, into)] action_label: Option<String>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let vocab = vocab();
    let notice = notice();
    let field = RwSignal::new(None::<i64>);
    let query = RwSignal::new(String::new());
    let action = action_label.unwrap_or_else(|| "套用".into());

    let results = LocalResource::new(move || {
        let (q, ft) = (query.get(), field.get());
        async move {
            if q.trim().is_empty() {
                Ok(Vec::new())
            } else {
                api::search_values(q.trim(), ft).await
            }
        }
    });
    let tree = LocalResource::new(move || {
        let ft = field.get();
        async move {
            match ft {
                Some(ft) => api::tree(ft).await,
                None => Ok(Vec::new()),
            }
        }
    });

    let pick = move |h: ValueHit| {
        on_pick.try_run(h);
        query.set(String::new());
    };

    let create = move |_| {
        let (Some(ft), q) = (field.get_untracked(), query.get_untracked()) else {
            return;
        };
        let ft_name = vocab.name_of(ft);
        spawn_local(async move {
            match api::create_value(ft, None, q.trim()).await {
                Ok(v) => {
                    tree.refetch();
                    pick(ValueHit {
                        breadcrumb: vec![v.value.clone()],
                        value: v,
                        field_type_name: ft_name,
                        aliases: vec![],
                    });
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
        <div class="picker">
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
                            <ul class="pick-tree">{render_nodes(nodes, ft, ft_name, vec![], Callback::new(pick), action)}</ul>
                        }.into_any(),
                    };
                }
                let exact_exists = results.get().and_then(|r| r.ok()).map(|hits| {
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
                            Some(Ok(hits)) if hits.is_empty() => view! { <li class="hint">"沒有符合的標籤"</li> }.into_any(),
                            Some(Ok(hits)) => {
                                let action = action.clone();
                                hits.into_iter().map(|h| {
                                    let label = crumb_label(&h.breadcrumb, &h.value.value);
                                    let aliases = h.aliases.join("、");
                                    let field_name = h.field_type_name.clone();
                                    let action = action.clone();
                                    view! {
                                        <li>
                                            <button class="pick-item" on:click=move |_| pick(h.clone()) title=action.clone()>
                                                <span class="chip-field">{field_name}</span>
                                                <span>{label}</span>
                                                {(!aliases.is_empty()).then(|| view! { <span class="muted small">" （別名："{aliases}"）"</span> })}
                                            </button>
                                        </li>
                                    }
                                }).collect_view().into_any()
                            }
                        }}
                        {creatable.then(|| view! { <li><button class="pick-item create" on:click=create>{create_label}</button></li> })}
                    </ul>
                }.into_any()
            }}
        </div>
    }
}

fn render_nodes(
    nodes: Vec<TreeNode>,
    ft: i64,
    ft_name: String,
    crumb: Vec<String>,
    pick: Callback<ValueHit>,
    action: String,
) -> AnyView {
    nodes
        .into_iter()
        .map(|n| {
            let hit = hit_from_node(&n, ft, &ft_name, &crumb);
            let mut child_crumb = crumb.clone();
            child_crumb.push(n.value.clone());
            let kids = (!n.children.is_empty()).then(|| {
                view! { <ul>{render_nodes(n.children.clone(), ft, ft_name.clone(), child_crumb, pick, action.clone())}</ul> }
            });
            view! {
                <li>
                    <button class="pick-item" title=action.clone() on:click=move |_| pick.run(hit.clone())>
                        {n.value.clone()}
                        <span class="muted small">{format!(" {}", n.subtree)}</span>
                    </button>
                    {kids}
                </li>
            }
        })
        .collect_view()
        .into_any()
}
