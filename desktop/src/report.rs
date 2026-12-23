//! `FileTag-log.txt` beside the program: versions, errors and times, for when
//! something does not work on a computer nobody else can see. No names of
//! files or folders. And a message box while there is no window yet.
use crate::system;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::{
    Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

pub const TITLE: &str = "檔案標籤（試用版）";

static OUT: Mutex<Option<File>> = Mutex::new(None);
/// Paths that are taken out of every line.
static HIDDEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Whether the first frame has been drawn.
pub static SEEN: AtomicBool = AtomicBool::new(false);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts a new file, in place of that of the last start.
pub fn start(dir: &Path) {
    hide(dir);
    if let Some(home) = std::env::home_dir() {
        hide(&home);
    }
    *lock(&OUT) = File::create(dir.join("FileTag-log.txt")).ok();
    line(&format!(
        "檔案標籤試用版 {} ({})，{}",
        env!("CARGO_PKG_VERSION"),
        option_env!("GITHUB_SHA").unwrap_or("local"),
        system::name()
    ));
    std::panic::set_hook(Box::new(panicked));
    if log::set_logger(&FromGpui).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

/// Has `path`, however it is written, left out of the log.
pub fn hide(path: &Path) {
    let plain = path.display().to_string();
    if plain.len() < 4 {
        return; // "C:\", "/": says nothing about anybody
    }
    let mut hidden = lock(&HIDDEN);
    // `{:?}` doubles the backslashes.
    hidden.extend([plain.replace('\\', "\\\\"), plain.replace('\\', "/"), plain]);
    hidden.sort_by_key(|s| std::cmp::Reverse(s.len()));
    hidden.dedup();
}

fn clean(text: &str) -> String {
    let hidden = lock(&HIDDEN);
    let text = hidden
        .iter()
        .fold(text.to_string(), |t, h| t.replace(h.as_str(), "[...]"));
    text.replace(['\n', '\r'], " | ")
}

pub fn line(text: &str) {
    let text = clean(text);
    let at = system::age().unwrap_or_default().as_secs_f64();
    if let Some(f) = lock(&OUT).as_mut() {
        // Windows' own editor shows CRLF everywhere.
        let _ = write!(f, "{at:9.3}s  {text}\r\n");
    }
}

/// The program cannot go on.
pub fn give_up(reason: &str, detail: &str) -> ! {
    line(&format!("無法繼續：{reason} {detail}"));
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!("\n\n原因：{detail}")
    };
    system::message(
        TITLE,
        &format!(
            "{reason}{detail}{}",
            if lock(&OUT).is_some() {
                "\n\n細節在程式旁邊的 FileTag-log.txt。"
            } else {
                ""
            }
        ),
    );
    std::process::exit(1)
}

fn panicked(info: &std::panic::PanicHookInfo) {
    let place = info.location().map(|l| {
        // Not where the crate was on the machine that built it.
        let file = l.file().replace('\\', "/");
        let from = file.rmatch_indices('/').nth(2).map_or(0, |(i, _)| i + 1);
        format!("{}:{}", &file[from..], l.line())
    });
    let place = place.unwrap_or_default();
    let thread = std::thread::current();
    // The server part answers such a request with an error and goes on. What
    // it says may contain the name of a file.
    if thread.name().is_some_and(|n| n.starts_with("tokio")) {
        return line(&format!("背景工作發生錯誤：{place}"));
    }
    let what = info.payload_as_str().unwrap_or("?");
    let reason = if SEEN.load(Relaxed) {
        "程式發生錯誤，必須結束。你的檔案沒有被更動。"
    } else {
        "無法開啟視窗。可能是顯示卡的驅動程式太舊，或這台電腦的 Windows 太舊（需要 Windows 10 1703 以上）。"
    };
    give_up(reason, &format!("{what} ({place})"))
}

/// What GPUI has to say: errors, and which graphics card it takes.
struct FromGpui;

impl log::Log for FromGpui {
    fn enabled(&self, m: &log::Metadata) -> bool {
        let to = m.target();
        to.starts_with("gpui_renderer") || to.starts_with("gpui") && m.level() <= log::Level::Warn
    }
    fn log(&self, r: &log::Record) {
        static LINES: AtomicUsize = AtomicUsize::new(0);
        if self.enabled(r.metadata()) && LINES.fetch_add(1, Relaxed) < 200 {
            line(&format!("[{}] {} {}", r.level(), r.target(), r.args()));
        }
    }
    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    #[test]
    fn paths_do_not_get_into_the_log() {
        super::hide(std::path::Path::new("C:\\Users\\王小明\\照片"));
        super::hide(std::path::Path::new("C:\\Users\\王小明"));
        for text in [
            "open C:\\Users\\王小明\\照片: denied",
            "open \"C:\\\\Users\\\\王小明\\\\照片\": denied",
            "open C:/Users/王小明/照片: denied",
            "open C:\\Users\\王小明\\Desktop: denied",
        ] {
            assert!(!super::clean(text).contains("王小明"), "{text}");
        }
    }
}
