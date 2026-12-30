//! Thumbnails of PDF files and videos (§9.8). Those of videos need `ffmpeg`,
//! and are skipped without it unless `FFMPEG_REQUIRED` is set (CI).

mod common;

use axum::http::{header, Method, StatusCode};
use common::*;
use filetag_server::api::AppState;
use filetag_server::config::Config;
use filetag_server::disk::Disks;
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MOMENT: Duration = Duration::from_secs(1);

/// A page of 300 × 400 points with `content`, encoded with `filters`; `forms`
/// follow as objects 5, 6, … and are known to all of them as `/F5`, `/F6`, …
fn pdf(filters: &str, content: &str, forms: &[String]) -> Vec<u8> {
    let names: String = (5..5 + forms.len())
        .map(|i| format!("/F{i} {i} 0 R"))
        .collect();
    let resources = format!("/Resources<</XObject<<{names}>>>>");
    let stream = |extra: &str, s: &str| {
        let length = s.len();
        format!("<<{extra}/Length {length}>>\nstream\n{s}\nendstream")
    };
    let mut objects = vec![
        "<</Type/Catalog/Pages 2 0 R>>".into(),
        "<</Type/Pages/Kids[3 0 R]/Count 1>>".into(),
        format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 400]/Contents 4 0 R{resources}>>"),
        stream(&format!("/Filter[{filters}]"), content),
    ];
    let kind = format!("/Type/XObject/Subtype/Form/BBox[0 0 300 400]{resources}");
    objects.extend(forms.iter().map(|f| stream(&kind, f)));
    let mut out = String::from("%PDF-1.7\n");
    let mut index = String::new();
    for (i, o) in objects.iter().enumerate() {
        index += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{o}\nendobj\n", i + 1);
    }
    let (n, at) = (objects.len() + 1, out.len());
    out += &format!("xref\n0 {n}\n0000000000 65535 f \n{index}");
    out += &format!("trailer\n<</Size {n}/Root 1 0 R>>\nstartxref\n{at}\n%%EOF");
    out.into_bytes()
}

/// The upper half red.
fn red() -> Vec<u8> {
    pdf("", "1 0 0 rg 0 200 300 200 re f", &[])
}

struct World {
    env: Env,
    admin: Client,
    sid: i64,
}

async fn world(change: impl FnOnce(&mut Config)) -> World {
    world_with(change, |_| {}).await
}

/// Also changes the state before the server starts.
async fn world_with(change: impl FnOnce(&mut Config), then: impl FnOnce(&mut AppState)) -> World {
    let itself = Some(env!("CARGO_BIN_EXE_filetag-server").into());
    let env = setup_state(
        |c| {
            c.itself = itself;
            change(c);
        },
        |s| {
            // On a busy machine, too, no disk hangs here that is not meant to.
            s.disks = Arc::new(Disks::new(3 * MOMENT));
            then(s);
        },
    );
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    World { env, admin: a, sid }
}

impl World {
    fn url(&self, path: &str) -> String {
        format!("/api/storages/{}/thumbnail?path={path}", self.sid)
    }

    fn put(&self, path: &str, data: impl AsRef<[u8]>) {
        let path = Path::new(&self.env.root).join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    async fn status(&mut self, path: &str) -> StatusCode {
        let url = self.url(path);
        self.admin.get(&url).await.status
    }

    /// The thumbnail's width and height, and its colour at a quarter of both.
    async fn look(&mut self, path: &str) -> (u32, u32, [u8; 3]) {
        let url = self.url(path);
        let r = self.admin.get(&url).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        let img = image::load_from_memory(&r.body).unwrap().into_rgb8();
        let (w, h) = img.dimensions();
        (w, h, img.get_pixel(w / 4, h / 4).0)
    }

    /// The sizes of the files in the cache.
    fn cached(&self) -> Vec<u64> {
        let dir = self.env.state.cfg.data_dir.join("thumbnails");
        let shards = std::fs::read_dir(dir).into_iter().flatten().flatten();
        shards
            .flat_map(|s| std::fs::read_dir(s.path()).unwrap().flatten())
            .map(|f| f.metadata().unwrap().len())
            .collect()
    }
}

fn is_red([r, g, b]: [u8; 3]) -> bool {
    r > 200 && g < 60 && b < 60
}

#[tokio::test]
async fn the_first_page_of_a_pdf() {
    let mut w = world(|_| {}).await;
    w.put("GameB/a.pdf", red());
    let (width, height, colour) = w.look("GameB/a.pdf").await;
    assert_eq!((width, height), (192, 256));
    assert!(is_red(colour), "{colour:?}");
    assert_eq!(w.cached().len(), 1);

    // Asked for each time, sent when changed.
    let url = w.url("GameB/a.pdf");
    let etag = w.admin.get(&url).await.headers[header::ETAG].clone();
    let known = [("if-none-match", etag.to_str().unwrap())];
    let r = w.admin.req(Method::GET, &url, None, &known).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);

    // For those who may read the file.
    let new = json!({"username": "bob", "password": "password-1"});
    w.admin.post("/api/users", new).await;
    let mut bob = Client::new(&w.env);
    bob.login("bob", "password-1").await;
    assert_eq!(bob.get(&url).await.status, StatusCode::FORBIDDEN);
}

/// A small file can ask for any amount of memory or time. The server goes on,
/// and does not try again whenever somebody opens the folder.
#[tokio::test]
async fn hostile_pdfs_end_and_are_remembered() {
    let mut w = world(|_| {}).await;
    // Four bytes stand for 128 spaces: 448 MiB.
    let spaces = "8120".repeat(3_500_000);
    let filters = "/ASCIIHexDecode/RunLengthDecode";
    w.put("memory.pdf", pdf(filters, &spaces, &[]));
    // Each form draws the next one twice, 40 deep.
    let twice = |i| format!("/F{i} Do /F{i} Do");
    let mut forms: Vec<_> = (6..46).map(twice).collect();
    forms.push(String::new());
    w.put("time.pdf", pdf("", "/F5 Do", &forms));
    w.put("nonsense.pdf", "not a PDF");

    // It is the limit that ends it, not the clock.
    let file = std::fs::File::open(Path::new(&w.env.root).join("memory.pdf")).unwrap();
    let mut draw = Command::new(env!("CARGO_BIN_EXE_filetag-server"));
    let out = draw.arg("draw-pdf").stdin(file).output().unwrap();
    let complaint = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && complaint.contains("memory allocation"));

    for (i, file) in ["memory.pdf", "time.pdf", "nonsense.pdf"]
        .iter()
        .enumerate()
    {
        let start = Instant::now();
        assert_eq!(w.status(file).await, StatusCode::NOT_FOUND, "{file}");
        assert!(start.elapsed() < Duration::from_secs(20), "{file}");
        assert_eq!(w.cached(), vec![0; i + 1], "{file}");
    }
    let start = Instant::now();
    assert_eq!(w.status("time.pdf").await, StatusCode::NOT_FOUND);
    assert!(start.elapsed() < Duration::from_secs(5), "tried again");
    assert_eq!(w.env.state.media_slots.available_permits(), 2);
    // A new version of the file is another matter.
    w.put("time.pdf", red());
    assert!(is_red(w.look("time.pdf").await.2));
}

/// A folder shows the cover that was chosen, else a picture, else a PDF.
#[tokio::test]
async fn covers() {
    let mut w = world(|_| {}).await;
    w.put("New/a.pdf", red());
    assert!(is_red(w.look("New/").await.2));
    w.put("New/b.png", png(40, 30));
    assert!(!is_red(w.look("New/").await.2), "pictures first");

    let url = format!("/api/storages/{}/cover", w.sid);
    let cover = json!({"folder": "New", "image": "New/a.pdf"});
    let r = w.admin.put(&url, cover).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(is_red(w.look("New/").await.2));
}

/// Only browsers show AVIF pictures. One is no cover, and a folder that has
/// got one all the same (before that was refused) shows what it would without.
#[tokio::test]
async fn no_cover_without_a_thumbnail() {
    let mut w = world(|_| {}).await;
    w.put("New/a.pdf", red());
    w.put("New/b.png", png(40, 30));
    w.put("New/c.avif", "only browsers show these");
    let url = format!("/api/storages/{}/cover", w.sid);
    let cover = |image: &str| json!({"folder": "New", "image": image});
    let r = w.admin.put(&url, cover("New/a.pdf")).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let id: i64 = w
        .env
        .db
        .read_sync(|c| {
            let sql = "SELECT id FROM files WHERE path='New/'";
            Ok(c.query_row(sql, [], |r| r.get(0))?)
        })
        .unwrap();
    let by_id = format!("/api/files/{id}/thumbnail");
    let avif = json!({"thumbnail_path": "New/c.avif"});
    for (url, body) in [(&url, cover("New/c.avif")), (&by_id, avif)] {
        let r = w.admin.put(url, body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{url}");
        assert!(is_red(w.look("New/").await.2), "the cover there was");
    }
    w.env
        .db
        .write_sync(|c| {
            let sql = "UPDATE files SET path='New/c.avif' WHERE path='New/a.pdf'";
            assert_eq!(c.execute(sql, [])?, 1);
            Ok(())
        })
        .unwrap();
    assert_eq!(w.look("New/").await.0, 40, "the first picture");
}

fn ffmpeg(args: &str, out: &Path) {
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args.split(' '))
        .arg(out)
        .status();
    assert!(ok.unwrap().success());
}

/// Nobody has the right to have videos converted here, and nothing could.
#[tokio::test]
async fn a_frame_of_a_video() {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        let required = std::env::var_os("FFMPEG_REQUIRED").is_some();
        assert!(!required, "ffmpeg is missing");
        eprintln!("skipped: no ffmpeg");
        return;
    }
    let mut w = world(|_| {}).await;
    let root = Path::new(&w.env.root).to_path_buf();
    // Black at first, and in the short one for as long as ffmpeg can see
    // without decoding more than single pictures: only the first is one.
    let dark = |seconds: u32, distance: u32, name: &str| {
        let filter = format!("drawbox=c=black:t=fill:enable='lt(t,{seconds})'");
        let length = seconds + 10;
        let source = format!("-f lavfi -i testsrc2=s=320x180:r=5:d={length}");
        let args = format!("{source} -vf {filter} -c:v mpeg4 -g {distance}");
        ffmpeg(&args, &root.join(name));
    };
    dark(55, 2, "film.avi");
    dark(1, 250, "clip.mkv");
    for name in ["film.avi", "clip.mkv"] {
        let url = w.url(name);
        let r = w.admin.get(&url).await;
        assert_eq!(r.status, StatusCode::OK, "{name}");
        let img = image::load_from_memory(&r.body).unwrap().into_luma8();
        assert_eq!(img.dimensions(), (256, 144));
        let bright = img.pixels().filter(|p| p.0[0] > 60).count();
        assert!(bright > 256 * 144 / 4, "{name}: {bright}");
    }

    // To ffmpeg, this is a program that opens another file.
    let list = format!(
        "ffconcat version 1.0\nfile '{}'\n",
        root.join("clip.mkv").display()
    );
    w.put("list.mp4", list);
    assert_eq!(w.status("list.mp4").await, StatusCode::NOT_FOUND);
}

/// Videos wait for their turn, but not for all of those that another user asked
/// for.
#[cfg(unix)]
#[tokio::test]
async fn nobody_takes_all_the_places() {
    let mut w = world(|c| c.ffmpeg = program(c, "sleep 0.2; exit 1")).await;
    for i in 0..10 {
        w.put(&format!("{i}.mp4"), "a video");
    }
    w.put("GameB/mine.mp4", "a video");
    let new = json!({"username": "bob", "password": "password-1"});
    let bob = w.admin.post("/api/users", new).await.json()["id"].clone();
    let read = json!({"principal_type": "user", "principal_id": bob, "resource_type": "system",
        "grant": {"read": true}});
    let r = w.admin.post("/api/permissions", read).await;
    assert!(r.status.is_success());
    let mut bob = Client::new(&w.env);
    bob.login("bob", "password-1").await;

    let mut all = tokio::task::JoinSet::new();
    for i in 0..10 {
        let (url, mut c) = (w.url(&format!("{i}.mp4")), Client::new(&w.env));
        c.cookies = bob.cookies.clone();
        all.spawn(async move { c.get(&url).await.status });
    }
    while w.env.state.media_slots.available_permits() > 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(w.status("GameB/mine.mp4").await, StatusCode::NOT_FOUND);
    let before = std::iter::from_fn(|| all.try_join_next()).count();
    assert!(before <= 5, "after {before} of the other's");
}

/// Something else that never ends. Nothing is known about the file then.
#[tokio::test]
async fn waiting_has_an_end() {
    let mut w = world(|_| {}).await;
    w.put("a.mp4", "a video");
    let slots = w.env.state.media_slots.clone();
    let _places = slots.acquire_many(2).await.unwrap();
    tokio::time::pause();
    assert_eq!(w.status("a.mp4").await, StatusCode::NOT_FOUND);
    assert_eq!(w.cached(), [0; 0]);
}

/// A program that takes the place of ffmpeg.
#[cfg(unix)]
fn program(c: &Config, script: &str) -> std::path::PathBuf {
    named(c, "ffmpeg", script)
}

/// A program for the server to run, by its `name`.
#[cfg(unix)]
fn named(c: &Config, name: &str, script: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = c.data_dir.join(name);
    std::fs::create_dir_all(&c.data_dir).unwrap();
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// A picture that another copy of the program makes the thumbnail of: noise,
/// coded without loss.
#[cfg(unix)]
fn lossless() -> Vec<u8> {
    let mut seed = 1u32;
    let img = image::RgbaImage::from_fn(300, 300, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        image::Rgba(seed.to_be_bytes())
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::WebP).unwrap();
    out.into_inner()
}

/// The other copy has its time, and is ended then. For a picture that says how
/// busy the machine is, not what the file is: it has no thumbnail until the
/// cache is tidied next, within the hour, and not for a day as one that cannot
/// be drawn.
#[cfg(unix)]
#[tokio::test]
async fn a_picture_that_is_not_drawn_in_time() {
    let slow = |c: &mut Config| c.itself = Some(named(c, "itself", "exec sleep 60"));
    let mut w = world_with(slow, |s| s.picture_wait = MOMENT / 2).await;
    w.put("slow.webp", lossless());
    w.put("none.webp", "RIFF....WEBP");
    let start = Instant::now();
    let late = StatusCode::SERVICE_UNAVAILABLE;
    assert_eq!(w.status("slow.webp").await, late);
    assert!(start.elapsed() < 10 * MOMENT, "{:?}", start.elapsed());
    // Not each time somebody opens the folder: a file that keeps the program
    // busy would take the place of others for as long.
    assert_eq!(w.status("slow.webp").await, StatusCode::NOT_FOUND);
    assert_eq!(w.status("none.webp").await, StatusCode::NOT_FOUND);
    assert_eq!(w.cached(), [0, 0]);
    let cache = w.env.state.cfg.data_dir.join("thumbnails");
    filetag_server::maintenance::evict_thumbnails(&cache, u64::MAX);
    assert_eq!(w.cached(), [0]);
    assert_eq!(w.status("none.webp").await, StatusCode::NOT_FOUND);
    assert_eq!(w.status("slow.webp").await, late, "not tried again");
    let slots = &w.env.state.thumb_slots;
    let all = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 4));
    assert_eq!(slots.available_permits(), all);
}

/// A PNG of one pixel whose palette has four bytes, not a multiple of three:
/// its decoder panics.
#[rustfmt::skip]
const ODD_PALETTE: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x03, 0x00, 0x00, 0x00, 0x28, 0xcb, 0x34,
    0xbb, 0x00, 0x00, 0x00, 0x04, 0x50, 0x4c, 0x54, 0x45, 0x01, 0x02, 0x03, 0x04, 0x23, 0xdb, 0x8a,
    0xab, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60, 0x00, 0x00, 0x00,
    0x02, 0x00, 0x01, 0x48, 0xaf, 0xa4, 0x71, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

/// An animated WebP picture with a frame of one pixel, in which there are
/// 64 × 64: that decoder panics, too.
#[rustfmt::skip]
const LARGER_FRAME: &[u8] = &[
    0x52, 0x49, 0x46, 0x46, 0x78, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38, 0x58,
    0x0a, 0x00, 0x00, 0x00, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0x4e,
    0x49, 0x4d, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0x4e, 0x4d, 0x46,
    0x4c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x64, 0x00, 0x00, 0x02, 0x41, 0x4c, 0x50, 0x48, 0x02, 0x00, 0x00, 0x00, 0x00, 0xff, 0x56, 0x50,
    0x38, 0x20, 0x2a, 0x00, 0x00, 0x00, 0x90, 0x03, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x00, 0x40, 0x00,
    0x3f, 0xfd, 0xfe, 0xff, 0x7f, 0xbf, 0xbb, 0xb8, 0xb2, 0x22, 0x08, 0x03, 0xf0, 0x3f, 0x89, 0x69,
    0x00, 0x00, 0x10, 0x37, 0x53, 0x50, 0x05, 0x78, 0x85, 0xb9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// A decoder that panics says that the file cannot be drawn, like any other
/// error, wherever it runs: that is remembered, and all the places are free.
#[tokio::test]
async fn a_decoder_that_panics() {
    let mut w = world(|_| {}).await;
    let free = w.env.state.thumb_slots.available_permits();
    for (i, (name, data)) in [("a.png", ODD_PALETTE), ("b.webp", LARGER_FRAME)]
        .into_iter()
        .enumerate()
    {
        w.put(name, data);
        for _ in 0..2 {
            assert_eq!(w.status(name).await, StatusCode::NOT_FOUND, "{name}");
            assert_eq!(w.cached(), vec![0; i + 1], "{name}");
        }
    }
    assert_eq!(w.env.state.thumb_slots.available_permits(), free);
}

/// The other copy has read a file from anywhere. What it writes is kept and
/// shown only if it begins as a thumbnail does: a JPEG or PNG picture, of no
/// more pixels than were asked for.
#[cfg(unix)]
#[tokio::test]
async fn what_the_other_copy_writes_is_looked_at() {
    let script = "cat > /dev/null; cat \"$0.out\"";
    let mut w = world(|c| c.itself = Some(named(c, "itself", script))).await;
    let out = w.env.state.cfg.data_dir.join("itself.out");
    let small = png(40, 30);
    let gif = b"GIF89a\x28\0\x1e\0\0\0\0\x3b";
    for (name, written, status) in [
        // Megabytes of pixels for whoever shows it, in a few thousand bytes.
        ("large.webp", &png(1024, 1024)[..], StatusCode::NOT_FOUND),
        ("more.webp", &png(257, 30), StatusCode::NOT_FOUND),
        ("start.webp", &small[..8], StatusCode::NOT_FOUND),
        ("cut.webp", &small[..20], StatusCode::NOT_FOUND),
        ("other.webp", gif, StatusCode::NOT_FOUND),
        ("good.webp", &small, StatusCode::OK),
    ] {
        std::fs::write(&out, written).unwrap();
        w.put(name, lossless());
        assert_eq!(w.status(name).await, status, "{name}");
    }
    let mut kept = w.cached();
    kept.sort();
    assert_eq!(kept, [0, 0, 0, 0, 0, small.len() as u64]);
}

/// Two people ask for the same thumbnail at the same time. One of the programs
/// fails, after the other has made it: that one is kept, and shown to both.
#[cfg(unix)]
#[tokio::test]
async fn a_failure_does_not_replace_a_thumbnail() {
    // The first to run waits to be told, and fails.
    let script = "if mkdir \"$0.first\" 2> /dev/null; then \
                  while ! [ -e \"$0.go\" ]; do sleep 0.05; done; exit 1; fi; \
                  cat > /dev/null; cat \"$0.out\"";
    let two = |s: &mut AppState| s.thumb_slots = Arc::new(tokio::sync::Semaphore::new(2));
    let set = |c: &mut Config| c.itself = Some(named(c, "itself", script));
    let mut w = world_with(set, two).await;
    let beside = |end: &str| w.env.state.cfg.data_dir.join(format!("itself.{end}"));
    let (first, go) = (beside("first"), beside("go"));
    std::fs::write(beside("out"), png(40, 30)).unwrap();
    w.put("a.webp", lossless());
    let url = w.url("a.webp");
    let mut other = admin(&w.env).await;
    let fails = async {
        let failed = other.get(&url).await.status;
        assert_eq!(failed, StatusCode::OK, "the thumbnail that there is");
    };
    let works = async {
        while !first.exists() {
            tokio::time::sleep(MOMENT / 100).await;
        }
        assert_eq!(w.status("a.webp").await, StatusCode::OK);
        std::fs::write(&go, "").unwrap();
    };
    let both = async { tokio::join!(fails, works) };
    let ended = tokio::time::timeout(30 * MOMENT, both).await;
    ended.expect("both are answered");
    assert_eq!(w.status("a.webp").await, StatusCode::OK);
    assert_eq!(w.cached().len(), 1);
}

/// A copy of the program that is refused memory ends with a signal, and on
/// many systems that leaves a file with all it had: hundreds of MiB for each
/// crafted file somebody looks at. Not these, whatever the server may leave.
#[cfg(target_os = "linux")]
#[test]
fn the_other_copies_leave_no_core() {
    use std::io::Write;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Stdio;
    let dir = tempfile::tempdir().unwrap();
    let start = |args: &[&str]| {
        let mut draw = Command::new(env!("CARGO_BIN_EXE_filetag-server"));
        draw.args(args).current_dir(dir.path());
        draw.stdin(Stdio::piped()).stderr(Stdio::null());
        // As large as this account may have them.
        let cores = || {
            let mut limit = std::mem::MaybeUninit::uninit();
            // SAFETY: both only take the limit, which the first one fills in.
            unsafe {
                if libc::getrlimit(libc::RLIMIT_CORE, limit.as_mut_ptr()) == 0 {
                    let mut limit = limit.assume_init();
                    limit.rlim_cur = limit.rlim_max;
                    libc::setrlimit(libc::RLIMIT_CORE, &limit);
                }
            }
            Ok(())
        };
        // SAFETY: nothing but those two calls, which may be made there.
        unsafe { draw.pre_exec(cores) };
        draw.spawn().unwrap()
    };
    // While they wait for their file, and so before they have read any of it.
    for args in [&["draw-pdf"][..], &["draw-picture", "256", "100000000"]] {
        let mut draw = start(args);
        let limits = format!("/proc/{}/limits", draw.id());
        let end = Instant::now() + 10 * MOMENT;
        loop {
            let limits = std::fs::read_to_string(&limits).unwrap();
            let cores = limits.lines().find(|l| l.starts_with("Max core file size"));
            let cores: Vec<_> = cores.unwrap().split_whitespace().skip(4).collect();
            if cores == ["0", "0", "bytes"] {
                break;
            }
            assert!(Instant::now() < end, "{args:?}: {cores:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(draw.stdin.take());
        assert!(!draw.wait().unwrap().success());
    }
    // One that ends so, where the system would put the file beside it.
    let mut draw = start(&["draw-picture", "256", "100000"]);
    let _ = draw.stdin.take().unwrap().write_all(&png(600, 300));
    assert_eq!(draw.wait().unwrap().signal(), Some(libc::SIGABRT));
    let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The files are not to blame when the server is stopped, and the programs with
/// it. ffmpeg then ends by itself, with 255.
#[cfg(unix)]
#[tokio::test]
async fn programs_ended_by_others() {
    for (script, cached) in [
        ("kill -TERM $$", 0),
        ("kill -KILL $$", 0),
        ("exit 255", 0),
        ("kill -ABRT $$", 1),
        ("exit 1", 1),
        // Ended by us, each time: it takes too long.
        ("exec sleep 60", 1),
    ] {
        let mut w = world(|c| c.ffmpeg = program(c, script)).await;
        w.put("a.mp4", "a video");
        assert_ne!(w.status("a.mp4").await, StatusCode::OK);
        assert_eq!(w.cached().len(), cached, "{script}");
    }
}

/// A video of a few hundred bytes can make ffmpeg ask for gigabytes.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn programs_get_little_memory() {
    let script = "sleep 0.3; ulimit -d >> $0.limit; exit 1";
    let mut w = world(|c| c.ffmpeg = program(c, script)).await;
    w.put("a.mp4", "a video");
    w.status("a.mp4").await;
    let limits = w.env.state.cfg.data_dir.join("ffmpeg.limit");
    let limits = std::fs::read_to_string(limits).unwrap();
    assert!(limits.lines().all(|l| l == "1048576"), "{limits}");
}

/// A thumbnail shows what is in a file, so the cache is for the server's
/// account alone, whoever else has one on the machine.
#[cfg(unix)]
#[tokio::test]
async fn what_is_kept_is_for_the_server_only() {
    use std::os::unix::fs::PermissionsExt;
    let mut w = world(|_| {}).await;
    assert_eq!(w.status("GameA/art/pic.png").await, StatusCode::OK);
    let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
    let inside = |p: &Path| -> Vec<_> {
        let all = std::fs::read_dir(p).unwrap().flatten();
        all.map(|e| e.path()).collect()
    };
    let dir = w.env.state.cfg.data_dir.join("thumbnails");
    let shards = inside(&dir);
    let kept = inside(&shards[0]);
    assert_eq!((shards.len(), kept.len()), (1, 1));
    assert_eq!((mode(&dir), mode(&shards[0])), (0o700, 0o700));
    assert_eq!(mode(&kept[0]), 0o600);
}

/// What the browser is given to ask with is made with a secret. The name in
/// the cache is not: it comes from where the picture really is, which a link
/// does not tell, and whoever had it could try the names of folders at home.
#[cfg(unix)]
#[tokio::test]
async fn an_etag_does_not_tell_where_a_picture_is() {
    let mut w = world(|_| {}).await;
    let link = Path::new(&w.env.root).join("GameB/link.png");
    std::os::unix::fs::symlink("../GameA/art/pic.png", link).unwrap();
    let url = w.url("GameB/link.png");
    let r = w.admin.get(&url).await;
    assert_eq!(r.status, StatusCode::OK);
    let etag = r.headers[header::ETAG].to_str().unwrap().to_string();
    let dir = w.env.state.cfg.data_dir.join("thumbnails");
    let shards = std::fs::read_dir(dir).unwrap().flatten();
    let kept: Vec<_> = shards
        .flat_map(|s| std::fs::read_dir(s.path()).unwrap().flatten())
        .map(|f| f.file_name().into_string().unwrap())
        .collect();
    assert_eq!(kept.len(), 1);
    assert!(!etag.contains(&kept[0]), "{etag}");

    // It still spares sending the picture again, until that changes.
    let known = [("if-none-match", &*etag)];
    let r = w.admin.req(Method::GET, &url, None, &known).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert_eq!(r.headers[header::ETAG], *etag);
    w.put("GameA/art/pic.png", png(300, 600));
    let r = w.admin.req(Method::GET, &url, None, &known).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_ne!(r.headers[header::ETAG], *etag);
}

/// What a link's name makes of a file says nothing about the file itself.
#[cfg(unix)]
#[tokio::test]
async fn a_link_with_another_ending() {
    let mut w = world(|_| {}).await;
    let link = Path::new(&w.env.root).join("GameA/art/pic.pdf");
    std::os::unix::fs::symlink("pic.png", link).unwrap();
    assert_eq!(w.status("GameA/art/pic.pdf").await, StatusCode::NOT_FOUND);
    assert_eq!(w.status("GameA/art/pic.png").await, StatusCode::OK);
}

/// Files that cannot be opened take the places of nobody else, and are not
/// remembered as having no thumbnail.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_that_hangs_holds_up_no_others() {
    let mut w = world(|c| c.ffmpeg = program(c, "exit 1")).await;
    let other = w.env._dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    for name in ["b.mp4", "c.mp4"] {
        std::fs::write(other.join(name), "a video").unwrap();
    }
    let other = json!({"name": "other", "type": "local", "root_path": other});
    let other = w.admin.post("/api/storages", other).await.json()["id"].clone();

    for (i, (name, healthy)) in [("a.mp4", "b.mp4"), ("a.pdf", "c.mp4")]
        .into_iter()
        .enumerate()
    {
        w.put(name, "a file");
        let lease = hold_up(&Path::new(&w.env.root).join(name));
        let mut viewers = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let (url, mut c) = (w.url(name), Client::new(&w.env));
            c.cookies = w.admin.cookies.clone();
            viewers.spawn(async move { c.get(&url).await.status });
        }
        tokio::time::sleep(MOMENT / 5).await;
        assert_eq!(w.env.state.media_slots.available_permits(), 2);
        let healthy = format!("/api/storages/{other}/thumbnail?path={healthy}");
        let healthy = tokio::time::timeout(2 * MOMENT, w.admin.get(&healthy)).await;
        assert_eq!(healthy.unwrap().status, StatusCode::NOT_FOUND);
        for status in viewers.join_all().await {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }
        assert_eq!(w.cached(), vec![0; i + 1], "only of the healthy disk");
        drop(lease);
        tokio::time::sleep(MOMENT / 5).await;
    }
}

/// The program fails because the disk does: that says nothing about the file.
/// Nor does it if the disk answers again by the time we ask.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_that_fails_during_the_work() {
    // From then on, the file cannot be opened any more.
    let script = "cd ${0%/*}/library && mv hangs a.mp4; exit 1";
    let mut w = world(|c| c.ffmpeg = program(c, script)).await;
    w.put("a.mp4", "a video");
    w.put("hangs", "a video");
    let hangs = Path::new(&w.env.root).join("hangs");
    let first = hold_up(&hangs);
    assert_eq!(w.status("a.mp4").await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(w.cached(), [0; 0]);
    drop(first);
    tokio::time::sleep(MOMENT / 5).await;

    w.put("a.mp4", "a video");
    w.put("hangs", "a video");
    let second = hold_up(&hangs);
    std::thread::spawn(move || {
        std::thread::sleep(2 * MOMENT);
        drop(second);
    });
    assert_eq!(w.status("a.mp4").await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(w.cached(), [0; 0]);
}

/// Starting the program can hang as well. Whoever asked does not wait for it,
/// nor is the disk of the file to blame.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_program_that_cannot_start() {
    use std::os::fd::AsRawFd;
    let mut w = world(|c| c.ffmpeg = program(c, "exit 1")).await;
    w.put("a.mp4", "a video");
    let lease = hold_up(&w.env.state.cfg.ffmpeg);
    let (url, mut c) = (w.url("a.mp4"), Client::new(&w.env));
    c.cookies = w.admin.cookies.clone();
    let viewer = tokio::spawn(async move { c.get(&url).await.status });
    tokio::time::sleep(4 * MOMENT).await;
    let folder = format!("/api/files?storage_id={}", w.sid);
    let folder = tokio::time::timeout(MOMENT, w.admin.get(&folder)).await;
    assert_eq!(folder.unwrap().status, StatusCode::OK);
    assert_eq!(viewer.await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(w.env.state.media_slots.available_permits(), 2);
    assert_eq!(w.cached(), [0; 0]);
    // The program waits with a copy of it: closing ours changes nothing.
    // SAFETY: touches no memory.
    unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
}

/// Without ffmpeg there is an icon, and thumbnails once it is installed.
#[tokio::test]
async fn a_missing_ffmpeg_is_not_remembered() {
    let mut w = world(|c| c.ffmpeg = "no-such-program".into()).await;
    w.put("a.mp4", "a video");
    assert_eq!(w.status("a.mp4").await, StatusCode::NOT_FOUND);
    assert_eq!(w.cached(), [0; 0]);
}
