//! Thumbnails (§9.8). The pixel count is checked from the header BEFORE
//! decoding, and decoding runs under allocation limits (decompression-bomb
//! defence, §9.5).

use crate::error::{Error, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use std::io::Cursor;

pub const MAX_PIXELS: u64 = 50_000_000;

/// Decodes `data`, turns it upright (phones store photos sideways and say so
/// in EXIF) and fits it within `max_dim`², never upscaling. Returns a JPEG;
/// a PNG, some ten times as large, only where JPEG would not do: for images
/// with transparency, and for small ones such as icons and sprites.
pub fn generate(data: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    let max_dim = if max_dim == 0 { 256 } else { max_dim };
    let reader = || {
        ImageReader::new(Cursor::new(data))
            .with_guessed_format()
            .map_err(|_| Error::invalid("unsupported image"))
    };
    let (w, h) = reader()?
        .into_dimensions()
        .map_err(|_| Error::invalid("unsupported image"))?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(Error::invalid("image exceeds pixel limit"));
    }
    let mut r = reader()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(w);
    limits.max_image_height = Some(h);
    limits.max_alloc = Some(MAX_PIXELS * 4 + (64 << 20));
    r.limits(limits);
    let bad = |_| Error::invalid("unsupported image");
    let mut decoder = r.into_decoder().map_err(bad)?;
    let orientation = decoder.orientation().map_err(bad)?;
    let mut img = DynamicImage::from_decoder(decoder).map_err(bad)?;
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
}
