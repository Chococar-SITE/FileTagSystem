//! Plays what the server converts (§9.9): a stream that begins wherever it is
//! asked to and is as long as the rest of the video. `<video>` alone could not
//! jump ahead in one, so the pieces go through Media Source Extensions: the
//! element sees a whole video, and what it needs next is fetched here.

use crate::api;
use crate::pages::sleep;
use js_sys::{Function, Object, Promise, Reflect, Uint8Array};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortController, HtmlVideoElement, MediaSource, MediaSourceReadyState,
    ReadableStreamDefaultReader, SourceBuffer, Url,
};

/// Seconds of video fetched in advance. At `MOST` we stop reading, which makes
/// the server wait; a pause of a minute ends the connection. Below `LEAST` a
/// new one is made.
const MOST: f64 = 45.0;
const LEAST: f64 = 20.0;
/// Seconds kept of what was already watched.
const KEEP: f64 = 30.0;
/// So many bytes without anything to play in them, and we ask again: the file's
/// sound has stopped, say, and the server has to be told to go on without.
const FRUITLESS: u32 = 8 << 20;

thread_local! {
    /// Tells this page from the viewer's others. The server converts one video
    /// at a time for it: the next takes the place of the last at once, also
    /// while that one's connection is still being closed.
    static PAGE: f64 = js_sys::Math::random();
}

/// Conversion in progress, from one point of the video on.
struct Connection {
    abort: AbortController,
    reader: ReadableStreamDefaultReader,
    from: f64,
    /// Up to where it has delivered.
    next: f64,
    /// Bytes received since `next` last moved.
    fruitless: u32,
}

impl Drop for Connection {
    /// Tells the server that it can stop.
    fn drop(&mut self) {
        self.abort.abort();
    }
}

impl Connection {
    /// Also returns the content type and the length of the whole video.
    async fn open(url: &str, from: f64) -> Result<(Self, String, Option<f64>), String> {
        let abort = AbortController::new().map_err(unsupported)?;
        let res = api::open_stream(&format!("{url}&start={from:.3}"), &abort.signal())
            .await
            .map_err(|e| e.to_string())?;
        let mime = res.headers().get("content-type").unwrap_or_default();
        let duration = res.headers().get("x-duration").and_then(|d| d.parse().ok());
        let body = res.body().ok_or("伺服器沒有送出影片")?;
        let connection = Connection {
            abort,
            reader: body.get_reader().unchecked_into(),
            from,
            next: from,
            fruitless: 0,
        };
        Ok((connection, mime, duration))
    }

    /// The next piece; `None` when all of it was sent.
    async fn read(&self) -> Result<Option<Uint8Array>, JsValue> {
        if self.fruitless > FRUITLESS {
            return Err(JsValue::UNDEFINED);
        }
        let r = JsFuture::from(self.reader.read()).await?;
        if Reflect::get(&r, &"done".into())?.is_truthy() {
            return Ok(None);
        }
        Ok(Some(Reflect::get(&r, &"value".into())?.unchecked_into()))
    }
}

fn unsupported(_: JsValue) -> String {
    "這個瀏覽器無法播放伺服器轉檔的影片".into()
}

/// Waits for the event whose handler `set` installs.
async fn event(set: impl FnOnce(&Function)) {
    let mut set = Some(set);
    let fired = Promise::new(&mut |resolve, _| {
        if let Some(set) = set.take() {
            set(&resolve);
        }
    });
    let _ = JsFuture::from(fired).await;
}

/// iPhones only have the "managed" kind, which works alike.
fn media_source(video: &HtmlVideoElement) -> Result<MediaSource, JsValue> {
    let window = js_sys::global();
    let managed = Reflect::get(&window, &"ManagedMediaSource".into())?;
    if managed.is_function() {
        Reflect::set(video, &"disableRemotePlayback".into(), &true.into())?;
        let managed: &Function = managed.unchecked_ref();
        let made = Reflect::construct(managed, &js_sys::Array::new())?;
        return Ok(made.unchecked_into());
    }
    if Reflect::get(&window, &"MediaSource".into())?.is_undefined() {
        return Err(JsValue::UNDEFINED);
    }
    MediaSource::new()
}

struct Player {
    video: HtmlVideoElement,
    source: MediaSource,
    buffer: SourceBuffer,
}

impl Player {
    /// What is there around `at`, as (start, end) in seconds. It may start up
    /// to `later` seconds after `at`.
    fn range(&self, at: f64, later: f64) -> Option<(f64, f64)> {
        let ranges = self.buffer.buffered().ok()?;
        (0..ranges.length())
            .filter_map(|i| Some((ranges.start(i).ok()?, ranges.end(i).ok()?)))
            .find(|(start, end)| start - later <= at && at <= end + 0.1)
    }

    /// What can be played at `at`. Strict: with a gap just ahead, the browser
    /// would wait forever.
    fn range_at(&self, at: f64) -> Option<(f64, f64)> {
        self.range(at, 0.05)
    }

    fn closed(&self) -> bool {
        self.source.ready_state() == MediaSourceReadyState::Closed
    }

    /// Until the buffer has dealt with what it was given.
    async fn settled(&self) {
        if self.buffer.updating() {
            event(|f| {
                self.buffer.set_onupdateend(Some(f));
                self.source.set_onsourceclose(Some(f));
            })
            .await;
        }
    }

    async fn forget(&self, from: f64, to: f64) {
        if from < to && self.buffer.remove(from, to).is_ok() {
            self.settled().await;
        }
    }

    async fn append(&self, piece: &Uint8Array, stopped: &AtomicBool) {
        let now = self.video.current_time();
        if self
            .range_at(now)
            .is_some_and(|(s, _)| s < now - 2.0 * KEEP)
        {
            self.forget(0.0, now - KEEP).await;
        }
        let piece: &Object = piece.unchecked_ref();
        // Refused when the browser's memory for video is full: make room, or
        // wait until some more has been watched.
        while self
            .buffer
            .append_buffer_with_array_buffer_view(piece)
            .is_err()
        {
            if self.closed() || stopped.load(Ordering::Relaxed) {
                return;
            }
            let now = self.video.current_time();
            self.forget(0.0, now - 5.0).await;
            self.forget(now + 2.0 * MOST, f64::INFINITY).await;
            sleep(500).await;
        }
        self.settled().await;
    }

    /// Makes the buffer ready for a new stream that starts at `from`.
    fn begin(&self, from: f64) {
        match self.source.ready_state() {
            // Closed: the main loop is about to notice.
            MediaSourceReadyState::Closed => return,
            // Forget half a piece.
            MediaSourceReadyState::Open => drop(self.buffer.abort()),
            _ => {}
        }
        self.buffer.set_timestamp_offset(from);
    }
}

/// Plays the video that `url` converts in `video`, from `start` seconds on,
/// until `stopped`. Returns a message for the viewer if that does not work (any
/// more).
pub async fn play(
    video: HtmlVideoElement,
    url: String,
    start: f64,
    stopped: Arc<AtomicBool>,
) -> Result<(), String> {
    // It goes there once it has something to play, and says so until then.
    video.set_current_time(start);
    let source = media_source(&video).map_err(unsupported)?;
    let link = Url::create_object_url_with_source(&source).map_err(unsupported)?;
    event(|f| {
        source.set_onsourceopen(Some(f));
        video.set_src(&link);
    })
    .await;
    let _ = Url::revoke_object_url(&link);

    let url = format!("{url}&player={}", PAGE.with(|page| *page));
    let from = (start - 1.0).max(0.0);
    let (first, mime, duration) = Connection::open(&url, from).await?;
    let mut connection = Some(first);
    if stopped.load(Ordering::Relaxed) {
        return Ok(());
    }
    let buffer = source.add_source_buffer(&mime).map_err(unsupported)?;
    if let Some(d) = duration {
        source.set_duration(d);
    }
    let player = Player {
        video,
        source,
        buffer,
    };
    player.begin(from);
    if let Ok(started) = player.video.play() {
        // If the browser wants another click for that, the controls are there.
        leptos::task::spawn_local(async move {
            let _ = JsFuture::from(started).await;
        });
    }

    // Where the video ends, once the server got there.
    let mut end = None;
    let (mut broke_at, mut failures) = (0.0, 0);
    while !stopped.load(Ordering::Relaxed) {
        if player.video.error().is_some() || player.closed() {
            return Err("瀏覽器無法播放轉檔後的影片".into());
        }
        let now = player.video.current_time();
        let want = player.range_at(now).map_or(now, |(_, e)| e);
        let ahead = want - now;
        let coming = |c: &Connection| c.from - 1.0 <= want && want <= c.next + 5.0;
        if end.is_some_and(|e| want >= e - 0.5) || !connection.as_ref().is_some_and(coming) {
            connection = None;
        }
        // Where the connection broke off or could not be made, and what to say.
        let mut broken = None;
        match &mut connection {
            None if end.is_some_and(|e| want >= e - 0.5) => {
                // Again: after a jump back from the end more was added.
                let _ = player.source.end_of_stream();
                sleep(250).await;
            }
            None if ahead > LEAST => sleep(250).await,
            // Paused, and it keeps failing: try again when it is needed.
            None if failures > 3 && ahead >= 1.0 && player.video.paused() => sleep(250).await,
            None => {
                // A little earlier, so that no gap is left. And not at the very
                // end, where there may be no picture any more.
                let last = duration.map_or(f64::INFINITY, |d| d - 1.0);
                let from = (want - 0.5).min(last).max(0.0);
                match Connection::open(&url, from).await {
                    Ok((c, _, _)) => {
                        player.begin(from);
                        connection = Some(c);
                    }
                    Err(e) => broken = Some((want, e)),
                }
            }
            Some(_) if ahead > MOST => sleep(250).await,
            Some(c) => match c.read().await {
                Ok(Some(piece)) => {
                    player.append(&piece, &stopped).await;
                    c.fruitless += piece.length();
                    if let Some((_, e)) = player.range(c.next, 0.6).filter(|(_, e)| *e > c.next) {
                        c.next = e;
                        c.fruitless = 0;
                    }
                }
                // It was only a part of the video, and got us further.
                Ok(None) if duration.is_some_and(|d| c.next + 2.0 < d) && c.next > c.from + 0.6 => {
                    connection = None;
                }
                Ok(None) => {
                    end = Some(c.next);
                    if player.range(c.next, 0.6).is_some() {
                        let _ = player.source.end_of_stream();
                    }
                }
                Err(_) => broken = Some((c.next, "影片的連線中斷了".into())),
            },
        }
        // By a long pause, or by trouble. Try again there, at least for as long
        // as there is something to watch meanwhile.
        if let Some((at, message)) = broken {
            connection = None;
            failures = if (at - broke_at).abs() > 1.0 {
                1
            } else {
                failures + 1
            };
            broke_at = at;
            if failures > 3 && ahead < 1.0 {
                return Err(message);
            }
            sleep(500 * failures.min(10)).await;
        }
    }
    Ok(())
}
