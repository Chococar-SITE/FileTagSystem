//! System administration (§6.3, §7.5, §8.8): users, groups, permissions and
//! the audit log. Visible to system admins; the server enforces it anyway.

use crate::api;
use crate::app::{notice, Session};
use crate::components::{ScanControl, StorageSelect};
use crate::focus::{focus_in, when_gone};
use crate::latest::latest;
use crate::pages::admin_passkey::AdminPasskeysCard;
use crate::pages::database::DatabaseTab;
use crate::pages::rules::describe;
use crate::util::clear_sent;
use filetag_shared::perm::{Group, PermSet, PrincipalType, ResourceType};
use filetag_shared::{
    AdminProof, AuditEntry, CreateUserRequest, GrantRequest, ScanSettings, SmbSettings, Storage,
    StorageImpact, StorageInput, UpdateUserRequest, User,
};
use leptos::ev::{MouseEvent, SubmitEvent};
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::use_query_map;
use serde_json::Value;
use wasm_bindgen::JsCast;

const ACTIONS: [(&str, &str, &str); 6] = [
    ("read", "讀取", "瀏覽、搜尋、預覽、下載"),
    ("write_meta", "編輯標籤", "貼標籤、設定封面"),
    ("write_file", "修改檔案", "保留給未來的檔案操作"),
    (
        "transcode",
        "影片轉檔",
        "瀏覽器無法播放的影片，由伺服器的 GPU 轉檔播放（另需讀取）",
    ),
    ("manage", "管理", "掃描、新增儲存空間、編輯分類詞庫"),
    ("admin", "管理員", "以上全部，並可授予權限"),
];

fn get(s: &PermSet, key: &str) -> bool {
    match key {
        "read" => s.read,
        "write_meta" => s.write_meta,
        "write_file" => s.write_file,
        "transcode" => s.transcode,
        "manage" => s.manage,
        _ => s.admin,
    }
}

fn set(s: &mut PermSet, key: &str, v: bool) {
    match key {
        "read" => s.read = v,
        "write_meta" => s.write_meta = v,
        "write_file" => s.write_file = v,
        "transcode" => s.transcode = v,
        "manage" => s.manage = v,
        _ => s.admin = v,
    }
}

fn action_badges(s: PermSet, deny: bool) -> impl IntoView {
    ACTIONS
        .iter()
        .filter(|(k, _, _)| get(&s, k))
        .map(|(_, label, _)| view! { <span class="badge" class:deny=deny class:on=!deny>{*label}</span> })
        .collect_view()
}

#[component]
pub fn AdminPage() -> impl IntoView {
    let session = expect_context::<Session>();
    let query = use_query_map();
    let tab = Memo::new(move |_| query.with(|q| q.get("tab").unwrap_or_else(|| "users".into())));
    let notice = notice();
    // Shared lists, refetched after any change. An empty one must not claim
    // that there are none when they could not be read.
    let version = RwSignal::new(0u32);
    let users = LocalResource::new(move || {
        version.get();
        async move {
            api::users()
                .await
                .map_err(|e| notice.err(e))
                .unwrap_or_default()
        }
    });
    let groups = LocalResource::new(move || {
        version.get();
        async move {
            api::groups()
                .await
                .map_err(|e| notice.err(e))
                .unwrap_or_default()
        }
    });
    let ctx = AdminCtx {
        version,
        users,
        groups,
    };
    let link = move |key: &'static str, label: &'static str| {
        let current = move || tab.get() == key;
        // Not `<A>`, to which all of them are the current page.
        view! { <a href=format!("/admin?tab={key}") class="tab" class:active=current
        aria-current=move || current().then_some("page")>{label}</a> }
    };
    // On a phone the tabs scroll sideways: bring the open one into view, once it
    // is marked. Not `scrollIntoView`, which may move the page as well.
    let tabs = NodeRef::<leptos::html::Nav>::new();
    Effect::new(move |_| {
        tab.track();
        let Some(nav) = tabs.get() else { return };
        request_animation_frame(move || {
            if let Ok(Some(open)) = nav.query_selector(".active") {
                let open: web_sys::HtmlElement = open.unchecked_into();
                let room = nav.client_width() - open.offset_width();
                nav.set_scroll_left(open.offset_left() - nav.offset_left() - room / 2);
            }
        });
    });
    view! {
        <Show when=move || session.is_admin.get() fallback=|| view! { <p class="center muted pad">"需要系統管理員權限。"</p> }>
            <div class="page wide">
                <nav class="tabs" aria-label="管理" node_ref=tabs>
                    {link("storages", "儲存空間")}
                    {link("users", "使用者")}
                    {link("groups", "群組")}
                    {link("perms", "權限")}
                    {link("audit", "稽核紀錄")}
                    {link("database", "資料庫")}
                </nav>
                {move || match tab.get().as_str() {
                    "groups" => view! { <GroupsTab ctx=ctx/> }.into_any(),
                    "perms" => view! { <PermsTab ctx=ctx/> }.into_any(),
                    "audit" => view! { <AuditTab ctx=ctx/> }.into_any(),
                    "storages" => view! { <StoragesTab/> }.into_any(),
                    "database" => view! { <DatabaseTab/> }.into_any(),
                    _ => view! { <UsersTab ctx=ctx/> }.into_any(),
                }}
            </div>
        </Show>
    }
}

#[derive(Clone, Copy)]
struct AdminCtx {
    version: RwSignal<u32>,
    users: LocalResource<Vec<User>>,
    groups: LocalResource<Vec<Group>>,
}

impl AdminCtx {
    fn bump(&self) {
        self.version.update(|v| *v += 1);
    }
    fn users(&self) -> Vec<User> {
        self.users.get().unwrap_or_default()
    }
    fn groups(&self) -> Vec<Group> {
        self.groups.get().unwrap_or_default()
    }
}

// ── users ────────────────────────────────────────────────────────────────────

#[component]
fn UsersTab(ctx: AdminCtx) -> impl IntoView {
    let notice = notice();
    let session = expect_context::<Session>();
    let username = RwSignal::new(String::new());
    let email = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let create = move |ev: SubmitEvent| {
        ev.prevent_default();
        let req = CreateUserRequest {
            username: username.get_untracked(),
            email: email.get_untracked(),
            password: password.get_untracked(),
        };
        spawn_local(async move {
            match api::create_user(&req).await {
                Ok(_) => {
                    notice.ok(format!("已建立 {}", req.username));
                    clear_sent(username, &req.username);
                    clear_sent(email, &req.email);
                    clear_sent(password, &req.password);
                    ctx.bump();
                }
                Err(e) => notice.err(e),
            }
        });
    };
    let me = move || session.user.get().map(|u| u.id).unwrap_or_default();
    view! {
        <form class="card row" on:submit=create>
            <b>"新增使用者"</b>
            <input placeholder="帳號" autocapitalize="none" spellcheck="false" required prop:value=move || username.get() on:input=move |ev| username.set(event_target_value(&ev))/>
            <input placeholder="Email（可留空）" type="email" prop:value=move || email.get() on:input=move |ev| email.set(event_target_value(&ev))/>
            <input placeholder="初始密碼（≥ 8 字元）" type="password" autocomplete="new-password" required minlength="8"
                prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev))/>
            <button class="btn primary" type="submit">"建立"</button>
        </form>
        <p class="hint">"新使用者預設沒有任何權限；請到「權限」分頁授予，或加入已有權限的群組。"</p>
        <table class="table">
            <thead><tr><th>"帳號"</th><th>"Email"</th><th>"狀態"</th><th></th></tr></thead>
            <tbody>
                // A row whose user did not change stays, with what is being typed in it.
                <For each=move || ctx.users() key=|u| (u.id, u.username.clone(), u.email.clone(), u.is_active) let(u)>
                    <UserRow is_me=me() == u.id u=u ctx=ctx/>
                </For>
            </tbody>
        </table>
        <AdminPasskeysCard version=ctx.version/>
    }
}

/// What is being asked in a user's row, in place of its buttons.
#[derive(Clone, Copy, PartialEq)]
enum Ask {
    Password,
    Reset2fa,
    Delete,
}

#[component]
fn UserRow(u: User, ctx: AdminCtx, is_me: bool) -> impl IntoView {
    let notice = notice();
    let asking = RwSignal::new(None::<Ask>);
    let pw = RwSignal::new(String::new());
    let id = u.id;
    // Each question takes the button pressed away, and so does its end. Of the
    // answers "no" gets the focus: a key held down must not delete anyone.
    let cell = NodeRef::<leptos::html::Td>::new();
    Effect::new(move |before: Option<Option<Ask>>| {
        let now = asking.get();
        let css = match (now, before.flatten()) {
            (Some(Ask::Password), _) => "input",
            (Some(_), _) => ".ghost",
            (None, Some(Ask::Password)) => "button",
            (None, Some(Ask::Reset2fa)) => "button:nth-of-type(2)",
            (None, Some(Ask::Delete)) => ".danger",
            (None, None) => return now,
        };
        request_animation_frame(move || {
            if let Some(cell) = cell.try_get_untracked().flatten() {
                focus_in(&cell, css);
            }
        });
        now
    });
    // Unless something else is being asked by now.
    let answered = move |ask: Ask| {
        if asking.try_get_untracked().flatten() == Some(ask) {
            asking.set(None);
        }
    };
    let active = u.is_active;
    let toggle = move |_| {
        spawn_local(async move {
            match api::update_user(
                id,
                &UpdateUserRequest {
                    is_active: Some(!active),
                    ..Default::default()
                },
            )
            .await
            {
                Ok(()) => ctx.bump(),
                Err(e) => notice.err(e),
            }
        })
    };
    let reset = move |ev: SubmitEvent| {
        ev.prevent_default();
        let p = pw.get_untracked();
        spawn_local(async move {
            match api::update_user(
                id,
                &UpdateUserRequest {
                    password: Some(p.clone()),
                    ..Default::default()
                },
            )
            .await
            {
                Ok(()) => {
                    notice.ok("已重設密碼並移除 Passkey，該使用者的登入已全部登出");
                    clear_sent(pw, &p);
                    // Otherwise the next one is being typed.
                    if pw.try_with_untracked(String::is_empty) == Some(true) {
                        answered(Ask::Password);
                    }
                    ctx.bump();
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let reset_2fa = move |_| {
        spawn_local(async move {
            let req = UpdateUserRequest {
                reset_2fa: true,
                ..Default::default()
            };
            match api::update_user(id, &req).await {
                Ok(()) => {
                    notice.ok("已移除該使用者的兩步驟驗證與 Passkey，並登出所有裝置");
                    answered(Ask::Reset2fa);
                    ctx.bump();
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let delete = move |ev: MouseEvent| {
        // On to the user below, or above.
        if let Some(row) = cell.get_untracked().and_then(|c| c.parent_element()) {
            let next = row.next_element_sibling();
            if let Some(next) = next.or_else(|| row.previous_element_sibling()) {
                when_gone(&ev, move || focus_in(&next, ".actions :is(input, button)"));
            }
        }
        spawn_local(async move {
            match api::delete_user(id).await {
                Ok(()) => ctx.bump(),
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <tr class:inactive=!active>
            <td><b>{u.username.clone()}</b>{is_me.then_some(" （你）")}</td>
            <td class="muted">{u.email.clone()}</td>
            <td>{if active { view! { <span class="badge on">"啟用"</span> } } else { view! { <span class="badge deny">"停用"</span> } }}</td>
            <td class="actions" node_ref=cell>
                {move || match asking.get() {
                    Some(Ask::Password) => view! {
                        <form class="row" on:submit=reset>
                            "Passkey 會一併移除。"
                            <input type="password" placeholder="新密碼" autocomplete="new-password" required minlength="8"
                                prop:value=move || pw.get() on:input=move |ev| pw.set(event_target_value(&ev))/>
                            <button class="btn small primary" type="submit">"確定"</button>
                            <button class="btn small ghost" type="button" on:click=move |_| asking.set(None)>"取消"</button>
                        </form>
                    }.into_any(),
                    Some(Ask::Reset2fa) => view! {
                        <span class="row">"用於對方遺失手機與備用碼時；Passkey 也會移除，之後只需密碼即可登入。"
                            <button class="btn small danger" on:click=reset_2fa>"確定移除"</button>
                            <button class="btn small ghost" on:click=move |_| asking.set(None)>"取消"</button></span>
                    }.into_any(),
                    Some(Ask::Delete) => view! {
                        <span class="row">"刪除後無法復原，其權限也一併移除。"
                            <button class="btn small danger" on:click=delete>"確定刪除"</button>
                            <button class="btn small ghost" on:click=move |_| asking.set(None)>"取消"</button></span>
                    }.into_any(),
                    None => view! {
                        <button class="btn small" on:click=move |_| asking.set(Some(Ask::Password))>"重設密碼"</button>
                        <button class="btn small" disabled=is_me on:click=move |_| asking.set(Some(Ask::Reset2fa))>"重設兩步驟驗證"</button>
                        <button class="btn small" disabled=is_me on:click=toggle>{if active { "停用" } else { "啟用" }}</button>
                        <button class="btn small danger" disabled=is_me on:click=move |_| asking.set(Some(Ask::Delete))>"刪除"</button>
                    }.into_any(),
                }}
            </td>
        </tr>
    }
}

// ── groups ───────────────────────────────────────────────────────────────────

#[component]
fn GroupsTab(ctx: AdminCtx) -> impl IntoView {
    let notice = notice();
    let name = RwSignal::new(String::new());
    let selected = RwSignal::new(None::<i64>);
    let create = move |ev: SubmitEvent| {
        ev.prevent_default();
        let n = name.get_untracked();
        let shown = selected.get_untracked();
        spawn_local(async move {
            match api::create_group(&n).await {
                Ok(r) => {
                    clear_sent(name, &n);
                    ctx.bump();
                    // Otherwise another one has been chosen by now.
                    if selected.try_get_untracked() == Some(shown) {
                        selected.set(Some(r.id));
                    }
                }
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <div class="split">
            <div class="card">
                <form class="row" on:submit=create>
                    <input placeholder="新群組名稱" required prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev))/>
                    <button class="btn" type="submit">"新增"</button>
                </form>
                <ul class="field-list">
                    {move || ctx.groups().into_iter().map(|g| view! {
                        <li><button class="field-item" class:active=move || selected.get() == Some(g.id) on:click=move |_| selected.set(Some(g.id))>{g.name.clone()}</button></li>
                    }).collect_view()}
                </ul>
                {move || ctx.groups().is_empty().then(|| view! { <p class="hint">"群組讓多個使用者共用同一組權限，例如「編輯」「訪客」。"</p> })}
            </div>
            {move || selected.get().and_then(|id| ctx.groups().into_iter().find(|g| g.id == id)).map(|g| view! {
                <GroupDetail g=g ctx=ctx on_deleted=Callback::new(move |_| selected.set(None))/>
            })}
        </div>
    }
}

#[component]
fn GroupDetail(g: Group, ctx: AdminCtx, on_deleted: Callback<()>) -> impl IntoView {
    let notice = notice();
    let gid = g.id;
    let local = RwSignal::new(0u32);
    let members = LocalResource::new(move || {
        local.get();
        async move { api::group_members(gid).await }
    });
    let others = move || {
        let members = members.get().and_then(Result::ok).unwrap_or_default();
        let mut users = ctx.users();
        users.retain(|u| members.iter().all(|m| m.id != u.id));
        users
    };
    let pick = RwSignal::new(String::new());
    let confirm = RwSignal::new(false);
    let add = move |ev: SubmitEvent| {
        ev.prevent_default();
        let Ok(uid) = pick.get_untracked().parse::<i64>() else {
            return;
        };
        spawn_local(async move {
            match api::add_member(gid, uid).await {
                Ok(()) => {
                    clear_sent(pick, &uid.to_string());
                    local.update(|v| *v += 1);
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let remove = move |uid: i64| {
        spawn_local(async move {
            match api::remove_member(gid, uid).await {
                Ok(()) => local.update(|v| *v += 1),
                Err(e) => notice.err(e),
            }
        })
    };
    let delete = move |_| {
        spawn_local(async move {
            match api::delete_group(gid).await {
                Ok(()) => {
                    ctx.bump();
                    on_deleted.try_run(());
                }
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <div class="card stack grow">
            <div class="row"><h2 class="grow">{g.name.clone()}</h2>
                {move || if confirm.get() {
                    view! { <span class="row">"刪除群組會一併移除它的權限。"
                        <button class="btn small danger" on:click=delete>"確定刪除"</button>
                        <button class="btn small ghost" on:click=move |_| confirm.set(false)>"取消"</button></span> }.into_any()
                } else {
                    view! { <button class="btn small danger" on:click=move |_| confirm.set(true)>"刪除群組"</button> }.into_any()
                }}
            </div>
            <h3>"成員"</h3>
            <div class="chips">
                {move || {
                    let ms = match members.get() {
                        None => return view! { <span class="hint">"載入中…"</span> }.into_any(),
                        Some(Err(e)) => return view! { <span class="error">{e.to_string()}</span> }.into_any(),
                        Some(Ok(ms)) if ms.is_empty() => return view! { <span class="hint">"尚無成員"</span> }.into_any(),
                        Some(Ok(ms)) => ms,
                    };
                    ms.into_iter().map(|u| {
                        let uid = u.id;
                        let label = format!("將 {} 移出群組", u.username);
                        view! { <span class="chip"><span class="chip-value">{u.username}</span>
                            <button class="chip-x" title="移出群組" aria-label=label on:click=move |_| remove(uid)>"×"</button></span> }
                    }).collect_view().into_any()
                }}
            </div>
            <form class="row" on:submit=add>
                <select required aria-label="使用者" on:change=move |ev| pick.set(event_target_value(&ev)) prop:value=move || pick.get()>
                    <option value="">"— 加入使用者 —"</option>
                    // Keyed: otherwise the chosen option may turn into another user's.
                    <For each=others key=|u| u.id let(u)>
                        <option value=u.id.to_string()>{u.username}</option>
                    </For>
                </select>
                <button class="btn" type="submit">"加入"</button>
            </form>
        </div>
    }
}

// ── permissions ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    System,
    Storage,
    Path,
}

#[component]
fn PermsTab(ctx: AdminCtx) -> impl IntoView {
    let session = expect_context::<Session>();
    let notice = notice();
    let local = RwSignal::new(0u32);
    let perms = LocalResource::new(move || {
        local.get();
        ctx.version.get();
        async move { api::permissions().await }
    });
    let storages = LocalResource::new(|| async { api::storages().await });

    let ptype = RwSignal::new(PrincipalType::User);
    let pid = RwSignal::new(String::new());
    let scope = RwSignal::new(Scope::Storage);
    let sid = RwSignal::new(None::<i64>);
    let path = RwSignal::new(String::new());
    let grant = RwSignal::new(PermSet {
        read: true,
        ..Default::default()
    });
    let deny = RwSignal::new(false);

    let submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        let Ok(principal_id) = pid.get_untracked().parse::<i64>() else {
            notice.err("請選擇對象");
            return;
        };
        let storage = sid.get_untracked();
        let req = match scope.get_untracked() {
            Scope::System => GrantRequest {
                principal_type: ptype.get_untracked(),
                principal_id,
                resource_type: ResourceType::System,
                resource_id: None,
                storage_id: None,
                path: None,
                grant: grant.get_untracked(),
                is_deny: deny.get_untracked(),
            },
            s => {
                let Some(storage) = storage else {
                    notice.err("請選擇儲存空間");
                    return;
                };
                GrantRequest {
                    principal_type: ptype.get_untracked(),
                    principal_id,
                    resource_type: if s == Scope::Storage {
                        ResourceType::Storage
                    } else {
                        ResourceType::File
                    },
                    resource_id: (s == Scope::Storage).then_some(storage),
                    storage_id: (s == Scope::Path).then_some(storage),
                    path: (s == Scope::Path).then(|| path.get_untracked()),
                    grant: grant.get_untracked(),
                    is_deny: deny.get_untracked(),
                }
            }
        };
        spawn_local(async move {
            match api::grant(&req).await {
                Ok(_) => {
                    notice.ok(if req.is_deny {
                        "已新增拒絕規則"
                    } else {
                        "已授予權限"
                    });
                    local.update(|v| *v += 1);
                }
                Err(e) if e.status == 404 => notice.err("找不到該路徑"),
                Err(e) => notice.err(e),
            }
        });
    };
    let revoke = move |id: i64| {
        spawn_local(async move {
            match api::revoke(id).await {
                Ok(()) => local.update(|v| *v += 1),
                Err(e) => notice.err(e),
            }
        })
    };

    view! {
        <details class="card guide">
            <summary>"權限如何判定？"</summary>
            <ul class="bullets">
                <li>"對象可以是使用者或群組；使用者同時擁有自己與所屬群組的權限。"</li>
                <li>"範圍由細到粗：檔案 / 資料夾 → 上層資料夾 → 儲存空間 → 系統。每個動作在「最細、且有提到它」的那一層決定，同一層「拒絕」優先。"</li>
                <li>"例：對儲存空間允許「讀取」，再對「私人/」資料夾拒絕「讀取」，就能讓大家看到除了私人以外的內容。"</li>
                <li>"都沒有提到 = 不允許。「管理員」隱含其他所有動作（除非被明確拒絕），且可以授予權限，但不能授予超過自己擁有的權限。"</li>
                <li>"規則跟著路徑走：在磁碟上把資料夾改名或搬走後，規則不會自動跟過去，原本拒絕「讀取」的資料夾會因此被看見。請掃描後到「遺失的項目」按「對應」，讓規則移到新位置。"</li>
            </ul>
        </details>
        <form class="card stack" on:submit=submit>
            <h2>"新增規則"</h2>
            <div class="row">
                <label>"對象"
                    <select on:change=move |ev| { ptype.set(if event_target_value(&ev) == "group" { PrincipalType::Group } else { PrincipalType::User }); pid.set(String::new()); }>
                        <option value="user">"使用者"</option>
                        <option value="group">"群組"</option>
                    </select>
                </label>
                <label>" "
                    <select required aria-label="選擇對象" on:change=move |ev| pid.set(event_target_value(&ev)) prop:value=move || pid.get()>
                        <option value="">"— 選擇 —"</option>
                        {move || match ptype.get() {
                            PrincipalType::User => ctx.users().into_iter().map(|u| view! { <option value=u.id.to_string()>{u.username}</option> }).collect_view().into_any(),
                            PrincipalType::Group => ctx.groups().into_iter().map(|g| view! { <option value=g.id.to_string()>{g.name}</option> }).collect_view().into_any(),
                        }}
                    </select>
                </label>
                <label>"範圍"
                    <select on:change=move |ev| scope.set(match event_target_value(&ev).as_str() { "system" => Scope::System, "path" => Scope::Path, _ => Scope::Storage })>
                        <option value="storage" selected>"整個儲存空間"</option>
                        <option value="path">"資料夾 / 檔案"</option>
                        <option value="system">"系統（所有儲存空間）"</option>
                    </select>
                </label>
                <Show when=move || scope.get() != Scope::System>
                    <label>"儲存空間"
                        <StorageSelect storages=storages label="儲存空間" none="— 選擇 —" required=true
                            value=sid on_pick=Callback::new(move |s| sid.set(s))/>
                    </label>
                </Show>
                <Show when=move || scope.get() == Scope::Path>
                    <label class="grow">"路徑"
                        <input required placeholder="例如 Projects/GameA/" prop:value=move || path.get() on:input=move |ev| path.set(event_target_value(&ev))/>
                    </label>
                </Show>
            </div>
            <div class="row">
                {ACTIONS.iter().map(|(key, label, desc)| {
                    let key = *key;
                    view! {
                        <label class="check" title=*desc>
                            <input type="checkbox" prop:checked=move || get(&grant.get(), key)
                                on:change=move |_| grant.update(|g| { let v = !get(g, key); set(g, key, v); })/>
                            {*label}
                        </label>
                    }
                }).collect_view()}
            </div>
            // Whoever sees this page while it is in force has proven a passkey.
            {move || (session.admin_passkey.get() == AdminProof::Yes
                && scope.get() == Scope::System && grant.get().admin && !deny.get()).then(|| view! {
                <p class="hint">"對方要用一次性代碼建立 Passkey 後才能管理：到「使用者」分頁發給他。"</p>
            })}
            <div class="row">
                <label class="check"><input type="radio" name="effect" prop:checked=move || !deny.get() on:change=move |_| deny.set(false)/>"允許"</label>
                <label class="check"><input type="radio" name="effect" prop:checked=move || deny.get() on:change=move |_| deny.set(true)/>"拒絕"</label>
                <span class="spacer"></span>
                <button class="btn primary" type="submit">"新增規則"</button>
            </div>
        </form>

        <table class="table">
            <thead><tr><th>"對象"</th><th>"範圍"</th><th>"動作"</th><th></th></tr></thead>
            <tbody>
                {move || match perms.get() {
                    None => view! { <tr><td colspan="4" class="hint">"載入中…"</td></tr> }.into_any(),
                    Some(Err(e)) => view! { <tr><td colspan="4" class="error">{e.to_string()}</td></tr> }.into_any(),
                    Some(Ok(rows)) if rows.is_empty() => view! { <tr><td colspan="4" class="hint">"沒有任何規則"</td></tr> }.into_any(),
                    Some(Ok(rows)) => rows.into_iter().map(|r| {
                        let id = r.permission.id;
                        let who = format!("{}{}", if r.permission.principal_type == PrincipalType::Group { "👥 " } else { "👤 " }, r.principal_name);
                        view! {
                            <tr>
                                <td>{who}</td>
                                <td class="path">{r.resource_label.clone()}</td>
                                <td>{if r.permission.is_deny { "拒絕：" } else { "" }}{action_badges(r.permission.grant, r.permission.is_deny)}</td>
                                <td class="actions"><button class="btn small" on:click=move |_| revoke(id)>"撤銷"</button></td>
                            </tr>
                        }
                    }).collect_view().into_any(),
                }}
            </tbody>
        </table>
        <EffectiveCard ctx=ctx storages=storages/>
    }
}

/// "What can this user actually do here?" — runs the real resolver (§8.8).
#[component]
fn EffectiveCard(
    ctx: AdminCtx,
    storages: LocalResource<api::ApiResult<Vec<Storage>>>,
) -> impl IntoView {
    let user = RwSignal::new(String::new());
    let sid = RwSignal::new(None::<i64>);
    let path = RwSignal::new(String::new());
    // What was asked; any change takes that back, along with the answer.
    let asked = RwSignal::new(None::<(i64, Option<i64>, String)>);
    let result = latest(
        move || asked.get(),
        RwSignal::new(0),
        |q| async move {
            let Some((user, storage, path)) = q else {
                return Ok(None);
            };
            let r = match storage {
                None => api::effective(user, "system", None).await,
                Some(s) if path.trim().is_empty() => api::effective(user, "storage", Some(s)).await,
                Some(s) => api::effective_path(user, s, &path).await,
            };
            r.map(|e| Some(e.effective))
        },
    );
    let check = move |ev: SubmitEvent| {
        ev.prevent_default();
        let Ok(uid) = user.get_untracked().parse::<i64>() else {
            return;
        };
        asked.set(Some((uid, sid.get_untracked(), path.get_untracked())));
    };
    view! {
        <form class="card stack" on:submit=check>
            <h2>"檢查有效權限"</h2>
            <div class="row">
                <select required aria-label="使用者" on:change=move |ev| { user.set(event_target_value(&ev)); asked.set(None); }>
                    <option value="">"— 使用者 —"</option>
                    {move || ctx.users().into_iter().map(|u| view! { <option value=u.id.to_string()>{u.username}</option> }).collect_view()}
                </select>
                <StorageSelect storages=storages label="範圍" none="系統層級"
                    value=sid on_pick=Callback::new(move |s| { sid.set(s); if s.is_none() { path.set(String::new()); } asked.set(None); })/>
                <input class="long" aria-label="路徑" placeholder=move || if sid.get().is_some() { "路徑（可留空）" } else { "要檢查資料夾或檔案，請先選儲存空間" }
                    disabled=move || sid.get().is_none() prop:value=move || path.get() on:input=move |ev| { path.set(event_target_value(&ev)); asked.set(None); }/>
                <button class="btn" type="submit">"檢查"</button>
            </div>
            {move || match result.get()? {
                Ok(s) => s.map(|s| view! {
                    <div class="row">
                        {ACTIONS.iter().map(|(k, label, _)| {
                            let ok = get(&s, k);
                            view! { <span class="badge" class:on=ok class:deny=!ok>{if ok { "✓ " } else { "✗ " }}{*label}</span> }
                        }).collect_view()}
                    </div>
                }.into_any()),
                Err(e) => Some(view! { <p class="error" role="alert">{e.to_string()}</p> }.into_any()),
            }}
        </form>
    }
}

// ── audit ────────────────────────────────────────────────────────────────────

fn action_label(a: &str) -> &str {
    match a {
        "login" => "登入",
        "login.fail" => "登入失敗",
        "login.locked" => "失敗過多，暫時鎖定",
        "login.pending" => "密碼正確，待驗證碼",
        "tag.apply" => "貼標籤",
        "tag.remove" => "移除標籤",
        "tag.batch" => "批次標籤",
        "tag.rule" => "依規則貼標籤",
        "tag_rule.create" => "新增標籤規則",
        "tag_rule.delete" => "刪除標籤規則",
        "field_value.delete" => "刪除標籤值",
        "field_value.merge" => "合併標籤值",
        "field_type.delete" => "刪除欄位",
        "perm.grant" => "授予權限",
        "perm.revoke" => "撤銷權限",
        "user.create" => "建立使用者",
        "user.update" => "更新使用者",
        "user.delete" => "刪除使用者",
        "user.password" => "變更密碼",
        "group.change" => "群組異動",
        "user.recover" => "救援管理員帳號",
        "session.revoke" => "登出裝置",
        "session.replay" => "登入憑證被重複使用，已登出該裝置",
        "storage.create" => "新增儲存空間",
        "storage.update" => "修改儲存空間",
        "storage.delete" => "刪除儲存空間",
        "file.forget" => "清除遺失紀錄",
        "file.relink" => "重新對應路徑",
        "cover.set" => "設定封面",
        "2fa.change" => "兩步驟驗證異動",
        "passkey.add" => "新增 Passkey",
        "passkey.remove" => "移除 Passkey",
        "passkey.code" => "發出一次性代碼",
        "passkey.recover" => "以一次性代碼建立 Passkey",
        "admin.passkey" => "系統管理員只能用 Passkey 登入",
        "database.move" => "搬移資料庫",
        other => other,
    }
}

/// What an entry says beyond that, in words; `None` where it is shown as it is
/// written.
fn detail_lines(action: &str, detail: &str) -> Option<Vec<String>> {
    let d: Value = serde_json::from_str(detail).ok()?;
    let text = |key: &str| d[key].as_str();
    let line = match action {
        "field_value.merge" => format!(
            "{}：{} → {}",
            text("field")?,
            text("value")?,
            text("into_value")?
        ),
        "passkey.add" | "passkey.recover" => format!("{}（{}）", text("name")?, text("origin")?),
        "passkey.remove" => text("name")?.to_string(),
        "admin.passkey" => match text("state")? {
            "on" => "啟用".to_string(),
            "off" => "停用（在伺服器上）".to_string(),
            _ => return None,
        },
        "tag.rule" => {
            let ids = d["rules"].as_array()?.iter().map(|id| format!("#{id}"));
            let ids: Vec<String> = ids.collect();
            let n = d["count"].as_i64()?;
            format!("規則 {} 貼上 {n} 個標籤", ids.join("、"))
        }
        "tag_rule.create" | "tag_rule.delete" => format!(
            "{} → {}：{}",
            describe(&serde_json::from_value(d.clone()).ok()?, text("storage")),
            text("field")?,
            text("value")?
        ),
        "group.change" if !d["add_user"].is_null() => format!("加入 {}", text("username")?),
        "group.change" if !d["remove_user"].is_null() => format!("移出 {}", text("username")?),
        "file.forget" => {
            let some = |key: &str, count: &str, one: &dyn Fn(&Value) -> String| {
                let shown: Vec<String> = d[key].as_array()?.iter().map(one).collect();
                let all = d[count].as_u64()? as usize;
                let more = if all > shown.len() { "…" } else { "" };
                Some((all, shown.join("、") + more))
            };
            let path = |p: &Value| match p.as_str().unwrap_or_default() {
                "" => "/".to_string(),
                p => p.to_string(),
            };
            let rule = |r: &Value| {
                let grant: PermSet = serde_json::from_value(r["grant"].clone()).unwrap_or_default();
                let may = ACTIONS.iter().filter(|(key, _, _)| get(&grant, key));
                let may: Vec<&str> = may.map(|(_, label, _)| *label).collect();
                let who = match r["principal"].as_str() {
                    Some(name) => name.to_string(),
                    None => format!("#{}", r["principal_id"]),
                };
                let effect = if r["is_deny"] == true {
                    "拒絕"
                } else {
                    "允許"
                };
                format!("{}：{effect} {who} {}", path(&r["path"]), may.join("／"))
            };
            let (n, paths) = some("paths", "count", &path)?;
            let mut lines = vec![format!("{n} 項：{paths}")];
            if let Some((n, rules)) = some("rules", "rule_count", &rule) {
                lines.push(format!("連同 {n} 條權限規則：{rules}"));
            }
            return Some(lines);
        }
        _ => return None,
    };
    Some(vec![line])
}

#[component]
fn AuditTab(ctx: AdminCtx) -> impl IntoView {
    const PAGE: usize = 200;
    let entries = RwSignal::new(Vec::<AuditEntry>::new());
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let more = RwSignal::new(false);
    let load = move || {
        busy.set(true);
        let before = entries.with_untracked(|es| es.last().map(|e| e.id));
        spawn_local(async move {
            let r = api::audit(PAGE, before).await;
            // The tab may be gone by now.
            let _ = busy.try_set(false);
            match r {
                Ok(page) => {
                    let _ = more.try_set(page.len() == PAGE);
                    let _ = error.try_set(None);
                    entries.try_update(|es| es.extend(page));
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.to_string()));
                }
            }
        });
    };
    load();
    let name_of = move |id: Option<i64>| match id {
        None => "—".to_string(),
        Some(id) => ctx
            .users()
            .into_iter()
            .find(|u| u.id == id)
            .map(|u| u.username)
            .unwrap_or_else(|| format!("#{id}")),
    };
    view! {
        <p class="hint">"敏感操作，新的在前（UTC 時間）。"</p>
        <table class="table">
            <thead><tr><th>"時間"</th><th>"使用者"</th><th>"操作"</th><th>"對象"</th><th>"細節"</th></tr></thead>
            <tbody>
                <For each=move || entries.get() key=|e| e.id let(e)>
                    <tr class:warn=matches!(&*e.action, "login.fail" | "login.locked")>
                        <td class="nowrap small">{e.created_at.clone()}</td>
                        <td>{move || name_of(e.user_id)}</td>
                        <td class="nowrap">{action_label(&e.action).to_string()}</td>
                        <td class="small">{e.resource_type.clone().map(|t| format!("{t} #{}", e.resource_id.map(|i| i.to_string()).unwrap_or_default())).unwrap_or_default()}</td>
                        <td>{match e.detail.as_deref().and_then(|d| detail_lines(&e.action, d)) {
                            Some(lines) => lines.into_iter().map(|l| view! { <p class="small detail">{l}</p> }).collect_view().into_any(),
                            None => view! { <code class="small">{e.detail.clone().unwrap_or_default()}</code> }.into_any(),
                        }}</td>
                    </tr>
                </For>
            </tbody>
        </table>
        {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
        {move || if busy.get() {
            view! { <p class="hint center">"載入中…"</p> }.into_any()
        } else if more.get() || error.with(Option::is_some) {
            view! { <p class="center"><button class="btn" on:click=move |_| load()>"載入更早的紀錄"</button></p> }.into_any()
        } else {
            ().into_any()
        }}
    }
}

// ── storages ─────────────────────────────────────────────────────────────────

/// Editable copy of a storage's settings.
#[derive(Clone, Copy)]
struct StorageForm {
    name: RwSignal<String>,
    root: RwSignal<String>,
    /// On a NAS, not on the server's own disks.
    remote: RwSignal<bool>,
    /// `None`: the viewer may not know, or change, the account used there.
    nas: RwSignal<Option<SmbSettings>>,
    /// Of the NAS account; never what is stored.
    password: RwSignal<String>,
    skip_hidden: RwSignal<bool>,
    exclude: RwSignal<String>,
    max_depth: RwSignal<String>,
    rescan: RwSignal<String>,
}

impl StorageForm {
    fn new(st: Option<&Storage>) -> Self {
        let scan = st.map(|s| s.scan.clone()).unwrap_or_default();
        StorageForm {
            name: RwSignal::new(st.map(|s| s.name.clone()).unwrap_or_default()),
            root: RwSignal::new(st.map(|s| s.root_path.clone()).unwrap_or_default()),
            remote: RwSignal::new(st.is_some_and(|s| s.kind == "smb")),
            nas: RwSignal::new(match st {
                Some(st) => st.smb.clone(),
                None => Some(SmbSettings {
                    port: 445,
                    ..Default::default()
                }),
            }),
            password: RwSignal::new(String::new()),
            skip_hidden: RwSignal::new(scan.skip_hidden),
            exclude: RwSignal::new(scan.exclude.join("\n")),
            max_depth: RwSignal::new(scan.max_depth.map(|d| d.to_string()).unwrap_or_default()),
            rescan: RwSignal::new(scan.rescan_hours.map(|h| h.to_string()).unwrap_or_default()),
        }
    }

    fn input(&self) -> StorageInput {
        let remote = self.remote.get_untracked();
        StorageInput {
            name: Some(self.name.get_untracked()),
            kind: None,
            root_path: (!remote).then(|| self.root.get_untracked()),
            smb: self.nas.get_untracked().filter(|_| remote),
            password: remote.then(|| self.password.get_untracked()),
            scan: Some(ScanSettings {
                skip_hidden: self.skip_hidden.get_untracked(),
                exclude: self
                    .exclude
                    .get_untracked()
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(String::from)
                    .collect(),
                max_depth: self.max_depth.get_untracked().trim().parse().ok(),
                rescan_hours: self.rescan.get_untracked().trim().parse().ok(),
            }),
        }
    }
}

/// Presets, plus the current interval when it was set to something else.
fn rescan_choices(current: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = [
        ("", "不自動"),
        ("1", "每小時"),
        ("6", "每 6 小時"),
        ("24", "每天"),
        ("168", "每週"),
    ]
    .map(|(v, l)| (v.to_string(), l.to_string()))
    .into();
    if !out.iter().any(|(v, _)| v == current) {
        out.push((current.to_string(), format!("每 {current} 小時")));
    }
    out
}

/// Where on the NAS, and with which account. `stored`: it has a password.
#[component]
fn NasFields(f: StorageForm, stored: bool) -> impl IntoView {
    let text = move |label, required, get: fn(&mut SmbSettings) -> &mut String| {
        let mut now = f.nas.get_untracked().unwrap_or_default();
        view! {
            <label class="grow">{label}<input required=required autocomplete="off" autocapitalize="none" spellcheck="false" value=get(&mut now).clone()
                on:input=move |ev| f.nas.update_untracked(|n| if let Some(n) = n { *get(n) = event_target_value(&ev) })/></label>
        }
    };
    let port = f.nas.get_untracked().unwrap_or_default().port;
    let set_port = move |ev| {
        let port = event_target_value(&ev).trim().parse().unwrap_or_default();
        f.nas.update_untracked(|n| {
            if let Some(n) = n {
                n.port = port;
            }
        });
    };
    let password = match stored {
        true => "密碼（空白＝不變）",
        false => "密碼",
    };
    view! {
        <div class="row">
            {text("NAS 的位址（IP 或主機名稱）", true, |n| &mut n.host)}
            <label class="port">"連接埠"<input type="number" min="1" max="65535" required value=port.to_string() on:input=set_port/></label>
        </div>
        <div class="row">
            {text("分享的名稱", true, |n| &mut n.share)}
            {text("分享裡的資料夾（空白＝整個分享）", false, |n| &mut n.folder)}
        </div>
        <div class="row">
            {text("NAS 的帳號", true, |n| &mut n.username)}
            <label class="grow">{password}<input type="password" required=!stored autocomplete="new-password"
                value=f.password.get_untracked() on:input=move |ev| f.password.set(event_target_value(&ev))/></label>
            {text("網域（通常留空）", false, |n| &mut n.domain)}
        </div>
        <p class="hint">"建議在 NAS 上另開一個只能讀取這個分享的帳號。能瀏覽、掃描、貼標籤、預覽與下載，但瀏覽器不支援的影片無法由伺服器轉檔。如果要用權限規則隱藏其中的資料夾，請在 NAS 關閉「跟隨符號連結」（Samba 的 follow symlinks = no），否則裡面的檔案可能經由別處的連結被看到。"{stored.then_some("換了位址或帳號時，需要重新輸入密碼。")}</p>
    }
}

#[component]
fn StorageFields(f: StorageForm, #[prop(optional)] stored: bool) -> impl IntoView {
    let place = move || {
        if !f.remote.get() {
            return view! {
                <label>"根目錄（伺服器上的絕對路徑）"
                    <input required placeholder="/srv/library" prop:value=move || f.root.get() on:input=move |ev| f.root.set(event_target_value(&ev))/></label>
            }
            .into_any();
        }
        let known = f.nas.with_untracked(Option::is_some);
        known
            .then(|| view! { <NasFields f=f stored=stored/> })
            .into_any()
    };
    view! {
        <label>"名稱"<input required prop:value=move || f.name.get() on:input=move |ev| f.name.set(event_target_value(&ev))/></label>
        {(!stored).then(|| view! {
            <fieldset class="row">
                <legend>"檔案在哪裡"</legend>
                <label class="check"><input type="radio" name="storage-kind" prop:checked=move || !f.remote.get() on:change=move |_| f.remote.set(false)/>"這台伺服器的資料夾"</label>
                <label class="check"><input type="radio" name="storage-kind" prop:checked=move || f.remote.get() on:change=move |_| f.remote.set(true)/>"NAS 的網路分享（SMB）"</label>
            </fieldset>
        })}
        {place}
        <div class="row top">
            <label class="grow">"略過的名稱（每行一個，資料夾連同內容一起略過）"
                <textarea rows="4" prop:value=move || f.exclude.get() on:input=move |ev| f.exclude.set(event_target_value(&ev))></textarea></label>
            <div class="stack">
                <label class="check"><input type="checkbox" prop:checked=move || f.skip_hidden.get() on:change=move |_| f.skip_hidden.update(|v| *v = !*v)/>"略過以 . 開頭的隱藏項目"</label>
                <label>"最大深度（空白＝不限）"<input type="number" min="0" prop:value=move || f.max_depth.get() on:input=move |ev| f.max_depth.set(event_target_value(&ev))/></label>
                <label>"自動重新掃描"
                    <select on:change=move |ev| f.rescan.set(event_target_value(&ev))>
                        {rescan_choices(&f.rescan.get_untracked()).into_iter().map(|(v, label)| {
                            let this = v.clone();
                            view! { <option value=v prop:selected=move || f.rescan.get() == this>{label}</option> }
                        }).collect_view()}
                    </select>
                </label>
            </div>
        </div>
    }
}

#[component]
fn StoragesTab() -> impl IntoView {
    let version = RwSignal::new(0u32);
    let storages = LocalResource::new(move || {
        version.get();
        async move { api::storages().await }
    });
    // The cards stay when reading the list again fails.
    let list = Memo::new(move |old: Option<&Vec<Storage>>| match storages.get() {
        Some(Ok(new)) => new,
        _ => old.cloned().unwrap_or_default(),
    });
    let adding = RwSignal::new(false);
    let on_change = Callback::new(move |_| version.update(|v| *v += 1));
    view! {
        <div class="row">
            <p class="hint grow">"儲存空間是伺服器或 NAS 上的一個資料夾。掃描會建立索引並找出被搬走或刪除的項目；搬移根目錄時標籤都會保留。"</p>
            <button class="btn primary" on:click=move |_| adding.update(|a| *a = !*a)>"＋ 新增儲存空間"</button>
        </div>
        <Show when=move || adding.get()>
            <NewStorage adding=adding on_change=on_change/>
        </Show>
        {move || match storages.get() {
            None => view! { <p class="hint">"載入中…"</p> }.into_any(),
            Some(Err(e)) => view! { <p class="error">{e.to_string()}</p> }.into_any(),
            Some(Ok(list)) if list.is_empty() => view! { <p class="hint">"還沒有儲存空間。"</p> }.into_any(),
            Some(Ok(_)) => ().into_any(),
        }}
        // All a card shows but the last scan, so that the end of a scan does
        // not close its settings while they are being edited.
        <For each=move || list.get() key=|s| (s.id, s.name.clone(), s.root_path.clone(), s.smb.clone(), s.scan.clone()) let(st)>
            {
                let id = st.id;
                let last_scan = Memo::new(move |_| list.with(|l| l.iter().find(|s| s.id == id)?.last_scan_at.clone()));
                view! { <StorageCard st=st last_scan=last_scan on_change=on_change/> }
            }
        </For>
    }
}

/// Made anew each time it is opened, so it starts out empty.
#[component]
fn NewStorage(adding: RwSignal<bool>, on_change: Callback<()>) -> impl IntoView {
    let notice = notice();
    let form = StorageForm::new(None);
    let busy = RwSignal::new(false);
    let add = move |ev: SubmitEvent| {
        ev.prevent_default();
        let mut input = form.input();
        input.kind = Some(if input.smb.is_some() { "smb" } else { "local" }.into());
        busy.set(true);
        spawn_local(async move {
            let added = api::create_storage_with(&input).await;
            let _ = busy.try_set(false);
            match added {
                Ok(st) => {
                    notice.ok(format!("已新增「{}」，開始掃描", st.name));
                    let _ = api::scan(st.id, None).await;
                    // Otherwise closed by now, and maybe open again.
                    if !form.name.is_disposed() {
                        adding.set(false);
                    }
                    on_change.try_run(());
                }
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <form class="card stack" on:submit=add>
            <h2>"新增儲存空間"</h2>
            <StorageFields f=form/>
            <div class="row"><button class="btn primary" type="submit" disabled=move || busy.get()>
                    {move || if busy.get() { "連線中…" } else { "新增並掃描" }}
                </button>
                <button class="btn ghost" type="button" on:click=move |_| adding.set(false)>"取消"</button></div>
        </form>
    }
}

#[component]
fn StorageCard(
    st: Storage,
    last_scan: Memo<Option<String>>,
    on_change: Callback<()>,
) -> impl IntoView {
    let notice = notice();
    let id = st.id;
    let editing = RwSignal::new(false);
    let impact = RwSignal::new(None::<StorageImpact>);
    let ask_delete = move |_| {
        spawn_local(async move {
            match api::storage_impact(id).await {
                Ok(i) => impact.set(Some(i)),
                Err(e) => notice.err(e),
            }
        })
    };
    let delete = move |_| {
        spawn_local(async move {
            match api::delete_storage(id).await {
                Ok(()) => {
                    notice.ok("已刪除儲存空間");
                    on_change.try_run(());
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let summary = {
        let s = &st.scan;
        let mut parts = Vec::new();
        if !s.exclude.is_empty() {
            parts.push(format!("略過 {} 種名稱", s.exclude.len()));
        }
        if s.skip_hidden {
            parts.push("略過隱藏項目".into());
        }
        if let Some(d) = s.max_depth {
            parts.push(format!("深度 ≤ {d}"));
        }
        parts.push(match s.rescan_hours {
            Some(h) if h % 24 == 0 => format!("每 {} 天自動掃描", h / 24),
            Some(h) => format!("每 {h} 小時自動掃描"),
            None => "手動掃描".into(),
        });
        parts.join(" · ")
    };
    let last = move || match last_scan.get() {
        Some(t) => t.chars().take(16).collect::<String>().replace('T', " "),
        None => "從未".into(),
    };
    view! {
        <div class="card stack">
            <div class="row">
                <h2 class="grow">"🗄 "{st.name.clone()}</h2>
                <ScanControl sid=Signal::derive(move || id) path=Signal::derive(String::new) on_done=on_change/>
                <a class="btn ghost" href=format!("/missing?s={id}")>"遺失項目"</a>
                <a class="btn ghost" href=format!("/browser?s={id}")>"瀏覽"</a>
                <button class="btn ghost" on:click=move |_| editing.update(|e| *e = !*e)>"設定"</button>
                <button class="btn danger" on:click=ask_delete>"刪除"</button>
            </div>
            <p class="muted small"><code>{st.root_path.clone()}</code>{move || format!(" · 上次完整掃描：{} (UTC) · {summary}", last())}</p>
            {move || impact.get().map(|i| view! {
                <div class="confirm">
                    <p>{format!("將刪除 {} 筆索引紀錄、{} 個項目的標籤與 {} 條權限規則（實際檔案不會被刪除）。無法復原。", i.files, i.tagged, i.permissions)}</p>
                    <button class="btn danger" on:click=delete>"確定刪除"</button>
                    <button class="btn ghost" on:click=move |_| impact.set(None)>"取消"</button>
                </div>
            })}
            <Show when=move || editing.get()>
                <StorageSettings st=st.clone() editing=editing on_change=on_change/>
            </Show>
        </div>
    }
}

/// Made anew each time it is opened, so it starts from what is stored.
#[component]
fn StorageSettings(st: Storage, editing: RwSignal<bool>, on_change: Callback<()>) -> impl IntoView {
    let notice = notice();
    let form = StorageForm::new(Some(&st));
    let old_root = st.root_path;
    let save = move |ev: SubmitEvent| {
        ev.prevent_default();
        let input = form.input();
        let old_root = old_root.clone();
        spawn_local(async move {
            match api::update_storage(st.id, &input).await {
                Ok(new) => {
                    // Otherwise closed by now, and maybe open again.
                    if !form.name.is_disposed() {
                        editing.set(false);
                    }
                    if new.root_path != old_root {
                        notice.ok("根目錄已更新，正在重新掃描以驗證");
                        let _ = api::scan(st.id, None).await;
                    } else {
                        notice.ok("已儲存");
                    }
                    on_change.try_run(());
                }
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <form class="stack" on:submit=save>
            <StorageFields f=form stored=true/>
            <p class="hint">"變更根目錄時，資料夾結構必須相同；所有標籤會保留，儲存後會自動重新掃描找出對不上的項目。"</p>
            <div class="row"><button class="btn primary" type="submit">"儲存"</button>
                <button class="btn ghost" type="button" on:click=move |_| editing.set(false)>"取消"</button></div>
        </form>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audit_details_in_words() {
        let lines = |action, detail: Value| detail_lines(action, &detail.to_string());
        let merged = json!({"field": "角色", "value": "a", "into": 3, "into_value": "b"});
        let want = Some(vec!["角色：a → b".to_string()]);
        assert_eq!(lines("field_value.merge", merged), want);
        let done = json!({"count": 12, "rules": [3, 5]});
        assert_eq!(
            lines("tag.rule", done).unwrap(),
            ["規則 #3、#5 貼上 12 個標籤"]
        );
        let rule = json!({"storage_id": 1, "folder": "A/", "files": true, "folders": false,
            "test": "extension", "text": "cbz", "field_value_id": 4,
            "storage": "s", "field": "種類", "value": "漫畫"});
        assert_eq!(
            lines("tag_rule.create", rule).unwrap(),
            ["「s」的「A/」裡副檔名是「cbz」的檔案 → 種類：漫畫"]
        );
        let joined = json!({"add_user": 3, "username": "eve"});
        assert_eq!(lines("group.change", joined).unwrap(), ["加入 eve"]);
        let left = json!({"remove_user": 3, "username": "eve"});
        assert_eq!(lines("group.change", left).unwrap(), ["移出 eve"]);
        let rule = |who: Value, deny| {
            json!({"principal_type": "user", "principal_id": 3, "principal": who, "is_deny": deny,
                "grant": PermSet { read: true, manage: true, ..Default::default() },
                "storage_id": 1, "path": "S/"})
        };
        let cleared = json!({"count": 3, "paths": ["S/", "S/a"], "rule_count": 2,
            "rules": [rule("eve".into(), true), rule(Value::Null, false)]});
        assert_eq!(
            lines("file.forget", cleared).unwrap(),
            [
                "3 項：S/、S/a…",
                "連同 2 條權限規則：S/：拒絕 eve 讀取／管理、S/：允許 #3 讀取／管理"
            ]
        );
        // Entries of earlier versions have no names in them.
        for (action, detail) in [
            ("field_value.merge", json!({"into": 3})),
            ("group.change", json!({"add_user": 3})),
            ("group.change", json!({"deleted": "team"})),
            ("file.forget", json!({"count": 2})),
            ("tag.batch", json!({"count": 2})),
        ] {
            assert_eq!(lines(action, detail), None, "{action}");
        }
        assert_eq!(detail_lines("file.forget", "?"), None);
    }
}
