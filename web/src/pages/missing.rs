//! Items the last scan could not find (§5.8): see what would be lost, relink
//! them to where they moved, or forget them.

use crate::api;
use crate::app::notice;
use crate::components::ChipList;
use crate::latest::latest;
use crate::util::browse_href;
use filetag_shared::paths::parent_dir;
use filetag_shared::{ForgetRequest, MissingItem};
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::use_query_map;

#[component]
pub fn MissingPage() -> impl IntoView {
    let query = use_query_map();
    let notice = notice();
    let sid = Memo::new(move |_| {
        query
            .with(|q| q.get("s").and_then(|s| s.parse::<i64>().ok()))
            .unwrap_or_default()
    });
    let version = RwSignal::new(0u32);
    let list = latest(
        move || sid.get(),
        version,
        |s| async move { api::missing(s).await },
    );
    let items = Memo::new(move |_| match list.get() {
        Some(Ok(m)) => m.items,
        _ => Vec::new(),
    });
    // Unknown while loading, and after an error.
    let may = Memo::new(move |_| list.get()?.ok().map(|m| m.can_manage));
    let can_manage = Memo::new(move |_| may.get() == Some(true));
    let bump = move || version.update(|v| *v += 1);
    let forget_unused = move |_| {
        let unused = ForgetRequest {
            all_unused: true,
            ..Default::default()
        };
        spawn_local(async move {
            match api::forget(sid.get_untracked(), &unused).await {
                Ok(r) => {
                    notice.ok(format!("已清除 {} 筆沒有標籤的紀錄", r.count));
                    bump();
                }
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <div class="page wide">
            <div class="row">
                <h2 class="grow">"遺失的項目"</h2>
                <a class="btn ghost" href=move || browse_href(sid.get(), "")>"← 回到瀏覽"</a>
            </div>
            <p class="hint">"上次掃描時找不到這些檔案或資料夾（可能被搬移、改名或刪除）。它們的標籤、封面與權限都還保留著，但在對應之前不會用在新位置。"
                {move || may.get().map(|may| if may {
                    "如果只是搬家，按「對應」把它們接到新位置；確定不要了再清除。"
                } else {
                    "要對應到新位置或清除，請聯絡管理員。"
                })}
            </p>
            {move || match list.get() {
                None => view! { <p class="hint">"載入中…"</p> }.into_any(),
                Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
                Some(Ok(m)) if m.total == 0 => view! { <div class="empty"><p>"✓ 沒有遺失的項目"</p></div> }.into_any(),
                Some(Ok(m)) => {
                    let truncated = m.total as usize > m.items.len();
                    let unused = m.items.iter().filter(|i| i.tags.is_empty() && i.permissions == 0 && i.file.thumbnail_path.is_none() && !i.only_below).count();
                    view! {
                        <div class="row">
                            <span class="muted">{format!("共 {} 項{}", m.total, if truncated { format!("（顯示前 {} 項）", m.items.len()) } else { String::new() })}</span>
                            <span class="spacer"></span>
                            {(m.can_manage && (unused > 0 || truncated)).then(|| view! {
                                <button class="btn" on:click=forget_unused title="只清除沒有標籤、封面或權限的紀錄">"清除所有沒有標籤的紀錄"</button>
                            })}
                        </div>
                    }.into_any()
                }
            }}
            <Show when=move || !items.with(Vec::is_empty)>
                <table class="table">
                    <thead><tr><th>"項目"</th><th>"保留的資料"</th>{move || can_manage.get().then(|| view! { <th>"處理"</th> })}</tr></thead>
                    <tbody>
                        // The other rows stay, with what is being typed in them.
                        <For each=move || items.get() key=|i| (i.file.id, i.file.path.clone()) let(it)>
                            <MissingRow it=it sid=sid.get_untracked() can_manage on_change=Callback::new(move |_| bump())/>
                        </For>
                    </tbody>
                </table>
            </Show>
        </div>
    }
}

#[component]
fn MissingRow(
    it: MissingItem,
    sid: i64,
    can_manage: Memo<bool>,
    on_change: Callback<()>,
) -> impl IntoView {
    let notice = notice();
    let id = it.file.id;
    let target = RwSignal::new(it.candidate.clone().unwrap_or_default());
    let editing = RwSignal::new(it.candidate.is_none());
    let relink = move |_| {
        let t = target.get_untracked();
        // A name may begin or end with a space, so the path goes as it is.
        if t.trim().is_empty() {
            return;
        }
        spawn_local(async move {
            match api::relink(id, &t).await {
                Ok(r) => {
                    notice.ok(format!("已對應到 {t}（{} 筆紀錄）", r.count));
                    on_change.try_run(());
                }
                Err(e) if e.status == 404 => notice.err("找不到新位置，請確認路徑"),
                Err(e) => notice.err(e),
            }
        })
    };
    // What to confirm before the item is cleared.
    let asking = RwSignal::new(None::<String>);
    // A folder goes with what is missing in it.
    let is_dir = it.file.is_dir;
    let request = move |dry_run| ForgetRequest {
        ids: vec![id],
        below: is_dir,
        dry_run,
        ..Default::default()
    };
    let forget = move || {
        spawn_local(async move {
            match api::forget(sid, &request(false)).await {
                Ok(r) => {
                    if r.count > 1 {
                        notice.ok(format!("已清除 {} 筆紀錄", r.count));
                    }
                    on_change.try_run(());
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let own_data = !it.tags.is_empty() || it.permissions > 0 || it.file.thumbnail_path.is_some();
    let kept = {
        let mut parts = Vec::new();
        if it.file.thumbnail_path.is_some() {
            parts.push("封面".to_string());
        }
        if it.only_below {
            parts.push("裡面的項目有標籤、封面或權限".to_string());
        }
        parts.join("、")
    };
    let rules = it.permissions;
    let has_data = own_data || it.only_below;
    let clear = move |_| {
        let all_of_it = "保留的資料會一併刪除，無法復原。".to_string();
        if !is_dir {
            return if has_data {
                asking.set(Some(all_of_it))
            } else {
                forget()
            };
        }
        spawn_local(async move {
            match api::forget(sid, &request(true)).await {
                Ok(r) if r.count > 1 => {
                    let inside = r.count - 1;
                    asking.try_set(Some(format!(
                        "裡面的 {inside} 項紀錄會一起清除，標籤、封面與權限也會刪除，無法復原。"
                    )));
                }
                Ok(_) if own_data => {
                    asking.try_set(Some(all_of_it));
                }
                Ok(_) => forget(),
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <tr>
            <td class="path">
                <span>{if it.file.is_dir { "📁 " } else { "📄 " }}{it.file.path.clone()}</span>
                <br/><a class="small" href=browse_href(sid, &parent_dir(&it.file.path))>"開啟原本的上層資料夾"</a>
            </td>
            <td>
                <ChipList chips=it.tags.clone() compact=true/>
                {(rules > 0).then(|| view! {
                    <span class="badge warn" title="新位置目前不受這些規則限制；按「對應」後才會移過去">{format!("{rules} 條權限，尚未用在新位置")}</span>
                })}
                {(!kept.is_empty()).then(|| view! { <span class="muted small">" "{kept.clone()}</span> })}
                {(!has_data).then(|| view! { <span class="muted small">"（沒有標籤）"</span> })}
            </td>
            {move || can_manage.get().then(|| view! {
            <td class="actions">
                {move || if editing.get() {
                    view! {
                        <span class="row">
                            <input aria-label="新路徑" placeholder="新路徑，例如 Projects/GameB/" prop:value=move || target.get() on:input=move |ev| target.set(event_target_value(&ev))/>
                            <button class="btn small primary" on:click=relink>"對應"</button>
                        </span>
                    }.into_any()
                } else {
                    view! {
                        <span class="row">
                            <span class="small">"可能搬到 "<b>{move || target.get()}</b></span>
                            <button class="btn small primary" on:click=relink>"對應"</button>
                            <button class="btn small ghost" on:click=move |_| editing.set(true)>"其他位置…"</button>
                        </span>
                    }.into_any()
                }}
                {move || if let Some(question) = asking.get() {
                    view! {
                        <span class="row">
                            <span class="small">{question}</span>
                            <button class="btn small danger" on:click=move |_| forget()>"確定清除"</button>
                            <button class="btn small ghost" on:click=move |_| asking.set(None)>"取消"</button>
                        </span>
                    }.into_any()
                } else {
                    view! {
                        <button class="btn small danger" title=if is_dir { "刪除這個資料夾與裡面項目的紀錄和標籤" } else { "刪除這筆紀錄與它的標籤" }
                            on:click=clear>"清除"</button>
                    }.into_any()
                }}
            </td>
            })}
        </tr>
    }
}
