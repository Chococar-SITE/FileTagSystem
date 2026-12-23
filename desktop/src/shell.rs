//! The window: a page with one button, then the browser; below, one line about
//! this process.
use crate::{
    browser::{Browser, ChooseFolder},
    local::{self, Client},
    look::{FONT, button, palette},
    report, system,
};
use filetag_server::api::Site;
use gpui::{prelude::*, *};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Where the open database is found when the program ends.
pub type Open = Arc<Mutex<Option<Arc<Site>>>>;

pub struct Shell {
    data: PathBuf,
    rt: tokio::runtime::Handle,
    open: Open,
    client: Option<Arc<Client>>,
    browser: Option<Entity<Browser>>,
    /// The system's dialog has been asked for and has not answered yet.
    choosing: bool,
    busy: bool,
    problem: SharedString,
    memory: SharedString,
    /// Graphics card and time to the first frame.
    facts: SharedString,
}

fn memory() -> String {
    let mb = |n: u64| n.div_ceil(1 << 20);
    let own = if cfg!(windows) { "私有" } else { "自有" };
    system::memory().map_or("記憶體：不明".into(), |m| {
        format!("記憶體 {} MB（{own} {} MB）", mb(m.resident), mb(m.own))
    })
}

impl Shell {
    pub fn new(
        data: PathBuf,
        rt: tokio::runtime::Handle,
        open: Open,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();
        cx.on_next_frame(window, |this, window, cx| this.first_frame(window, cx));
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let now: SharedString = memory().into();
                let shown = this.update(cx, |this, cx| {
                    if this.memory != now {
                        this.memory = now;
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
        })
        .detach();
        Shell {
            data,
            rt,
            open,
            client: None,
            browser: None,
            choosing: false,
            busy: false,
            problem: "".into(),
            memory: memory().into(),
            facts: "".into(),
        }
    }

    fn first_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        report::SEEN.store(true, std::sync::atomic::Ordering::Relaxed);
        let took = system::age().unwrap_or_default().as_secs_f64();
        let card = match window.gpu_specs() {
            // Where there is no other, Windows does not mark it as software.
            Some(g) if g.is_software_emulated || g.device_name.contains("Basic Render") => {
                format!("{}（軟體模擬）", g.device_name)
            }
            Some(g) => g.device_name,
            None => "不明".into(),
        };
        self.facts = format!("顯示卡：{card}　第一個畫面 {took:.2} 秒").into();
        self.memory = memory().into();
        let scale = window.scale_factor();
        report::line(&format!(
            "第一個畫面 {took:.3} 秒，{}，{}，縮放 {scale}",
            self.memory, self.facts
        ));
        cx.notify();
    }

    /// Asks for a folder with the system's own dialog. Only once: GPUI would
    /// show one for each click of a double-click, one after the other.
    fn choose(&mut self, cx: &mut Context<Self>) {
        if self.choosing || self.busy {
            return;
        }
        self.choosing = true;
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("選擇要看的資料夾".into()),
        });
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            this.update(cx, |this, cx| {
                this.choosing = false;
                match answer {
                    Ok(Ok(Some(folders))) => {
                        if let Some(f) = folders.into_iter().next() {
                            this.open(f, cx)
                        }
                    }
                    Ok(Ok(None)) | Err(_) => {}
                    Ok(Err(e)) => this.fail("無法開啟選擇資料夾的視窗", &e, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    fn fail(&mut self, what: &str, e: &anyhow::Error, cx: &mut Context<Self>) {
        report::line(&format!("{what}：{e:#}"));
        self.problem = format!("{what}：{e:#}").into();
        self.browser = None;
        self.busy = false;
        cx.notify();
    }

    pub fn open(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        report::hide(&folder);
        self.busy = true;
        self.problem = "".into();
        let (client, data, open) = (self.client.clone(), self.data.clone(), self.open.clone());
        let work = self.rt.spawn(async move {
            let client = match client {
                Some(c) => c,
                None => {
                    let (c, site) = local::open(&data).await?;
                    *open.lock().unwrap() = Some(site);
                    c
                }
            };
            let library = client.library(&folder).await;
            anyhow::Ok((client, library))
        });
        cx.spawn(async move |this, cx| {
            let done = work.await;
            this.update(cx, |this, cx| {
                let library = match done {
                    Ok(Ok((client, library))) => {
                        this.client = Some(client);
                        library
                    }
                    Ok(Err(e)) => {
                        return this.fail("無法開啟 FileTag-trial-data 裡的資料庫", &e, cx);
                    }
                    Err(e) => {
                        return this.fail("無法開啟 FileTag-trial-data 裡的資料庫", &e.into(), cx);
                    }
                };
                match (library, &this.client) {
                    (Ok(st), Some(client)) => {
                        let (client, rt) = (client.clone(), this.rt.clone());
                        let b = cx.new(|cx| Browser::new(client, rt, st, cx));
                        cx.subscribe(&b, |this, _, _: &ChooseFolder, cx| this.choose(cx))
                            .detach();
                        this.browser = Some(b);
                        this.busy = false;
                        report::line(&format!("資料夾已開啟，{}", memory()));
                    }
                    (Err(e), _) => this.fail("無法開啟這個資料夾", &e, cx),
                    (Ok(_), None) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    #[cfg(test)]
    pub fn browser(&self) -> Option<Entity<Browser>> {
        self.browser.clone()
    }
    #[cfg(test)]
    pub fn client(&self) -> Option<Arc<Client>> {
        self.client.clone()
    }

    fn start_page(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let p = palette(window, cx);
        let beside = format!("資料會放在：{}", self.data.display());
        let temporary = std::env::temp_dir()
            .canonicalize()
            .and_then(|t| Ok(self.data.canonicalize()?.starts_with(t)))
            .unwrap_or(false);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .px_6()
            .child(div().text_2xl().child(report::TITLE))
            .child("這是用來測試視窗、中文與輸入法的版本。它只會讀取你選的資料夾，不會更動裡面的檔案。")
            .child(
                div()
                    .id("choose")
                    .my_4()
                    .px_6()
                    .py_3()
                    .rounded_md()
                    .bg(rgb(0x1a56c4))
                    .text_color(rgb(0xffffff))
                    .text_lg()
                    .map(|b| match self.busy {
                        true => b.opacity(0.6).child("開啟中…"),
                        false => b
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x2f6de0)))
                            .child("選擇要看的資料夾")
                            .on_click(cx.listener(|this, _, _, cx| this.choose(cx))),
                    }),
            )
            .when(!self.problem.is_empty(), |d| {
                d.child(div().text_color(rgb(p.bad)).child(self.problem.clone()))
            })
            .when(temporary, |d| {
                d.child(
                    div()
                        .text_color(rgb(p.bad))
                        .child("程式正在暫存資料夾裡執行。請先把 zip 解壓縮，再執行解壓縮後的程式。"),
                )
            })
            .child(div().text_xs().text_color(rgb(p.dim)).child(beside))
            .child(
                button("start-dark", "深色／淺色", false, p)
                    .text_color(rgb(p.dim))
                    .on_click(move |_, _, cx| crate::look::choose(!p.dark, cx)),
            )
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(window, cx);
        let page = match &self.browser {
            Some(b) => div().flex_1().min_h_0().child(b.clone()),
            None => self.start_page(window, cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(p.bg))
            .text_color(rgb(p.fg))
            .text_sm()
            .font_family(FONT)
            .child(page)
            .child(
                div()
                    .h(px(26.))
                    .flex_none()
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_4()
                    .border_t_1()
                    .border_color(rgb(p.line))
                    .text_xs()
                    .text_color(rgb(p.dim))
                    .child(self.memory.clone())
                    .child(self.facts.clone()),
            )
    }
}
