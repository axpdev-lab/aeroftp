// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// ─── AeroImage: Image editing pipeline ──────────────────────────────────────
//
// Provides a single `process_image` command that accepts a pipeline of
// operations (crop, resize, rotate, flip, color adjustments, filters)
// and saves the result to the specified output path and format.

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};
use serde::{Deserialize, Serialize};
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::filesystem::validate_path;

/// An image editing operation to apply in sequence.
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum ImageOperation {
    Crop {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    Resize {
        width: u32,
        height: u32,
    },
    Rotate90,
    Rotate180,
    Rotate270,
    FlipH,
    FlipV,
    Brightness {
        value: i32,
    },
    Contrast {
        value: f32,
    },
    Blur {
        sigma: f32,
    },
    Sharpen {
        sigma: f32,
    },
    Grayscale,
    Invert,
    HueRotate {
        degrees: i32,
    },
}

/// Result returned after processing.
#[derive(Debug, Serialize)]
pub struct ImageResult {
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub size: u64,
    pub format: String,
}

/// Process an image through a pipeline of operations and save the result.
///
/// Operations are applied in the order they appear in the `operations` vec.
/// For JPEG output, `jpeg_quality` controls compression (1-100, default 90).
#[tauri::command]
pub async fn process_image(
    input_path: String,
    output_path: String,
    operations: Vec<ImageOperation>,
    jpeg_quality: Option<u8>,
) -> Result<ImageResult, String> {
    process_image_with_guard_and_hook(
        crate::sync_run_lease::admit(None),
        input_path,
        output_path,
        operations,
        jpeg_quality,
        || {},
    )
    .await
}

async fn process_image_with_guard_and_hook<H>(
    admit: Result<crate::sync_run_lease::NativeWork, String>,
    input_path: String,
    output_path: String,
    operations: Vec<ImageOperation>,
    jpeg_quality: Option<u8>,
    on_before_persist: H,
) -> Result<ImageResult, String>
where
    H: FnOnce() + Send + 'static,
{
    // Hold native-work admission through the image write so Quit cannot
    // terminate mid-encode and new image saves are refused once Quit starts
    // (review 6213152952, ImageViewer.tsx:633).
    let _native_work = admit?;
    validate_path(&input_path)?;
    validate_path(&output_path)?;

    // Size guard: refuse files over 100 MB
    let input_meta = tokio::fs::metadata(&input_path)
        .await
        .map_err(|e| format!("Cannot read file: {e}"))?;
    if input_meta.len() > 100 * 1024 * 1024 {
        return Err("Image exceeds 100 MB limit".to_string());
    }

    // Load image (blocking: spawn on rayon / blocking thread)
    let input = input_path.clone();
    let output = output_path.clone();
    let quality = jpeg_quality.unwrap_or(90).clamp(1, 100);

    let result = tokio::task::spawn_blocking(move || -> Result<ImageResult, String> {
        // Cap the decode dimensions up front: a tiny file can declare enormous
        // dimensions (e.g. a 4 KB PNG claiming 60000x60000), and `image::open`
        // leans solely on the crate's default 512 MiB alloc ceiling. Bound width
        // and height to the same 16384 the resize path enforces so an oversized
        // image is rejected before allocation rather than spiking memory.
        // (CLAUDE-AV-B1-08)
        const MAX_DECODE_DIMENSION: u32 = 16384;
        let reader = image::ImageReader::open(&input)
            .map_err(|e| format!("Failed to open image: {e}"))?
            .with_guessed_format()
            .map_err(|e| format!("Failed to read image format: {e}"))?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_DECODE_DIMENSION);
        limits.max_image_height = Some(MAX_DECODE_DIMENSION);
        let mut img = decode_upright(reader, limits)?;

        // Apply operations in order
        for op in &operations {
            img = apply_operation(img, op)?;
        }

        let (width, height) = img.dimensions();

        // Determine output format from extension
        let ext = std::path::Path::new(&output)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("png")
            .to_lowercase();

        let format_name = ext.clone();
        let output_format = image::ImageFormat::from_extension(&ext)
            .ok_or_else(|| format!("Unsupported output image format: {ext}"))?;

        // Each save owns an exclusive staging file in the destination directory.
        // Persist only after encoding and flushing; failure drops just this file.
        let staged = stage_image(&img, Path::new(&output), output_format, quality)?;
        on_before_persist();
        staged
            .persist(&output)
            .map_err(|e| format!("Failed to finalize output file: {e}"))?;

        // Get output file size
        let output_meta =
            std::fs::metadata(&output).map_err(|e| format!("Failed to read output: {e}"))?;

        Ok(ImageResult {
            path: output,
            width,
            height,
            size: output_meta.len(),
            format: format_name,
        })
    })
    .await
    .map_err(|e| format!("Processing thread failed: {e}"))??;

    Ok(result)
}

/// Encode and flush an image into an exclusively created, per-save staging file.
/// The caller publishes it atomically; dropping it cleans up an abandoned save.
fn stage_image(
    img: &DynamicImage,
    output: &Path,
    format: image::ImageFormat,
    quality: u8,
) -> Result<tempfile::NamedTempFile, String> {
    let parent = output.parent().unwrap_or(Path::new("."));
    let mut staged = tempfile::Builder::new()
        .prefix(".aeroftp-img-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|e| format!("Failed to create output file: {e}"))?;
    {
        // Both encoders use the owned file handle; reopening a staging path can
        // truncate another save's file or follow a substituted path.
        let mut writer = BufWriter::new(staged.as_file_mut());
        if format == image::ImageFormat::Jpeg {
            let rgb = img.to_rgb8();
            let encoder = JpegEncoder::new_with_quality(&mut writer, quality);
            rgb.write_with_encoder(encoder)
                .map_err(|e| format!("Failed to encode JPEG: {e}"))?;
        } else if format == image::ImageFormat::Png {
            writer
                .write_all(&encode_png(img)?)
                .map_err(|e| format!("Failed to save image: {e}"))?;
        } else {
            img.write_to(&mut writer, format)
                .map_err(|e| format!("Failed to save image: {e}"))?;
        }
        writer
            .flush()
            .map_err(|e| format!("Failed to flush output file: {e}"))?;
    }
    Ok(staged)
}

/// Encodes a PNG in the ways a photo, a screenshot and a picture of few colors
/// each want, and keeps the smallest. The `image` crate compresses for speed by
/// default and never writes a palette, so a crop could outgrow its original
/// (#1800); a better encoder than these three can still have made a smaller one.
///
/// A small picture is compressed as far as it goes: on a very regular one the
/// default level gives up much, and an original that did not would be smaller
/// than its crop. On a large photo that takes ten seconds and gains 3%.
///
/// A huge picture is encoded once: each way holds a result of its own, which
/// can be as large as the pixels.
fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, String> {
    const SMALL: u64 = 1_000_000;
    const HUGE: u64 = 50_000_000;
    let (width, height) = img.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    let thorough = if pixels <= SMALL {
        CompressionType::Best
    } else {
        CompressionType::Default
    };
    let encode = |level, filter| {
        let mut out = Vec::new();
        img.write_with_encoder(PngEncoder::new_with_quality(&mut out, level, filter))
            .map_err(|e| format!("Failed to encode PNG: {e}"))?;
        Ok::<_, String>(out)
    };
    if pixels > HUGE {
        return encode(thorough, PngFilter::Adaptive);
    }
    let (adaptive, plain) = std::thread::scope(|scope| {
        let adaptive = scope.spawn(|| encode(thorough, PngFilter::Adaptive));
        let plain = encode(CompressionType::Default, PngFilter::NoFilter);
        (adaptive.join(), plain)
    });
    let adaptive = adaptive.map_err(|_| "Failed to encode PNG".to_string())??;
    let mut smallest = adaptive;
    for other in [Some(plain?), encode_palette_png(img)?]
        .into_iter()
        .flatten()
    {
        if other.len() < smallest.len() {
            smallest = other;
        }
    }
    Ok(smallest)
}

/// The picture with a palette, when it has at most 256 colors: decoding turned
/// the palette of the original into full colors, several times its size. Up to
/// 16 colors, several pixels share a byte.
fn encode_palette_png(img: &DynamicImage) -> Result<Option<Vec<u8>>, String> {
    if img.color().bytes_per_pixel() > img.color().channel_count() {
        return Ok(None); // more than 8 bits for a channel
    }
    let (width, height) = img.dimensions();
    let mut index_of = std::collections::HashMap::new();
    let (mut palette, mut alpha) = (Vec::new(), Vec::new());
    let mut indexes = Vec::new();
    for (_, _, image::Rgba([r, g, b, a])) in img.pixels() {
        let index = match index_of.get(&[r, g, b, a]) {
            Some(index) => *index,
            None => {
                let Ok(index) = u8::try_from(alpha.len()) else {
                    return Ok(None);
                };
                index_of.insert([r, g, b, a], index);
                palette.extend([r, g, b]);
                alpha.push(a);
                index
            }
        };
        indexes.push(index);
    }
    let (depth, bits) = match alpha.len() {
        0..=2 => (png::BitDepth::One, 1),
        3..=4 => (png::BitDepth::Two, 2),
        5..=16 => (png::BitDepth::Four, 4),
        _ => (png::BitDepth::Eight, 8),
    };
    // Each line starts on a new byte, its first pixel in the high bits.
    let packed: Vec<u8> = indexes
        .chunks(width as usize)
        .flat_map(|line| line.chunks(8 / bits))
        .map(|pixels| {
            let byte = pixels
                .iter()
                .fold(0, |byte, i| (byte << bits) | u32::from(*i));
            (byte << (bits * (8 / bits - pixels.len()))) as u8
        })
        .collect();
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Indexed);
    encoder.set_depth(depth);
    encoder.set_palette(palette);
    if alpha.iter().any(|a| *a != u8::MAX) {
        encoder.set_trns(alpha);
    }
    encoder.set_compression(png::Compression::Balanced);
    encoder.set_filter(png::Filter::NoFilter);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&packed))
        .map_err(|e| format!("Failed to encode PNG: {e}"))?;
    Ok(Some(out))
}

/// Apply a single operation to a DynamicImage, returning the modified image.
/// Decodes the picture the way the preview shows it: turned by its EXIF
/// orientation. A phone photo is stored sideways with an orientation tag, the
/// preview (and the crop drawn on it) follows the tag, and a decode that
/// ignores it crops the sideways picture: the selection lands elsewhere or
/// "exceeds image bounds" (#1075). The saved file carries no EXIF, so the
/// turn has to be in the pixels.
///
/// `limits` bound the decode as `ImageReader::decode` does, including the
/// decoded-buffer allocation (`max_alloc`, 512 MiB by default): the decoder
/// path does not reserve it on its own, so a small file declaring a huge
/// picture would otherwise be allocated before any check. A quarter turn
/// (orientations 5 to 8) builds the turned picture while the decoded one is
/// still alive, so it reserves a second buffer of the same size; a half turn
/// or a mirror works in place.
fn decode_upright<R: std::io::BufRead + std::io::Seek>(
    mut reader: image::ImageReader<R>,
    mut limits: image::Limits,
) -> Result<DynamicImage, String> {
    use image::ImageDecoder;
    reader.limits(limits.clone());
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("Failed to open image: {e}"))?;
    use image::metadata::Orientation;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let buffers = match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => 2,
        _ => 1,
    };
    limits
        .reserve(decoder.total_bytes().saturating_mul(buffers))
        .map_err(|e| format!("Failed to open image: {e}"))?;
    let mut img =
        DynamicImage::from_decoder(decoder).map_err(|e| format!("Failed to open image: {e}"))?;
    img.apply_orientation(orientation);
    Ok(img)
}

fn apply_operation(img: DynamicImage, op: &ImageOperation) -> Result<DynamicImage, String> {
    match op {
        ImageOperation::Crop {
            x,
            y,
            width,
            height,
        } => {
            if *width == 0 || *height == 0 {
                return Err("Crop dimensions must be non-zero".to_string());
            }
            let (img_w, img_h) = img.dimensions();
            if x + width > img_w || y + height > img_h {
                return Err(format!(
                    "Crop area ({},{} {}x{}) exceeds image bounds ({}x{})",
                    x, y, width, height, img_w, img_h
                ));
            }
            Ok(img.crop_imm(*x, *y, *width, *height))
        }
        ImageOperation::Resize { width, height } => {
            const MAX_DIMENSION: u32 = 16384;
            const MAX_PIXELS: u64 = 256_000_000; // 256 megapixels

            if *width == 0 || *height == 0 {
                return Err("Resize dimensions must be non-zero".to_string());
            }
            if *width > MAX_DIMENSION || *height > MAX_DIMENSION {
                return Err(format!(
                    "Resize dimension {}x{} exceeds maximum allowed ({}x{})",
                    width, height, MAX_DIMENSION, MAX_DIMENSION
                ));
            }
            let total_pixels = *width as u64 * *height as u64;
            if total_pixels > MAX_PIXELS {
                return Err(format!(
                    "Resize would produce {} megapixels, exceeding the {} MP limit",
                    total_pixels / 1_000_000,
                    MAX_PIXELS / 1_000_000
                ));
            }
            Ok(img.resize_exact(*width, *height, FilterType::Lanczos3))
        }
        ImageOperation::Rotate90 => Ok(img.rotate90()),
        ImageOperation::Rotate180 => Ok(img.rotate180()),
        ImageOperation::Rotate270 => Ok(img.rotate270()),
        ImageOperation::FlipH => Ok(img.fliph()),
        ImageOperation::FlipV => Ok(img.flipv()),
        ImageOperation::Brightness { value } => Ok(DynamicImage::ImageRgba8(
            image::imageops::brighten(&img, *value),
        )),
        ImageOperation::Contrast { value } => Ok(DynamicImage::ImageRgba8(
            image::imageops::contrast(&img, *value),
        )),
        ImageOperation::Blur { sigma } => Ok(img.blur(*sigma)),
        ImageOperation::Sharpen { sigma } => Ok(img.unsharpen(*sigma, 5)),
        ImageOperation::Grayscale => Ok(img.grayscale()),
        ImageOperation::Invert => {
            let mut inverted = img;
            inverted.invert();
            Ok(inverted)
        }
        ImageOperation::HueRotate { degrees } => Ok(DynamicImage::ImageRgba8(
            image::imageops::huerotate(&img, *degrees),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    #[test]
    fn overlapping_stages_keep_their_own_images_and_leave_existing_files_untouched() {
        let dir = tempfile::tempdir().expect("test directory");
        let existing = dir
            .path()
            .join(format!(".aeroftp-img-{}.tmp", std::process::id()));
        std::fs::write(&existing, b"existing file").expect("existing staging name");
        let mut pending = Vec::new();
        for (ext, format, width, color) in [
            ("jpg", image::ImageFormat::Jpeg, 8, [220, 30, 10, 255]),
            ("png", image::ImageFormat::Png, 12, [10, 220, 30, 100]),
            ("webp", image::ImageFormat::WebP, 16, [30, 10, 220, 200]),
        ] {
            let img = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                width,
                6,
                image::Rgba(color),
            ));
            let output = dir.path().join(format!("output.{ext}"));
            let staged = stage_image(&img, &output, format, 85).expect("stage image");
            let bytes = std::fs::read(staged.path()).expect("staged bytes");
            pending.push((staged, output, format, width, color, bytes));
        }
        for (index, (staged, _, _, _, _, bytes)) in pending.iter().enumerate() {
            assert_eq!(
                &std::fs::read(staged.path()).expect("stage survives other saves"),
                bytes
            );
            assert!(pending
                .iter()
                .skip(index + 1)
                .all(|other| other.0.path() != staged.path()));
        }
        // Finish in the opposite order to creation, after every stage exists.
        for (staged, output, format, width, color, bytes) in pending.into_iter().rev() {
            staged.persist(&output).expect("publish this save");
            assert_eq!(std::fs::read(&output).expect("published bytes"), bytes);
            let saved = image::open(&output).expect("decode saved image");
            assert_eq!(saved.dimensions(), (width, 6));
            if format != image::ImageFormat::Jpeg {
                assert_eq!(saved.get_pixel(0, 0), image::Rgba(color));
            }
        }
        assert_eq!(
            std::fs::read(&existing).expect("existing file survives"),
            b"existing file"
        );
        assert_eq!(std::fs::read_dir(dir.path()).expect("outputs").count(), 4);
    }

    #[tokio::test]
    async fn failed_publication_cleans_up_only_its_staging_file() {
        let dir = tempfile::tempdir().expect("test directory");
        let input = dir.path().join("original.png");
        DynamicImage::new_rgb8(8, 6).save(&input).expect("fixture");
        let original_bytes = std::fs::read(&input).expect("original bytes");
        let output = dir.path().join("destination.png");
        std::fs::create_dir(&output).expect("block publication with a directory");
        let marker = output.join("keep.txt");
        std::fs::write(&marker, b"keep").expect("destination contents");
        let other_stage = stage_image(
            &DynamicImage::new_rgb8(2, 3),
            &input,
            image::ImageFormat::Png,
            90,
        )
        .expect("another pending save");
        let other_bytes = std::fs::read(other_stage.path()).expect("other stage bytes");
        let err = process_image(
            input.to_string_lossy().into_owned(),
            output.to_string_lossy().into_owned(),
            Vec::new(),
            None,
        )
        .await
        .expect_err("cannot replace a directory with an image");
        assert!(err.contains("Failed to finalize output file"), "{err}");
        assert_eq!(
            std::fs::read(&input).expect("original survives"),
            original_bytes
        );
        assert_eq!(
            std::fs::read(&marker).expect("destination survives"),
            b"keep"
        );
        assert_eq!(
            std::fs::read(other_stage.path()).expect("other stage survives"),
            other_bytes
        );
        assert_eq!(
            std::fs::read_dir(dir.path())
                .expect("only owned stage remains")
                .count(),
            3
        );
        drop(other_stage);
        assert_eq!(
            std::fs::read_dir(dir.path())
                .expect("abandoned stage removed")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn saves_a_crop_as_a_copy_and_over_the_original_in_every_output_format() {
        let dir = tempfile::tempdir().expect("test directory");
        let original = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(8, 6, |x, y| {
            image::Rgba([(x * 30) as u8, (y * 40) as u8, 80, 255])
        }));
        for (ext, format) in [
            ("png", image::ImageFormat::Png),
            ("jpg", image::ImageFormat::Jpeg),
            ("jpeg", image::ImageFormat::Jpeg),
            ("webp", image::ImageFormat::WebP),
            ("bmp", image::ImageFormat::Bmp),
            ("tiff", image::ImageFormat::Tiff),
            ("gif", image::ImageFormat::Gif),
        ] {
            let input = dir.path().join(format!("original.{ext}"));
            // JPEG cannot encode an alpha channel, as in the production path.
            original
                .to_rgb8()
                .save_with_format(&input, format)
                .expect("fixture");
            let original_bytes = std::fs::read(&input).expect("original bytes");
            for replace in [false, true] {
                let output = if replace {
                    input.clone()
                } else {
                    dir.path().join(format!("copy.{ext}"))
                };
                let result = process_image(
                    input.to_string_lossy().into_owned(),
                    output.to_string_lossy().into_owned(),
                    vec![ImageOperation::Crop {
                        x: 2,
                        y: 1,
                        width: 4,
                        height: 3,
                    }],
                    Some(85),
                )
                .await
                .unwrap_or_else(|err| panic!("{ext}, replace={replace}: {err}"));
                assert_eq!(result.path, output.to_string_lossy());
                assert_eq!((result.width, result.height), (4, 3));
                assert_eq!(result.format, ext);
                let bytes = std::fs::read(&output).expect("saved bytes");
                assert_eq!(result.size, bytes.len() as u64);
                assert_eq!(image::guess_format(&bytes).expect("encoded format"), format);
                assert_eq!(
                    image::open(&output)
                        .expect("decode saved crop")
                        .dimensions(),
                    (4, 3)
                );
                if !replace {
                    assert_eq!(
                        std::fs::read(&input).expect("original survives"),
                        original_bytes
                    );
                }
            }
        }
        assert_eq!(std::fs::read_dir(dir.path()).expect("outputs").count(), 14);
    }

    /// #1800: a crop came out larger than its original. The originals here are
    /// written as other programs do: with a palette, or fully compressed.
    #[tokio::test]
    async fn a_cropped_png_is_smaller_than_its_original_and_keeps_its_pixels() {
        const SIDE: u32 = 400;
        // Few colors, some of them transparent; many flat areas with text-like
        // edges; a smooth picture with some grain.
        let few = image::RgbaImage::from_fn(SIDE + 1, SIDE, |x, y| {
            let n = (x / 7 * 31 + y / 5 * 17) % 200;
            image::Rgba([n as u8, 255 - n as u8, 90, if n < 9 { 40 } else { 255 }])
        });
        let flat = image::RgbaImage::from_fn(SIDE + 1, SIDE, |x, y| {
            let line = (x * x / 3 + y / 9 * 13) % 11 < 3 && y % 9 < 6;
            let shade = (x / 40 * 23 + y / 9 * 5) as u8;
            image::Rgba([if line { 20 } else { shade }, shade, (y / 2) as u8, 255])
        });
        let smooth = image::RgbaImage::from_fn(SIDE + 1, SIDE, |x, y| {
            let grain = (x * 7919 + y * 104_729 + x * y) % 5;
            image::Rgba([
                (x / 2 + grain) as u8,
                (y / 2 + grain) as u8,
                ((x + y) / 4) as u8,
                255,
            ])
        });
        // 2, 4 and 16 colors without a pattern to compress: several pixels to a
        // byte, on lines that do not end on one.
        let noise = |colors: u32| {
            let mut state = 1_u32;
            image::RgbaImage::from_fn(SIDE + 1, SIDE, move |_, _| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let shade = ((state >> 24) % colors * 15) as u8;
                image::Rgba([shade, shade, 200, 255])
            })
        };
        let dir = tempfile::tempdir().expect("test directory");
        for (name, picture) in [
            ("few", few),
            ("few 2", noise(2)),
            ("few 4", noise(4)),
            ("few 16", noise(16)),
            ("flat", flat),
            ("smooth", smooth),
        ] {
            let picture = DynamicImage::ImageRgba8(picture);
            let original = if name.starts_with("few") {
                encode_palette_png(&picture)
                    .expect("palette")
                    .expect("at most 256 colors")
            } else {
                let mut out = Vec::new();
                picture
                    .write_with_encoder(PngEncoder::new_with_quality(
                        &mut out,
                        CompressionType::Best,
                        PngFilter::Adaptive,
                    ))
                    .expect("original");
                out
            };
            let input = dir.path().join(format!("{name}.png"));
            std::fs::write(&input, &original).expect("original file");
            let output = dir.path().join(format!("{name}_edited.png"));
            let result = process_image(
                input.to_string_lossy().into_owned(),
                output.to_string_lossy().into_owned(),
                vec![ImageOperation::Crop {
                    x: 20,
                    y: 20,
                    width: SIDE - 39,
                    height: SIDE - 40,
                }],
                None,
            )
            .await
            .expect("crop");
            assert!(
                result.size < original.len() as u64,
                "{name}: {} bytes from {}",
                result.size,
                original.len()
            );
            let saved = image::open(&output).expect("saved crop").to_rgba8();
            assert_eq!(
                saved,
                picture.crop_imm(20, 20, SIDE - 39, SIDE - 40).to_rgba8(),
                "{name}"
            );
        }
    }

    /// A 4x2 JPEG whose EXIF says "turn 90 degrees clockwise to view".
    fn sideways_jpeg() -> Vec<u8> {
        jpeg_with_orientation(6)
    }

    /// A 4x2 JPEG carrying the EXIF orientation `value`.
    fn jpeg_with_orientation(value: u8) -> Vec<u8> {
        let pixels = image::RgbImage::from_pixel(4, 2, image::Rgb([200, 30, 30]));
        let mut out = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
        // TIFF header, one IFD entry: Orientation (0x0112), SHORT, 1, value.
        let exif: Vec<u8> = vec![
            b'I', b'I', 0x2a, 0x00, 0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x12, 0x01, 0x03, 0x00,
            0x01, 0x00, 0x00, 0x00, value, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        enc.set_exif_metadata(exif).expect("jpeg takes exif");
        enc.write_image(pixels.as_raw(), 4, 2, image::ExtendedColorType::Rgb8)
            .expect("encode");
        out
    }

    #[test]
    fn decodes_a_tagged_photo_the_way_the_preview_shows_it() {
        let bytes = sideways_jpeg();
        let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .expect("format");
        let img = decode_upright(reader, image::Limits::default()).expect("decode");
        // Stored 4x2, shown (and cropped) as 2x4.
        assert_eq!(img.dimensions(), (2, 4));
        // A crop of the bottom half of what the preview shows fits.
        let op = ImageOperation::Crop {
            x: 0,
            y: 2,
            width: 2,
            height: 2,
        };
        let cropped = apply_operation(img, &op).expect("crop inside the shown picture");
        assert_eq!(cropped.dimensions(), (2, 2));
    }

    #[test]
    fn decodes_an_untagged_picture_unchanged() {
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(&[0u8; 4 * 2 * 3], 4, 2, image::ExtendedColorType::Rgb8)
            .expect("encode");
        let reader = image::ImageReader::new(std::io::Cursor::new(out))
            .with_guessed_format()
            .expect("format");
        assert_eq!(
            decode_upright(reader, image::Limits::default())
                .expect("decode")
                .dimensions(),
            (4, 2)
        );
    }

    #[test]
    fn refuses_a_picture_larger_than_the_allocation_limit_before_decoding_it() {
        // 4x2 RGB needs 24 bytes; a 16-byte allowance must refuse it, as
        // ImageReader::decode does with its 512 MiB default.
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(&[0u8; 4 * 2 * 3], 4, 2, image::ExtendedColorType::Rgb8)
            .expect("encode");
        let reader = image::ImageReader::new(std::io::Cursor::new(out))
            .with_guessed_format()
            .expect("format");
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(16);
        assert!(decode_upright(reader, limits).is_err());
    }

    #[test]
    fn a_quarter_turn_reserves_the_turned_copy_too() {
        // 4x2 RGB is 24 bytes. A quarter turn holds the decoded and the turned
        // picture at once (48 bytes); a half turn works in place (24 bytes).
        let decode = |orientation: u8, max_alloc: u64| {
            let reader =
                image::ImageReader::new(std::io::Cursor::new(jpeg_with_orientation(orientation)))
                    .with_guessed_format()
                    .expect("format");
            let mut limits = image::Limits::default();
            limits.max_alloc = Some(max_alloc);
            decode_upright(reader, limits)
        };
        assert!(decode(6, 40).is_err(), "quarter turn over the allowance");
        assert!(decode(6, 48).is_ok(), "quarter turn within it");
        assert!(decode(3, 40).is_ok(), "half turn needs one buffer");
    }

    fn write_tiny_png(path: &Path) {
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&[12u8; 4 * 2 * 3], 4, 2, image::ExtendedColorType::Rgb8)
            .expect("encode png");
        std::fs::write(path, bytes).expect("write png");
    }

    /// 7Aa1QZ: process_image refuses saves while EXITING is set without writing
    /// the output file.
    #[tokio::test]
    async fn process_image_refuses_during_exit_without_writing_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.png");
        let output = dir.path().join("out.png");
        write_tiny_png(&input);

        let exiting = std::sync::atomic::AtomicBool::new(true);
        let work = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let admit = crate::sync_run_lease::admit_with_counters(None, &exiting, &work);
        let err = process_image_with_guard_and_hook(
            admit,
            input.to_string_lossy().to_string(),
            output.to_string_lossy().to_string(),
            Vec::new(),
            None,
            || panic!("must not encode when admission fails"),
        )
        .await
        .expect_err("exiting must refuse process_image");
        assert!(err.to_lowercase().contains("quitting"));
        assert_eq!(work.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            !output.exists(),
            "refused process_image must not write output_path"
        );
    }

    /// 7Aa1QZ: an in-flight process_image holds NativeWorkGuard across the
    /// blocking encode/persist work and releases it on completion.
    #[tokio::test]
    async fn process_image_holds_native_work_guard_across_encode_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.png");
        let output = dir.path().join("out.png");
        write_tiny_png(&input);

        let exiting = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let work = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let release = std::sync::Arc::new(std::sync::Barrier::new(2));

        let admit = crate::sync_run_lease::admit_with_counters(None, &exiting, &work);
        let entered_c = std::sync::Arc::clone(&entered);
        let release_c = std::sync::Arc::clone(&release);
        let in_str = input.to_string_lossy().to_string();
        let out_str = output.to_string_lossy().to_string();
        let handle = tokio::spawn(async move {
            process_image_with_guard_and_hook(admit, in_str, out_str, Vec::new(), None, move || {
                entered_c.wait();
                release_c.wait();
            })
            .await
        });

        tokio::task::spawn_blocking(move || entered.wait())
            .await
            .unwrap();
        assert_eq!(
            work.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "in-flight process_image must keep native-work counter non-zero until persist finishes"
        );
        // Concurrent Quit sets EXITING: a second image save must be refused
        // while the first save is still encoding.
        exiting.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(crate::sync_run_lease::admit_with_counters(None, &exiting, &work).is_err());

        tokio::task::spawn_blocking(move || release.wait())
            .await
            .unwrap();
        let res = handle
            .await
            .unwrap()
            .expect("in-flight save finishes cleanly");
        assert_eq!(res.width, 4);
        assert_eq!(res.height, 2);
        assert!(output.exists());
        assert_eq!(
            work.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "native-work guard must be released once process_image returns"
        );
    }
}
