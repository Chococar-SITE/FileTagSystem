//! "Which database?", asked by a server that is new and before moving to
//! another one.

use crate::api;
use filetag_shared::{
    DatabaseCheck, DatabaseChoice, LoginRequest, PostgresServer, SetupRequest, TlsChoice,
};
use leptos::prelude::*;
use leptos::task::spawn_local;

/// The answers so far.
#[derive(Clone, Copy)]
pub struct DatabaseForm {
    pub postgres: RwSignal<bool>,
    host: RwSignal<String>,
    port: RwSignal<String>,
    database: RwSignal<String>,
    user: RwSignal<String>,
    password: RwSignal<String>,
    tls: RwSignal<TlsChoice>,
    ca: RwSignal<String>,
    /// Have the database and the account made …
    make: RwSignal<bool>,
    /// … with this one, which may do so.
    admin: RwSignal<String>,
    admin_password: RwSignal<String>,
    /// What a test of just these answers found.
    pub found: RwSignal<Option<Result<DatabaseCheck, String>>>,
}

impl DatabaseForm {
    pub fn new(postgres: bool) -> Self {
        let f = DatabaseForm {
            postgres: RwSignal::new(postgres),
            host: RwSignal::new(String::new()),
            port: RwSignal::new("5432".into()),
            database: RwSignal::new("filetag".into()),
            user: RwSignal::new("filetag".into()),
            password: RwSignal::new(String::new()),
            tls: RwSignal::new(TlsChoice::default()),
            ca: RwSignal::new(String::new()),
            make: RwSignal::new(true),
            admin: RwSignal::new("postgres".into()),
            admin_password: RwSignal::new(String::new()),
            found: RwSignal::new(None),
        };
        Effect::new(move |_| {
            f.choice();
            f.found.set(None);
        });
        f
    }

    pub fn choice(&self) -> DatabaseChoice {
        if !self.postgres.get() {
            return DatabaseChoice::Sqlite;
        }
        let make = self.make.get();
        let tls = self.tls.get();
        DatabaseChoice::Postgres(PostgresServer {
            host: self.host.get(),
            port: self.port.get().trim().parse().unwrap_or_default(),
            database: self.database.get(),
            user: self.user.get(),
            password: if make {
                String::new()
            } else {
                self.password.get()
            },
            tls,
            ca: if tls == TlsChoice::Ca {
                self.ca.get()
            } else {
                String::new()
            },
            admin: make.then(|| LoginRequest {
                username: self.admin.get(),
                password: self.admin_password.get(),
            }),
        })
    }
}

#[component]
pub fn DatabaseKind(f: DatabaseForm) -> impl IntoView {
    view! {
        <fieldset class="stack">
            <legend>"資料庫"</legend>
            <label class="check"><input type="radio" name="db-kind" prop:checked=move || !f.postgres.get() on:change=move |_| f.postgres.set(false)/>
                <span>"SQLite 檔案 "<span class="muted small">"不需要設定，適合大多數人"</span></span></label>
            <label class="check"><input type="radio" name="db-kind" prop:checked=move || f.postgres.get() on:change=move |_| f.postgres.set(true)/>
                <span>"PostgreSQL "<span class="muted small">"使用另外架設的資料庫伺服器"</span></span></label>
        </fieldset>
    }
}

/// How to reach PostgreSQL. `code` is the setup code of a new server.
#[component]
pub fn PostgresFields(
    f: DatabaseForm,
    #[prop(optional)] code: Option<RwSignal<String>>,
) -> impl IntoView {
    let testing = RwSignal::new(false);
    let test = move |_| {
        testing.set(true);
        f.found.set(None);
        let database = untrack(|| f.choice());
        spawn_local(async move {
            let found = match code {
                Some(code) => {
                    let code = code.get_untracked();
                    api::check_for_setup(&SetupRequest {
                        code,
                        database,
                        admin: None,
                    })
                    .await
                }
                None => api::check_database(&database).await,
            };
            // Otherwise this form is gone, and SQLite may have been chosen.
            if testing.try_set(false).is_none() {
                f.found.set(Some(found.map_err(|e| e.to_string())));
            }
        });
    };
    let explained = move |c: DatabaseCheck| {
        let version = c.version.unwrap_or_default();
        let result = match (c.users, code) {
            (0, _) if f.make.get_untracked() => "可以建立資料庫與帳號。".into(),
            (0, _) => "可以使用這個資料庫。".into(),
            (n, Some(_)) => format!(
                "裡面已經有 FileTag 網站的資料（{n} 個帳號），會直接沿用，不需要另外建立管理員。"
            ),
            (_, None) => "但裡面已經有 FileTag 網站的資料，不能搬到這裡，請改用空的資料庫。".into(),
        };
        format!("連線成功（PostgreSQL {version}）。{result}")
    };
    view! {
        // What is being tested must not change meanwhile.
        <fieldset class="stack" disabled=move || testing.get()>
            <div class="row">
                <label class="grow">"主機"<input required autocomplete="off" autocapitalize="none" spellcheck="false" placeholder="db.example.com"
                    prop:value=move || f.host.get() on:input=move |ev| f.host.set(event_target_value(&ev))/></label>
                <label class="port">"連接埠"<input type="number" min="1" max="65535" required
                    prop:value=move || f.port.get() on:input=move |ev| f.port.set(event_target_value(&ev))/></label>
            </div>
            <label>"連線加密"
                <select on:change=move |ev| f.tls.set(match event_target_value(&ev).as_str() {
                    "off" => TlsChoice::Off,
                    "ca" => TlsChoice::Ca,
                    _ => TlsChoice::Public,
                })>
                    <option value="public" prop:selected=move || f.tls.get() == TlsChoice::Public>"加密，憑證由公開的憑證機構簽發"</option>
                    <option value="ca" prop:selected=move || f.tls.get() == TlsChoice::Ca>"加密，憑證由自己的憑證機構簽發"</option>
                    <option value="off" prop:selected=move || f.tls.get() == TlsChoice::Off>"不加密"</option>
                </select>
            </label>
            {move || match f.tls.get() {
                TlsChoice::Public => ().into_any(),
                TlsChoice::Ca => view! {
                    <label>"憑證機構的憑證（PEM 格式）"
                        <textarea class="pem" rows="5" required autocomplete="off" spellcheck="false" placeholder="-----BEGIN CERTIFICATE-----"
                            prop:value=move || f.ca.get() on:input=move |ev| f.ca.set(event_target_value(&ev))></textarea></label>
                }.into_any(),
                TlsChoice::Off => view! {
                    <p class="warning" role="status">"⚠ 所有內容都會以明文傳送，途中的人可以看到並竄改。只有資料庫就在同一台機器，或在可信任的私人網路裡，才適合不加密。"</p>
                }.into_any(),
            }}
            <fieldset class="stack">
                <legend>"資料庫與帳號"</legend>
                <label class="check"><input type="radio" name="db-make" prop:checked=move || f.make.get() on:change=move |_| f.make.set(true)/>
                    "自動建立資料庫與帳號"</label>
                <label class="check"><input type="radio" name="db-make" prop:checked=move || !f.make.get() on:change=move |_| f.make.set(false)/>
                    "使用已經建好的資料庫"</label>
            </fieldset>
            <div class="row">
                <label class="grow">"資料庫名稱"<input required maxlength="63" autocomplete="off" autocapitalize="none" spellcheck="false"
                    prop:value=move || f.database.get() on:input=move |ev| f.database.set(event_target_value(&ev))/></label>
                <label class="grow">"資料庫的帳號"<input required maxlength="63" autocomplete="off" autocapitalize="none" spellcheck="false"
                    prop:value=move || f.user.get() on:input=move |ev| f.user.set(event_target_value(&ev))/></label>
            </div>
            {move || if f.make.get() {
                view! {
                    <p class="hint">"會建立這個資料庫，以及只能使用它的帳號（密碼自動產生）。為此需要資料庫伺服器的管理員帳號，只會使用這一次，不會儲存。"</p>
                    <div class="row">
                        <label class="grow">"資料庫伺服器的管理員"<input required autocomplete="off" autocapitalize="none" spellcheck="false"
                            prop:value=move || f.admin.get() on:input=move |ev| f.admin.set(event_target_value(&ev))/></label>
                        <label class="grow">"管理員的密碼"<input type="password" required autocomplete="off"
                            prop:value=move || f.admin_password.get() on:input=move |ev| f.admin_password.set(event_target_value(&ev))/></label>
                    </div>
                }.into_any()
            } else {
                view! {
                    <label>"資料庫帳號的密碼"<input type="password" required autocomplete="off"
                        prop:value=move || f.password.get() on:input=move |ev| f.password.set(event_target_value(&ev))/></label>
                }.into_any()
            }}
            <div><button class="btn" type="button" on:click=test>{move || if testing.get() { "測試中…" } else { "測試連線" }}</button></div>
            {move || f.found.get().map(|found| match found {
                Ok(c) => view! { <p class="found" role="status">{explained(c)}</p> }.into_any(),
                Err(e) => view! { <p class="error" role="alert">{e}</p> }.into_any(),
            })}
        </fieldset>
    }
}
