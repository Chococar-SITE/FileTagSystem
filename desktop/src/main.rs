//! 檔案標籤，Windows 試用版: does GPUI draw a window there, is Chinese right,
//! does the input method work, how much memory? The data goes into one folder
//! beside the program ([`DATA`]) and nowhere else; no port; nothing from the environment.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]
#![recursion_limit = "256"]

mod browser;
mod input;
mod local;
mod look;
mod report;
mod shell;
mod system;
#[cfg(test)]
mod tests;
mod thumbs;

use gpui::{App, AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

/// Not `data`, the name an installed server gives its own folder: beside such
/// a server this program would open, migrate and maintain the live database.
const DATA: &str = "FileTag-trial-data";

/// The folder beside the program, for this program alone.
fn data_folder(beside: &Path) -> (PathBuf, File) {
    let data = beside.join(DATA);
    let made = std::fs::create_dir_all(&data).and_then(|()| {
        let mut open = File::options();
        open.write(true).create(true).truncate(false);
        open.open(data.join("lock"))
    });
    let lock = made.unwrap_or_else(|e| {
        report::give_up(
            "無法寫入程式旁邊的 FileTag-trial-data 資料夾。請把程式解壓縮到可以寫入的地方，例如「下載」裡的一個新資料夾，再執行一次。",
            &e.to_string(),
        )
    });
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => report::give_up("這個程式已經開著了。", ""),
        // Some network folders know no locks.
        Err(TryLockError::Error(_)) => {}
    }
    (data, lock)
}

fn main() {
    let program = std::env::current_exe().unwrap_or_default();
    let beside = program.parent().unwrap_or(Path::new(".")).to_path_buf();
    // First the lock: a second start must leave the log of the first alone.
    let (data, _lock) = data_folder(&beside);
    report::start(&beside);
    // For the test in GitHub Actions: a folder without the dialog.
    let mut args = std::env::args_os().skip(1);
    let folder = args.next().filter(|a| a == "--test-open");
    let folder = folder.and(args.next()).map(PathBuf::from);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap_or_else(|e| report::give_up("無法啟動程式。", &e.to_string()));
    let rt = runtime.handle().clone();
    report::line("準備開啟視窗");
    gpui_platform::application().run(move |cx: &mut App| {
        input::bind(cx);
        let screen = cx.primary_display().map(|d| d.bounds().size);
        let mut wanted = size(px(1200.), px(780.));
        if let Some(screen) = screen {
            wanted = wanted.min(&screen.map(|side| side * 0.9));
        }
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, wanted, cx))),
            titlebar: Some(TitlebarOptions {
                title: Some(report::TITLE.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let open = shell::Open::default();
        let (rt2, open2) = (rt.clone(), open.clone());
        let window = cx.open_window(options, move |window, cx| {
            cx.new(|cx| {
                let mut shell = shell::Shell::new(data, rt2, open2, window, cx);
                if let Some(folder) = folder {
                    shell.open(folder, cx);
                }
                shell
            })
        });
        cx.spawn(async move |_| {
            if let Err(e) = window.await {
                report::give_up("無法開啟視窗。", &format!("{e:#}"));
            }
        })
        .detach();

        // GPUI gives handlers of its own 200 ms, too little for a slow stick;
        // without this the latest changes may be in the `-wal` file.
        let close = move || {
            let site = open.lock().ok().and_then(|mut s| s.take());
            if let Some(site) = site {
                site.wind_down();
                rt.block_on(site.close());
                report::line("資料庫已關閉");
            }
        };
        let close2 = close.clone();
        cx.on_window_closed(move |cx, _| {
            if cx.windows().is_empty() {
                close();
                cx.quit();
            }
        })
        .detach();
        // Signing out of Windows.
        cx.on_app_quit(move |_| {
            close2();
            async {}
        })
        .detach();
        cx.activate(true);
    });
    report::line("程式正常結束");
    // Not waiting for calls to a disk that does not answer.
    std::process::exit(0)
}
