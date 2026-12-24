//! A network mount that stops answering while its files are open. Then even
//! closing them hangs, which a lease (see `common`) cannot show: this takes a
//! file system of our own (FUSE), and the right to mount it. Skipped without,
//! unless `FUSE_REQUIRED` is set (CI).
#![cfg(target_os = "linux")]

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use filetag_server::config::Config;
use filetag_server::disk::Disks;
use serde_json::json;
use std::ffi::CString;
use std::fs::File;
use std::future::Future;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

const MOMENT: Duration = Duration::from_secs(1);
const NAMES: [&str; 4] = ["a.mp4", "b.mp4", "c.mp4", "d.mp4"];
const SIZE: u64 = 4 << 20;

/// Files of zeros at `at`.
struct Mount {
    at: CString,
    hangs: Arc<AtomicBool>,
}

impl Mount {
    fn new(at: &Path) -> Option<Mount> {
        std::fs::create_dir(at).unwrap();
        let at = CString::new(at.to_str().unwrap()).unwrap();
        let device = File::options().read(true).write(true).open("/dev/fuse");
        let mounted = device.ok().filter(|device| {
            let fd = device.as_raw_fd();
            let options = format!("fd={fd},rootmode=40000,user_id=0,group_id=0,allow_other");
            let options = CString::new(options).unwrap();
            // SAFETY: all of them end with a zero, and live until it returns.
            let failed = unsafe {
                let (name, kind) = (c"dead".as_ptr(), c"fuse".as_ptr());
                libc::mount(name, at.as_ptr(), kind, 0, options.as_ptr().cast())
            };
            failed == 0
        });
        let Some(device) = mounted else {
            assert!(std::env::var_os("FUSE_REQUIRED").is_none(), "cannot mount");
            eprintln!("skipped: cannot mount a file system");
            return None;
        };
        let hangs = Arc::new(AtomicBool::new(false));
        let h2 = hangs.clone();
        std::thread::spawn(move || serve(device, &h2));
        Some(Mount { at, hangs })
    }

    /// Answers nothing for 20 seconds, or while what is returned is `true`.
    fn hang(&self) -> Arc<AtomicBool> {
        let hangs = self.hangs.clone();
        hangs.store(true, SeqCst);
        std::thread::spawn(move || {
            std::thread::sleep(20 * MOMENT);
            hangs.store(false, SeqCst);
        });
        self.hangs.clone()
    }
}

impl Drop for Mount {
    /// Everything that hangs fails.
    fn drop(&mut self) {
        // SAFETY: the path ends with a zero.
        unsafe { libc::umount2(self.at.as_ptr(), libc::MNT_FORCE | libc::MNT_DETACH) };
    }
}

/// Answers the kernel, as `linux/fuse.h` wants it, unless it `hangs`.
fn serve(mut device: File, hangs: &AtomicBool) {
    let mut request = vec![0; 1 << 20];
    while let Ok(n) = device.read(&mut request) {
        while hangs.load(SeqCst) {
            std::thread::sleep(MOMENT / 100);
        }
        let number = |at: usize, n: usize| {
            let bytes = request[at..at + n].iter().rev();
            bytes.fold(0, |all, b| all << 8 | u64::from(*b))
        };
        let (what, id, node) = (number(4, 4), number(8, 8), number(16, 8));
        let longs = |v: &[u64]| v.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<_>>();
        let ints = |v: &[u32]| v.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<_>>();
        let about = |node: u64| {
            let (size, mode) = match node {
                1 => (0, 0o040755),
                _ => (SIZE, 0o100644),
            };
            let times = [1_700_000_000; 3];
            let numbers = longs(&[node, size, size / 512, times[0], times[1], times[2]]);
            [numbers, ints(&[0, 0, 0, mode, 1, 0, 0, 0, 4096, 0])].concat()
        };
        let answer = match what {
            // INIT
            26 => Some(ints(&[
                7,
                23,
                1 << 16,
                0,
                0,
                1 << 16,
                1,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ])),
            // LOOKUP
            1 => {
                let name = &request[40..n - 1];
                let found = NAMES.iter().position(|n| n.as_bytes() == name);
                found.map(|i| {
                    let node = i as u64 + 2;
                    [longs(&[node, 0, 0, 0, 0]), about(node)].concat()
                })
            }
            // GETATTR
            3 => Some([longs(&[0, 0]), about(node)].concat()),
            // OPEN, OPENDIR
            14 | 27 => Some(longs(&[0, 0])),
            // READ
            15 => Some(vec![0; number(56, 4).min(SIZE - number(48, 8)) as usize]),
            // READDIR
            28 => {
                let entry = |(i, name): (usize, &&str)| {
                    let (node, length) = (i as u64 + 2, name.len() as u32);
                    let head = [longs(&[node, i as u64 + 1]), ints(&[length, 8])].concat();
                    let mut entry = [&head, name.as_bytes()].concat();
                    entry.resize(entry.len().next_multiple_of(8), 0);
                    entry
                };
                let names = NAMES.iter().enumerate().skip(number(48, 8) as usize);
                Some(names.flat_map(entry).collect())
            }
            // FLUSH, RELEASE, RELEASEDIR
            25 | 18 | 29 => Some(vec![]),
            // FORGET, INTERRUPT, BATCH_FORGET
            2 | 36 | 42 => continue,
            _ => None,
        };
        let error = match (what, &answer) {
            (_, Some(_)) => 0,
            (1, None) => -libc::ENOENT,
            _ => -libc::ENOSYS,
        };
        let data = answer.unwrap_or_default();
        let head = [ints(&[data.len() as u32 + 16, error as u32]), longs(&[id])].concat();
        // Fails if nobody waits for it any more.
        let _ = device.write(&[head, data].concat());
    }
}

/// One test at a time: what one has open on its mount holds up the programs of
/// the other.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Storages on a dead mount and on a healthy disk, with the same files.
struct World {
    env: Env,
    dead: i64,
    healthy: i64,
    admin: Client,
    ffmpeg: PathBuf,
    mount: Mount,
    _one: tokio::sync::MutexGuard<'static, ()>,
}

/// Reads all of the video, and does not like it.
const PROGRAM: &str = "#!/bin/sh\n: > $0.started; sleep 0.3; cat > /dev/null; exit 1\n";

async fn world() -> Option<World> {
    let _one = ONE.lock().await;
    let mut ffmpeg = PathBuf::new();
    let change = |c: &mut Config| {
        ffmpeg = c.data_dir.join("ffmpeg");
        std::fs::create_dir_all(&c.data_dir).unwrap();
        std::fs::write(&ffmpeg, PROGRAM).unwrap();
        std::fs::set_permissions(&ffmpeg, PermissionsExt::from_mode(0o755)).unwrap();
        c.ffmpeg = ffmpeg.clone();
    };
    let env = setup_state(change, |s| s.disks = Arc::new(Disks::new(3 * MOMENT)));
    let at = env._dir.path().join("mount");
    let mount = Mount::new(&at)?;
    let mut admin = admin(&env).await;
    let healthy = storage(&mut admin, &env.root).await;
    let dead = json!({"name": "dead", "type": "local", "root_path": at});
    let dead = admin.post("/api/storages", dead).await.json();
    for name in NAMES {
        std::fs::write(Path::new(&env.root).join(name), "a video").unwrap();
    }
    Some(World {
        env,
        dead: dead["id"].as_i64().unwrap(),
        healthy,
        admin,
        ffmpeg,
        mount,
        _one,
    })
}

impl World {
    /// The status, unless the server does not get around to it.
    fn get(&self, url: String) -> impl Future<Output = StatusCode> {
        let mut c = Client::new(&self.env);
        c.cookies = self.admin.cookies.clone();
        let status = tokio::spawn(async move { c.get(&url).await.status });
        async { status.await.unwrap() }
    }

    fn thumbnail(&self, sid: i64, name: &str) -> impl Future<Output = StatusCode> {
        self.get(format!("/api/storages/{sid}/thumbnail?path={name}"))
    }
}

/// The program that reads the file cannot be ended, nor the file be closed.
/// Nobody else waits for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_that_hangs() {
    let Some(w) = world().await else { return };
    let dead = NAMES[..2].iter().map(|name| w.thumbnail(w.dead, name));
    let dead: Vec<_> = dead.collect();
    while !w.ffmpeg.with_extension("started").exists() {
        sleep(MOMENT / 100).await;
    }
    let hanging = w.mount.hang();
    for status in dead {
        assert_eq!(status.await, StatusCode::SERVICE_UNAVAILABLE);
    }
    assert_eq!(w.env.state.media_slots.available_permits(), 2);
    sleep(MOMENT).await;
    // Its program runs, and finds that this is no video.
    let healthy = w.thumbnail(w.healthy, NAMES[2]).await;
    assert_eq!(healthy, StatusCode::NOT_FOUND);
    assert!(hanging.load(SeqCst), "all of this took too long");

    // Afterwards, everything is as before.
    while hanging.load(SeqCst) {
        sleep(MOMENT / 10).await;
    }
    sleep(MOMENT).await;
    let again = w.thumbnail(w.dead, NAMES[0]).await;
    assert_eq!(again, StatusCode::NOT_FOUND);
}

/// Viewers who have paused, and leave when the disk has died. Until then, no
/// program for another disk can begin; but that one is not to blame.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn viewers_who_leave() {
    let Some(mut w) = world().await else { return };
    let mut viewers = Vec::new();
    for _ in 0..8 {
        let url = format!("/api/storages/{}/raw?path=a.mp4", w.dead);
        let video = w.admin.open(Method::GET, &url, None, &[]).await;
        assert_eq!(video.status(), StatusCode::OK);
        viewers.push(video);
    }
    let hanging = w.mount.hang();
    w.thumbnail(w.healthy, NAMES[0]).await;
    sleep(4 * MOMENT).await;
    let folder = format!("/api/files?storage_id={}", w.healthy);
    assert_eq!(w.get(folder.clone()).await, StatusCode::OK);
    for video in viewers {
        tokio::spawn(async move { drop(video) });
    }
    sleep(MOMENT).await;
    assert_eq!(w.get(folder).await, StatusCode::OK);
    assert!(hanging.load(SeqCst), "all of this took too long");
}
