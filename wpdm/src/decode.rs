//! Decode wallpapers into raw RGBA buffers for GPU upload.
//!
//! No channel conversion happens CPU-side: the texture is declared
//! Rgba8Unorm and every sampled color comes back normalized (r,g,b,a)
//! the same way Bgra8Unorm did, so the decoders' only remaining costs
//! are the format decode itself and (rare) oversized-image pre-scaling.

use std::path::Path;

use anyhow::Context;
use image::DynamicImage;
use wpdm_macros::timed;

/// wgpu's default `max_texture_dimension_2d`.
const MAX_TEXTURE_DIM: u32 = 8192;
/// Transient texture budget; larger decodes are pre-scaled to fit. One 4K
/// BGRA frame is ~32 MB — beyond that the GPU composite downsizes anyway,
/// and the budget bounds the staging allocation `write_texture` makes
/// (the allocator retains it after the upload).
const MAX_TEXTURE_BYTES: u64 = 1_000_000_000;

/// Decode a source image into raw RGBA bytes at native resolution (no
/// resize: the GPU scales and crops at draw time), capped to the texture
/// budget.
#[timed]
pub fn decode_wallpaper(path: &Path) -> anyhow::Result<DecodedWallpaper> {
    let img = image::ImageReader::open(path)?
        .with_guessed_format()?
        .decode()
        .with_context(|| format!("failed to decode {path:?}"))?;
    let img = cap(img)?;
    let (width, height) = (img.width(), img.height());
    Ok(DecodedWallpaper {
        pixels: img.into_rgba8().into_vec(),
        width,
        height
    })
}

/// A decoded wallpaper ready for GPU upload: RGBA8 pixels at the image's
/// native resolution.
pub struct DecodedWallpaper {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32
}

/// Pre-scale a decoded image into the texture budget via the rare path:
/// only ran for images exceeding the max texture dimension or size.
/// `image`'s own resampling is orders of magnitude slower per pixel, so
/// this rides on `fast_image_resize` (SIMD kernels, runtime detected).
#[timed]
fn cap(img: DynamicImage) -> anyhow::Result<DynamicImage> {
    let (width, height) = (img.width(), img.height());
    let bytes = width as u64 * height as u64 * 4;
    dbg!(width, height, bytes);
    if width <= MAX_TEXTURE_DIM && height <= MAX_TEXTURE_DIM && bytes <= MAX_TEXTURE_BYTES {
        return Ok(img);
    }
    let dim_scale = (MAX_TEXTURE_DIM as f32) / (width.max(height) as f32);
    let byte_scale = ((MAX_TEXTURE_BYTES as f32) / (bytes as f32)).sqrt();
    let scale = dim_scale.min(byte_scale);
    let (new_width, new_height) = (
        ((width as f32 * scale) as u32).max(1),
        ((height as f32 * scale) as u32).max(1),
    );

    // Both sides must share a pixel type for `fast_image_resize`, so the
    // source is flattened to RGBA8 first (a cheap pass next to the resize
    // it enables), and the destination is the matching U8x4.
    let src = img.into_rgba8();
    let mut dst = fast_image_resize::images::Image::new(
        new_width,
        new_height,
        fast_image_resize::PixelType::U8x4,
    );
    fast_image_resize::Resizer::new()
        .resize(&src, &mut dst, &fast_image_resize::ResizeOptions::new())
        .context("failed to pre-scale oversized wallpaper")?;
    let rgba = image::RgbaImage::from_raw(new_width, new_height, dst.buffer().to_vec())
        .context("pre-scale buffer size mismatch")?;
    Ok(DynamicImage::ImageRgba8(rgba))
}
