//! The first page of a PDF file, for its thumbnail (§9.8).
//!
//! The files are untrusted, and a few hundred bytes of PDF are enough to ask
//! for any amount of time or memory. A thread that does so cannot be stopped,
//! and memory that runs out ends the whole program. So another copy of this
//! program draws the page: it may take [`MEMORY`], is ended when it takes too
//! long, and has nothing to do with the database.

use crate::disk::{self, Held};
use crate::error::{Error, Result};
use crate::transcode::{command, picture, PICTURE_TIME};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use std::alloc::{GlobalAlloc, Layout};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::Arc;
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

/// The other copy: a PDF comes in, a PNG goes out. Whatever goes wrong may end
/// it, as nobody else depends on it.
pub fn draw() {
    CAPPED.store(true, Relaxed);
    // The server ends it before that, unless it is gone itself.
    std::thread::spawn(|| {
        std::thread::sleep(2 * PICTURE_TIME);
        std::process::exit(1);
    });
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
static LEFT: AtomicIsize = AtomicIsize::new(MEMORY);

/// The memory allocator `A`, which gives [`draw`] no more than [`MEMORY`]. In
/// the server it only looks whether it is there.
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
