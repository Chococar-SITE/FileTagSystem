//! Thumbnails (§9.8). The pixel count is checked from the header BEFORE
//! decoding, and decoding runs under allocation limits (decompression-bomb
//! defence, §9.5).

use crate::error::{Error, Result};
use image::{ImageFormat, ImageReader, Limits};
use std::io::Cursor;

pub const MAX_PIXELS: u64 = 50_000_000;

/// Decodes `data`, fits it within `max_dim`² (never upscaling) and returns PNG.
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
    let img = r
        .decode()
        .map_err(|_| Error::invalid("unsupported image"))?;
    let img = if w > max_dim || h > max_dim {
        img.thumbnail(max_dim, max_dim)
    } else {
        img
    };
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(Error::internal)?;
    Ok(out)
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
    fn small_images_not_upscaled_and_garbage_rejected() {
        let t = generate(&png(10, 20), 256).unwrap();
        let (w, h) = ImageReader::new(Cursor::new(&t))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!((w, h), (10, 20));
        assert!(generate(b"not an image", 256).is_err());
    }
}
