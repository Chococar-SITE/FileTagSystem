//! App shell: session, shared vocabulary, notifications, routing.

use crate::api;
use crate::pages::{BrowserPage, LoginPage, SearchPage, TagsPage};
use filetag_shared::{FieldType, User};
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::components::{Redirect, Route, Router, Routes, A};
use leptos_router::path;
use std::time::Duration;

/// Logged-in user (None → login page).
#[derive(Clone, Copy)]
pub struct Session {
    pub user: RwSignal<Option<User>>,
}

/// Field types, shared by every page; reloaded after vocabulary edits.
#[derive(Clone, Copy)]
pub struct Vocab {
    pub types: RwSignal<Vec<FieldType>>,
}

impl Vocab {
    pub fn reload(&self) {
        let types = self.types;
        spawn_local(async move {
            if let Ok(t) = api::field_types().await {
                types.set(t);
            }
        });
    }

    pub fn name_of(&self, id: i64) -> String {
        self.types.with(|ts| {
            ts.iter()
                .find(|t| t.id == id)
                .map(|t| t.name.clone())
                .unwrap_or_default()
        })
    }
}

/// A transient message at the bottom of the screen.
#[derive(Clone, Copy)]
pub struct Notice {
    msg: RwSignal<Option<(String, bool)>>,
    seq: RwSignal<u32>,
}

impl Notice {
    fn show(&self, text: String, error: bool) {
        self.msg.set(Some((text, error)));
        let seq = self.seq.get_untracked() + 1;
        self.seq.set(seq);
        let (msg, cur) = (self.msg, self.seq);
        set_timeout(
            move || {
                if cur.get_untracked() == seq {
                    msg.set(None);
                }
            },
            Duration::from_millis(if error { 6000 } else { 2500 }),
        );
    }
    pub fn ok(&self, text: impl Into<String>) {
        self.show(text.into(), false);
    }
    pub fn err(&self, e: impl std::fmt::Display) {
        self.show(e.to_string(), true);
    }
}

pub fn notice() -> Notice {
    expect_context::<Notice>()
}

pub fn vocab() -> Vocab {
    expect_context::<Vocab>()
}

#[component]
pub fn App() -> impl IntoView {
    let user = RwSignal::new(None::<User>);
    let checked = RwSignal::new(false);
    let vocab = Vocab {
        types: RwSignal::new(Vec::new()),
    };
    let notice = Notice {
        msg: RwSignal::new(None),
        seq: RwSignal::new(0),
    };
    provide_context(Session { user });
    provide_context(vocab);
    provide_context(notice);

    api::set_on_unauthorized(move || user.set(None));
    spawn_local(async move {
        if let Ok(u) = api::me().await {
            user.set(Some(u));
        }
        checked.set(true);
    });
    Effect::new(move |_| {
        if user.get().is_some() {
            vocab.reload();
        }
    });

    view! {
        <Router>
            <Show when=move || checked.get() fallback=|| view! { <div class="center muted">"載入中…"</div> }>
                <Show when=move || user.get().is_some() fallback=|| view! { <LoginPage/> }>
                    <NavBar/>
                    <main class="main">
                        <Routes fallback=|| view! { <p class="center muted">"找不到頁面"</p> }>
                            <Route path=path!("/") view=|| view! { <Redirect path="/browser"/> }/>
                            <Route path=path!("/login") view=|| view! { <Redirect path="/browser"/> }/>
                            <Route path=path!("/browser") view=BrowserPage/>
                            <Route path=path!("/search") view=SearchPage/>
                            <Route path=path!("/tags") view=TagsPage/>
                        </Routes>
                    </main>
                </Show>
            </Show>
            {move || notice.msg.get().map(|(m, err)| view! {
                <div class="toast" class:toast-err=err role="status">{m}</div>
            })}
        </Router>
    }
}

#[component]
fn NavBar() -> impl IntoView {
    let session = expect_context::<Session>();
    let logout = move |_| {
        spawn_local(async move {
            let _ = api::logout().await;
            session.user.set(None);
        });
    };
    view! {
        <nav class="nav">
            <span class="brand">"🏷 FileTag"</span>
            <A href="/browser">"瀏覽"</A>
            <A href="/search">"搜尋"</A>
            <A href="/tags">"分類管理"</A>
            <span class="spacer"></span>
            <span class="muted">{move || session.user.get().map(|u| u.username).unwrap_or_default()}</span>
            <button class="btn ghost" on:click=logout>"登出"</button>
        </nav>
    }
}
