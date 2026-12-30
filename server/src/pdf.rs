//! The first page of a PDF file, for its thumbnail (§9.8).
//!
//! The files are untrusted, and a few hundred bytes of PDF are enough to ask
//! for any amount of time or memory. A thread that does so cannot be stopped,
//! and memory that runs out ends the whole program. So another copy of this
//! program draws the page: it may take [`MEMORY`], is ended when it takes too
//! long, and has nothing to do with the database.
//!
//! The same for pictures whose decoder may take any amount of memory: WebP
//! (see [`crate::thumbnail::apart`]).

use crate::disk::{self, Held};
use crate::error::{Error, Result};
use crate::thumbnail::{self, Lent};
use crate::transcode::{command, picture, PICTURE_TIME};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use std::alloc::{GlobalAlloc, Layout};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// The first argument that makes `filetag-server` draw what it reads.
pub const COMMAND: &str = "draw-pdf";
/// Read as a whole: the index of a PDF is at its end.
const MAX_FILE: u64 = 128 << 20;
/// For the file and everything it needs. An A3 page scanned in colour, at 600
/// dots per inch, takes some 220 MiB.
const MEMORY: isize = 384 << 20;
/// Pixels on the longer side, see [`crate::transcode::FRAME`].
const SIZE: f32 = 512.0;

/// The first argument that makes `filetag-server` make the thumbnail of the
/// picture it reads. The longer side in pixels and the bytes of memory it may
/// take follow.
pub const PICTURE: &str = "draw-picture";
/// How long that may take: more than the largest picture does on a slow
/// machine. Here it would have as long as it likes.
pub const PICTURE_WAIT: Duration = Duration::from_secs(30);

/// Draws the first page of `file`, of `size` bytes, with `program`: ourselves.
/// `place` is for that.
pub async fn first_page(
    program: &Path,
    file: Held<File>,
    size: i64,
    place: Arc<disk::Program>,
) -> Result<Vec<u8>> {
    if size > MAX_FILE as i64 {
        return Err(Error::invalid("the PDF is too large"));
    }
    let mut c = command(program);
    c.arg(COMMAND).stdin(file.try_clone()?);
    let page = picture(c, Instant::now() + PICTURE_TIME, &place).await?;
    page.ok_or_else(|| Error::invalid("the PDF cannot be drawn"))
}

/// The thumbnail of the picture `data`, as [`thumbnail::generate`] makes it,
/// but made by `program`, ourselves, with the memory that was `lent` and no
/// more. `place` is for that, and `time` what it may take. `None` if that was
/// not enough: a picture has its limit of pixels, so it is the machine that is
/// busy or slow, and nothing is known about the file.
pub async fn thumbnail(
    program: &Path,
    data: Vec<u8>,
    max_dim: u32,
    lent: Lent,
    place: Arc<disk::Program>,
    time: Duration,
) -> Result<Option<Vec<u8>>> {
    let (from, mut to) = std::io::pipe()?;
    let mut c = command(program);
    c.args([PICTURE, &max_dim.to_string(), &lent.bytes.to_string()]);
    c.stdin(from);
    // Fails, and so ends, when the program is gone before it has read all.
    tokio::task::spawn_blocking(move || to.write_all(&data));
    let end = Instant::now() + time;
    let thumb = picture(c, end, &place).await;
    drop(lent);
    let Some(thumb) = thumb? else {
        // Ended by us, which is never before the time is up, or by itself?
        if Instant::now() >= end {
            return Ok(None);
        }
        return Err(Error::invalid("the picture cannot be drawn"));
    };
    // From a program that has read a file from anywhere: a picture, no less,
    // and of no more pixels than it was asked for.
    if !thumbnail::is_one(&thumb, max_dim) {
        return Err(Error::invalid("the picture cannot be drawn"));
    }
    Ok(Some(thumb))
}

/// Makes this copy one that may take `memory` bytes and `time`. The server
/// ends it before that, unless it is gone itself. One that is refused memory
/// ends with a signal, and shall not leave a file with all it had (a core
/// dump) where the system keeps those: hundreds of MiB for each crafted file.
fn alone(memory: isize, time: Duration) {
    #[cfg(unix)]
    {
        use rustix::process::{setrlimit, Resource, Rlimit};
        let none = Rlimit {
            current: Some(0),
            maximum: Some(0),
        };
        let _ = setrlimit(Resource::Core, none);
    }
    // A program that the kernel hands them to (systemd-coredump, apport) is
    // started whatever that limit, and is left to heed it. Not for this.
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{set_dumpable_behavior, DumpableBehavior};
        let _ = set_dumpable_behavior(DumpableBehavior::NotDumpable);
    }
    LEFT.store(memory, Relaxed);
    CAPPED.store(true, Relaxed);
    std::thread::spawn(move || {
        std::thread::sleep(time);
        std::process::exit(1);
    });
}

/// The other copy for pictures: one comes in, its thumbnail goes out. `args`
/// are what follows [`PICTURE`].
pub fn draw_picture(mut args: impl Iterator<Item = String>) {
    let max_dim = args.next().and_then(|n| n.parse().ok()).expect("a size");
    let memory = args.next().and_then(|n| n.parse().ok());
    alone(memory.expect("bytes of memory"), 2 * PICTURE_WAIT);
    let mut data = Vec::new();
    std::io::stdin().read_to_end(&mut data).expect("a file");
    let thumb = thumbnail::generate_alone(&data, max_dim).expect("a picture");
    std::io::stdout().write_all(&thumb).expect("a reader");
}

/// The other copy: a PDF comes in, a PNG goes out. Whatever goes wrong may end
/// it, as nobody else depends on it.
pub fn draw() {
    alone(MEMORY, 2 * PICTURE_TIME);
    let mut data = Vec::new();
    let read = std::io::stdin().take(MAX_FILE).read_to_end(&mut data);
    read.expect("a file");
    let pdf = hayro::hayro_syntax::Pdf::new(data).expect("a PDF");
    let page = pdf.pages().first().expect("a page");
    let (w, h) = page.render_dimensions();
    let scale = SIZE / w.max(h);
    let page = hayro::render(
        page,
        &RenderCache::new(),
        &Default::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    let png = page.into_png().expect("a picture");
    std::io::stdout().write_all(&png).expect("a reader");
}

static CAPPED: AtomicBool = AtomicBool::new(false);
static LEFT: AtomicIsize = AtomicIsize::new(0);

/// The memory allocator `A`, which gives the other copy no more than it may
/// take (see [`alone`]). In the server it only looks whether it is there.
pub struct Capped<A>(pub A);

impl<A> Capped<A> {
    /// Takes `n` bytes, if there are as many. If not, the program ends.
    fn take(n: usize) -> bool {
        !CAPPED.load(Relaxed) || LEFT.fetch_sub(n as isize, Relaxed) >= n as isize
    }

    fn give(n: usize) {
        if CAPPED.load(Relaxed) {
            LEFT.fetch_add(n as isize, Relaxed);
        }
    }
}

// SAFETY: hands everything on to `A`, or refuses with a null pointer.
unsafe impl<A: GlobalAlloc> GlobalAlloc for Capped<A> {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if !Self::take(l.size()) {
            return std::ptr::null_mut();
        }
        self.0.alloc(l)
    }

    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        if !Self::take(l.size()) {
            return std::ptr::null_mut();
        }
        self.0.alloc_zeroed(l)
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        self.0.dealloc(p, l);
        Self::give(l.size());
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        if !Self::take(size.saturating_sub(l.size())) {
            return std::ptr::null_mut();
        }
        Self::give(l.size().saturating_sub(size));
        self.0.realloc(p, l, size)
    }
}
