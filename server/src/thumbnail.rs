//! Thumbnails (§9.8). The pixel count is checked from the header BEFORE
//! decoding, and so is the memory that decoding takes: all the pictures being
//! decoded share one allowance (decompression-bomb defence, §9.5). The header of
//! a WebP picture does not tell what it takes, so another copy of this program
//! decodes those (see [`apart`]).

use crate::error::{Error, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{ColorType, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use std::borrow::Cow;
use std::io::Cursor;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

pub const MAX_PIXELS: u64 = 50_000_000;

/// For how long the cache remembers that a file has no thumbnail, as an empty
/// file there: then it is tried again.
pub const NONE_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// Bytes that the pictures being decoded may take together, however many of
/// them there are at a time: what four of them were meant to take before, at
/// 4 bytes a pixel each. The limits of the `image` crate do not see to it:
/// they leave out the pixels themselves (8 bytes each for 16 bits a channel)
/// and most of what the decoders keep besides, which is several times as
/// much for some files of less than a megabyte.
const ALL_DECODING: u64 = 1 << 30;
static DECODING: Budget = Budget::new(ALL_DECODING);

/// What a PNG may keep besides its pixels (a colour profile, say). Its decoder
/// is held to it, and has twice as much for a moment while such a buffer grows.
/// The same for a GIF, unless its first frame needs more (see [`open`]).
const BESIDES: u64 = 32 << 20;
/// For the thumbnail itself, and odds and ends.
const SMALL: u64 = 2 << 20;
/// Copies of the file, or of parts of it, that a decoder may hold.
const COPIES: u64 = 3;
/// Bytes for each pixel of the width: the rows a decoder is working on.
const ROWS: u64 = 1024;
/// Bytes of Huffman tables that `image-webp` makes of one byte of a picture
/// coded without loss: 2 KiB for a table that some 90 bits describe, and up
/// to 327 680 of them whatever the size of the picture. Found by trying, with
/// little to spare: nothing says that it is the most there can be.
const TABLES: u64 = 200;
/// Bytes of them that there is room for. A picture that an encoder made has
/// less, however large it is: `libwebp` writes 2600 sets of five tables at
/// most, some 30 MiB.
const USUAL_TABLES: u64 = 64 << 20;
/// Copies of a WebP file that the program for those may hold: two while it
/// reads the file, into a buffer that grows, and four in the decoder.
const WEBP_COPIES: u64 = 6;

/// An allowance that is taken in turn: whoever asks first gets it first, so
/// that a large picture is not kept waiting by small ones for ever.
struct Budget {
    all: u64,
    state: Mutex<Turns>,
    changed: Condvar,
}

struct Turns {
    free: u64,
    /// The numbers of the next to ask, and of the next to be served.
    last: u64,
    next: u64,
}

/// A part of the allowance, given back when dropped.
struct Taken<'a>(&'a Budget, u64);

impl Budget {
    const fn new(all: u64) -> Self {
        let state = Mutex::new(Turns {
            free: all,
            last: 0,
            next: 0,
        });
        Budget {
            all,
            state,
            changed: Condvar::new(),
        }
    }

    fn turns(&self) -> MutexGuard<'_, Turns> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for `bytes` of it. `None` if that is more than there is.
    fn take(&self, bytes: u64) -> Option<Taken<'_>> {
        if bytes > self.all {
            return None;
        }
        let mut turns = self.turns();
        let mine = turns.last;
        turns.last += 1;
        while turns.next != mine || turns.free < bytes {
            let woken = self.changed.wait(turns);
            turns = woken.unwrap_or_else(PoisonError::into_inner);
        }
        turns.free -= bytes;
        turns.next += 1;
        self.changed.notify_all();
        Some(Taken(self, bytes))
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        self.0.turns().free += self.1;
        self.0.changed.notify_all();
    }
}

fn unsupported<E>(_: E) -> Error {
    Error::invalid("unsupported image")
}

fn too_large() -> Error {
    Error::invalid("image exceeds pixel limit")
}

fn too_much() -> Error {
    Error::invalid("decoding the image would exceed the memory limit")
}

/// Does `work` with a decoder, which may panic over a file it does not expect.
/// Then that cannot be decoded, like any other that a decoder gives up on.
fn caught<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    // What was being worked on is gone, and nothing else has been changed.
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| Err(unsupported(())))
}

/// The file `data` without the text that a PNG has before its pixels: what a
/// program was told to make it, or all of a drawing, in some MiB. No thumbnail
/// shows it, but the decoder keeps it, and gives up on the picture where that
/// is more than its limit.
fn without_text(data: &[u8]) -> Cow<'_, [u8]> {
    if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Cow::Borrowed(data);
    }
    // Hands over all of the file, piece by piece, and whether each is text.
    let pieces = |found: &mut dyn FnMut(bool, &[u8])| {
        let (start, mut rest) = data.split_at(8);
        found(false, start);
        while let Some(&[a, b, c, d, ref name @ ..]) = rest.get(..8) {
            // The length, the name, what is in it and a sum.
            let len = u32::from_be_bytes([a, b, c, d]) as usize;
            let Some((chunk, after)) = rest.split_at_checked(len.saturating_add(12)) else {
                break;
            };
            if name == b"IDAT" {
                break;
            }
            found(matches!(name, b"tEXt" | b"zTXt" | b"iTXt"), chunk);
            rest = after;
        }
        found(false, rest);
    };
    let mut text = 0;
    pieces(&mut |is_text, piece| text += if is_text { piece.len() } else { 0 });
    if text == 0 {
        return Cow::Borrowed(data);
    }
    let mut kept = Vec::with_capacity(data.len() - text);
    pieces(&mut |is_text, piece| {
        if !is_text {
            kept.extend_from_slice(piece);
        }
    });
    Cow::Owned(kept)
}

/// A decoder for `data` that has read no more than its header, and the format.
fn open(data: &[u8]) -> Result<(ImageFormat, impl ImageDecoder + '_)> {
    let mut reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(unsupported)?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(BESIDES);
    reader.limits(limits.clone());
    let format = reader.format().ok_or_else(|| unsupported(()))?;
    let mut decoder = reader.into_decoder().map_err(unsupported)?;
    if format == ImageFormat::Gif {
        // A first frame that does not fill the picture is read apart from it.
        limits.max_alloc = Some(decoder.total_bytes().max(BESIDES));
        decoder.set_limits(limits).map_err(unsupported)?;
    }
    Ok((format, decoder))
}

/// Bytes for each pixel that `zune-jpeg` keeps of a JPEG picture besides the
/// pixels themselves, going by what is before its first scan. Nothing if it
/// decodes a few rows at a time, as it does when that scan has all the
/// components of a picture that is not progressive. Otherwise it keeps every
/// coefficient until the last scan: 2 bytes each in a progressive picture and
/// 4 in the others, for every component. Anything out of the ordinary counts
/// as the worst: the decoder looks for the next marker where this stops.
fn jpeg_kept(data: &[u8], grey: bool) -> u64 {
    let worst = if grey { 4 } else { 16 };
    let mut frame = None;
    let mut at = 2;
    loop {
        let Some(&[0xff, marker, high, low]) = data.get(at..at + 4) else {
            return worst;
        };
        let len = usize::from(u16::from_be_bytes([high, low]));
        let Some(body) = data.get(at + 4..at + 2 + len) else {
            return worst;
        };
        match (marker, frame) {
            // APPn, COM, DQT, DHT and DRI: skipped by their length.
            (0xe0..=0xef | 0xfe | 0xdb | 0xc4 | 0xdd, _) => {}
            // SOF0 to SOF2, with the number of components. A second one is
            // an error to the decoder.
            (0xc0..=0xc2, None) => match body.get(5) {
                Some(&components @ 1..=4) => frame = Some((marker, u64::from(components))),
                _ => return worst,
            },
            // SOS, with the number of components in this scan.
            (0xda, Some((kind, components))) => {
                let all = body.first().is_some_and(|&n| u64::from(n) == components);
                return match kind {
                    0xc2 => 2 * components,
                    _ if all => 0,
                    _ => 4 * components,
                };
            }
            _ => return worst,
        }
        at += 2 + len;
    }
}

/// Bytes of a WebP file that are coded without loss, pictures (VP8L) and
/// transparency (ALPH) alike. All of it if the file is not what it should be.
fn webp_lossless(data: &[u8]) -> u64 {
    fn chunks(mut data: &[u8], found: &mut u64) -> Option<()> {
        while !data.is_empty() {
            let (name, rest) = data.split_at_checked(4)?;
            let (len, rest) = rest.split_at_checked(4)?;
            let len = u32::from_le_bytes(len.try_into().ok()?) as usize;
            let body = rest.get(..len)?;
            match name {
                b"VP8L" | b"ALPH" => *found += len as u64,
                // A frame of an animation: 16 bytes about it, then its chunks.
                b"ANMF" => chunks(body.get(16..)?, found)?,
                _ => {}
            }
            // Each starts at an even place.
            data = rest.get(len + len % 2..).unwrap_or_default();
        }
        Some(())
    }
    let mut found = 0;
    match data.get(12..).and_then(|all| chunks(all, &mut found)) {
        Some(()) => found,
        None => data.len() as u64,
    }
}

/// The size of the picture in `data`, and the bytes that decoding it takes at
/// most: for the pixels, and for what the decoder of its format keeps besides.
/// Measured in `tests/thumbnail_memory.rs`. For a WebP picture that is what the
/// program that decodes it gets: enough for any that an encoder made.
fn measure(data: &[u8]) -> Result<(u32, u32, u64)> {
    let (format, decoder) = open(data)?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(too_large());
    }
    let len = data.len() as u64;
    // Decoders work on whole blocks, of up to 32 pixels.
    let (w, h) = (u64::from(width) + 32, u64::from(height) + 32);
    let besides = match format {
        // And the file without its text.
        ImageFormat::Png => 2 * BESIDES + len,
        ImageFormat::Gif => BESIDES + decoder.total_bytes().max(BESIDES) + len,
        ImageFormat::Bmp => 0,
        ImageFormat::Jpeg => {
            let grey = decoder.color_type() == ColorType::L8;
            COPIES * len + jpeg_kept(data, grey) * w * h
        }
        // The planes of a lossy picture (1.5), its transparency while that is
        // made out (5), and the canvas of an animation (4).
        ImageFormat::WebP => {
            let tables = (TABLES * webp_lossless(data)).min(USUAL_TABLES);
            WEBP_COPIES * len + 11 * w * h + tables
        }
        _ => return Err(unsupported(())),
    };
    let mut need = decoder.total_bytes() + besides + ROWS * w + SMALL;
    if format == ImageFormat::WebP {
        // Generous for the largest pictures: they do with less.
        need = need.min(ALL_DECODING);
    }
    Ok((width, height, need))
}

/// Bytes that making a thumbnail of `data` takes at most, of the allowance
/// that all pictures share.
pub fn needs(data: &[u8]) -> Result<u64> {
    Ok(measure(&without_text(data))?.2)
}

fn is_webp(data: &[u8]) -> bool {
    matches!(image::guess_format(data), Ok(ImageFormat::WebP))
}

/// Bytes of memory for another copy of this program to make the thumbnail of
/// `data` with (`pdf::thumbnail`), if that is the way to make it: of every
/// WebP picture. The `image` crate passes no limit on to its decoder, and that
/// believes the file: data about the picture (EXIF) may be said to take 4 GiB,
/// the picture inside may be larger than the file says at its start, and what
/// is coded without loss may have hundreds of MiB of tables. Those are many
/// small pieces of memory, too, which stay with this program long after they
/// are given back. The other program is held to its memory whatever the
/// decoder does, and a crafted file only ends it.
pub fn apart(data: &[u8]) -> Option<u64> {
    // The header of these is a few bytes, read without leave.
    is_webp(data).then(|| caught(|| needs(data)).ok()).flatten()
}

/// A part of the allowance that another program takes, until this is dropped.
pub struct Lent {
    pub bytes: u64,
    _taken: Taken<'static>,
}

/// Waits for `bytes` of the allowance. `None` if that is more than there is.
pub fn lend(bytes: u64) -> Option<Lent> {
    let _taken = DECODING.take(bytes)?;
    Some(Lent { bytes, _taken })
}

/// As [`generate`], in a program that does nothing else and is held to its
/// memory as a whole: there is nobody to wait for.
pub fn generate_alone(data: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    generate_within(&Budget::new(u64::MAX), data, max_dim)
}

/// Decodes `data`, turns it upright (phones store photos sideways and say so
/// in EXIF) and fits it within `max_dim`², never upscaling. Returns a JPEG;
/// a PNG, some ten times as large, only where JPEG would not do: for images
/// with transparency, and for small ones such as icons and sprites. Not of
/// WebP pictures, for which nothing holds the decoder to a limit here (see
/// [`apart`]).
pub fn generate(data: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    if is_webp(data) {
        return Err(unsupported(()));
    }
    generate_within(&DECODING, data, max_dim)
}

/// The most pixels on a side of a thumbnail that is asked for with `max_dim`.
fn side(max_dim: u32) -> u32 {
    if max_dim == 0 {
        256
    } else {
        max_dim
    }
}

/// Whether `thumb` begins as what [`generate`] returns for `max_dim`: a JPEG
/// or PNG picture that is no larger, going by its header. For what another
/// program made of a file from anywhere: whoever is shown it decodes no more
/// pixels than that. Reading the header takes a copy of a JPEG, and up to
/// [`SMALL`] for a PNG. The rest is not decoded again here: of what is not
/// ours that takes several times as much, besides the allowance, and still
/// does not tell what follows a picture.
pub fn is_one(thumb: &[u8], max_dim: u32) -> bool {
    let reader = ImageReader::new(Cursor::new(thumb)).with_guessed_format();
    let Ok(mut reader) = reader else {
        return false;
    };
    if !matches!(reader.format(), Some(ImageFormat::Jpeg | ImageFormat::Png)) {
        return false;
    }
    let mut limits = Limits::default();
    limits.max_alloc = Some(SMALL);
    reader.limits(limits);
    let side = 1..=side(max_dim);
    let fits = |(w, h)| side.contains(&w) && side.contains(&h);
    caught(|| reader.into_dimensions().map_err(unsupported)).is_ok_and(fits)
}

fn generate_within(budget: &Budget, data: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    caught(|| decode(budget, data, max_dim))
}

fn decode(budget: &Budget, data: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    let max_dim = side(max_dim);
    // Reading the header takes memory, too: a PNG has its colour profile
    // there. That goes before the rest is waited for.
    let header = (COPIES * data.len() as u64).saturating_add(2 * BESIDES);
    let (w, h, need) = {
        let _taken = budget.take(header).ok_or_else(too_much)?;
        measure(&without_text(data))?
    };
    let _taken = budget.take(need.max(header)).ok_or_else(too_much)?;
    let data = without_text(data);
    let (_, mut decoder) = open(&data)?;
    let orientation = decoder.orientation().map_err(unsupported)?;
    let mut img = DynamicImage::from_decoder(decoder).map_err(unsupported)?;
    let shrink = w > max_dim || h > max_dim;
    if shrink {
        img = img.thumbnail(max_dim, max_dim);
    }
    img.apply_orientation(orientation);
    let img = img.into_rgba8();
    let mut out = Vec::new();
    if shrink && img.pixels().all(|p| p[3] == u8::MAX) {
        let rgb = DynamicImage::ImageRgba8(img).into_rgb8();
        rgb.write_with_encoder(JpegEncoder::new_with_quality(&mut out, 82))
            .map_err(Error::internal)?;
    } else {
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .map_err(Error::internal)?;
    }
    Ok(out)
}

/// The type of what [`generate`] returned.
pub fn mime(thumb: &[u8]) -> &'static str {
    if thumb.starts_with(b"\xff\xd8") {
        "image/jpeg"
    } else {
        "image/png"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb([200, 10, 10]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn scales_down_preserving_aspect() {
        let t = generate(&png(600, 300), 256).unwrap();
        let (w, h) = ImageReader::new(Cursor::new(&t))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!((w, h), (256, 128));
    }

    #[test]
    fn photos_are_turned_upright() {
        // Left half red, right half blue; EXIF says "rotate 90° clockwise".
        let img = image::RgbImage::from_fn(600, 300, |x, _| {
            image::Rgb(if x < 300 { [255, 0, 0] } else { [0, 0, 255] })
        });
        let mut jpeg = Vec::new();
        img.write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
            .unwrap();
        let exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let mut marked = vec![0xff, 0xd8, 0xff, 0xe1, 0, exif.len() as u8 + 2];
        marked.extend(exif);
        marked.extend(&jpeg[2..]);
        let t = generate(&marked, 256).unwrap();
        assert_eq!(mime(&t), "image/jpeg");
        let t = image::load_from_memory(&t).unwrap().into_rgb8();
        assert_eq!(t.dimensions(), (128, 256));
        let (top, bottom) = (t.get_pixel(64, 40), t.get_pixel(64, 215));
        assert!(top[0] > 200 && top[2] < 60, "{top:?}");
        assert!(bottom[2] > 200 && bottom[0] < 60, "{bottom:?}");
    }

    #[test]
    fn transparency_is_kept() {
        let img = image::RgbaImage::from_pixel(600, 600, image::Rgba([9, 9, 9, 0]));
        let mut data = Vec::new();
        img.write_to(&mut Cursor::new(&mut data), ImageFormat::Png)
            .unwrap();
        let t = generate(&data, 256).unwrap();
        assert_eq!(mime(&t), "image/png");
        assert_eq!(
            image::load_from_memory(&t)
                .unwrap()
                .into_rgba8()
                .get_pixel(0, 0)[3],
            0
        );
    }

    #[test]
    fn small_images_not_upscaled_and_garbage_rejected() {
        let t = generate(&png(10, 20), 256).unwrap();
        assert_eq!(mime(&t), "image/png");
        let (w, h) = ImageReader::new(Cursor::new(&t))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!((w, h), (10, 20));
        assert!(generate(b"not an image", 256).is_err());
    }

    #[test]
    fn what_begins_as_a_thumbnail() {
        // A JPEG of a picture that was made smaller, a PNG of a small one.
        let (shrunk, small) = (generate(&png(600, 300), 256), generate(&png(10, 20), 0));
        let (shrunk, small) = (shrunk.unwrap(), small.unwrap());
        assert_eq!((mime(&shrunk), mime(&small)), ("image/jpeg", "image/png"));
        assert!(is_one(&shrunk, 256) && is_one(&shrunk, 0) && is_one(&small, 20));
        // More pixels than were asked for, either way.
        assert!(!is_one(&shrunk, 255) && !is_one(&small, 19));
        assert!(!is_one(&png(20, 257), 256) && !is_one(&png(257, 20), 256));
        // The first bytes of one and no more, or with something else.
        assert!(!is_one(&small[..33], 256) && !is_one(&shrunk[..2], 256));
        assert!(!is_one(&[&small[..8], &b"<script>"[..]].concat(), 256));
        // Other pictures, and none.
        let mut webp = Vec::new();
        let img = image::RgbaImage::new(10, 10);
        img.write_to(&mut Cursor::new(&mut webp), ImageFormat::WebP)
            .unwrap();
        assert!(!is_one(&webp, 256) && !is_one(b"GIF89a", 256) && !is_one(b"", 256));
    }

    /// Whoever asks first is served first, also when a later one would fit.
    #[test]
    fn the_allowance_is_taken_in_turn() {
        use std::sync::{mpsc, Arc};
        use std::time::Duration;
        let budget = Arc::new(Budget::new(100));
        assert!(budget.take(101).is_none());
        let first = budget.take(60).unwrap();
        let (tell, told) = mpsc::channel();
        for (turn, bytes) in [(1, 60), (2, 10)] {
            let (theirs, tell) = (budget.clone(), tell.clone());
            std::thread::spawn(move || {
                let _taken = theirs.take(bytes).unwrap();
                tell.send(bytes).unwrap();
                std::thread::sleep(Duration::from_millis(50));
            });
            while budget.turns().last == turn {
                std::thread::yield_now();
            }
        }
        // The second has room, but the first waits before it.
        assert!(told.recv_timeout(Duration::from_millis(100)).is_err());
        drop(first);
        let minute = Duration::from_secs(60);
        let mut served = [(); 2].map(|()| told.recv_timeout(minute).unwrap());
        served.sort();
        assert_eq!(served, [10, 60]);
        while budget.turns().free != 100 {
            std::thread::yield_now();
        }
    }

    #[test]
    fn what_does_not_fit_is_not_decoded() {
        // Half a megabyte of pixels, and what a PNG may keep besides.
        let data = png(600, 300);
        let enough = Budget::new(2 * BESIDES + (4 << 20));
        assert!(generate_within(&enough, &data, 256).is_ok());
        assert_eq!(enough.turns().free, enough.all);
        for short in [2 * BESIDES + (2 << 20), 2 * BESIDES - 1] {
            let refused = generate_within(&Budget::new(short), &data, 256);
            assert!(matches!(refused, Err(Error::Invalid(why)) if why.contains("memory")));
        }
        // Read with the same limits, and given back when it fails.
        assert!(generate_within(&enough, &data[..data.len() / 2], 256).is_err());
        assert_eq!(enough.turns().free, enough.all);
    }

    #[test]
    fn a_panic_gives_back_the_allowance() {
        // A palette of four bytes, not a multiple of three.
        let mut data = png(1, 1);
        data[25] = 3;
        let sum = crc32fast::hash(&data[12..29]).to_be_bytes();
        data[29..33].copy_from_slice(&sum);
        let palette = b"PLTE\x01\x02\x03\x04";
        let sum = crc32fast::hash(palette).to_be_bytes();
        let palette = [&[0, 0, 0, 4], &palette[..], &sum].concat();
        data.splice(33..33, palette);
        let budget = Budget::new(ALL_DECODING);
        let refused = generate_within(&budget, &data, 256);
        assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
        assert_eq!(budget.turns().free, budget.all);
        // It does panic. Once it does not, it needs another file here.
        let panics = catch_unwind(|| decode(&Budget::new(ALL_DECODING), &data, 256));
        assert!(panics.is_err());
    }

    #[test]
    fn text_is_left_out_of_a_png() {
        let whole = png(600, 300);
        assert!(matches!(without_text(&whole), Cow::Borrowed(_)));
        let chunk = |name: &[u8; 4], body: &[u8]| {
            let len = (body.len() as u32).to_be_bytes();
            [&len, &name[..], body, b"sum?"].concat()
        };
        let texts = [chunk(b"tEXt", b"a\0b"), chunk(b"iTXt", b"")].concat();
        let (other, more) = (chunk(b"gAMA", b"none"), chunk(b"zTXt", b"c"));
        let (head, rest) = whole.split_at(33);
        let with = [head, &texts, &other, &more, rest].concat();
        assert_eq!(*without_text(&with), [head, &other, rest].concat());
        // Not after the pixels, nor what is cut off or only looks like it.
        for (before, after) in [(head, &[][..]), (&whole, &texts), (head, &texts[..14])] {
            let odd = [before, after].concat();
            assert_eq!(*without_text(&odd), odd);
        }
        let endless = [head, &u32::MAX.to_be_bytes(), b"tEXt", rest].concat();
        assert_eq!(*without_text(&endless), endless);
        let gif = [b"GIF89a..", &texts[..]].concat();
        assert_eq!(*without_text(&gif), gif);
    }

    /// A WebP picture of noise, which an encoder cannot make smaller: nearly
    /// 3 bytes for each pixel, coded without loss.
    fn noise(w: u32, h: u32) -> Vec<u8> {
        let mut seed = 1u32;
        let img = image::RgbaImage::from_fn(w, h, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgba(seed.to_be_bytes())
        });
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::WebP)
            .unwrap();
        out
    }

    #[test]
    fn which_pictures_another_program_decodes() {
        // Every WebP picture, and with room for the usual tables at most,
        // whatever their 200 times the file would come to.
        let (small, large) = (noise(70, 70), noise(400, 400));
        assert!(small.len() > 15_000 && small.len() < 20_000);
        assert!(large.len() > 500_000, "{}", large.len());
        let there = apart(&small).unwrap();
        assert!(there > TABLES * 15_000 && there < 8 << 20, "{there}");
        let there = apart(&large).unwrap();
        assert_eq!(there, needs(&large).unwrap());
        // The usual tables, the pixels and the file, a few times each.
        let rest = 15 * 432 * 432 + 6 * large.len() as u64 + (ROWS << 9) + SMALL;
        assert!(there > USUAL_TABLES && there < USUAL_TABLES + rest);
        // Transparency without loss in a lossy picture counts, too.
        let alpha = [&b"ALPH"[..], &40_000u32.to_le_bytes(), &[0; 40_000]].concat();
        let lossy = [0, 0, 0, 0x9d, 0x01, 0x2a, 64, 0, 64, 0];
        let lossy = [&b"VP8 "[..], &10u32.to_le_bytes(), &lossy].concat();
        let extended = [0x10, 0, 0, 0, 63, 0, 0, 63, 0, 0];
        let extended = [&b"VP8X"[..], &10u32.to_le_bytes(), &extended].concat();
        let mixed = [&b"RIFF....WEBP"[..], &extended, &alpha, &lossy].concat();
        assert!(apart(&mixed).unwrap() > TABLES * 40_000);
        // Never more than there is for all.
        let more = (ALL_DECODING / WEBP_COPIES) as u32;
        let junk = [&b"JUNK"[..], &more.to_le_bytes(), &vec![0; more as usize]];
        let long = [&mixed[..], &junk.concat()].concat();
        assert_eq!(apart(&long), Some(ALL_DECODING));
        // No other kind, and nothing that is no picture.
        assert_eq!(apart(&png(600, 300)), None);
        assert_eq!(apart(&large[..20]), None);
        assert_eq!(apart(b"not an image"), None);

        // Of the allowance, and no more than there is.
        assert!(lend(ALL_DECODING + 1).is_none());
        assert_eq!(lend(there).unwrap().bytes, there);
        // The other program decodes it whatever it was said to take. Here
        // nobody does.
        let thumb = generate_alone(&large, 256).unwrap();
        assert_eq!(mime(&thumb), "image/png");
        assert!(generate(&large, 256).is_err() && generate(&small, 256).is_err());
        assert!(generate_alone(b"not an image", 256).is_err());
    }

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let len = (body.len() as u16 + 2).to_be_bytes();
        [&[0xff, marker], &len[..], body].concat()
    }

    /// The start of a JPEG file: `before`, a frame of the kind `frame` with
    /// `components`, and a scan with `in_scan` of them.
    fn jpeg_start(before: &[u8], frame: u8, components: u8, in_scan: u8) -> Vec<u8> {
        let frame = segment(frame, &[8, 0, 16, 0, 16, components]);
        [&[0xff, 0xd8], before, &frame, &segment(0xda, &[in_scan])].concat()
    }

    #[test]
    fn what_a_jpeg_decoder_keeps() {
        let tables = [segment(0xe0, b"JFIF\0"), segment(0xdb, &[0; 65])].concat();
        assert_eq!(jpeg_kept(&jpeg_start(&tables, 0xc0, 3, 3), false), 0);
        assert_eq!(jpeg_kept(&jpeg_start(&tables, 0xc1, 4, 4), false), 0);
        assert_eq!(jpeg_kept(&jpeg_start(&tables, 0xc0, 1, 1), true), 0);
        assert_eq!(jpeg_kept(&jpeg_start(&tables, 0xc0, 3, 1), false), 12);
        assert_eq!(jpeg_kept(&jpeg_start(&tables, 0xc0, 4, 3), false), 16);
        assert_eq!(jpeg_kept(&jpeg_start(&tables, 0xc2, 3, 3), false), 6);
        assert_eq!(jpeg_kept(&jpeg_start(&tables, 0xc2, 1, 1), true), 2);
        // Where the decoder would look on for a marker (in the segment of one
        // it does not know, after other bytes), with other ways of coding, a
        // second frame, or cut off: as if it kept everything.
        let hidden = segment(0x02, &segment(0xda, &[1]));
        let second = segment(0xc0, &[8, 0, 16, 0, 16, 3]);
        for odd in [&hidden[..], &[0xff], &[0], &second] {
            assert_eq!(jpeg_kept(&jpeg_start(odd, 0xc0, 3, 3), false), 16);
        }
        for frame in [0xc3, 0xc9, 0xca] {
            assert_eq!(jpeg_kept(&jpeg_start(&[], frame, 3, 3), false), 16);
        }
        assert_eq!(jpeg_kept(&jpeg_start(&[], 0xc0, 5, 5), false), 16);
        assert_eq!(jpeg_kept(&jpeg_start(&[], 0xc0, 3, 3)[..12], false), 16);
        assert_eq!(jpeg_kept(b"\xff\xd8\xff", true), 4);
    }

    #[test]
    fn what_of_a_webp_is_coded_without_loss() {
        let chunk = |name: &[u8; 4], len: usize| {
            let body = vec![7; len + len % 2];
            [&name[..], &(len as u32).to_le_bytes(), &body].concat()
        };
        let file = |chunks: &[Vec<u8>]| [&b"RIFF....WEBP"[..], &chunks.concat()].concat();
        let lossy = file(&[chunk(b"VP8X", 10), chunk(b"ALPH", 7), chunk(b"VP8 ", 90)]);
        assert_eq!(webp_lossless(&lossy), 7);
        assert_eq!(
            webp_lossless(&file(&[chunk(b"VP8L", 30), chunk(b"EXIF", 5)])),
            30
        );
        // In the frames of an animation.
        let frame = [
            &[0; 8][..],
            &[0; 16],
            &chunk(b"ALPH", 3),
            &chunk(b"VP8L", 20),
        ]
        .concat();
        let mut moving = [&b"ANMF"[..], &(frame.len() as u32 - 8).to_le_bytes()].concat();
        moving.extend(&frame[8..]);
        let moving = file(&[chunk(b"VP8X", 10), moving.clone(), moving]);
        assert_eq!(webp_lossless(&moving), 46);
        // Not as it should be: all of it may be.
        let cut = &lossy[..lossy.len() - 40];
        assert_eq!(webp_lossless(cut), cut.len() as u64);
        assert_eq!(webp_lossless(b"RIFF"), 4);
    }
}
