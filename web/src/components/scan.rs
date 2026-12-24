//! Start / follow / cancel a scan of a storage or one folder.

use crate::api;
use crate::app::notice;
use crate::pages::sleep;
use filetag_shared::ScanStatus;
use leptos::prelude::*;
use leptos::task::spawn_local;

/// Whether the server gave the details: not of a scan of a folder that one may
/// neither read nor manage, nor stop.
fn told(st: &ScanStatus) -> bool {
    st.started_at.is_some()
}

/// A scan button that shows live progress and can cancel. `path` is the
/// folder to scan (`""` = whole storage). `on_done` runs after a completed scan.
#[component]
pub fn ScanControl(
    #[prop(into)] sid: Signal<i64>,
    #[prop(into)] path: Signal<String>,
    on_done: Callback<()>,
) -> impl IntoView {
    let notice = notice();
    let status = RwSignal::new(None::<ScanStatus>);
    // A scan outlives this button: after every await the page may be gone, or
    // show another storage. Then stop quietly instead of touching disposed
    // state (which would panic) or reporting the wrong storage's progress.
    let still_here = move |s: i64| sid.try_get_untracked() == Some(s);
    let follow = move |s: i64| {
        spawn_local(async move {
            loop {
                let st = api::scan_status(s).await;
                if !still_here(s) {
                    break;
                }
                match st {
                    Ok(st) if st.state == "scanning" => {
                        status.set(Some(st));
                        sleep(700).await;
                    }
                    Ok(st) => {
                        match st.state.as_str() {
                            "done" => {
                                notice.ok(if !told(&st) {
                                    "掃描完成".to_string()
                                } else if st.unread == 0 {
                                    format!("掃描完成：{} 個項目", st.processed)
                                } else {
                                    format!(
                                        "掃描完成：{} 個項目；有 {} 處讀不到，那裡的紀錄維持原狀",
                                        st.processed, st.unread
                                    )
                                });
                                on_done.try_run(());
                            }
                            "cancelled" => notice.ok("已取消掃描（先前存下的部分會保留）"),
                            // It knows of no scan: the server was restarted.
                            "idle" => notice.err("伺服器重新啟動，掃描中斷了，請重新掃描"),
                            _ if !told(&st) => notice.err("掃描失敗"),
                            _ => notice.err(format!(
                                "掃描失敗：{}",
                                crate::util::zh_error(st.error.as_deref().unwrap_or_default())
                            )),
                        }
                        status.set(None);
                        break;
                    }
                    Err(e) if matches!(e.status, 401 | 403 | 404) => {
                        notice.err(e);
                        status.set(None);
                        break;
                    }
                    // The scan goes on without us.
                    Err(_) => sleep(2_000).await,
                }
            }
        });
    };
    // Pick up a scan that is already running (e.g. scheduled).
    Effect::new(move |_| {
        let s = sid.get();
        status.set(None);
        spawn_local(async move {
            if let Ok(st) = api::scan_status(s).await {
                if st.state == "scanning"
                    && still_here(s)
                    && status.try_with_untracked(Option::is_none) == Some(true)
                {
                    status.set(Some(st));
                    follow(s);
                }
            }
        });
    });
    let start = move |_| {
        let (s, p) = (sid.get_untracked(), path.get_untracked());
        spawn_local(async move {
            match api::scan(s, (!p.is_empty()).then_some(p.as_str())).await {
                Ok(_) if !still_here(s) => {}
                Ok(st) => {
                    status.set(Some(st));
                    follow(s);
                }
                Err(e) => notice.err(e),
            }
        });
    };
    let cancel = move |_| {
        let s = sid.get_untracked();
        spawn_local(async move {
            if let Err(e) = api::cancel_scan(s).await {
                notice.err(e);
            }
        });
    };
    view! {
        {move || match status.get() {
            Some(st) if !told(&st) => view! {
                <span class="scan-progress">
                    <span class="spinner" aria-hidden="true"></span>
                    "掃描中…"
                </span>
            }.into_any(),
            Some(st) => view! {
                <span class="scan-progress">
                    <span class="spinner" aria-hidden="true"></span>
                    {format!("掃描{}中… {} 項", if st.path.is_empty() { String::new() } else { format!("「{}」", st.path) }, st.processed)}
                    <button class="btn small ghost" on:click=cancel>"取消"</button>
                </span>
            }.into_any(),
            None => view! {
                <button class="btn ghost" on:click=start
                    title=move || if path.get().is_empty() { "掃描整個儲存空間，更新索引並找出遺失的項目" } else { "只掃描目前這個資料夾" }>
                    {move || if path.get().is_empty() { "⟳ 掃描" } else { "⟳ 掃描此資料夾" }}
                </button>
            }.into_any(),
        }}
    }
}
