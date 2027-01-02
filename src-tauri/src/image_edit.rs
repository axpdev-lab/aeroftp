// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// ─── AeroImage: Image editing pipeline ──────────────────────────────────────
//
// Provides a `process_image` command that accepts a pipeline of
// operations (crop, resize, rotate, flip, color adjustments, filters)
// and saves the result to the specified output path and format.

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::{BufRead, BufWriter, Read, Seek, SeekFrom, Write};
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

/// What the save dialog has to know about a file before it offers to write one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSource {
    pub format: &'static str,
    /// The file holds other frames or pages. A save keeps only the first one,
    /// so the dialog says it, and asks before replacing the original.
    pub multi_frame: bool,
}

/// Inspect the file, including the bitstream inside extended WebP containers.
#[tauri::command]
pub async fn image_source_format(input_path: String) -> Result<ImageSource, String> {
    validate_path(&input_path)?;
    tokio::task::spawn_blocking(move || source_format(Path::new(&input_path)))
        .await
        .map_err(|e| format!("Image inspection failed: {e}"))?
}

fn source_format(path: &Path) -> Result<ImageSource, String> {
    use image::ImageFormat;
    use std::io::BufReader;
    if !path.is_file() {
        return Err("Not a regular image file".into());
    }
    let file = std::fs::File::open(path).map_err(|e| format!("Cannot open image: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Cannot inspect image: {e}"))?;
    check_image_size(meta.len())?;
    let mut reader = BufReader::new(file);
    let header = reader
        .fill_buf()
        .map_err(|e| format!("Cannot read image: {e}"))?;
    // A file whose other frames cannot be told apart counts as having some:
    // a needless question costs less than an animation lost in silence.
    // `guess_format` does not know BigTIFF, which `process_image` opens by its
    // extension.
    let big_tiff = header.starts_with(b"II+\0") || header.starts_with(b"MM\0+");
    let guessed = image::guess_format(header);
    let (format, multi_frame) = match guessed {
        _ if big_tiff => ("tiff", tiff_has_more_pages(reader).unwrap_or(true)),
        Ok(ImageFormat::WebP) => {
            let mut webp = image_webp::WebPDecoder::new(reader)
                .map_err(|e| format!("Cannot inspect WebP: {e}"))?;
            let format = if webp.is_lossy() {
                "webp-lossy"
            } else {
                "webp-lossless"
            };
            (format, webp.is_animated())
        }
        Ok(ImageFormat::Jpeg) => ("jpg", false),
        Ok(ImageFormat::Png) => ("png", png_is_animated(reader).unwrap_or(true)),
        Ok(ImageFormat::Gif) => ("gif", gif_is_animated(reader).unwrap_or(true)),
        Ok(ImageFormat::Bmp) => ("bmp", false),
        Ok(ImageFormat::Tiff) => ("tiff", tiff_has_more_pages(reader).unwrap_or(true)),
        _ => ("other", false),
    };
    Ok(ImageSource {
        format,
        multi_frame,
    })
}

fn png_is_animated(reader: impl BufRead + Seek) -> Result<bool, png::DecodingError> {
    let reader = png::Decoder::new(reader).read_info()?;
    let info = reader.info();
    // A picture with no frame data of its own stands apart from the animation,
    // for readers that do not know APNG: even one frame is then a second image.
    let apart = info.frame_control.is_none();
    Ok(info
        .animation_control
        .is_some_and(|animation| apart || animation.num_frames > 1))
}

fn gif_is_animated(reader: impl BufRead + Seek) -> image::ImageResult<bool> {
    use image::{AnimationDecoder, ImageDecoder};
    let mut decoder = image::codecs::gif::GifDecoder::new(reader)?;
    decoder.set_limits(decode_limits())?;
    let mut frames = decoder.into_frames();
    frames.next().transpose()?;
    Ok(frames.next().is_some())
}

/// Whether the first page of a TIFF names a second one. A TIFF is a chain of
/// directories, one for each page, and every directory ends with the offset of
/// the next, zero on the last. BigTIFF (version 43) has wider fields.
fn tiff_has_more_pages(mut file: impl Read + Seek) -> std::io::Result<bool> {
    let mut start = [0u8; 16];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut start[..8])?;
    let little = start.starts_with(b"II");
    let number = |bytes: &[u8]| {
        let add = |value: u64, byte: &u8| (value << 8) | u64::from(*byte);
        if little {
            bytes.iter().rev().fold(0, add)
        } else {
            bytes.iter().fold(0, add)
        }
    };
    let big = number(&start[2..4]) == 43;
    let (first, count_size, entry_size, offset_size) = if big {
        file.read_exact(&mut start[8..])?;
        (number(&start[8..]), 8, 20, 8)
    } else {
        (number(&start[4..8]), 2, 12, 4)
    };
    let mut field = [0u8; 8];
    file.seek(SeekFrom::Start(first))?;
    file.read_exact(&mut field[..count_size])?;
    let entries = number(&field[..count_size]);
    let skip = entries
        .checked_mul(entry_size)
        .and_then(|bytes| i64::try_from(bytes).ok())
        .ok_or(std::io::ErrorKind::InvalidData)?;
    file.seek(SeekFrom::Current(skip))?;
    file.read_exact(&mut field[..offset_size])?;
    Ok(number(&field[..offset_size]) != 0)
}

/// Cap the decode dimensions up front: a tiny file can declare enormous
/// dimensions (e.g. a 4 KB PNG claiming 60000x60000), and `image::open` leans
/// solely on the crate's default 512 MiB alloc ceiling. Bound width and height
/// to the same 16384 the resize path enforces so an oversized image is rejected
/// before allocation rather than spiking memory. (CLAUDE-AV-B1-08)
fn decode_limits() -> image::Limits {
    const MAX_DECODE_DIMENSION: u32 = 16384;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits
}

fn check_image_size(bytes: u64) -> Result<(), String> {
    if bytes > 100 * 1024 * 1024 {
        return Err("Image exceeds 100 MB limit".to_string());
    }
    Ok(())
}

/// Process an image through a pipeline of operations and save the result.
///
/// Operations are applied in the order they appear in the `operations` vec.
/// A supplied `webp_quality` selects lossy WebP. Omit it for lossless.
/// For JPEG output, `jpeg_quality` controls compression (1-100, default 90).
#[tauri::command]
pub async fn process_image(
    input_path: String,
    output_path: String,
    operations: Vec<ImageOperation>,
    jpeg_quality: Option<u8>,
    webp_quality: Option<u8>,
) -> Result<ImageResult, String> {
    process_image_with_guard_and_hook(
        crate::sync_run_lease::admit(None),
        input_path,
        output_path,
        operations,
        jpeg_quality,
        webp_quality,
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
    webp_quality: Option<u8>,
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
    check_image_size(input_meta.len())?;

    // Load image (blocking: spawn on rayon / blocking thread)
    let input = input_path.clone();
    let output = output_path.clone();
    let quality = jpeg_quality.unwrap_or(90).clamp(1, 100);

    let result = tokio::task::spawn_blocking(move || -> Result<ImageResult, String> {
        let reader = image::ImageReader::open(&input)
            .map_err(|e| format!("Failed to open image: {e}"))?
            .with_guessed_format()
            .map_err(|e| format!("Failed to read image format: {e}"))?;
        let mut img = decode_upright(reader, decode_limits())?;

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
        let staged = stage_image(
            &img,
            Path::new(&output),
            output_format,
            quality,
            webp_quality,
        )?;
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
    webp_quality: Option<u8>,
) -> Result<tempfile::NamedTempFile, String> {
    let parent = output.parent().unwrap_or(Path::new("."));
    let mut staged = tempfile::Builder::new()
        .prefix(".aeroftp-img-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|e| format!("Failed to create output file: {e}"))?;
    {
        // All encoders use the owned file handle; reopening a staging path can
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
        } else if let (image::ImageFormat::WebP, Some(q)) = (format, webp_quality) {
            write_lossy_webp(img, q, &mut writer)?;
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

/// `WebPEncodeRGB` and `WebPEncodeRGBA`: pixels, width, height, stride, quality
/// and where to put the output, whose length they return.
type WebpEncode = unsafe extern "C" fn(*const u8, i32, i32, i32, f32, *mut *mut u8) -> usize;

/// Only the lossy encoder crosses the FFI boundary. Decoding and lossless
/// output continue to use the Rust image codecs.
fn write_lossy_webp(
    img: &DynamicImage,
    quality: u8,
    writer: &mut impl Write,
) -> Result<(), String> {
    let (width, height) = img.dimensions();
    if !(1..=16_383).contains(&width) || !(1..=16_383).contains(&height) {
        return Err("Lossy WebP supports up to 16,383 pixels per side. Choose lossless WebP or resize the image.".into());
    }
    // The pixels of an 8-bit picture are encoded where they are: a second copy
    // of a large one takes as much memory again.
    let (pixels, alpha): (Cow<[u8]>, bool) = match img {
        DynamicImage::ImageRgb8(rgb) => (Cow::Borrowed(rgb.as_raw()), false),
        DynamicImage::ImageRgba8(rgba) => (Cow::Borrowed(rgba.as_raw()), true),
        _ if img.color().has_alpha() => (Cow::Owned(img.to_rgba8().into_raw()), true),
        _ => (Cow::Owned(img.to_rgb8().into_raw()), false),
    };
    let (channels, encode) = if alpha {
        (4, libwebp_sys::WebPEncodeRGBA as WebpEncode)
    } else {
        (3, libwebp_sys::WebPEncodeRGB as WebpEncode)
    };
    let stride = (width as i32)
        .checked_mul(channels)
        .ok_or("Invalid WebP stride")?;
    let size = (stride as usize)
        .checked_mul(height as usize)
        .ok_or("Invalid WebP size")?;
    if pixels.len() != size {
        return Err("Invalid WebP pixel buffer".into());
    }
    struct WebpBuffer(*mut u8);
    impl Drop for WebpBuffer {
        fn drop(&mut self) {
            // SAFETY: this is the unique owner of the pointer returned by
            // the encoder. WebPFree also accepts null on encoder failure.
            unsafe { libwebp_sys::WebPFree(self.0.cast()) }
        }
    }
    let mut output = WebpBuffer(std::ptr::null_mut());
    // SAFETY: the checked dimensions fit i32 and pixels holds height complete
    // rows of stride bytes for the synchronous call. libwebp owns the output
    // allocation until WebPFree, including when writing the staged file fails.
    unsafe {
        let len = encode(
            pixels.as_ptr(),
            width as i32,
            height as i32,
            stride,
            f32::from(quality.clamp(1, 100)),
            &mut output.0,
        );
        if output.0.is_null() || len == 0 || len > isize::MAX as usize {
            Err("Failed to encode lossy WebP".into())
        } else {
            writer
                .write_all(std::slice::from_raw_parts(output.0, len))
                .map_err(|e| format!("Failed to save WebP: {e}"))
        }
    }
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
/// Channels the picture does not use (an alpha that is always opaque, three
/// equal colors) are left out. Above 50 MP only one full-size result is held:
/// the one without the unused channels, when there are some. An optional
/// palette attempt packs rows directly into a size-limited stream.
fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, String> {
    encode_png_holding_one_above(img, 50_000_000)
}

fn encode_png_holding_one_above(img: &DynamicImage, huge: u64) -> Result<Vec<u8>, String> {
    const SMALL: u64 = 1_000_000;
    let (width, height) = img.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    let thorough = if pixels <= SMALL {
        CompressionType::Best
    } else {
        CompressionType::Default
    };
    let encode = |img: &DynamicImage, level, filter| {
        let mut out = Vec::new();
        img.write_with_encoder(PngEncoder::new_with_quality(&mut out, level, filter))
            .map_err(|e| format!("Failed to encode PNG: {e}"))?;
        Ok::<_, String>(out)
    };
    if pixels > huge {
        let original = match reduced_color_layout(img) {
            Some(color) => encode_reduced_png(img, color, png::Compression::Balanced)?,
            None => encode(img, thorough, PngFilter::Adaptive)?,
        };
        return Ok(
            encode_palette_png(img, Some(original.len().saturating_sub(1)))?.unwrap_or(original),
        );
    }
    let (adaptive, plain) = std::thread::scope(|scope| {
        let adaptive = scope.spawn(|| encode(img, thorough, PngFilter::Adaptive));
        let plain = encode(img, CompressionType::Default, PngFilter::NoFilter);
        (adaptive.join(), plain)
    });
    let adaptive = adaptive.map_err(|_| "Failed to encode PNG".to_string())??;
    let mut smallest = adaptive;
    for other in [Some(plain?), encode_palette_png(img, None)?]
        .into_iter()
        .flatten()
    {
        if other.len() < smallest.len() {
            smallest = other;
        }
    }
    // Retain the original encoding if the smaller pixel layout compresses worse.
    if let Some(color) = reduced_color_layout(img) {
        let level = if pixels <= SMALL {
            png::Compression::High
        } else {
            png::Compression::Balanced
        };
        let other = encode_reduced_png(img, color, level)?;
        if other.len() < smallest.len() {
            smallest = other;
        }
    }
    Ok(smallest)
}

/// The channels that hold every pixel exactly, when they are fewer than those
/// of the picture.
fn reduced_color_layout(img: &DynamicImage) -> Option<png::ColorType> {
    let gray = |p: &[u8]| p[0] == p[1] && p[1] == p[2];
    match img {
        DynamicImage::ImageRgba8(rgba) => {
            let opaque = rgba.pixels().all(|p| p[3] == u8::MAX);
            match (rgba.pixels().all(|p| gray(&p.0)), opaque) {
                (true, true) => Some(png::ColorType::Grayscale),
                (true, false) => Some(png::ColorType::GrayscaleAlpha),
                (false, true) => Some(png::ColorType::Rgb),
                (false, false) => None,
            }
        }
        DynamicImage::ImageRgb8(rgb) if rgb.pixels().all(|p| gray(&p.0)) => {
            Some(png::ColorType::Grayscale)
        }
        _ => None,
    }
}

/// Writes the channels `reduced_color_layout` chose, one row at a time: the
/// reduced picture is never held whole.
fn encode_reduced_png(
    img: &DynamicImage,
    color: png::ColorType,
    level: png::Compression,
) -> Result<Vec<u8>, String> {
    let kept: &[usize] = match color {
        png::ColorType::Grayscale => &[0],
        png::ColorType::GrayscaleAlpha => &[0, 3],
        _ => &[0, 1, 2],
    };
    let channels = usize::from(img.color().channel_count());
    let (width, height) = img.dimensions();
    let mut out = Vec::new();
    (|| -> Result<(), png::EncodingError> {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(level);
        encoder.set_filter(png::Filter::Adaptive);
        let mut writer = encoder.write_header()?;
        let mut stream = writer.stream_writer()?;
        let mut line = Vec::with_capacity(width as usize * kept.len());
        for row in img.as_bytes().chunks_exact(width as usize * channels) {
            line.clear();
            for pixel in row.chunks_exact(channels) {
                line.extend(kept.iter().map(|channel| pixel[*channel]));
            }
            stream.write_all(&line)?;
        }
        stream.finish()?;
        writer.finish()
    })()
    .map_err(|e| format!("Failed to encode PNG: {e}"))?;
    Ok(out)
}

/// The picture with a palette, when it has at most 256 colors: decoding turned
/// the palette of the original into full colors, several times its size. Up to
/// 16 colors, several pixels share a byte.
fn encode_palette_png(img: &DynamicImage, limit: Option<usize>) -> Result<Option<Vec<u8>>, String> {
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
        if limit.is_none() {
            indexes.push(index);
        }
    }
    let (depth, bits) = match alpha.len() {
        0..=2 => (png::BitDepth::One, 1),
        3..=4 => (png::BitDepth::Two, 2),
        5..=16 => (png::BitDepth::Four, 4),
        _ => (png::BitDepth::Eight, 8),
    };
    let configure = |out| {
        let mut encoder = png::Encoder::new(out, width, height);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(depth);
        encoder.set_palette(palette);
        if alpha.iter().any(|a| *a != u8::MAX) {
            encoder.set_trns(alpha);
        }
        encoder.set_compression(png::Compression::Balanced);
        encoder.set_filter(png::Filter::NoFilter);
        encoder
    };
    if let Some(limit) = limit {
        // Fixed-size sink: never retain a second full image or a full index
        // buffer. If the optional attempt fills the sink, keep the original.
        let mut out = vec![0; limit.min(8 * 1024 * 1024)];
        let mut sink = out.as_mut_slice();
        let result = (|| -> Result<(), png::EncodingError> {
            let mut writer = configure(&mut sink as &mut dyn Write).write_header()?;
            let mut stream = writer.stream_writer()?;
            let mut row = vec![0u8; (width as usize * bits).div_ceil(8)];
            for y in 0..height {
                row.fill(0);
                for x in 0..width {
                    let index = index_of[&img.get_pixel(x, y).0];
                    let bit = x as usize * bits;
                    row[bit / 8] |= index << (8 - bits - bit % 8);
                }
                stream.write_all(&row)?;
            }
            stream.finish()?;
            writer.finish()
        })();
        if result.is_err() {
            return Ok(None);
        }
        let remaining = sink.len();
        out.truncate(out.len() - remaining);
        return Ok(Some(out));
    }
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
    configure(&mut out as &mut dyn Write)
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
    fn webp_fixture(lossy: bool, alpha: bool, extended: bool) -> Vec<u8> {
        let pixels = image::RgbaImage::from_fn(160, 96, |x, y| {
            let v = (x * 29 + y * 31 + x * y) as u8;
            image::Rgba([v, x as u8, y as u8, if alpha { (x + y) as u8 } else { 255 }])
        });
        let mut bytes = Vec::new();
        let mut encoder = image_webp::WebPEncoder::new(&mut bytes);
        let mut params = image_webp::EncoderParams::default();
        params.use_lossy = lossy;
        params.lossy_quality = 80;
        encoder.set_params(params);
        if extended {
            encoder.set_xmp_metadata(b"VP8 VP8L".to_vec());
        }
        if alpha {
            encoder
                .encode(&pixels, 160, 96, image_webp::ColorType::Rgba8)
                .unwrap();
        } else {
            let rgb = DynamicImage::ImageRgba8(pixels).to_rgb8();
            encoder
                .encode(&rgb, 160, 96, image_webp::ColorType::Rgb8)
                .unwrap();
        }
        bytes
    }

    #[test]
    fn webp_source_uses_bitstream_even_with_extended_header_or_wrong_extension() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("photo.jpg");
        for lossy in [true, false] {
            for extended in [true, false] {
                let bytes = webp_fixture(lossy, false, extended);
                if extended {
                    assert_eq!(&bytes[12..16], b"VP8X");
                }
                std::fs::write(&file, bytes).unwrap();
                assert_eq!(
                    source_format(&file).unwrap().format,
                    if lossy { "webp-lossy" } else { "webp-lossless" }
                );
            }
        }
        let png = dir.path().join("photo.webp");
        DynamicImage::new_rgb8(3, 2)
            .save_with_format(&png, image::ImageFormat::Png)
            .unwrap();
        assert_eq!(source_format(&png).unwrap().format, "png");
    }

    /// A save keeps one frame, or one page: the dialog has to know that the
    /// file holds more, in every format that can.
    #[test]
    fn a_file_with_more_frames_or_pages_is_told_from_a_still() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("image");
        let source = |bytes: &[u8]| {
            std::fs::write(&file, bytes).unwrap();
            source_format(&file).unwrap()
        };
        let still = image::RgbaImage::from_pixel(4, 3, image::Rgba([9, 8, 7, 255]));
        for (frames, multi_frame) in [(1usize, false), (2, true)] {
            let mut gif = Vec::new();
            image::codecs::gif::GifEncoder::new(&mut gif)
                .encode_frames((0..frames).map(|_| image::Frame::new(still.clone())))
                .unwrap();
            assert_eq!(
                source(&gif),
                ImageSource {
                    format: "gif",
                    multi_frame
                }
            );

            let mut animated_png = Vec::new();
            let mut encoder = png::Encoder::new(&mut animated_png, 4, 3);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_animated(frames as u32, 0).unwrap();
            let mut writer = encoder.write_header().unwrap();
            for _ in 0..frames {
                writer.write_image_data(still.as_raw()).unwrap();
            }
            writer.finish().unwrap();
            assert_eq!(
                source(&animated_png),
                ImageSource {
                    format: "png",
                    multi_frame
                }
            );

            for (little, big) in [(true, false), (false, false), (true, true), (false, true)] {
                let bytes = tiff_pages(frames, little, big);
                assert_eq!(
                    source(&bytes),
                    ImageSource {
                        format: "tiff",
                        multi_frame
                    },
                    "little {little}, big {big}"
                );
            }
        }

        // One WebP of each bitstream, as the only frame of an animation.
        for (lossy, format) in [(true, "webp-lossy"), (false, "webp-lossless")] {
            let single = webp_fixture(lossy, false, false);
            assert!(!source(&single).multi_frame);
            assert_eq!(
                source(&animated_webp(&single, 160, 96)),
                ImageSource {
                    format,
                    multi_frame: true
                }
            );
        }

        // What cannot be read to its second page is not declared a still.
        let cut = &tiff_pages(1, true, false)[..12];
        assert!(source(cut).multi_frame);
    }

    /// One frame beside a picture of its own is two images.
    #[test]
    fn a_png_with_a_picture_outside_its_animation_has_two_images() {
        let still = image::RgbaImage::from_pixel(4, 3, image::Rgba([9, 8, 7, 255]));
        let mut beside = Vec::new();
        let mut encoder = png::Encoder::new(&mut beside, 4, 3);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_animated(1, 0).unwrap();
        encoder.set_sep_def_img(true).unwrap();
        let mut writer = encoder.write_header().unwrap();
        for _ in 0..2 {
            writer.write_image_data(still.as_raw()).unwrap();
        }
        writer.finish().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("beside.png");
        std::fs::write(&path, &beside).unwrap();
        assert!(source_format(&path).unwrap().multi_frame);
    }

    /// A chain of directories with one entry each. Their content is never read.
    fn tiff_pages(pages: usize, little: bool, big: bool) -> Vec<u8> {
        let number = |value: usize, size: usize| -> Vec<u8> {
            let bytes = (value as u64).to_le_bytes()[..size].to_vec();
            if little {
                bytes
            } else {
                bytes.into_iter().rev().collect()
            }
        };
        let (count, entry, offset) = if big { (8, 20, 8) } else { (2, 12, 4) };
        let mut out = if little {
            b"II".to_vec()
        } else {
            b"MM".to_vec()
        };
        out.extend(number(if big { 43 } else { 42 }, 2));
        if big {
            out.extend(number(8, 2));
            out.extend(number(0, 2));
        }
        out.extend(number(out.len() + offset, offset));
        for page in 1..=pages {
            out.extend(number(1, count));
            out.extend(vec![0; entry]);
            let next = out.len() + offset;
            out.extend(number(if page == pages { 0 } else { next }, offset));
        }
        out
    }

    /// Two frames, both the picture of `single`, in an animated WebP.
    fn animated_webp(single: &[u8], width: u32, height: u32) -> Vec<u8> {
        let chunk = |name: &[u8], data: &[u8]| {
            let mut out = name.to_vec();
            out.extend((data.len() as u32).to_le_bytes());
            out.extend(data);
            out.resize(out.len().next_multiple_of(2), 0);
            out
        };
        let three = |value: u32| value.to_le_bytes()[..3].to_vec();
        let size = [three(width - 1), three(height - 1)].concat();
        let mut body = b"WEBP".to_vec();
        body.extend(chunk(b"VP8X", &[&[2, 0, 0, 0][..], &size].concat()));
        body.extend(chunk(b"ANIM", &[0; 6]));
        let frame = [&[0; 6][..], &size, &three(100), &[0], &single[12..]].concat();
        body.extend(chunk(b"ANMF", &frame));
        body.extend(chunk(b"ANMF", &frame));
        chunk(b"RIFF", &body)
    }

    #[test]
    fn webp_crops_preserve_alpha_and_the_selected_compression() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copy.webp");
        for (lossy, alpha) in [(true, false), (true, true), (false, true)] {
            let original = webp_fixture(lossy, alpha, false);
            let crop = image::load_from_memory(&original)
                .unwrap()
                .crop_imm(3, 2, 80, 90);
            let staged = stage_image(
                &crop,
                &path,
                image::ImageFormat::WebP,
                90,
                lossy.then_some(80),
            )
            .unwrap();
            let bytes = std::fs::read(staged.path()).unwrap();
            let decoded = image::load_from_memory(&bytes).unwrap().to_rgba8();
            assert_eq!(decoded.dimensions(), crop.dimensions());
            assert!(decoded
                .pixels()
                .zip(crop.to_rgba8().pixels())
                .all(|(a, b)| a[3] == b[3]));
            if lossy {
                assert!(
                    bytes.len() < original.len(),
                    "{} >= {}",
                    bytes.len(),
                    original.len()
                );
                assert_eq!(source_format(staged.path()).unwrap().format, "webp-lossy");
                let low =
                    stage_image(&crop, &path, image::ImageFormat::WebP, 90, Some(15)).unwrap();
                assert_ne!(std::fs::read(low.path()).unwrap(), bytes);
            } else {
                assert_eq!(decoded, crop.to_rgba8());
                assert_eq!(
                    source_format(staged.path()).unwrap().format,
                    "webp-lossless"
                );
            }
        }
    }

    #[test]
    fn lossy_webp_refuses_oversize_without_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.webp");
        for (w, h) in [(16384, 1), (1, 16384)] {
            let err = stage_image(
                &DynamicImage::new_rgb8(w, h),
                &path,
                image::ImageFormat::WebP,
                90,
                Some(80),
            )
            .unwrap_err();
            assert!(err.contains("16,383") && err.contains("lossless"), "{err}");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    fn assert_reduced_png(img: DynamicImage) {
        let baseline = |level, filter| {
            let mut out = Vec::new();
            img.write_with_encoder(PngEncoder::new_with_quality(&mut out, level, filter))
                .unwrap();
            out.len()
        };
        let level = if img.width() * img.height() > 1_000_000 {
            CompressionType::Default
        } else {
            CompressionType::Best
        };
        let mut old_min = baseline(level, PngFilter::Adaptive)
            .min(baseline(CompressionType::Default, PngFilter::NoFilter));
        if let Some(palette) = encode_palette_png(&img, None).unwrap() {
            old_min = old_min.min(palette.len());
        }
        let encoded = encode_png(&img).unwrap();
        assert!(encoded.len() < old_min, "{} >= {old_min}", encoded.len());
        assert_eq!(
            image::load_from_memory(&encoded).unwrap().to_rgba8(),
            img.to_rgba8()
        );
    }

    #[test]
    fn bounded_palette_packs_partial_rows_and_honors_the_output_cap() {
        for n in [2, 4, 16, 128] {
            let img = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(137, 15, |x, y| {
                let v = ((x + y) % n) as u8;
                image::Rgba([v, v, 0, 255 - v])
            }));
            let bytes = encode_palette_png(&img, Some(4096)).unwrap().unwrap();
            assert_eq!(
                image::load_from_memory(&bytes).unwrap().to_rgba8(),
                img.to_rgba8()
            );
            assert!(encode_palette_png(&img, Some(bytes.len() - 1))
                .unwrap()
                .is_none());
        }
        let many = DynamicImage::ImageRgb8(image::RgbImage::from_fn(257, 1, |x, _| {
            image::Rgb([x as u8, (x >> 8) as u8, 0])
        }));
        assert!(encode_palette_png(&many, Some(4096)).unwrap().is_none());
    }

    #[test]
    fn encode_png_reduces_opaque_rgba8_with_many_colors() {
        // Over 256 distinct non-gray colors with every alpha at 255: palette is
        // out, and dropping the unused alpha channel must shrink the file.
        let mut state = 0x1234_5678_u32;
        let rgba = image::RgbaImage::from_fn(360, 280, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (state >> 24) as u8;
            let g = (state >> 16) as u8;
            let b = (state >> 8) as u8;
            image::Rgba([r, if g == r { g.wrapping_add(1) } else { g }, b, 255])
        });
        let distinct: std::collections::HashSet<_> = rgba.pixels().collect();
        assert!(distinct.len() > 256);
        let img = DynamicImage::ImageRgba8(rgba);

        assert_reduced_png(img);
    }

    #[test]
    fn encode_png_reduces_equal_channel_rgb8_to_grayscale() {
        let rgb = image::RgbImage::from_fn(360, 280, |x, y| {
            let v = ((x / 3 + y / 3) % 256) as u8;
            image::Rgb([v, v, v])
        });
        let img = DynamicImage::ImageRgb8(rgb);

        assert_reduced_png(img);
    }

    #[test]
    fn encode_png_reduces_opaque_gray_rgba8_to_grayscale() {
        let rgba = image::RgbaImage::from_fn(360, 280, |x, y| {
            let v = ((x / 3 + y / 3) % 256) as u8;
            image::Rgba([v, v, v, 255])
        });
        let img = DynamicImage::ImageRgba8(rgba);

        assert_reduced_png(img);
    }

    #[test]
    fn encode_png_reduces_gray_rgba8_above_one_megapixel() {
        // 1024x1024 is over 1 MP: reductions are allowed there too, but Best
        // compression is not. Equal-channel opaque RGBA8 must still find L8.
        let rgba = image::RgbaImage::from_fn(1024, 1024, |x, y| {
            let v = ((x / 3 + y / 3) % 256) as u8;
            image::Rgba([v, v, v, 255])
        });
        let img = DynamicImage::ImageRgba8(rgba);

        assert_reduced_png(img);
    }

    /// A gray picture with a transparency of its own keeps two channels, not
    /// four, and both come back exact.
    #[test]
    fn encode_png_reduces_transparent_gray_rgba8_to_two_channels() {
        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(200, 150, |x, y| {
            let v = (x * 7 + y * 13 + x * y) as u8;
            image::Rgba([v, v, v, (x * 3 + y * 5) as u8])
        }));
        let encoded = encode_png(&img).unwrap();
        // Byte 25 of a PNG holds the color type: 4 is gray with alpha.
        assert_eq!(encoded[25], 4);
        assert_eq!(
            image::load_from_memory(&encoded).unwrap().to_rgba8(),
            img.to_rgba8()
        );
    }

    /// Above the limit a single encoding is made, and it leaves the unused
    /// channels out as the smaller pictures do.
    #[test]
    fn encode_png_leaves_unused_channels_out_of_a_huge_picture() {
        // Byte 25 of a PNG holds the color type: gray, color, gray with alpha.
        for (gray, opaque, color_type) in [(true, true, 0), (false, true, 2), (true, false, 4)] {
            let img = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(200, 150, |x, y| {
                let (a, b) = ((x * 7 + y * 13 + x * y) as u8, (x * 5 + y) as u8);
                let (g, b) = if gray { (a, a) } else { (b, a ^ b) };
                let alpha = if opaque { 255 } else { (x * 3 + y * 5) as u8 };
                image::Rgba([a, g, b, alpha])
            }));
            let encoded = encode_png_holding_one_above(&img, 1).unwrap();
            assert_eq!(encoded[25], color_type, "gray {gray}, opaque {opaque}");
            assert_eq!(
                image::load_from_memory(&encoded).unwrap().to_rgba8(),
                img.to_rgba8()
            );
        }
    }

    #[test]
    fn encode_png_preserves_transparency_on_many_color_rgba8() {
        let mut state = 7_777_777_u32;
        let rgba = image::RgbaImage::from_fn(320, 240, |x, y| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let r = (state >> 24) as u8;
            let g = (state >> 16) as u8;
            let b = (state >> 8) as u8;
            let a = match (x + y) % 5 {
                0 => 0,
                1 => 1,
                2 => 128,
                3 => 254,
                _ => 255,
            };
            image::Rgba([r, if g == r { g.wrapping_add(1) } else { g }, b, a])
        });
        let distinct: std::collections::HashSet<_> = rgba.pixels().collect();
        assert!(distinct.len() > 256);
        let img = DynamicImage::ImageRgba8(rgba);

        let encoded = encode_png(&img).expect("encode png");
        // IHDR color type byte (8 signature + 4 len + 4 type + 4 width +
        // 4 height): 6 is RGBA, so the alpha channel was not dropped. With over
        // 256 colors a palette is not an option.
        assert_eq!(encoded[25], 6, "alpha channel must survive encoding");
        let decoded = image::load_from_memory(&encoded).expect("decode png");
        assert_eq!(decoded.to_rgba8(), img.to_rgba8());
    }

    #[test]
    fn encode_png_preserves_16_bit_depth_even_when_gray_or_opaque() {
        let rgb16 = image::ImageBuffer::<image::Rgb<u16>, Vec<u16>>::from_fn(96, 64, |x, y| {
            let v = ((x * 977 + y * 131) % 65536) as u16;
            image::Rgb([v, v, v])
        });
        let rgba16 = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::from_fn(96, 64, |x, y| {
            let v = ((x * 613 + y * 397) % 65536) as u16;
            image::Rgba([v, v, v, u16::MAX])
        });
        for img in [
            DynamicImage::ImageRgb16(rgb16),
            DynamicImage::ImageRgba16(rgba16),
        ] {
            let encoded = encode_png(&img).expect("encode 16-bit png");
            // PNG signature (8) + chunk length (4) + "IHDR" (4) + width (4)
            // + height (4) = byte 24 holds the bit depth.
            assert_eq!(
                encoded[24], 16,
                "16-bit channels must not be downconverted to 8-bit"
            );
            let decoded = image::load_from_memory(&encoded).expect("decode 16-bit png");
            assert_eq!(decoded.to_rgba16(), img.to_rgba16());
        }
    }

    #[tokio::test]
    async fn webp_command_crops_lossy_in_place_and_preserves_input_on_guard_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input.webp");
        let path = file.to_string_lossy().into_owned();
        let original = webp_fixture(true, true, false);
        std::fs::write(&file, &original).unwrap();
        assert_eq!(
            image_source_format(path.clone()).await.unwrap().format,
            "webp-lossy"
        );
        process_image(
            path.clone(),
            path.clone(),
            vec![ImageOperation::Crop {
                x: 2,
                y: 3,
                width: 80,
                height: 90,
            }],
            None,
            Some(80),
        )
        .await
        .unwrap();
        let saved = std::fs::read(&file).unwrap();
        assert!(saved.len() < original.len());
        assert_eq!(source_format(&file).unwrap().format, "webp-lossy");
        let expected = image::load_from_memory(&original)
            .unwrap()
            .crop_imm(2, 3, 80, 90);
        let actual = image::open(&file).unwrap();
        assert_eq!(actual.dimensions(), expected.dimensions());
        assert!(actual
            .pixels()
            .zip(expected.pixels())
            .all(|(a, b)| a.2[3] == b.2[3]));

        let err = process_image(
            path.clone(),
            path.clone(),
            vec![ImageOperation::Resize {
                width: 16385,
                height: 10,
            }],
            None,
            Some(80),
        )
        .await
        .unwrap_err();
        assert!(err.contains("16384"), "{err}");
        assert_eq!(std::fs::read(&file).unwrap(), saved);
        std::fs::File::create(&file)
            .unwrap()
            .set_len(100 * 1024 * 1024 + 1)
            .unwrap();
        assert!(image_source_format(path.clone())
            .await
            .unwrap_err()
            .contains("100 MB"));
        assert!(process_image(path.clone(), path, vec![], None, None)
            .await
            .unwrap_err()
            .contains("100 MB"));
    }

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
            let staged = stage_image(&img, &output, format, 85, None).expect("stage image");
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
            None,
        )
        .expect("another pending save");
        let other_bytes = std::fs::read(other_stage.path()).expect("other stage bytes");
        let err = process_image(
            input.to_string_lossy().into_owned(),
            output.to_string_lossy().into_owned(),
            Vec::new(),
            None,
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
                    None,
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
                encode_palette_png(&picture, None)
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
            process_image_with_guard_and_hook(
                admit,
                in_str,
                out_str,
                Vec::new(),
                None,
                None,
                move || {
                    entered_c.wait();
                    release_c.wait();
                },
            )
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
