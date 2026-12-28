//! Converting videos (§9.9): who may, what comes out, and what ffmpeg must not
//! be talked into. Uses the software encoder; needs `ffmpeg`, and is skipped
//! without it unless `FFMPEG_REQUIRED` is set (CI).

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use filetag_server::config::{Config, Transcode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

fn ffmpeg(args: &[&str], out: &Path) {
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args)
        .arg(out)
        .status();
    assert!(ok.unwrap().success());
}

struct World {
    env: Env,
    admin: Client,
    bob: Client,
    bob_id: i64,
    sid: i64,
}

/// A server that converts one video at a time, `GameB/old.avi` (20 seconds,
/// with sound), and "bob", who may read everything.
async fn world() -> Option<World> {
    world_of(1).await
}

/// The same, with so many at a time.
async fn world_of(places: usize) -> Option<World> {
    world_with(|c| c.transcode_max = places).await
}

async fn world_with(change: impl FnOnce(&mut Config)) -> Option<World> {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        assert!(
            std::env::var_os("FFMPEG_REQUIRED").is_none(),
            "ffmpeg is missing"
        );
        eprintln!("skipped: no ffmpeg");
        return None;
    }
    let env = setup_with(|c| {
        c.transcode = Transcode::Cpu;
        c.transcode_max = 1;
        change(c);
    });
    let args =
        "-f lavfi -i testsrc2=s=320x240:r=25:d=20 -f lavfi -i sine=440:d=20 -c:v mpeg4 -c:a mp3";
    let args: Vec<_> = args.split(' ').collect();
    ffmpeg(&args, &Path::new(&env.root).join("GameB/old.avi"));
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let new = json!({"username": "bob", "password": "password-1"});
    let bob_id = a.post("/api/users", new).await.json()["id"]
        .as_i64()
        .unwrap();
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    let mut w = World {
        env,
        admin: a,
        bob,
        bob_id,
        sid,
    };
    w.rule(json!({"read": true}), None, false).await;
    Some(w)
}

impl World {
    async fn rule(&mut self, grant: Value, path: Option<&str>, deny: bool) {
        let mut v = json!({"principal_type": "user", "principal_id": self.bob_id,
            "grant": grant, "is_deny": deny, "storage_id": self.sid});
        match path {
            Some(p) => {
                v["resource_type"] = "file".into();
                v["path"] = p.into();
            }
            None => {
                v["resource_type"] = "storage".into();
                v["resource_id"] = self.sid.into();
            }
        }
        let r = self.admin.post("/api/permissions", v).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }

    fn url(&self, what: &str, path: &str) -> String {
        format!("/api/storages/{}/{what}?path={path}", self.sid)
    }
}

/// The codecs in `mp4`, and its length in seconds.
fn examine(mp4: &[u8]) -> (String, f64) {
    let f = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(f.path(), mp4).unwrap();
    let ask = |what: &str| {
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-of", "csv=p=0", "-show_entries", what])
            .arg(f.path())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().replace('\n', " ")
    };
    // Counting packets reads the whole file.
    let length = ask("format=duration").trim().parse().unwrap();
    (ask("stream=codec_name").trim().into(), length)
}

#[tokio::test]
async fn converting_takes_its_own_right() {
    let Some(mut w) = world().await else { return };
    let (info, video) = (
        w.url("preview", "GameB/old.avi"),
        w.url("video", "GameB/old.avi"),
    );
    let mut expect = Vec::new();
    let mut check = async |w: &mut World, state: &str, status: u16| {
        expect.push(w.bob.get(&info).await.json()["transcode"] == state);
        let r = w.bob.open(Method::GET, &video, None, &[]).await;
        expect.push(r.status() == status);
        assert!(expect.iter().all(|ok| *ok), "{expect:?}");
    };
    check(&mut w, "denied", 403).await;
    // Granted for the storage, taken back for one folder.
    w.rule(json!({"transcode": true}), None, false).await;
    check(&mut w, "allowed", 200).await;
    w.rule(json!({"transcode": true}), Some("GameB/"), true)
        .await;
    check(&mut w, "denied", 403).await;

    // Administrators may, and the right is of no use without `read`.
    assert_eq!(w.admin.get(&info).await.json()["transcode"], "allowed");
    w.rule(json!({"transcode": true}), Some("GameB/old.avi"), false)
        .await;
    check(&mut w, "allowed", 200).await;
    w.rule(json!({"read": true}), Some("GameB/old.avi"), true)
        .await;
    assert_eq!(w.bob.get(&video).await.status, StatusCode::FORBIDDEN);
    let mut nobody = Client::new(&w.env);
    assert_eq!(nobody.get(&video).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_video_can_be_watched_from_anywhere() {
    let Some(mut w) = world().await else { return };
    let url = w.url("video", "GameB/old.avi");
    let whole = w.admin.get(&url).await;
    assert_eq!(whole.status, StatusCode::OK);
    let length: f64 = whole.headers["x-duration"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((19.9..20.1).contains(&length), "{length}");
    assert_eq!(
        whole.headers["content-type"],
        "video/mp4; codecs=\"avc1.64002a,mp4a.40.2\""
    );
    let (codecs, length) = examine(&whole.body);
    assert_eq!(codecs, "h264 aac");
    assert!((19.5..20.5).contains(&length), "{length}");

    let r = w.admin.get(&format!("{url}&start=15")).await;
    let (_, length) = examine(&r.body);
    assert!((4.5..5.5).contains(&length), "{length}");

    // Where the file's sound has ended there is silence, as the player needs
    // sound throughout; pieces of 10 seconds, in case it starts again.
    let args = "-f lavfi -i testsrc2=s=320x240:r=25:d=60 -f lavfi -i sine=d=3 -c:v mpeg4 -c:a mp3";
    let args: Vec<_> = args.split(' ').collect();
    ffmpeg(&args, &Path::new(&w.env.root).join("GameB/short.mkv"));
    let short = w.url("video", "GameB/short.mkv&start=30");
    let (codecs, length) = examine(&w.admin.get(&short).await.body);
    assert_eq!(codecs, "h264 aac");
    assert!((9.5..10.5).contains(&length), "{length}");

    // Beyond the end there is nothing, which is no error.
    let r = w.admin.get(&format!("{url}&start=99")).await;
    assert_eq!(r.status, StatusCode::OK);
    for bad in ["-1", "inf", "nan"] {
        let r = w.admin.get(&format!("{url}&start={bad}")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn a_place_is_free_again_when_the_viewer_leaves() {
    let Some(mut w) = world().await else { return };
    let url = w.url("video", "GameB/old.avi");
    let watching = w.admin.open(Method::GET, &url, None, &[]).await;
    assert_eq!(watching.status(), StatusCode::OK);
    let r = w.admin.get(&url).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "only one at a time");
    drop(watching);
    let r = w.admin.open(Method::GET, &url, None, &[]).await;
    assert_eq!(r.status(), StatusCode::OK);
    drop(r);

    // Someone who jumps ahead does not wait for the old connection to end.
    let url = format!("{url}&player=a");
    let before = w.admin.open(Method::GET, &url, None, &[]).await;
    let r = w.admin.get(&format!("{url}&start=15")).await;
    assert_eq!(r.status, StatusCode::OK);
    let cut_off = before.into_body().collect().await;
    assert!(cut_off.is_err(), "not to be taken for the end of the video");
}

/// With two places, one viewer would keep everybody else waiting.
#[tokio::test]
async fn one_viewer_does_not_take_every_place() {
    let Some(mut w) = world_of(2).await else {
        return;
    };
    w.rule(json!({"transcode": true}), None, false).await;
    let url = w.url("video", "GameB/old.avi");
    let watching = w.bob.open(Method::GET, &url, None, &[]).await;
    assert_eq!(watching.status(), StatusCode::OK);
    // Another player is no other person.
    let more = w.bob.get(&format!("{url}&player=b")).await;
    assert_eq!(more.status, StatusCode::CONFLICT);
    assert_eq!(
        more.json()["error"],
        "your other videos are still being converted"
    );
    let other = w.admin.open(Method::GET, &url, None, &[]).await;
    assert_eq!(other.status(), StatusCode::OK);
    drop(watching);
    let again = w.bob.open(Method::GET, &url, None, &[]).await;
    assert_eq!(again.status(), StatusCode::OK);
}

/// A file's index can claim to need any amount of memory. The programs tell
/// here how much they may ask for, once they were told, or after ten seconds.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_programs_get_limited_memory() {
    use std::os::unix::fs::PermissionsExt;
    let programs = tempfile::tempdir().unwrap();
    let log = programs.path().join("log");
    for name in ["ffmpeg", "ffprobe"] {
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *file:/dev/fd/0*)\n  i=0\n  \
             while [ $(ulimit -d) = unlimited ] && [ $i -lt 100 ]; do\n    \
             sleep 0.1\n    i=$((i+1))\n  done\n  \
             echo {name} $(ulimit -d) >> '{}';;\nesac\nexec {name} \"$@\"\n",
            log.display()
        );
        let path = programs.path().join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let ffmpeg = programs.path().join("ffmpeg");
    let Some(mut w) = world_with(|c| c.ffmpeg = ffmpeg).await else {
        return;
    };
    let r = w.admin.get(&w.url("video", "GameB/old.avi")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(examine(&r.body).0, "h264 aac");
    let log = std::fs::read_to_string(log).unwrap();
    let limit = |name: &str| {
        let line = log.lines().find_map(|l| l.strip_prefix(name));
        line.expect(name).trim().parse::<u64>()
    };
    // In units of 1024 bytes. Converting takes more: enough for 8K.
    assert_eq!(limit("ffprobe "), Ok(1 << 20), "{log}");
    assert!(limit("ffmpeg ").is_ok_and(|kb| kb >= 4 << 20), "{log}");
}

/// To ffmpeg, a playlist is a list of files to open, whatever its name.
#[tokio::test]
async fn a_video_cannot_name_other_files() {
    let Some(mut w) = world().await else { return };
    let dir = Path::new(&w.env.root).join("GameB");
    let secret = w.env._dir.path().join("secret.ts");
    let args: Vec<_> = "-f lavfi -i testsrc2=s=320x240:d=1".split(' ').collect();
    ffmpeg(&args, &secret);
    let secret = secret.display();
    let lists = [
        (
            "hls.avi",
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n{secret}\n#EXT-X-ENDLIST\n"),
        ),
        (
            "concat.mkv",
            format!("ffconcat version 1.0\nfile '{secret}'\n"),
        ),
        ("text.mp4", "no video at all".into()),
        ("empty.mp4", String::new()),
    ];
    for (name, text) in lists {
        std::fs::write(dir.join(name), text).unwrap();
        let r = w.admin.get(&w.url("video", &format!("GameB/{name}"))).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name}");
    }
    // One that ffmpeg would take, but no container on our list: the list works.
    let args = "-f lavfi -i testsrc2=s=320x240:d=1 -pix_fmt yuv420p -f yuv4mpegpipe";
    ffmpeg(&args.split(' ').collect::<Vec<_>>(), &dir.join("y4m.mp4"));
    let r = w.admin.get(&w.url("video", "GameB/y4m.mp4")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // Neither a picture nor a folder is a video.
    for path in ["GameA/art/pic.png", "GameB/"] {
        let r = w.admin.get(&w.url("video", path)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{path}");
    }
}

#[tokio::test]
async fn without_a_gpu_the_preview_says_so() {
    let env = setup();
    std::fs::write(Path::new(&env.root).join("a.mkv"), "x").unwrap();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let url = format!("/api/storages/{sid}/preview?path=a.mkv");
    assert_eq!(a.get(&url).await.json()["transcode"], "unavailable");
    let r = a
        .get(&format!("/api/storages/{sid}/video?path=a.mkv"))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
}

/// The loudest there is in `mp4`, in dB.
fn loudness(mp4: &[u8]) -> f64 {
    let f = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(f.path(), mp4).unwrap();
    let out = Command::new("ffmpeg")
        .arg("-i")
        .arg(f.path())
        .args(["-af", "volumedetect", "-f", "null", "-"])
        .output()
        .unwrap();
    let log = String::from_utf8(out.stderr).unwrap();
    let max = log.split("max_volume: ").nth(1).expect("sound");
    max.split(' ').next().unwrap().parse().unwrap()
}

/// A recording's clock does not start at 0, nor its sound with the picture. It
/// is also found under the name most recorders give it.
#[tokio::test]
async fn the_sound_of_a_recording_is_found() {
    let Some(mut w) = world().await else { return };
    let args = "-f lavfi -i testsrc2=s=320x240:r=25:d=45 -itsoffset 30 -f lavfi -i sine=d=15 \
                -c:v mpeg2video -c:a mp2 -output_ts_offset 50000 -f mpegts";
    let args: Vec<_> = args.split_whitespace().collect();
    ffmpeg(&args, &Path::new(&w.env.root).join("GameB/tv.ts"));
    for (start, silent) in [("0", true), ("19.5", true), ("29", false), ("35", false)] {
        let url = w.url("video", &format!("GameB/tv.ts&start={start}"));
        let r = w.admin.get(&url).await;
        assert_eq!(r.status, StatusCode::OK, "{start}");
        let max = loudness(&r.body);
        assert_eq!(max < -60.0, silent, "{start}: {max} dB");
    }
    std::fs::write(Path::new(&w.env.root).join("GameB/app.ts"), "let a = 1;").unwrap();
    let r = w.admin.get(&w.url("video", "GameB/app.ts")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

/// A small file can hold pictures that take gigabytes; 8K is still converted.
#[tokio::test]
async fn huge_pictures_are_refused() {
    let Some(mut w) = world().await else { return };
    let folder = Path::new(&w.env.root).join("GameB");
    let make = |args: &str, name: &str| {
        let args: Vec<_> = args.split(' ').collect();
        ffmpeg(&args, &folder.join(name));
    };
    for (name, size, codec, status) in [
        ("8k.avi", "7680x4320", "mpeg4", StatusCode::OK),
        ("huge.mkv", "8000x8000", "png", StatusCode::BAD_REQUEST),
        ("huge.avi", "8000x8000", "mpeg4", StatusCode::BAD_REQUEST),
    ] {
        let args = format!("-f lavfi -i color=red:s={size}:r=10:d=0.2 -c:v {codec}");
        make(&args, name);
        let r = w.admin.get(&w.url("video", &format!("GameB/{name}"))).await;
        assert_eq!(r.status, status, "{name}");
        if status == StatusCode::OK {
            assert_eq!(examine(&r.body).0, "h264");
        } else {
            assert_eq!(r.json()["error"], "this video cannot be converted");
        }
    }

    // Before anything is converted: that would take as long as the sound.
    make("-f lavfi -i anullsrc=r=8000:cl=mono -t 60", "sound.m4a");
    let sound = folder.join("sound.m4a");
    let sound = format!("-stream_loop -1 -i {} -t 36000", sound.display());
    let args = format!("-f lavfi -i color=red:s=8000x8000:r=10:d=0.2 {sound} -c:a copy -c:v png");
    make(&args, "long.mkv");
    let url = w.url("video", "GameB/long.mkv");
    let answer = tokio::time::timeout(Duration::from_secs(10), w.admin.get(&url)).await;
    assert_eq!(answer.unwrap().status, StatusCode::BAD_REQUEST);

    // Those that come later are left out.
    make("-f lavfi -i testsrc2=s=320x240:r=10:d=2 -c:v mpeg4", "a.ts");
    let args = "-f lavfi -i color=red:s=8000x8000:r=10:d=1 -c:v mpeg4 -output_ts_offset 2";
    make(args, "b.ts");
    let both = ["a.ts", "b.ts"].map(|name| std::fs::read(folder.join(name)).unwrap());
    std::fs::write(folder.join("grows.ts"), both.concat()).unwrap();
    let r = w.admin.get(&w.url("video", "GameB/grows.ts")).await;
    let (_, length) = examine(&r.body);
    assert!((1.9..2.5).contains(&length), "{length}");
}

/// Millions of pictures for one moment: looking ten seconds ahead, there is no
/// end to them, and the list was kept in memory.
#[tokio::test]
async fn a_video_with_too_much_at_once_is_refused() {
    let Some(mut w) = world().await else { return };
    let file = Path::new(&w.env.root).join("GameB/dense.flv");
    let args: Vec<_> = "-f lavfi -i testsrc2=s=64x48:r=25:d=0.2 -c:v flv1"
        .split(' ')
        .collect();
    ffmpeg(&args, &file);
    let url = w.url("video", "GameB/dense.flv");
    assert_eq!(w.admin.get(&url).await.status, StatusCode::OK);
    let mut flv = std::fs::read(&file).unwrap();
    let picture = b"\x09\0\0\x02\0\0\0\0\0\0\0\x22\0\0\0\0\x0d";
    flv.extend(picture.repeat(400_000));
    std::fs::write(&file, flv).unwrap();
    assert_eq!(w.admin.get(&url).await.status, StatusCode::BAD_REQUEST);
}
