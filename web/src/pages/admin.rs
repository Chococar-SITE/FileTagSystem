//! System administration (§6.3, §7.5, §8.8): users, groups, permissions and
//! the audit log. Visible to system admins; the server enforces it anyway.

use crate::api;
use crate::app::{notice, Session};
use filetag_shared::perm::{Group, PermSet, PrincipalType, ResourceType};
use filetag_shared::{CreateUserRequest, GrantRequest, UpdateUserRequest, User};
use leptos::ev::SubmitEvent;
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::components::A;
use leptos_router::hooks::use_query_map;

const ACTIONS: [(&str, &str, &str); 5] = [
    ("read", "讀取", "瀏覽、搜尋、預覽、下載"),
    ("write_meta", "編輯標籤", "貼標籤、設定封面"),
    ("write_file", "修改檔案", "保留給未來的檔案操作"),
    ("manage", "管理", "掃描、新增儲存空間、編輯分類詞庫"),
    ("admin", "管理員", "以上全部，並可授予權限"),
];

fn get(s: &PermSet, key: &str) -> bool {
    match key {
        "read" => s.read,
        "write_meta" => s.write_meta,
        "write_file" => s.write_file,
        "manage" => s.manage,
        _ => s.admin,
    }
}

fn set(s: &mut PermSet, key: &str, v: bool) {
    match key {
        "read" => s.read = v,
        "write_meta" => s.write_meta = v,
        "write_file" => s.write_file = v,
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
    // Shared lists, refetched after any change.
    let version = RwSignal::new(0u32);
    let users = LocalResource::new(move || {
        version.get();
        async move { api::users().await.unwrap_or_default() }
    });
    let groups = LocalResource::new(move || {
        version.get();
        async move { api::groups().await.unwrap_or_default() }
    });
    let ctx = AdminCtx {
        version,
        users,
        groups,
    };
    let link = move |key: &'static str, label: &'static str| {
        view! { <A href=format!("/admin?tab={key}") attr:class=move || if tab.get() == key { "tab active" } else { "tab" }>{label}</A> }
    };
    view! {
        <Show when=move || session.is_admin.get() fallback=|| view! { <p class="center muted pad">"需要系統管理員權限。"</p> }>
            <div class="page wide">
                <nav class="tabs">
                    {link("users", "使用者")}
                    {link("groups", "群組")}
                    {link("perms", "權限")}
                    {link("audit", "稽核紀錄")}
                </nav>
                {move || match tab.get().as_str() {
                    "groups" => view! { <GroupsTab ctx=ctx/> }.into_any(),
                    "perms" => view! { <PermsTab ctx=ctx/> }.into_any(),
                    "audit" => view! { <AuditTab ctx=ctx/> }.into_any(),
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
                    username.set(String::new());
                    email.set(String::new());
                    password.set(String::new());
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
            <input placeholder="帳號" required prop:value=move || username.get() on:input=move |ev| username.set(event_target_value(&ev))/>
            <input placeholder="Email（可留空）" type="email" prop:value=move || email.get() on:input=move |ev| email.set(event_target_value(&ev))/>
            <input placeholder="初始密碼（≥ 8 字元）" type="password" autocomplete="new-password" required minlength="8"
                prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev))/>
            <button class="btn primary" type="submit">"建立"</button>
        </form>
        <p class="hint">"新使用者預設沒有任何權限；請到「權限」分頁授予，或加入已有權限的群組。"</p>
        <table class="table">
            <thead><tr><th>"帳號"</th><th>"Email"</th><th>"狀態"</th><th></th></tr></thead>
            <tbody>
                {move || ctx.users().into_iter().map(|u| { let is_me = me() == u.id; view! { <UserRow u=u ctx=ctx is_me=is_me/> } }).collect_view()}
            </tbody>
        </table>
    }
}

#[component]
fn UserRow(u: User, ctx: AdminCtx, is_me: bool) -> impl IntoView {
    let notice = notice();
    let resetting = RwSignal::new(false);
    let confirm_delete = RwSignal::new(false);
    let pw = RwSignal::new(String::new());
    let id = u.id;
    let active = u.is_active;
    let toggle = move |_| {
        spawn_local(async move {
            match api::update_user(
                id,
                &UpdateUserRequest {
                    is_active: Some(!active),
                    password: None,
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
                    is_active: None,
                    password: Some(p),
                },
            )
            .await
            {
                Ok(()) => {
                    notice.ok("已重設密碼，該使用者的登入已全部登出");
                    resetting.set(false);
                    pw.set(String::new());
                }
                Err(e) => notice.err(e),
            }
        })
    };
    let delete = move |_| {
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
            <td class="actions">
                {move || if resetting.get() {
                    view! {
                        <form class="row" on:submit=reset>
                            <input type="password" placeholder="新密碼" autocomplete="new-password" required minlength="8"
                                prop:value=move || pw.get() on:input=move |ev| pw.set(event_target_value(&ev))/>
                            <button class="btn small primary" type="submit">"確定"</button>
                            <button class="btn small ghost" type="button" on:click=move |_| resetting.set(false)>"取消"</button>
                        </form>
                    }.into_any()
                } else if confirm_delete.get() {
                    view! {
                        <span class="row">"刪除後無法復原，其權限也一併移除。"
                            <button class="btn small danger" on:click=delete>"確定刪除"</button>
                            <button class="btn small ghost" on:click=move |_| confirm_delete.set(false)>"取消"</button></span>
                    }.into_any()
                } else {
                    view! {
                        <button class="btn small" on:click=move |_| resetting.set(true)>"重設密碼"</button>
                        <button class="btn small" disabled=is_me on:click=toggle>{if active { "停用" } else { "啟用" }}</button>
                        <button class="btn small danger" disabled=is_me on:click=move |_| confirm_delete.set(true)>"刪除"</button>
                    }.into_any()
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
        spawn_local(async move {
            match api::create_group(&n).await {
                Ok(r) => {
                    name.set(String::new());
                    ctx.bump();
                    selected.set(Some(r.id));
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
        async move { api::group_members(gid).await.unwrap_or_default() }
    });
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
                    pick.set(String::new());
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
                    on_deleted.run(());
                }
                Err(e) => notice.err(e),
            }
        })
    };
    view! {
        <div class="card stack grow">
            <div class="row"><h3 class="grow">{g.name.clone()}</h3>
                {move || if confirm.get() {
                    view! { <span class="row">"刪除群組會一併移除它的權限。"
                        <button class="btn small danger" on:click=delete>"確定刪除"</button>
                        <button class="btn small ghost" on:click=move |_| confirm.set(false)>"取消"</button></span> }.into_any()
                } else {
                    view! { <button class="btn small danger" on:click=move |_| confirm.set(true)>"刪除群組"</button> }.into_any()
                }}
            </div>
            <h4>"成員"</h4>
            <div class="chips">
                {move || {
                    let ms = members.get().unwrap_or_default();
                    if ms.is_empty() {
                        return view! { <span class="hint">"尚無成員"</span> }.into_any();
                    }
                    ms.into_iter().map(|u| {
                        let uid = u.id;
                        view! { <span class="chip"><span class="chip-value">{u.username}</span>
                            <button class="chip-x" title="移出群組" on:click=move |_| remove(uid)>"×"</button></span> }
                    }).collect_view().into_any()
                }}
            </div>
            <form class="row" on:submit=add>
                <select required on:change=move |ev| pick.set(event_target_value(&ev)) prop:value=move || pick.get()>
                    <option value="">"— 加入使用者 —"</option>
                    {move || {
                        let current: Vec<i64> = members.get().unwrap_or_default().iter().map(|u| u.id).collect();
                        ctx.users().into_iter().filter(|u| !current.contains(&u.id)).map(|u| view! {
                            <option value=u.id.to_string()>{u.username}</option>
                        }).collect_view()
                    }}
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
    let notice = notice();
    let local = RwSignal::new(0u32);
    let perms = LocalResource::new(move || {
        local.get();
        ctx.version.get();
        async move { api::permissions().await }
    });
    let storages = LocalResource::new(|| async { api::storages().await.unwrap_or_default() });

    let ptype = RwSignal::new(PrincipalType::User);
    let pid = RwSignal::new(String::new());
    let scope = RwSignal::new(Scope::Storage);
    let sid = RwSignal::new(String::new());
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
        let storage = sid.get_untracked().parse::<i64>().ok();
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
            </ul>
        </details>
        <form class="card stack" on:submit=submit>
            <h3>"新增規則"</h3>
            <div class="row">
                <label>"對象"
                    <select on:change=move |ev| { ptype.set(if event_target_value(&ev) == "group" { PrincipalType::Group } else { PrincipalType::User }); pid.set(String::new()); }>
                        <option value="user">"使用者"</option>
                        <option value="group">"群組"</option>
                    </select>
                </label>
                <label>" "
                    <select required on:change=move |ev| pid.set(event_target_value(&ev)) prop:value=move || pid.get()>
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
                        <select required on:change=move |ev| sid.set(event_target_value(&ev)) prop:value=move || sid.get()>
                            <option value="">"— 選擇 —"</option>
                            {move || storages.get().unwrap_or_default().into_iter().map(|s| view! { <option value=s.id.to_string()>{s.name}</option> }).collect_view()}
                        </select>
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
                                <td>{r.resource_label.clone()}</td>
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
    storages: LocalResource<Vec<filetag_shared::Storage>>,
) -> impl IntoView {
    let notice = notice();
    let user = RwSignal::new(String::new());
    let sid = RwSignal::new(String::new());
    let path = RwSignal::new(String::new());
    let result = RwSignal::new(None::<PermSet>);
    let check = move |ev: SubmitEvent| {
        ev.prevent_default();
        let Ok(uid) = user.get_untracked().parse::<i64>() else {
            return;
        };
        let storage = sid.get_untracked().parse::<i64>().ok();
        let p = path.get_untracked();
        spawn_local(async move {
            let r = match storage {
                None => api::effective(uid, "system", None).await,
                Some(s) if p.trim().is_empty() => api::effective(uid, "storage", Some(s)).await,
                Some(s) => api::effective_path(uid, s, &p).await,
            };
            match r {
                Ok(e) => result.set(Some(e.effective)),
                Err(e) => notice.err(e),
            }
        });
    };
    view! {
        <form class="card stack" on:submit=check>
            <h3>"檢查有效權限"</h3>
            <div class="row">
                <select required on:change=move |ev| { user.set(event_target_value(&ev)); result.set(None); }>
                    <option value="">"— 使用者 —"</option>
                    {move || ctx.users().into_iter().map(|u| view! { <option value=u.id.to_string()>{u.username}</option> }).collect_view()}
                </select>
                <select on:change=move |ev| { sid.set(event_target_value(&ev)); result.set(None); }>
                    <option value="">"系統層級"</option>
                    {move || storages.get().unwrap_or_default().into_iter().map(|s| view! { <option value=s.id.to_string()>{s.name}</option> }).collect_view()}
                </select>
                <input class="grow" placeholder="路徑（可留空）" prop:value=move || path.get() on:input=move |ev| { path.set(event_target_value(&ev)); result.set(None); }/>
                <button class="btn" type="submit">"檢查"</button>
            </div>
            {move || result.get().map(|s| view! {
                <div class="row">
                    {ACTIONS.iter().map(|(k, label, _)| {
                        let ok = get(&s, k);
                        view! { <span class="badge" class:on=ok class:deny=!ok>{if ok { "✓ " } else { "✗ " }}{*label}</span> }
                    }).collect_view()}
                </div>
            })}
        </form>
    }
}

// ── audit ────────────────────────────────────────────────────────────────────

fn action_label(a: &str) -> &str {
    match a {
        "login" => "登入",
        "login.fail" => "登入失敗",
        "tag.apply" => "貼標籤",
        "tag.remove" => "移除標籤",
        "tag.batch" => "批次標籤",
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
        "storage.delete" => "刪除儲存空間",
        "2fa.change" => "兩步驟驗證異動",
        other => other,
    }
}

#[component]
fn AuditTab(ctx: AdminCtx) -> impl IntoView {
    let entries = LocalResource::new(|| async { api::audit(300).await });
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
        <p class="hint">"最近 300 筆敏感操作（UTC 時間）。"</p>
        <table class="table">
            <thead><tr><th>"時間"</th><th>"使用者"</th><th>"操作"</th><th>"對象"</th><th>"細節"</th></tr></thead>
            <tbody>
                {move || match entries.get() {
                    None => view! { <tr><td colspan="5" class="hint">"載入中…"</td></tr> }.into_any(),
                    Some(Err(e)) => view! { <tr><td colspan="5" class="error">{e.to_string()}</td></tr> }.into_any(),
                    Some(Ok(es)) => es.into_iter().map(|e| view! {
                        <tr class:warn=e.action == "login.fail">
                            <td class="nowrap small">{e.created_at.clone()}</td>
                            <td>{name_of(e.user_id)}</td>
                            <td>{action_label(&e.action).to_string()}</td>
                            <td class="small">{e.resource_type.clone().map(|t| format!("{t} #{}", e.resource_id.map(|i| i.to_string()).unwrap_or_default())).unwrap_or_default()}</td>
                            <td><code class="small">{e.detail.clone().unwrap_or_default()}</code></td>
                        </tr>
                    }).collect_view().into_any(),
                }}
            </tbody>
        </table>
    }
}
