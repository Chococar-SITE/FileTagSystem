//! What decoding a picture for its thumbnail takes (§9.5, §9.8): never more
//! memory than `thumbnail::needs` says before, which is what the pictures
//! being decoded share. The pictures here are made for what their decoders
//! keep besides the pixels; most are a few hundred bytes for millions of
//! pixels. One test only: the memory of the whole program is counted.
//!
//! Some also have to take no less than they did. Where that fails, a decoder
//! has become more frugal, and what is asked for it can be lowered.

mod common;

use axum::http::StatusCode;
use filetag_server::error::Error;
use filetag_server::thumbnail::{apart, generate, generate_alone, needs};
use image::{DynamicImage, ImageFormat};
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Cursor, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

const MIB: u64 = 1 << 20;

struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

fn more(bytes: usize) {
    MOST.fetch_max(NOW.fetch_add(bytes, Relaxed) + bytes, Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        more(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        more(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        NOW.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(at, layout) }
    }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // The old and the new one, as when it has to be moved.
        more(size);
        NOW.fetch_sub(layout.size(), Relaxed);
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The most memory that `work` had at a time, over what there was before.
fn most<T>(work: impl FnOnce() -> T) -> (T, u64) {
    let before = NOW.load(Relaxed);
    MOST.store(before, Relaxed);
    let done = work();
    (done, MOST.load(Relaxed).saturating_sub(before) as u64)
}

fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
    let len = (body.len() as u16 + 2).to_be_bytes();
    [&[0xff, marker], &len[..], body].concat()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scans {
    /// Not progressive, all components in one scan: what cameras write.
    Together,
    /// Not progressive, a scan for each component.
    Apart,
    Progressive,
}

/// A JPEG picture of `w` × `h` with `components`, all of one colour: every
/// block says "as before" and "nothing more", in a bit each.
fn jpeg(w: u16, h: u16, components: u8, scans: Scans) -> Vec<u8> {
    let mut out = vec![0xff, 0xd8];
    out.extend(segment(0xdb, &[&[0][..], &[1; 64]].concat()));
    let mut frame = [&[8][..], &h.to_be_bytes(), &w.to_be_bytes(), &[components]].concat();
    for id in 1..=components {
        frame.extend([id, 0x11, 0]);
    }
    let kind = if scans == Scans::Progressive {
        0xc2
    } else {
        0xc0
    };
    out.extend(segment(kind, &frame));
    // A table with one code of one bit: for DC and for AC.
    let table = [&[1][..], &[0; 15], &[0]].concat();
    out.extend(segment(
        0xc4,
        &[&[0x00][..], &table, &[0x10], &table].concat(),
    ));
    let blocks = usize::from(w.div_ceil(8)) * usize::from(h.div_ceil(8));
    let mut scan = |ids: &[u8], bits: usize, last: u8| {
        let mut head = vec![ids.len() as u8];
        ids.iter().for_each(|&id| head.extend([id, 0x00]));
        head.extend([0, last, 0]);
        out.extend(segment(0xda, &head));
        let bits = blocks * ids.len() * bits;
        out.extend(vec![0; bits / 8]);
        if !bits.is_multiple_of(8) {
            out.push(0x7f);
        }
    };
    let ids: Vec<u8> = (1..=components).collect();
    match scans {
        Scans::Together => scan(&ids, 2, 63),
        Scans::Apart => ids.iter().for_each(|&id| scan(&[id], 2, 63)),
        Scans::Progressive => scan(&ids, 1, 0),
    }
    out.extend([0xff, 0xd9]);
    out
}

fn encoded(img: DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), format).unwrap();
    out
}

/// Pixels that do not compress to nothing.
fn noise(w: u32, h: u32) -> image::RgbaImage {
    let mut seed = 1u32;
    image::RgbaImage::from_fn(w, h, |x, y| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [a, b, c, _] = seed.to_be_bytes();
        image::Rgba([a, b ^ x as u8, c ^ y as u8, 255 - (a & 1)])
    })
}

/// `len` zero bytes as a zlib stream, some thousand times smaller.
fn zeros(len: usize) -> Vec<u8> {
    let mut bits = Bits::default();
    // The last block, with the codes that need no table.
    bits.put(0b011, 3);
    bits.code(0x30, 8);
    let mut left = len - 1;
    while left > 0 {
        // The 258 bytes before, or as many as are left: codes 285 and 257…
        let run = left.min(258);
        match run {
            258 => bits.code(0xc5, 8),
            3..=10 => bits.code(run as u32 - 2, 7),
            _ => {
                bits.code(0x30, 8);
                left -= 1;
                continue;
            }
        }
        // … from one byte back.
        bits.code(0, 5);
        left -= run;
    }
    bits.code(0, 7);
    let sum = ((len % 65521) as u32) << 16 | 1;
    [&[0x78, 0x01][..], &bits.done(), &sum.to_be_bytes()].concat()
}

fn png_chunk(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let named = [&name[..], body].concat();
    let sum = crc32fast::hash(&named).to_be_bytes();
    [&(body.len() as u32).to_be_bytes()[..], &named, &sum].concat()
}

/// `png` with a colour profile of `len` bytes.
fn with_profile(png: &[u8], len: usize) -> Vec<u8> {
    let profile = [&b"big\0\0"[..], &zeros(len)].concat();
    // After the signature and IHDR.
    [&png[..33], &png_chunk(b"iCCP", &profile), &png[33..]].concat()
}

/// `png` with `texts` before its pixels, each a chunk and what is in it.
fn with_texts(png: &[u8], texts: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let texts = texts.iter().map(|(name, body)| png_chunk(name, body));
    let texts = texts.collect::<Vec<_>>().concat();
    [&png[..33], &texts, &png[33..]].concat()
}

/// The start of a PNG of `w` × `h` in 16 bits with transparency, in seven
/// passes (`interlaced`) or one.
fn png16_head(w: u32, h: u32, interlaced: bool) -> Vec<u8> {
    let kind = [16, 6, 0, 0, u8::from(interlaced)];
    let head = [&w.to_be_bytes()[..], &h.to_be_bytes(), &kind].concat();
    [&b"\x89PNG\r\n\x1a\n"[..], &png_chunk(b"IHDR", &head)].concat()
}

/// All of it, every pixel zero.
fn png16(w: u32, h: u32, interlaced: bool) -> Vec<u8> {
    let rows = |w: u32, h: u32| {
        if w == 0 {
            0
        } else {
            (1 + 8 * w as usize) * h as usize
        }
    };
    let passes = [(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4)];
    let passes = [&passes[..], &[(0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)]].concat();
    let in_passes = passes
        .iter()
        .map(|&(x, y, dx, dy)| rows((w + dx - 1 - x) / dx, (h + dy - 1 - y) / dy));
    let len = match interlaced {
        true => in_passes.sum(),
        false => rows(w, h),
    };
    let mut out = png16_head(w, h, interlaced);
    out.extend(png_chunk(b"IDAT", &zeros(len)));
    out.extend(png_chunk(b"IEND", &[]));
    out
}

/// A GIF of `w` × `h` whose only frame starts one pixel to the right.
fn gif(w: u16, h: u16) -> Vec<u8> {
    let (w, h) = (w.to_le_bytes(), h.to_le_bytes());
    let mut out = [&b"GIF89a"[..], &w, &h, &[0, 0, 0]].concat();
    let frame = (u16::from_le_bytes(w) - 1).to_le_bytes();
    // At (1, 0), with two colours of its own.
    out.extend([&[0x2c, 1, 0, 0, 0][..], &frame, &h, &[0x80], &[9; 6], &[2]].concat());
    let pixels = usize::from(u16::from_le_bytes(frame)) * usize::from(u16::from_le_bytes(h));
    let mut bits = Bits::default();
    // "Forget the table" (4), then two pixels (0): the codes stay 3 bits wide.
    for _ in 0..pixels.div_ceil(2) {
        bits.put(4, 9);
    }
    bits.put(5, 3);
    for part in bits.done().chunks(255) {
        out.push(part.len() as u8);
        out.extend(part);
    }
    out.extend([0, 0x3b]);
    out
}

/// Bits as GIF, zlib and WebP pack them: the first in the lowest place.
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    held: u64,
    count: u32,
}

impl Bits {
    fn put(&mut self, value: u32, count: u32) {
        self.held |= u64::from(value) << self.count;
        self.count += count;
        while self.count >= 8 {
            self.out.push(self.held as u8);
            self.held >>= 8;
            self.count -= 8;
        }
    }

    /// A Huffman code, which starts with its highest bit.
    fn code(&mut self, code: u32, len: u32) {
        (0..len).rev().for_each(|bit| self.put(code >> bit & 1, 1));
    }

    fn done(mut self) -> Vec<u8> {
        self.put(0, 7);
        self.out
    }
}

/// A code for one symbol only, which then takes no bits in the picture.
fn only(bits: &mut Bits, symbol: u32) {
    bits.put(0b01, 2);
    match symbol {
        0 | 1 => bits.put(symbol << 1, 2),
        _ => bits.put(symbol << 1 | 1, 9),
    }
}

/// A code for eleven symbols, in 1 to 10 bits: its table has 1024 entries,
/// and describing it takes 93 bits.
fn wide(bits: &mut Bits) {
    bits.put(0, 1);
    bits.put(14 - 4, 4);
    // The lengths of the codes for the lengths 1 to 10, in the order of the
    // format: 17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10.
    for len in [0, 0, 0, 3, 3, 3, 3, 3, 0, 3, 4, 4, 4, 4] {
        bits.put(len, 3);
    }
    // Eleven symbols follow.
    bits.put(1, 1);
    bits.put(1, 3);
    bits.put(11 - 2, 4);
    for len in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 10] {
        match len {
            1..=6 => bits.code(len - 1, 3),
            _ => bits.code(len + 5, 4),
        }
    }
}

/// A WebP picture without loss (VP8L), `w` × `h`, all of one colour. With
/// `groups` over one, its parts are said to take their codes from so many
/// sets of five, each with tables as large as they get; the picture uses the
/// last.
fn vp8l(w: u32, h: u32, groups: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.put(0x2f, 8);
    bits.put(w - 1, 14);
    bits.put(h - 1, 14);
    // Transparency; version 0; no transform; no colour cache.
    bits.put(1, 6);
    match groups {
        1 => {
            bits.put(0, 1);
            (0..5).for_each(|_| only(&mut bits, 0));
        }
        _ => {
            // A picture of which set each block of 4 × 4 uses, itself of one
            // colour and without a cache: red and green are the number.
            bits.put(1, 5);
            let last = groups - 1;
            only(&mut bits, last & 0xff);
            only(&mut bits, last >> 8);
            (0..3).for_each(|_| only(&mut bits, 0));
            (0..groups * 5).for_each(|_| wide(&mut bits));
            (0..w * h * 4).for_each(|_| bits.code(0, 1));
        }
    }
    bits.done()
}

fn riff_chunk(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let pad = vec![0; body.len() % 2];
    [&name[..], &(body.len() as u32).to_le_bytes(), body, &pad].concat()
}

fn webp(chunks: &[Vec<u8>]) -> Vec<u8> {
    riff_chunk(b"RIFF", &[&b"WEBP"[..], &chunks.concat()].concat())
}

/// An animation of two frames, each the whole canvas of `w` × `h`.
fn animation(w: u32, h: u32) -> Vec<u8> {
    let size = [&(w - 1).to_le_bytes()[..3], &(h - 1).to_le_bytes()[..3]].concat();
    let frame = [&[0; 6][..], &size, &[100, 0, 0, 2]].concat();
    let frame = [&frame[..], &riff_chunk(b"VP8L", &vp8l(w, h, 1))].concat();
    webp(&[
        riff_chunk(b"VP8X", &[&[0x12, 0, 0, 0][..], &size].concat()),
        riff_chunk(b"ANIM", &[0; 6]),
        riff_chunk(b"ANMF", &frame),
        riff_chunk(b"ANMF", &frame),
    ])
}

/// 46 bytes, 4 GiB of them EXIF data by its header.
fn said_to_have_4_gib() -> Vec<u8> {
    let start = [
        riff_chunk(b"VP8X", &[8, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        riff_chunk(b"VP8 ", &[]),
    ];
    let mut out = webp(&start);
    out.extend([&b"EXIF"[..], &0xffff_fffe_u32.to_le_bytes()].concat());
    out
}

/// A picture of one pixel, on its own or as the frame of an animation, whose
/// lossy data is said to be 16383 pixels wide and high.
fn larger_inside(moving: bool) -> Vec<u8> {
    let vp8 = riff_chunk(b"VP8 ", &[0, 0, 0, 0x9d, 1, 0x2a, 0xff, 0x3f, 0xff, 0x3f]);
    let head = |flags| riff_chunk(b"VP8X", &[flags, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    if !moving {
        return webp(&[head(0), vp8]);
    }
    let frame = [&[0; 12][..], &[100, 0, 0, 2], &vp8].concat();
    let start = riff_chunk(b"ANIM", &[0; 6]);
    webp(&[head(2), start, riff_chunk(b"ANMF", &frame)])
}

/// A lossy picture of 64 × 64 that an encoder made, with `more` zeros at the
/// end of its data. The decoder has all of that several times.
fn padded_lossy(more: usize) -> Vec<u8> {
    #[rustfmt::skip]
    let vp8 = &[
        0x90, 0x03, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x00, 0x40, 0x00, 0x3e, 0xd1,
        0x68, 0xaf, 0x52, 0xa8, 0x26, 0x24, 0x22, 0xa2, 0x08, 0x01, 0x00, 0x1a,
        0x09, 0x69, 0x00, 0x00, 0x10, 0x37, 0x53, 0x50, 0x05, 0x78, 0x85, 0xb9,
        0x00, 0x00, 0xfe, 0xf3, 0x62, 0x00, 0x00, 0x00, 0x00, 0x00,
    ][..];
    webp(&[riff_chunk(b"VP8 ", &[vp8, &vec![0; more]].concat())])
}

/// What the server does with pictures whose decoder may take any amount of
/// memory for its tables: `real` is one that an encoder made, `hostile` one
/// with all the tables there can be. Another copy of the program draws them,
/// held to what such a picture usually takes, and none of that is the
/// server's memory.
async fn drawn_apart(real: &[u8], hostile: &[u8]) {
    let itself = env!("CARGO_BIN_EXE_filetag-server");
    let env = common::setup_state(|c| c.itself = Some(itself.into()), |_| {});
    let mut admin = common::admin(&env).await;
    let sid = common::storage(&mut admin, &env.root).await;
    let mut look = async |name: &str, data: &[u8]| {
        std::fs::write(Path::new(&env.root).join(name), data).unwrap();
        let url = format!("/api/storages/{sid}/thumbnail?path={name}");
        let before = NOW.load(Relaxed);
        MOST.store(before, Relaxed);
        let answer = admin.get(&url).await;
        let took = MOST.load(Relaxed).saturating_sub(before) as u64;
        // The file itself, once or twice, and no picture.
        let most = 2 * data.len() as u64 + 8 * MIB;
        assert!(took < most, "{name}: the server took {} MiB", took / MIB);
        answer
    };
    let thumb = look("real.webp", real).await;
    assert_eq!(thumb.status, StatusCode::OK);
    let thumb = image::load_from_memory(&thumb.body).unwrap();
    assert_eq!((thumb.width(), thumb.height()), (256, 156));
    let none = look("hostile.webp", hostile).await;
    assert_eq!(none.status, StatusCode::NOT_FOUND);
    // Remembered as one that has none.
    let cache = env.state.cfg.data_dir.join("thumbnails");
    let kept = std::fs::read_dir(cache).unwrap().flatten();
    let kept = kept.flat_map(|shard| std::fs::read_dir(shard.path()).unwrap().flatten());
    let mut kept: Vec<u64> = kept.map(|file| file.metadata().unwrap().len()).collect();
    kept.sort();
    assert!(kept.len() == 2 && kept[0] == 0 && kept[1] > 0, "{kept:?}");

    // Files that say one thing where the server looks, and another where the
    // decoder does: it would take gigabytes for the first, hundreds of MiB for
    // the second and third, and for the last twice what was thought.
    for (name, data, status) in [
        ("exif.webp", said_to_have_4_gib(), StatusCode::NOT_FOUND),
        ("larger.webp", larger_inside(false), StatusCode::NOT_FOUND),
        ("frame.webp", larger_inside(true), StatusCode::NOT_FOUND),
        ("padded.webp", padded_lossy(9 << 20), StatusCode::OK),
    ] {
        assert_eq!(look(name, &data).await.status, status, "{name}");
    }

    // It is the limit that ends the other copy: here it is given what the
    // tables of an ordinary picture take three times over.
    let mut draw = Command::new(itself);
    draw.args(["draw-picture", "256", &(192 * MIB).to_string()]);
    draw.stdin(Stdio::piped()).stderr(Stdio::piped());
    let mut draw = draw.spawn().unwrap();
    let _ = draw.stdin.take().unwrap().write_all(hostile);
    let out = draw.wait_with_output().unwrap();
    let complaint = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && complaint.contains("memory allocation"));
}

/// Decodes `data` and holds its memory against what was asked for. A WebP
/// picture as the other copy of the program does, which is given that much.
fn within(name: &str, data: &[u8]) -> u64 {
    let asked = needs(data).unwrap_or_else(|e| panic!("{name}: {e}"));
    let make = match apart(data) {
        Some(_) => generate_alone,
        None => generate,
    };
    let (thumb, took) = most(|| make(data, 256));
    assert!(thumb.is_ok(), "{name}: {:?}", thumb.err());
    assert!(
        took <= asked,
        "{name}: took {} MiB of memory, having asked for {} MiB",
        took / MIB,
        asked / MIB
    );
    took
}

#[test]
fn decoding_takes_no_more_than_it_asks_for() {
    // The largest that is taken, in whole and in its parts.
    let (side, all) = (7071, 1024 * MIB);
    let pixels = u64::from(side) * u64::from(side);

    // What the decoder of each format keeps, at a size that takes no time.
    let (w, h) = (1024, 1024);
    let small = u64::from(w * h);
    for components in [1, 3, 4] {
        for scans in [Scans::Together, Scans::Apart, Scans::Progressive] {
            let name = format!("JPEG {components} {scans:?}");
            let took = within(&name, &jpeg(w as u16, h as u16, components, scans));
            let kept = match (scans, components) {
                (Scans::Together, _) | (Scans::Apart, 1) => 0,
                (Scans::Apart, _) => 4,
                (Scans::Progressive, _) => 2,
            };
            let least = small * u64::from(components.min(3) + kept * components);
            assert!(took >= least, "{name}: {took}");
            // And at the largest size, from the header alone.
            let large = jpeg(side as u16, side as u16, components, scans);
            let asked = needs(&large).unwrap();
            assert!(asked >= pixels * least / small, "{name}: {asked}");
            assert!(asked < pixels * least / small + 32 * MIB, "{name}: {asked}");
        }
    }
    // Very wide and very high ones: the rows a decoder works on.
    for (w, h) in [(60000, 40), (40, 60000)] {
        for scans in [Scans::Together, Scans::Apart, Scans::Progressive] {
            within(&format!("JPEG {w} × {h} {scans:?}"), &jpeg(w, h, 4, scans));
        }
    }

    let rgba = DynamicImage::ImageRgba8(noise(w, h));
    let rgb = DynamicImage::ImageRgb8(rgba.to_rgb8());
    within("PNG", &encoded(rgb.clone(), ImageFormat::Png));
    let deep = DynamicImage::ImageRgba16(rgba.to_rgba16());
    let took = within("PNG, 16 bits", &encoded(deep, ImageFormat::Png));
    assert!(took >= small * 8);
    within("PNG, 16 bits, zeros", &png16(w, h, false));
    within("PNG, 16 bits, in passes", &png16(w, h, true));
    within("PNG, wide", &png16(200_000, 8, true));
    within("BMP", &encoded(rgb, ImageFormat::Bmp));
    let part = rgba.crop_imm(0, 0, 400, 400);
    within("GIF", &encoded(part, ImageFormat::Gif));
    let took = within("GIF, frame apart", &gif(w as u16, h as u16));
    assert!(took >= small * 7);
    let even = image::RgbaImage::from_fn(w, h, |x, y| {
        image::Rgba([
            (x / 8) as u8,
            (y / 8) as u8,
            (x / 64 + y / 64) as u8,
            (x / 16) as u8,
        ])
    });
    let even = DynamicImage::ImageRgba8(even);
    within("WebP", &encoded(even.to_rgb8().into(), ImageFormat::WebP));
    within("WebP, transparent", &encoded(even, ImageFormat::WebP));
    within(
        "WebP, one colour",
        &webp(&[riff_chunk(b"VP8L", &vp8l(w, h, 1))]),
    );
    // Most of it at the end of its data.
    within("WebP, padded", &padded_lossy(17 << 20));
    // The picture, the canvas and the frame.
    let took = within("WebP, animation", &animation(w, h));
    assert!(took >= small * 11);

    // A colour profile of 250 MiB in a PNG of less than 2 MiB: left alone,
    // not made out and then held, as up to 254 MiB of it used to be.
    let profile = with_profile(&png16(w, h, false), 250 << 20);
    assert!(profile.len() < 2 << 20);
    let took = within("PNG with a large profile", &profile);
    assert!(took < 100 * MIB, "{took}");

    // Text that programs keep in a PNG: a drawing with its pictures, or how
    // it was made. As much as a file may have, in one piece or several.
    let small_png = png16(300, 200, false);
    let text = |start: &[u8], mib: usize| [start, &vec![b'a'; mib << 20]].concat();
    for (name, texts) in [
        ("tEXt", vec![(b"tEXt", text(b"scene\0", 17))]),
        ("zTXt", vec![(b"zTXt", text(b"mxfile\0\0", 17))]),
        ("iTXt", vec![(b"iTXt", text(b"workflow\0\0\0\0\0", 49))]),
        ("four", vec![(b"tEXt", text(b"scene\0", 6)); 4]),
    ] {
        within(&format!("PNG, {name}"), &with_texts(&small_png, &texts));
    }
    // With a profile that would take as much as it can get, too.
    let texts = [(b"tEXt", text(b"scene\0", 17))];
    within("PNG, both", &with_texts(&profile, &texts));
    // Over 32 MiB for the first frame, which does not fill the picture.
    within("GIF, large frame apart", &gif(2900, 2900));

    // Tables that have nothing to do with the size of the picture: 41 MiB
    // for one pixel here, and 660 MiB with all the sets there can be. There
    // is room for those of a picture that an encoder made.
    let tables = webp(&[riff_chunk(b"VP8L", &vp8l(1, 1, 4096))]);
    let took = within("WebP with many tables", &tables);
    assert!(took > 32 * MIB, "{took}");
    let sets = vp8l(1, 1, 65536);
    let asked = needs(&webp(&[riff_chunk(b"VP8L", &sets)])).unwrap();
    assert!(asked > 64 * MIB && asked < 100 * MIB, "{asked}");
    // Wherever they are in the file.
    let alpha = [&[1][..], &sets[..]].concat();
    let asked = needs(&webp(&[
        riff_chunk(b"VP8X", &[0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        riff_chunk(b"ALPH", &alpha),
        riff_chunk(b"VP8 ", &[0, 0, 0, 0x9d, 0x01, 0x2a, 1, 0, 1, 0]),
    ]));
    assert!(asked.is_ok_and(|asked| asked > 64 * MIB && asked < 100 * MIB));

    // A picture of noise that an encoder made, in more than 5 MiB, and the
    // one with all the tables: for another copy of the program.
    let real = encoded(noise(1800, 1100).into(), ImageFormat::WebP);
    assert!(real.len() > 5 << 20, "{}", real.len());
    let hostile = webp(&[riff_chunk(b"VP8L", &sets)]);
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_all().build().unwrap();
    runtime.block_on(drawn_apart(&real, &hostile));

    // The server itself decodes none of them, not even a small one.
    for data in [&hostile, &padded_lossy(0)] {
        let (refused, took) = most(|| generate(data, 256));
        assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
        assert!(took < MIB, "{took}");
    }

    // The largest pictures of the other kinds, by what their headers say.
    let large = |name: &str, data: Vec<u8>, least: u64| {
        let asked = needs(&data).unwrap();
        assert!(asked >= least * pixels && asked <= all, "{name}: {asked}");
    };
    let start = [png16_head(side, side, false), png_chunk(b"IDAT", &[])].concat();
    large("PNG, 16 bits", start, 8);
    let mut huge = gif(16, 16);
    huge[6..10].copy_from_slice(&[0x9f, 0x1b, 0x9f, 0x1b]);
    large("GIF", huge, 8);
    large("WebP, animation", animation(side, side), 12);
}
