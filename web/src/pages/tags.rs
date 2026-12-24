//! Classification management (§5, §5.11): fields (facets) and their value
//! trees, with usage counts, aliases, move, merge and safe deletes.

use super::rules::Rules;
use crate::api;
use crate::app::{notice, vocab, Session};
use crate::focus::{focus_in, focus_lost, focus_on};
use crate::util::clear_sent;
use filetag_shared::{FieldType, FieldTypeInput, TreeNode};
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::{use_navigate, use_query_map};
use std::collections::{HashMap, HashSet};
use web_sys::HtmlElement;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Act {
    Rename,
    AddChild,
    Move,
    Merge,
    Aliases,
    Delete,
}

/// Editing the vocabulary takes system-level `manage`; everyone may look.
fn can_manage() -> impl Fn() -> bool + Copy + Send + Sync + 'static {
    let session = expect_context::<Session>();
    move || session.can_manage.get()
}

/// Puts the keyboard into the first field of a form that has just opened.
fn focus_first(form: &web_sys::HtmlFormElement) {
    focus_in(form, "input, select");
}

/// The button that opened a form gets the focus back when the form is gone.
fn focus_button(b: NodeRef<leptos::html::Button>) {
    if let Some(b) = b.try_get_untracked().flatten() {
        let _ = b.focus();
    }
}

#[component]
pub fn TagsPage() -> impl IntoView {
    let can_manage = can_manage();
    let vocab = vocab();
    let query = use_query_map();
    let navigate = use_navigate();
    let selected =
        Memo::new(move |_| query.with(|q| q.get("ft").and_then(|s| s.parse::<i64>().ok())));
    let select = move |id: i64| navigate(&format!("/tags?ft={id}"), Default::default());
    // They are loaded again after any change: the open one is drawn again only
    // if it is another one now, or what is typed there would be lost.
    let current = Memo::new(move |_| {
        selected.get().and_then(|id| {
            vocab
                .types
                .with(|ts| ts.iter().find(|t| t.id == id).cloned())
        })
    });
    view! {
        <div class="tags-page">
            <aside class="tags-side">
                <FieldList selected=selected on_select=Callback::new(select)/>
            </aside>
            <section class="tags-main">
                <Guide/>
                <Show when=can_manage><Rules/></Show>
                {move || match current.get() {
                    Some(ft) if can_manage() => view! { <FieldEditor ft=ft.clone()/><ValueTree ft=ft/> }.into_any(),
                    Some(ft) => view! {
                        <div class="card"><h2>{ft.name.clone()}</h2><p class="hint">{ft.description.clone()}</p></div>
                        <ValueTree ft=ft/>
                    }.into_any(),
                    None => view! { <p class="hint pad">"從左側選擇一個欄位。"</p> }.into_any(),
                }}
            </section>
        </div>
    }
}

/// What else goes with a value, before it is deleted.
fn rules_too(n: i64) -> String {
    match n {
        0 => String::new(),
        n => format!("用到它的 {n} 條自動貼標籤規則也會一起刪除。"),
    }
}

/// The modeling advice of §5.10, where people make the decisions.
#[component]
fn Guide() -> impl IntoView {
    view! {
        <details class="card guide">
            <summary>"💡 分類怎麼設計比較好用？"</summary>
            <ol>
                <li><b>"一個欄位只放一種東西。"</b>"作品、角色、場景、畫師…各開一個欄位，就能任意交叉搜尋（作品＝明日方舟 且 角色＝凱爾希）。"</li>
                <li><b>"只有「純包含」才用樹。"</b>"種類 › 作品（明日方舟一定是手機遊戲）適合；不要把角色掛在作品底下——那會讓「凱爾希」無法跨作品搜尋。"</li>
                <li><b>"單選 vs 多選："</b>"一個項目只會有一個值的（作品、狀態、年份）用單選；可能有很多個的（角色、主題）用多選。"</li>
                <li><b>"貼在資料夾上。"</b>"資料夾的標籤會自動套用到裡面所有內容；子資料夾貼同欄位的另一個值即可覆蓋。只有例外才需要逐檔貼。"</li>
                <li><b>"同義詞用別名，重複就合併。"</b>"「Kal'tsit」設成「凱爾希」的別名，搜哪個都找得到；不小心建了兩個值，用「合併」收成一個。"</li>
                <li><b>"寫下欄位說明。"</b>"說明會顯示在貼標籤的地方，多人一起整理時能保持一致。"</li>
            </ol>
        </details>
    }
}

#[component]
fn FieldList(selected: Memo<Option<i64>>, on_select: Callback<i64>) -> impl IntoView {
    let can_manage = can_manage();
    let vocab = vocab();
    let notice = notice();
    let creating = RwSignal::new(false);
    let name = RwSignal::new(String::new());
    let multi = RwSignal::new(false);
    let desc = RwSignal::new(String::new());
    let form = NodeRef::<leptos::html::Form>::new();
    // Each time: `on_load` is for once, and panics at the next form.
    Effect::new(move |_| form.get().map(|f| focus_first(&f)));
    let opener = NodeRef::<leptos::html::Button>::new();
    let close = move || {
        creating.set(false);
        focus_button(opener);
    };
    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let input = FieldTypeInput {
            name: Some(name.get_untracked()),
            allow_multi: Some(multi.get_untracked()),
            description: Some(desc.get_untracked()),
        };
        let shown = selected.get_untracked();
        spawn_local(async move {
            match api::create_field_type(&input).await {
                Ok(ft) => {
                    vocab.reload();
                    // Otherwise the page is gone, or something else has been
                    // chosen by now, which then keeps the focus, too.
                    let here = selected.try_get_untracked() == Some(shown);
                    clear_sent(name, &input.name.unwrap_or_default());
                    // Otherwise the next one is being typed.
                    if name.try_with_untracked(String::is_empty) == Some(true) {
                        desc.set(String::new());
                        multi.set(false);
                        match here {
                            true => close(),
                            false => creating.set(false),
                        }
                    }
                    if here {
                        on_select.try_run(ft.id);
                    }
                }
                Err(e) => notice.err(e),
            }
        });
    };
    view! {
        <header class="side-head">
            <h2>"欄位"</h2>
            <Show when=can_manage>
                <button class="btn small" node_ref=opener on:click=move |_| creating.update(|c| *c = !*c)>"＋ 新增"</button>
            </Show>
        </header>
        <Show when=move || creating.get()>
            <form class="card stack" node_ref=form on:submit=submit>
                <input aria-label="欄位名稱" placeholder="欄位名稱（如：角色）" required prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev))/>
                <input aria-label="欄位說明" placeholder="說明（放什麼？可留空）" prop:value=move || desc.get() on:input=move |ev| desc.set(event_target_value(&ev))/>
                <label class="check"><input type="checkbox" prop:checked=move || multi.get() on:change=move |_| multi.update(|m| *m = !*m)/>"可多選（一個項目可有多個值）"</label>
                <div class="row"><button class="btn primary" type="submit">"建立"</button>
                    <button class="btn ghost" type="button" on:click=move |_| close()>"取消"</button></div>
            </form>
        </Show>
        <ul class="field-list">
            <For each=move || vocab.types.get() key=|t| (t.id, t.name.clone(), t.allow_multi) let(t)>
                <li>
                    <button class="field-item" class:active=move || selected.get() == Some(t.id) on:click=move |_| on_select.run(t.id)>
                        <span>{t.name.clone()}</span>
                        {t.allow_multi.then(|| view! { <span class="badge">"多選"</span> })}
                    </button>
                </li>
            </For>
        </ul>
        {move || vocab.types.with(Vec::is_empty).then(|| view! { <p class="hint">
            {move || if vocab.loaded.get() { "還沒有欄位。先建立「作品」「角色」之類的欄位。" } else { "載入中…" }}
        </p> })}
    }
}

#[component]
fn FieldEditor(ft: FieldType) -> impl IntoView {
    let vocab = vocab();
    let notice = notice();
    let navigate = use_navigate();
    let name = RwSignal::new(ft.name.clone());
    let desc = RwSignal::new(ft.description.clone());
    let multi = RwSignal::new(ft.allow_multi);
    let confirm = RwSignal::new(None::<filetag_shared::DryRun>);
    let opener = NodeRef::<leptos::html::Button>::new();
    let close = move || {
        confirm.set(None);
        focus_button(opener);
    };
    let id = ft.id;
    let save = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let input = FieldTypeInput {
            name: Some(name.get_untracked()),
            allow_multi: Some(multi.get_untracked()),
            description: Some(desc.get_untracked()),
        };
        spawn_local(async move {
            match api::update_field_type(id, &input).await {
                Ok(_) => {
                    notice.ok("已儲存");
                    vocab.reload();
                }
                Err(e) => {
                    multi.set(
                        vocab
                            .types
                            .with_untracked(|ts| ts.iter().any(|t| t.id == id && t.allow_multi)),
                    );
                    notice.err(e)
                }
            }
        });
    };
    let ask_delete = move |_| {
        spawn_local(async move {
            match api::field_type_dry_run(id).await {
                Ok(d) => confirm.set(Some(d)),
                Err(e) => notice.err(e),
            }
        })
    };
    let do_delete = move |_| {
        let navigate = navigate.clone();
        spawn_local(async move {
            match api::delete_field_type(id).await {
                Ok(()) => {
                    notice.ok("已刪除欄位");
                    vocab.reload();
                    // Otherwise something else is open by now.
                    if !confirm.is_disposed() {
                        navigate("/tags", Default::default());
                    }
                }
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <form class="card field-editor" on:submit=save>
            <div class="row">
                <input class="title-input" aria-label="欄位名稱" prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev))/>
                <label class="check"><input type="checkbox" prop:checked=move || multi.get() on:change=move |_| multi.update(|m| *m = !*m)/>"多選"</label>
                <button class="btn primary" type="submit">"儲存"</button>
                <button class="btn danger" type="button" node_ref=opener on:click=ask_delete>"刪除欄位"</button>
            </div>
            <input aria-label="欄位說明" placeholder="說明：這個欄位放什麼？（會顯示在貼標籤時）"
                prop:value=move || desc.get() on:input=move |ev| desc.set(event_target_value(&ev))/>
            {move || confirm.get().map(|d| {
                let do_delete = do_delete.clone();
                view! {
                    <div class="confirm">
                        <p>{format!("將刪除 {} 個標籤值，並從 {} 個項目移除此欄位。{}無法復原。", d.values, d.files, rules_too(d.rules))}</p>
                        <button class="btn danger" type="button" on:click=do_delete>"確定刪除"</button>
                        <button class="btn ghost" type="button" on:click=move |_| close()>"取消"</button>
                    </div>
                }
            })}
        </form>
    }
}

/// Flattened (id, "a / b", path-ids) list for move/merge targets.
fn flatten(
    nodes: &[TreeNode],
    prefix: &[String],
    ids: &[i64],
    out: &mut Vec<(i64, String, Vec<i64>)>,
) {
    for n in nodes {
        let mut p = prefix.to_vec();
        p.push(n.value.clone());
        let mut chain = ids.to_vec();
        chain.push(n.id);
        out.push((n.id, p.join(" / "), chain.clone()));
        flatten(&n.children, &p, &chain, out);
    }
}

/// One line of the tree; everything it shows.
#[derive(Clone, PartialEq)]
struct Line {
    depth: usize,
    id: i64,
    value: String,
    aliases: Vec<String>,
    /// Items with this value, and with it or one below; for managers only.
    used: Option<(i64, i64)>,
    has_kids: bool,
}

/// The lines to show: what matches `q` (lower case) with the way there, or
/// without a filter everything outside the `collapsed` branches. Returns
/// whether anything was added.
fn lines(
    nodes: &[TreeNode],
    depth: usize,
    q: &str,
    collapsed: &HashSet<i64>,
    out: &mut Vec<Line>,
) -> bool {
    let start = out.len();
    for n in nodes {
        let at = out.len();
        out.push(Line {
            depth,
            id: n.id,
            value: n.value.clone(),
            aliases: n.aliases.clone(),
            used: n.direct.zip(n.subtree),
            has_kids: !n.children.is_empty(),
        });
        let below = (!q.is_empty() || !collapsed.contains(&n.id))
            && lines(&n.children, depth + 1, q, collapsed, out);
        let hit = |s: &String| s.to_lowercase().contains(q);
        if !(q.is_empty() || below || hit(&n.value) || n.aliases.iter().any(hit)) {
            out.truncate(at);
        }
    }
    out.len() > start
}

/// Lines drawn at first, and by each "more".
const PAGE: usize = 200;

#[derive(Clone, Copy)]
struct TreeCtx {
    ft: i64,
    /// Offer the editing buttons.
    editable: Signal<bool>,
    version: RwSignal<u32>,
    collapsed: RwSignal<HashSet<i64>>,
    active: RwSignal<Option<(i64, Act)>>,
    /// The button that opened the form, for the focus to go back to.
    opener: StoredValue<Option<HtmlElement>, LocalStorage>,
    filter: RwSignal<String>,
    all: RwSignal<Vec<(i64, String, Vec<i64>)>>,
}

impl TreeCtx {
    /// Closes the form of a line.
    fn close(self) {
        self.active.set(None);
        if let Some(Some(b)) = self.opener.try_get_value() {
            let _ = b.focus();
        }
    }
}

/// A reload that moves or removes the line with the focus drops it at the top
/// of the page: back to the line, or else to the tree.
fn keep_focus(opener: HtmlElement) {
    if !focus_lost() {
        return;
    }
    if opener.is_connected() {
        let _ = opener.focus();
    } else {
        focus_on(".tree");
    }
}

#[component]
fn ValueTree(ft: FieldType) -> impl IntoView {
    let notice = notice();
    let can_manage = can_manage();
    let ctx = TreeCtx {
        ft: ft.id,
        editable: Signal::derive(can_manage),
        version: RwSignal::new(0),
        collapsed: RwSignal::new(HashSet::new()),
        active: RwSignal::new(None),
        opener: StoredValue::new_local(None),
        filter: RwSignal::new(String::new()),
        all: RwSignal::new(Vec::new()),
    };
    let tree = LocalResource::new(move || {
        ctx.version.get();
        async move { api::tree(ctx.ft).await }
    });
    // The last tree that arrived; it stays while a newer one is on its way.
    let nodes = RwSignal::new(None::<Vec<TreeNode>>);
    Effect::new(move |_| {
        if let Some(Ok(new)) = tree.get() {
            let mut out = Vec::new();
            flatten(&new, &[], &[], &mut out);
            // A big tree starts folded up, as an overview.
            if nodes.with_untracked(Option::is_none) && out.len() > PAGE {
                let parents = out.iter().filter_map(|(_, _, ids)| ids.iter().rev().nth(1));
                ctx.collapsed.set(parents.copied().collect());
            }
            ctx.all.set(out);
            nodes.set(Some(new));
            if ctx.active.with_untracked(Option::is_none) {
                if let Some(b) = ctx.opener.try_update_value(Option::take).flatten() {
                    request_animation_frame(move || keep_focus(b));
                }
            }
        }
    });
    let limit = RwSignal::new(PAGE);
    let shown = Memo::new(move |_| {
        let q = ctx.filter.with(|f| f.trim().to_lowercase());
        let mut out = Vec::new();
        nodes.with(|n| {
            if let Some(n) = n {
                ctx.collapsed.with(|c| lines(n, 0, &q, c, &mut out));
            }
        });
        out
    });
    let by_id = Memo::new(move |_| {
        shown.with(|v| {
            v.iter()
                .map(|l| (l.id, l.clone()))
                .collect::<HashMap<_, _>>()
        })
    });
    let state = Memo::new(
        move |_| match (tree.get(), nodes.with(|n| n.as_ref().map(Vec::len))) {
            (Some(Err(e)), _) => Loaded::Failed(e.to_string()),
            (_, None) => Loaded::No,
            (_, Some(0)) => Loaded::Empty,
            _ => Loaded::Yes,
        },
    );
    let new_root = RwSignal::new(String::new());
    let add_root = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let v = new_root.get_untracked();
        spawn_local(async move {
            match api::create_value(ctx.ft, None, &v).await {
                Ok(_) => {
                    clear_sent(new_root, &v);
                    ctx.version.update(|x| *x += 1);
                }
                Err(e) => notice.err(e),
            }
        });
    };
    view! {
        <div class="card">
            <div class="row">
                <form class="row grow" on:submit=add_root hidden=move || !can_manage()>
                    <input aria-label="新增最上層的值" placeholder="新增最上層的值…" required prop:value=move || new_root.get() on:input=move |ev| new_root.set(event_target_value(&ev))/>
                    <button class="btn" type="submit">"新增"</button>
                </form>
                <input type="search" aria-label="篩選標籤值" placeholder="篩選（含別名）" prop:value=move || ctx.filter.get() on:input=move |ev| { ctx.filter.set(event_target_value(&ev)); limit.set(PAGE); }/>
            </div>
            {move || can_manage().then(|| view! {
                <p class="hint small">"數字：直接套用的項目數 · 含子分類的項目數。灰色＝沒有任何項目使用，可以考慮清理。"</p>
            })}
            {move || match state.get() {
                Loaded::No => view! { <p class="hint">"載入中…"</p> }.into_any(),
                Loaded::Failed(e) => view! { <p class="error">{e}</p> }.into_any(),
                Loaded::Empty => view! { <p class="hint">"這個欄位還沒有值。"</p> }.into_any(),
                Loaded::Yes => view! {
                    <ul class="tree" tabindex="-1">
                        // By id: a line that changes keeps its open form.
                        <For each=move || shown.with(|v| v.iter().take(limit.get()).cloned().collect::<Vec<_>>()) key=|l| l.id let(l)>
                            <TreeLine l=Memo::new(move |_| by_id.with(|m| m.get(&l.id).cloned()).unwrap_or_else(|| l.clone())) ctx=ctx/>
                        </For>
                    </ul>
                    {move || {
                        let rest = shown.with(Vec::len).saturating_sub(limit.get());
                        (rest > 0).then(|| view! {
                            <p class="center"><button class="btn" on:click=move |_| limit.update(|n| *n += PAGE)>
                                {format!("顯示更多（還有 {rest} 個）")}
                            </button></p>
                        })
                    }}
                    {move || shown.with(Vec::is_empty).then(|| view! { <p class="hint">"沒有符合的值"</p> })}
                }.into_any(),
            }}
        </div>
    }
}

/// What there is to show; compared, so that a reload keeps the list in place.
#[derive(Clone, PartialEq)]
enum Loaded {
    No,
    Failed(String),
    Empty,
    Yes,
}

#[component]
fn TreeLine(l: Memo<Line>, ctx: TreeCtx) -> impl IntoView {
    let id = l.with_untracked(|l| l.id);
    let has_kids = move || l.with(|l| l.has_kids);
    let open = move || {
        !ctx.collapsed.with(|c| c.contains(&id)) || ctx.filter.with(|f| !f.trim().is_empty())
    };
    let act = move |a: Act, ev: leptos::ev::MouseEvent| {
        ctx.opener.set_value(Some(event_target(&ev)));
        ctx.active.update(|cur| {
            *cur = if *cur == Some((id, a)) {
                None
            } else {
                Some((id, a))
            }
        });
    };
    let button = move |a: Act, what: &'static str, icon: &'static str| {
        view! {
            <button class="icon-btn" title=what aria-label=move || l.with(|l| format!("{what}：{}", l.value))
                on:click=move |ev| act(a, ev)>{icon}</button>
        }
    };
    let alias_note = move || {
        l.with(|l| (!l.aliases.is_empty()).then(|| format!("別名：{}", l.aliases.join("、"))))
    };
    view! {
        <li style:--depth=move || l.with(|l| l.depth.to_string())>
            <div class="tree-row" class:unused=move || l.with(|l| l.used.is_some_and(|(_, below)| below == 0))>
                <button class="twisty" disabled=move || !has_kids()
                    aria-label=move || if open() { "收合" } else { "展開" }
                    on:click=move |_| ctx.collapsed.update(|c| if !c.remove(&id) { c.insert(id); })>
                    {move || if !has_kids() { "·" } else if open() { "▾" } else { "▸" }}
                </button>
                <span class="tree-label" title=move || alias_note().unwrap_or_default()>{move || l.with(|l| l.value.clone())}</span>
                {move || l.with(|l| (!l.aliases.is_empty()).then(|| view! { <span class="badge">{format!("別名 {}", l.aliases.len())}</span> }))}
                {move || l.with(|l| l.used).map(|(direct, below)| view! { <span class="count" title="直接 · 含子分類">{format!("{direct} · {below}")}</span> })}
                <span class="spacer"></span>
                <span class="tree-actions" hidden=move || !ctx.editable.get()>
                    {button(Act::AddChild, "新增子值", "＋")}
                    {button(Act::Rename, "重新命名", "✏️")}
                    {button(Act::Aliases, "別名", "≈")}
                    {button(Act::Move, "移動到…", "↕")}
                    {button(Act::Merge, "合併到…", "⇢")}
                    {button(Act::Delete, "刪除", "🗑")}
                </span>
            </div>
            {move || ctx.active.get().filter(|(a, _)| *a == id).map(|(_, a)| view! { <NodeAction id=id value=l.with_untracked(|l| l.value.clone()) act=a ctx=ctx/> })}
        </li>
    }
}

#[component]
fn NodeAction(id: i64, value: String, act: Act, ctx: TreeCtx) -> impl IntoView {
    let notice = notice();
    let text = RwSignal::new(if act == Act::Rename {
        value.clone()
    } else {
        String::new()
    });
    let target = RwSignal::new(String::new());
    let form = NodeRef::<leptos::html::Form>::new();
    form.on_load(|f| focus_first(&f));
    let refocus = move || {
        if let Some(f) = form.try_get_untracked().flatten() {
            focus_first(&f);
        }
    };
    let done = move |msg: &'static str, sent: &str| {
        notice.ok(msg);
        if act == Act::AddChild {
            clear_sent(text, sent);
            refocus();
        } else if ctx.active.try_get_untracked().flatten() == Some((id, act)) {
            // Otherwise another form is open by now.
            ctx.close();
        }
        ctx.version.update(|v| *v += 1);
    };
    // Targets exclude the node itself and its descendants.
    let targets = move || {
        ctx.all.with(|all| {
            all.iter()
                .filter(|(_, _, chain)| !chain.contains(&id))
                .map(|(i, l, _)| (*i, l.clone()))
                .collect::<Vec<_>>()
        })
    };
    let aliases = LocalResource::new(move || async move {
        if act == Act::Aliases {
            api::aliases(id).await
        } else {
            Ok(Vec::new())
        }
    });
    let dry = LocalResource::new(move || async move {
        if act == Act::Delete {
            api::value_dry_run(id).await.map(Some)
        } else {
            Ok(None)
        }
    });

    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let (t, tgt) = (text.get_untracked(), target.get_untracked());
        spawn_local(async move {
            let r = match act {
                Act::Rename => api::rename_value(id, &t).await.map(|_| "已重新命名"),
                Act::AddChild => api::create_value(ctx.ft, Some(id), &t).await.map(|_| {
                    ctx.collapsed.update(|c| {
                        c.remove(&id);
                    });
                    "已新增子值"
                }),
                Act::Move => api::move_value(id, tgt.parse().ok())
                    .await
                    .map(|_| "已移動"),
                Act::Merge => match tgt.parse() {
                    Ok(t) => api::merge_value(id, t)
                        .await
                        .map(|_| "已合併；原名稱已成為別名"),
                    Err(_) => return,
                },
                Act::Aliases => match api::add_alias(id, &t).await {
                    Ok(_) => {
                        clear_sent(text, &t);
                        refocus();
                        aliases.refetch();
                        ctx.version.update(|v| *v += 1);
                        return;
                    }
                    Err(e) => Err(e),
                },
                Act::Delete => api::delete_value(id).await.map(|_| "已刪除"),
            };
            match r {
                Ok(msg) => done(msg, &t),
                Err(e) => notice.err(e),
            }
        });
    };

    let body = match act {
        Act::Rename | Act::AddChild => view! {
            <input required placeholder=if act == Act::Rename { "新名稱" } else { "子值名稱" }
                prop:value=move || text.get() on:input=move |ev| text.set(event_target_value(&ev))/>
            <button class="btn primary" type="submit">"確定"</button>
        }
        .into_any(),
        Act::Move | Act::Merge => view! {
            <select required aria-label="目標" on:change=move |ev| target.set(event_target_value(&ev))>
                <option value="">{if act == Act::Move { "— 選擇新位置 —" } else { "— 合併到 —" }}</option>
                {(act == Act::Move).then(|| view! { <option value="root">"（最上層）"</option> })}
                // Keyed: otherwise the chosen option may turn into another value's.
                <For each=targets key=|t| t.clone() let((i, l))>
                    <option value=i.to_string()>{l}</option>
                </For>
            </select>
            <button class="btn primary" type="submit">{if act == Act::Move { "移動" } else { "合併" }}</button>
            {(act == Act::Merge).then(|| view! { <p class="hint small">"所有使用「"{value.clone()}"」的項目會改用目標值，原名稱自動成為別名。只能合併沒有子值的值。"</p> })}
        }
        .into_any(),
        Act::Aliases => view! {
            <div class="chips">
                {move || {
                    let list = match aliases.get() {
                        None => return view! { <span class="hint">"載入中…"</span> }.into_any(),
                        Some(Err(e)) => return view! { <span class="error">{e.to_string()}</span> }.into_any(),
                        Some(Ok(list)) => list,
                    };
                    list.into_iter().map(|a| {
                        let aid = a.id;
                        let label = format!("移除別名 {}", a.alias);
                        view! { <span class="chip"><span class="chip-value">{a.alias}</span>
                            <button class="chip-x" type="button" title="移除別名" aria-label=label on:click=move |_| spawn_local(async move {
                                match api::delete_alias(id, aid).await {
                                    Ok(()) => { refocus(); aliases.refetch(); ctx.version.update(|v| *v += 1); }
                                    Err(e) => notice.err(e),
                                }
                            })>"×"</button></span> }
                    }).collect_view().into_any()
                }}
            </div>
            <input aria-label="新增別名" placeholder="新增別名（同義詞、外文名…）" prop:value=move || text.get() on:input=move |ev| text.set(event_target_value(&ev))/>
            <button class="btn" type="submit">"加入"</button>
        }
        .into_any(),
        Act::Delete => view! {
            {move || match dry.get() {
                None => view! { <p class="hint">"載入中…"</p> }.into_any(),
                Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
                Some(Ok(d)) => view! {
                    {d.map(|d| view! { <p>{format!("將刪除 {} 個值（含子值），並從 {} 個項目移除。{}無法復原。", d.values, d.files, rules_too(d.rules))}</p> })}
                    <button class="btn danger" type="submit">"確定刪除"</button>
                }.into_any(),
            }}
        }
        .into_any(),
    };
    view! {
        <form class="node-action" node_ref=form on:submit=submit>
            {body}
            <button class="btn ghost" type="button" on:click=move |_| ctx.close()>{if act == Act::AddChild { "關閉" } else { "取消" }}</button>
        </form>
    }
}
