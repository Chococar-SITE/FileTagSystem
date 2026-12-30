//! Videos the browser cannot play, converted to H.264 while they are watched
//! (§9.9). ffmpeg does the work, on the GPU: it reads the file, and what it
//! writes goes straight to the viewer. Nothing is kept.
//!
//! The files are untrusted, and to ffmpeg some of them are programs: a
//! playlist, whatever its name, makes it open other files and addresses. So it
//! gets the opened file rather than a path, may use no other protocol, and
//! only the container formats listed here. Our secrets are not passed on.

use crate::config::{Config, Transcode, SECRETS};
use crate::disk::{Held, Program};
use crate::error::{Error, Result};
use crate::thumbnail::MAX_PIXELS;
use axum::body::{Body, Bytes};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::{spawn_blocking, JoinHandle};
use tokio::time::{timeout, timeout_at, Instant};

/// Plain containers only: nothing that refers to other files.
const FORMATS: &str = "mov,mp4,matroska,webm,avi,flv,asf,mpegts,mpeg,ogg,rm";
/// A viewer who takes no data for this long has paused, or gone without a
/// word: the GPU is freed. The player asks again when it runs out of video.
const IDLE: Duration = Duration::from_secs(60);
/// For the first bytes, from a disk that may have to wake up.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long to wait for a place: someone who jumps ahead in a video needs the
/// one they are just leaving.
const QUEUE: Duration = Duration::from_secs(5);
const CHUNK: usize = 64 * 1024;
/// Pixels on the longer side of a [`frame`]: twice those of the thumbnail made
/// of it, which is as good as from the whole picture.
pub const FRAME: u32 = 512;
/// For the [`picture`] of a file, from the start of the program to its end.
pub(crate) const PICTURE_TIME: Duration = Duration::from_secs(10);
/// How long a program may take to start, or to be gone when it was ended,
/// unless it hangs.
const DYING: Duration = Duration::from_secs(2);
/// Bytes of memory a program may ask for to make one, or to say what is in a
/// file: the index of a video of a few hundred bytes can claim to need any
/// amount.
#[cfg(target_os = "linux")]
const PICTURE_MEMORY: u64 = 1 << 30;
/// Bytes of a [`picture`]: more than any of that size takes.
const PICTURE_LIMIT: u64 = 4 << 20;
/// Seconds looked ahead for sound, see [`Sound::Silence`].
const AHEAD: f64 = 10.0;
/// Bytes of what ffprobe writes about that. Ten seconds of a film with several
/// sound tracks take 1 or 2 MB; a crafted file can put everything there.
const PROBE_LIMIT: u64 = 8 << 20;

/// How this machine encodes H.264.
#[derive(Debug, Clone)]
struct Encoder {
    name: &'static str,
    /// Device options, before the input.
    device: Vec<String>,
    /// The last filter: hands the pictures over in the format it takes.
    upload: &'static str,
    options: &'static [&'static str],
}

impl Encoder {
    fn new(name: &'static str) -> Self {
        Encoder {
            name,
            device: Vec::new(),
            upload: "format=nv12",
            options: &[],
        }
    }

    /// What `mode` allows, best first. Which of them work is found by trying.
    fn candidates(mode: Transcode) -> Vec<Encoder> {
        let gpu = [
            (Transcode::Nvenc, "h264_nvenc"),
            (Transcode::Qsv, "h264_qsv"),
            (Transcode::Vaapi, "h264_vaapi"),
            (Transcode::Amf, "h264_amf"),
            (Transcode::Videotoolbox, "h264_videotoolbox"),
        ];
        match mode {
            Transcode::Off => vec![],
            Transcode::Cpu => vec![Encoder {
                options: &["-preset", "veryfast"],
                ..Encoder::new("libx264")
            }],
            _ => gpu
                .into_iter()
                .filter(|(m, _)| mode == Transcode::Auto || mode == *m)
                .flat_map(|(m, name)| match m {
                    // Recent Intel chips only have the "low power" way.
                    Transcode::Vaapi => render_nodes()
                        .into_iter()
                        .flat_map(|node| {
                            [&[][..], &["-low_power", "1"][..]].map(|options| Encoder {
                                device: vec!["-vaapi_device".into(), node.clone()],
                                upload: "format=nv12,hwupload",
                                options,
                                ..Encoder::new(name)
                            })
                        })
                        .collect(),
                    _ => vec![Encoder::new(name)],
                })
                .collect(),
        }
    }

    fn on_gpu(&self) -> bool {
        self.name != "libx264"
    }
}

/// `/dev/dri/renderD128`, …: the GPUs, as VA-API names them.
fn render_nodes() -> Vec<String> {
    let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.path().to_str().map(String::from))
        .filter(|p| p.contains("/renderD"))
        .collect();
    nodes.sort();
    nodes
}

/// What ffprobe says about a file, and about the seconds that come next.
#[derive(Debug, Default, Deserialize)]
struct Probe {
    #[serde(default)]
    packets: Vec<Packet>,
    #[serde(default)]
    streams: Vec<Stream>,
    #[serde(default)]
    format: Format,
}

#[derive(Debug, Default, Deserialize)]
struct Format {
    duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Packet {
    stream_index: u32,
    pts_time: Option<String>,
    dts_time: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Stream {
    index: u32,
    codec_type: Option<String>,
    #[serde(default)]
    width: u64,
    #[serde(default)]
    height: u64,
    color_transfer: Option<String>,
    #[serde(default)]
    disposition: Disposition,
}

#[derive(Debug, Default, Deserialize)]
struct Disposition {
    /// A cover picture rather than a video.
    #[serde(default)]
    attached_pic: u8,
}

impl Probe {
    fn video(&self) -> Option<&Stream> {
        self.streams
            .iter()
            .find(|s| s.codec_type.as_deref() == Some("video") && s.disposition.attached_pic == 0)
    }

    fn sound(&self, video: &Stream) -> Sound {
        let is_audio = |s: &&Stream| s.codec_type.as_deref() == Some("audio");
        let Some(audio) = self.streams.iter().find(is_audio) else {
            return Sound::None;
        };
        let last = |s: &Stream| {
            let packets = self.packets.iter().filter(|p| p.stream_index == s.index);
            packets
                .filter_map(|p| p.pts_time.as_ref().or(p.dts_time.as_ref())?.parse().ok())
                .fold(f64::NEG_INFINITY, f64::max)
        };
        if last(audio) + AHEAD / 2.0 < last(video) {
            Sound::Silence
        } else {
            Sound::Real
        }
    }

    fn duration(&self) -> Option<f64> {
        let d = self.format.duration.as_ref()?.parse().ok()?;
        (d > 0.0 && f64::is_finite(d)).then_some(d)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sound {
    None,
    Real,
    /// The file has sound, but not here. A browser only plays what it has both
    /// for, and ffmpeg learns that the sound is over at the end of the file. So
    /// we make some silence, for a short piece; then the player asks again.
    Silence,
}

/// A video on its way to a viewer.
pub struct Converted {
    /// The whole video's length in seconds, if the file tells.
    pub duration: Option<f64>,
    /// With the codecs, as `SourceBuffer` wants it.
    pub mime: &'static str,
    pub body: Body,
}

pub struct Transcoder {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    encoder: Encoder,
    /// Can this ffmpeg turn HDR colours into ordinary ones?
    tonemap: bool,
    slots: Arc<Semaphore>,
    /// How many of them one user may have, and those of each user who has any.
    per_user: usize,
    users: Mutex<HashMap<i64, Weak<Semaphore>>>,
    /// How to end what is being converted, by user and player.
    players: Mutex<HashMap<(i64, String), Weak<Notify>>>,
}

/// The program, without our secrets, and gone when we lose interest.
pub(crate) fn command(program: &Path) -> Command {
    let mut c = Command::new(program);
    for k in SECRETS {
        c.env_remove(k);
    }
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    c
}

/// Starts `c` before `end`; returns what it writes, and what it complains about.
/// `c` has a file open, and closing that may hang: then the thread that does it
/// also keeps `place`.
async fn run(
    mut c: Command,
    end: Instant,
    place: impl Send + 'static,
) -> Result<(Child, ChildStdout, JoinHandle<String>)> {
    let started = spawn_blocking(move || {
        let child = c.spawn();
        if let Err(e) = &child {
            // Such as our own, replaced by an update: until the server is
            // started again there are no thumbnails of PDFs and WebPs.
            let program = c.as_std().get_program().to_string_lossy();
            tracing::warn!("cannot start {program}: {e}");
        }
        drop((c, place));
        child
    });
    let started = timeout_at(end, started).await;
    let started = started.map_err(|_| Error::NotAnswering)?;
    let mut child = started.map_err(Error::internal)??;
    let out = child.stdout.take();
    let out = out.ok_or_else(|| Error::internal("no stdout"))?;
    let err = child.stderr.take();
    let err = err.ok_or_else(|| Error::internal("no stderr"))?;
    Ok((child, out, tokio::spawn(drain(err))))
}

/// Keeps the program `child` from asking for more than `bytes` of memory.
#[cfg(target_os = "linux")]
fn limit_memory(child: &Child, bytes: u64) {
    use rustix::process::{prlimit, Pid, Resource, Rlimit};
    if let Some(pid) = child.id().and_then(|id| i32::try_from(id).ok()) {
        let limit = Rlimit {
            current: Some(bytes),
            maximum: Some(bytes),
        };
        let _ = prlimit(Pid::from_raw(pid), Resource::Data, limit);
    }
}

/// Bytes of memory for converting a video without a GPU. A last resort only,
/// as real videos need much: 8K pictures up to 4 GB, and the encoder some
/// 60 MB for each of its threads, three for every two processors it counts.
#[cfg(target_os = "linux")]
fn convert_memory() -> u64 {
    let processors = rustix::thread::sched_getaffinity(None).map_or(128, |set| set.count());
    (4 << 30) + u64::from(processors) * (128 << 20)
}

/// The start of what is written to `r`. Reads on to the end, so that the
/// writer never has to wait.
async fn drain(mut r: impl AsyncRead + Unpin) -> String {
    let mut head = Vec::new();
    let _ = (&mut r).take(2048).read_to_end(&mut head).await;
    let _ = tokio::io::copy(&mut r, &mut tokio::io::sink()).await;
    String::from_utf8_lossy(&head).trim().replace('\n', "; ")
}

/// The picture `c` writes before `end`, `None` if there is none. The program is
/// gone when this returns, unless it hangs: then it keeps `place`. It gives way
/// to others: somebody may be watching a video.
pub(crate) async fn picture(
    #[cfg_attr(not(windows), allow(unused_mut))] mut c: Command,
    end: Instant,
    place: &Arc<Program>,
) -> Result<Option<Vec<u8>>> {
    #[cfg(windows)]
    c.creation_flags(0x4000); // BELOW_NORMAL_PRIORITY_CLASS
    let now = Instant::now();
    if now >= end {
        return Ok(None);
    }
    let started = run(c, end.max(now + DYING), place.clone()).await;
    if matches!(started, Err(Error::NotAnswering)) {
        place.hangs();
    }
    let (mut child, out, complaints) = started?;
    // Not the lowest: on a busy machine nothing would be done in time.
    #[cfg(unix)]
    if let Some(pid) = child.id().and_then(|id| i32::try_from(id).ok()) {
        use rustix::process::*;
        let _ = setpriority_process(Pid::from_raw(pid), 10);
    }
    #[cfg(target_os = "linux")]
    limit_memory(&child, PICTURE_MEMORY);
    let mut data = Vec::new();
    let ended = async {
        out.take(PICTURE_LIMIT).read_to_end(&mut data).await?;
        child.wait().await
    };
    let Ok(status) = timeout_at(end, ended).await else {
        if let Ok(gone) = timeout(DYING, child.kill()).await {
            gone?;
            tracing::debug!("no picture in time");
            return Ok(None);
        }
        // Its disk does not answer. Or another one: before a program begins, it
        // closes what the server had open, and that hangs just the same.
        place.hangs();
        let place = place.clone();
        tokio::spawn(async move {
            let _ = child.wait().await;
            drop(place);
        });
        return Err(Error::NotAnswering);
    };
    let status = status?;
    if status.success() && !data.is_empty() {
        return Ok(Some(data));
    }
    if was_stopped(status) {
        return Err(Error::internal("the program was stopped"));
    }
    tracing::debug!("no picture: {}", complaints.await.unwrap_or_default());
    Ok(None)
}

/// Did somebody else end the program, with everything on this machine or for
/// want of memory? That says nothing about the file.
fn was_stopped(status: ExitStatus) -> bool {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        use rustix::process::Signal;
        return [Signal::INT, Signal::TERM, Signal::KILL]
            .map(Signal::as_raw)
            .contains(&signal);
    }
    // ffmpeg notices the first two, and ends by itself.
    status.code() == Some(255)
}

/// A picture of the video `file`, for its thumbnail (§9.8). `path` as in
/// [`Transcoder::start`]; `place` is for the program.
///
/// Films begin in the dark, and with somebody's logo: it is one from after the
/// first minute, or a few seconds into shorter videos, which often fade in. Of
/// three there that do not build on others, ffmpeg chooses the one most like
/// the rest, which a black one is not. A short video may have a single one like
/// that, at its start: then some seconds are decoded, which costs more. What is
/// too short or too large for that is looked at from the beginning.
pub async fn frame(
    ffmpeg: &Path,
    mut file: Held<File>,
    path: &Path,
    place: Arc<Program>,
) -> Result<Vec<u8>> {
    let end = Instant::now() + PICTURE_TIME;
    for (start, skip, choose) in [
        ("60", "nokey", ",thumbnail=3"),
        ("3", "nokey", ",thumbnail=3"),
        ("3", "noref", ""),
        ("0", "nokey", ",thumbnail=10"),
    ] {
        let mut c = command(ffmpeg);
        c.args(["-nostdin", "-v", "error"])
            .args(["-threads", "1", "-filter_threads", "1"])
            .args(["-protocol_whitelist", "file", "-format_whitelist", FORMATS])
            .args(["-max_pixels", &MAX_PIXELS.to_string()])
            .args(["-discard:V", skip, "-skip_frame", skip, "-ss", start])
            .args(["-i", &input(path), "-map", "0:V:0", "-vf"])
            .arg(format!(
                "scale=w='if(gt(dar,1),{FRAME},ceil({FRAME}*dar))'\
                 :h='if(gt(dar,1),ceil({FRAME}/dar),{FRAME})'{choose}"
            ))
            .args(["-frames:v", "1", "-c:v", "bmp"])
            .args(["-f", "image2pipe", "pipe:1"])
            .stdin(stdin_of(&mut file)?);
        // The last one takes little, and always gets its turn.
        let end = if start == "0" {
            end
        } else {
            end - Duration::from_secs(3)
        };
        if let Some(frame) = picture(c, end, &place).await? {
            return Ok(frame);
        }
    }
    Err(Error::invalid("the video has no picture"))
}

impl Transcoder {
    /// Finds out what this machine can do by doing it: an encoder that ffmpeg
    /// knows of says nothing about the hardware or its driver.
    pub async fn detect(cfg: &Config) -> Option<Self> {
        let ffmpeg = cfg.ffmpeg.clone();
        let mut why = Vec::new();
        for encoder in Encoder::candidates(cfg.transcode) {
            let mut c = command(&ffmpeg);
            c.args(["-nostdin", "-v", "error"])
                .args(&encoder.device)
                .args(["-f", "lavfi", "-i", "color=s=320x240:r=25:d=0.4", "-vf"])
                .arg(encoder.upload)
                .args(["-c:v", encoder.name])
                .args(encoder.options)
                .args(["-bf", "0", "-f", "null", "-"]);
            match timeout(PATIENCE, c.output()).await {
                Ok(Ok(out)) if out.status.success() => {
                    let filters = command(&ffmpeg)
                        .args(["-v", "error", "-filters"])
                        .output()
                        .await;
                    let filters = filters.map(|o| o.stdout).unwrap_or_default();
                    let filters = String::from_utf8_lossy(&filters);
                    tracing::info!("video conversion: {}", encoder.name);
                    return Some(Transcoder {
                        ffprobe: beside(&ffmpeg, "ffprobe"),
                        ffmpeg,
                        encoder,
                        tonemap: [" zscale ", " tonemap "]
                            .iter()
                            .all(|f| filters.contains(f)),
                        slots: Arc::new(Semaphore::new(cfg.transcode_max)),
                        // Half: whoever watches several leaves room for others.
                        per_user: cfg.transcode_max.div_ceil(2),
                        users: Mutex::default(),
                        players: Mutex::default(),
                    });
                }
                Ok(Ok(out)) => {
                    let e = String::from_utf8_lossy(&out.stderr);
                    // Those of other systems are not worth mentioning.
                    if !e.contains("Unknown encoder") {
                        let first = e.lines().next().unwrap_or_default();
                        let first = first.split_once("] ").map_or(first, |(_, e)| e);
                        why.push(format!("{}: {first}", encoder.name));
                    }
                }
                Ok(Err(e)) => {
                    why.push(format!("{}: {e}", ffmpeg.display()));
                    break;
                }
                Err(_) => why.push(format!("{} does not answer", encoder.name)),
            }
        }
        if cfg.transcode != Transcode::Off {
            tracing::info!("video conversion is not available: {}", why.join("; "));
        }
        None
    }

    /// Starts converting `file` at `start` seconds; may end before the video
    /// does. `path` is for systems where a program cannot be given an opened
    /// file.
    ///
    /// `player` (a user and a name, empty for none) jumped to another place if
    /// it asks again. Its old connection may be closed much later, by some
    /// browsers and proxies, so that is not waited for.
    pub async fn start(
        &self,
        file: Held<File>,
        path: PathBuf,
        start: f64,
        player: (i64, String),
    ) -> Result<Converted> {
        let replaced = Arc::new(Notify::new());
        if !player.1.is_empty() {
            let mut players = self.players.lock().unwrap_or_else(PoisonError::into_inner);
            players.retain(|_, p| p.strong_count() > 0);
            let before = players.insert(player.clone(), Arc::downgrade(&replaced));
            if let Some(before) = before.and_then(|p| p.upgrade()) {
                before.notify_one();
            }
        }
        tokio::select! {
            r = self.convert(file, path, start, player.0, replaced.clone()) => r,
            _ = replaced.notified() => Err(Error::conflict("the player asked for something else")),
        }
    }

    /// A place for `user`: one of their own first, so that whoever waits for
    /// that keeps nobody else out.
    async fn place(&self, user: i64) -> Result<[OwnedSemaphorePermit; 2]> {
        let own = {
            let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
            users.retain(|_, places| places.strong_count() > 0);
            let known = users.get(&user).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let places = Arc::new(Semaphore::new(self.per_user));
                users.insert(user, Arc::downgrade(&places));
                places
            })
        };
        let end = Instant::now() + QUEUE;
        let own = timeout_at(end, own.acquire_owned())
            .await
            .map_err(|_| Error::conflict("your other videos are still being converted"))?
            .map_err(Error::internal)?;
        let slot = timeout_at(end, self.slots.clone().acquire_owned())
            .await
            .map_err(|_| {
                Error::conflict("the server is converting as many videos as it can, try later")
            })?
            .map_err(Error::internal)?;
        Ok([own, slot])
    }

    async fn convert(
        &self,
        mut file: Held<File>,
        path: PathBuf,
        start: f64,
        user: i64,
        replaced: Arc<Notify>,
    ) -> Result<Converted> {
        let slot = self.place(user).await?;
        let probe = self.probe(&mut file, &path, start).await?;
        let Some(video) = probe.video() else {
            return Err(cannot());
        };
        let sound = probe.sound(video);
        let mut c = command(&self.ffmpeg);
        c.args(self.arguments(video, sound, start, &input(&path)))
            .stdin(stdin_of(&mut file)?);
        let (mut child, mut out, complaints) = run(c, Instant::now() + PATIENCE, ()).await?;
        // What a GPU's driver needs is not known.
        #[cfg(target_os = "linux")]
        if !self.encoder.on_gpu() {
            limit_memory(&child, convert_memory());
        }

        // Wait for the first bytes: until then a failure can still be told.
        let first = timeout(PATIENCE, chunk(&mut out)).await;
        let first = first.map_err(|_| Error::internal("ffmpeg does not answer"))??;
        if first.is_empty() && !child.wait().await?.success() {
            tracing::warn!("ffmpeg: {}", complaints.await.unwrap_or_default());
            return Err(cannot());
        }
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            tokio::select! {
                _ = pump(child, out, first, tx, slot) => {}
                _ = replaced.notified() => {}
            }
        });
        let body = futures_util::stream::unfold(Some(rx), |rx| async {
            let mut rx = rx?;
            match rx.recv().await {
                Some(b) if b.is_empty() => None,
                Some(b) => Some((Ok(b), Some(rx))),
                // Not the end of the video: break the connection off, or the
                // player would take it for that.
                None => Some((Err(std::io::Error::other("conversion stopped")), None)),
            }
        });
        Ok(Converted {
            duration: probe.duration(),
            mime: match sound {
                Sound::None => "video/mp4; codecs=\"avc1.64002a\"",
                _ => "video/mp4; codecs=\"avc1.64002a,mp4a.40.2\"",
            },
            body: Body::from_stream(body),
        })
    }

    async fn probe(&self, file: &mut File, path: &Path, start: f64) -> Result<Probe> {
        let mut c = command(&self.ffprobe);
        c.args(["-v", "error", "-protocol_whitelist", "file"])
            // It decodes the first pictures, to know more about them.
            .args(["-max_pixels", &MAX_PIXELS.to_string()])
            .args(["-format_whitelist", FORMATS, "-of", "json", "-show_entries"])
            .arg(
                "format=duration:stream=index,codec_type,width,height,color_transfer\
                 :stream_disposition=attached_pic:packet=stream_index,pts_time,dts_time",
            )
            // With a `+`, from the file's own beginning, as `-ss` counts:
            // the clock of a recording may start anywhere.
            .args(["-read_intervals", &format!("+{start:.3}%+{AHEAD}")])
            .args(["-i", &input(path)])
            .stdin(stdin_of(file)?);
        let (mut child, out, complaints) = run(c, Instant::now() + PATIENCE, ()).await?;
        #[cfg(target_os = "linux")]
        limit_memory(&child, PICTURE_MEMORY);
        let mut json = Vec::new();
        let ended = async {
            out.take(PROBE_LIMIT).read_to_end(&mut json).await?;
            if json.len() as u64 == PROBE_LIMIT {
                return Ok(None);
            }
            child.wait().await.map(Some)
        };
        let ended = timeout(PATIENCE, ended)
            .await
            .map_err(|_| Error::internal("ffprobe does not answer"))??;
        let Some(status) = ended else {
            tracing::warn!("ffprobe: too many packets at {start:.3} s");
            return Err(cannot());
        };
        let complaints = complaints.await.unwrap_or_default();
        if !status.success() {
            tracing::warn!("ffprobe: {complaints}");
            return Err(cannot());
        }
        let probe: Probe = serde_json::from_slice(&json).map_err(Error::internal)?;
        let pixels = probe.video().map_or(0, |v| v.width * v.height);
        // Pictures beyond the limit mostly have no size here, only a complaint.
        // The size alone may also be missing from a recording that starts in
        // the middle. ffmpeg would go through all of the sound before it fails.
        if pixels > MAX_PIXELS || (pixels == 0 && complaints.contains("max pixel count")) {
            tracing::warn!("the pictures are too large: {complaints}");
            return Err(cannot());
        }
        Ok(probe)
    }

    fn arguments(&self, video: &Stream, sound: Sound, start: f64, input: &str) -> Vec<String> {
        let mut a: Vec<String> = ["-nostdin", "-v", "error"].map(String::from).into();
        let mut add = |s: &[&str]| a.extend(s.iter().map(|s| s.to_string()));
        add(&self.encoder.device.iter().map(|s| &**s).collect::<Vec<_>>());
        if self.encoder.on_gpu() {
            // Decoding too, where the GPU can.
            add(&["-hwaccel", "auto"]);
        }
        add(&["-protocol_whitelist", "file", "-format_whitelist", FORMATS]);
        // Memory for whole pictures, whose size may change on the way: a small
        // file can hold huge ones.
        add(&["-max_pixels", &MAX_PIXELS.to_string()]);
        add(&["-ss", &format!("{start:.3}"), "-i", input]);
        if sound == Sound::Silence {
            add(&["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"]);
            // No further than we looked.
            add(&["-t", &AHEAD.to_string(), "-shortest"]);
        }
        add(&["-map", "0:V:0", "-sn", "-dn"]);
        add(&["-map_metadata", "-1", "-map_chapters", "-1"]);

        // From the very start, at most 60 pictures a second, and at most Full
        // HD, whichever way up.
        let mut filters = String::from(
            "yadif=deint=interlaced,fps=fps='min(source_fps,60)':start_time=0,\
             scale=w='if(gt(iw,ih),min(1920,iw),min(1080,iw))'\
             :h='if(gt(iw,ih),min(1080,ih),min(1920,ih))'\
             :force_original_aspect_ratio=decrease:force_divisible_by=2,",
        );
        let hdr = matches!(
            video.color_transfer.as_deref(),
            Some("smpte2084" | "arib-std-b67")
        );
        if hdr && self.tonemap {
            filters.push_str(
                "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,\
                 tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,",
            );
        }
        filters.push_str(self.encoder.upload);
        let (rate, max) = match video.width * video.height {
            n if n <= 640 * 480 => ("2M", "3M"),
            n if n <= 1280 * 720 => ("4M", "6M"),
            _ => ("6M", "9M"),
        };
        add(&["-vf", &filters, "-c:v", self.encoder.name]);
        add(self.encoder.options);
        // Each group of pictures is sent as one piece. Without B-frames the
        // times start at exactly 0, where the player expects them.
        add(&["-b:v", rate, "-maxrate", max, "-bufsize", max]);
        add(&["-g", "50", "-bf", "0"]);
        match sound {
            Sound::None => {}
            Sound::Real => add(&["-map", "0:a:0", "-af", "aresample=async=1:first_pts=0"]),
            Sound::Silence => add(&["-map", "1:a"]),
        }
        if sound != Sound::None {
            add(&["-c:a", "aac", "-ac", "2", "-b:a", "160k"]);
        }
        add(&["-movflags", "+frag_keyframe+empty_moov+default_base_moof"]);
        add(&["-f", "mp4", "pipe:1"]);
        a
    }
}

fn cannot() -> Error {
    Error::invalid("this video cannot be converted")
}

/// `ffprobe` where `ffmpeg` is.
fn beside(ffmpeg: &Path, name: &str) -> PathBuf {
    ffmpeg.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// On Unix the file itself, as standard input: it was checked when it was
/// opened, and a path could lead elsewhere by now.
fn input(path: &Path) -> String {
    if cfg!(unix) {
        "file:/dev/fd/0".into()
    } else {
        format!("file:{}", path.display())
    }
}

fn stdin_of(file: &mut File) -> Result<Stdio> {
    file.seek(SeekFrom::Start(0))?;
    Ok(if cfg!(unix) {
        file.try_clone()?.into()
    } else {
        Stdio::null()
    })
}

/// The next piece; empty at the end.
async fn chunk(r: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Bytes> {
    let mut buf = Vec::with_capacity(CHUNK);
    r.read_buf(&mut buf).await?;
    Ok(buf.into())
}

/// Passes on what ffmpeg writes, and an empty piece if all of it arrived. Ends
/// it, and frees the place, as soon as the viewer leaves or stops taking data.
async fn pump(
    mut child: Child,
    mut out: impl AsyncRead + Unpin,
    mut next: Bytes,
    tx: mpsc::Sender<Bytes>,
    _slot: [OwnedSemaphorePermit; 2],
) {
    while !next.is_empty() {
        if tx.send_timeout(next, IDLE).await.is_err() {
            return;
        }
        next = tokio::select! {
            _ = tx.closed() => return,
            r = chunk(&mut out) => match r {
                Ok(b) => b,
                Err(_) => return,
            },
        };
    }
    if child.wait().await.is_ok_and(|s| s.success()) {
        let _ = tx.send(Bytes::new()).await;
    }
}
