//! Image decoding and encoding — pixel format conversion, DXT decompression, zlib compression.
//!
//! Ported from MapleLib's `PngUtility.cs` and `WzPngProperty.cs`.
//! Decoders output RGBA8888; encoders accept RGBA8888 and produce WZ-native formats.

pub mod dxt;
#[cfg(feature = "write")]
pub mod encode;
pub mod pixel;

use crate::crypto::{WZ_BMSCLASSIC_IV, WZ_GMSIV, WZ_MSEAIV};
use crate::wz::error::{WzError, WzResult};
use crate::wz::keys::WzKey;
use crate::wz::properties::CanvasProperty;
use crate::wz::types::WzPngFormat;

// Tolerates short data by zero-padding (matches C# pre-allocated buffer behavior).
pub fn decode_pixels(
    raw: &[u8],
    width: u32,
    height: u32,
    format: WzPngFormat,
) -> WzResult<Vec<u8>> {
    use std::borrow::Cow;

    let expected = format.raw_data_size(width, height);

    let data: Cow<[u8]> = if expected > 0 && raw.len() < expected {
        let mut padded = raw.to_vec();
        padded.resize(expected, 0);
        Cow::Owned(padded)
    } else {
        Cow::Borrowed(raw)
    };

    let pixel_count = (width * height) as usize;
    match format {
        //   1 — BGRA4444
        WzPngFormat::Bgra4444 => pixel::bgra4444_to_rgba(&data, pixel_count),
        //   2 — BGRA8888
        WzPngFormat::Bgra8888 => pixel::bgra8888_to_rgba(&data, pixel_count),
        //   3 — DXT3 grayscale  /  1026 — DXT3 colored
        WzPngFormat::Dxt3Grayscale | WzPngFormat::Dxt3 => {
            dxt::decompress_dxt3(&data, width, height)
        }
        // 257 — ARGB1555
        WzPngFormat::Argb1555 => pixel::argb1555_to_rgba(&data, pixel_count),
        // 513 — RGB565
        WzPngFormat::Rgb565 => pixel::rgb565_to_rgba(&data, pixel_count),
        // 517 — RGB565 block
        WzPngFormat::Rgb565Block => pixel::rgb565_block_to_rgba(&data, width, height),
        // 769 — R16
        WzPngFormat::R16 => pixel::r16_to_rgba(&data, pixel_count),
        // 2050 — DXT5
        WzPngFormat::Dxt5 => dxt::decompress_dxt5(&data, width, height),
        // 2304 — A8
        WzPngFormat::A8 => pixel::a8_to_rgba(&data, pixel_count),
        // 2562 — RGBA1010102
        WzPngFormat::Rgba1010102 => pixel::rgba1010102_to_rgba(&data, pixel_count),
        // 4097 — DXT1/BC1
        WzPngFormat::Dxt1 => dxt::decompress_dxt1(&data, width, height),
        // 4098 — BC7
        WzPngFormat::Bc7 => dxt::decompress_bc7(&data, width, height),
        // 4100 — RGBA32Float
        WzPngFormat::Rgba32Float => pixel::rgba32float_to_rgba(&data, pixel_count),

        WzPngFormat::Unknown(id) => Err(WzError::UnsupportedPngFormat(id)),
    }
}

/// Decode a canvas's decompressed bytes to RGBA8888, honoring the WZ scale
/// exponent (`format2`).
///
/// When `scale == 0` this is exactly [`decode_pixels`]. When `scale > 0` the
/// pixel data is stored at `(width >> scale) × (height >> scale)` (the reduced
/// resolution the compressed `raw` actually contains) and is then
/// nearest-neighbor upscaled to the full `(width, height)`. This matches the
/// official v83 client, where solid-color / gradient fill layers (sky, water,
/// flat backgrounds) are stored downscaled to save space.
pub fn decode_canvas_pixels(
    raw: &[u8],
    width: u32,
    height: u32,
    scale: u8,
    format: WzPngFormat,
) -> WzResult<Vec<u8>> {
    if scale == 0 {
        return decode_pixels(raw, width, height, format);
    }
    if scale >= 32 {
        return Err(WzError::Custom(format!(
            "Invalid canvas scale exponent: {} (must be < 32)",
            scale
        )));
    }
    let sw = (width >> scale).max(1);
    let sh = (height >> scale).max(1);
    let small = decode_pixels(raw, sw, sh, format)?;
    Ok(nearest_upscale(&small, sw, sh, width, height))
}

/// Nearest-neighbor upscale of an RGBA8888 buffer from `(sw, sh)` to `(dw, dh)`.
fn nearest_upscale(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = vec![0u8; (dw as usize) * (dh as usize) * 4];
    if sw == 0 || sh == 0 {
        return out;
    }
    for y in 0..dh {
        let sy = ((y * sh) / dh).min(sh - 1);
        for x in 0..dw {
            let sx = ((x * sw) / dw).min(sw - 1);
            let si = ((sy * sw + sx) as usize) * 4;
            let di = ((y * dw + x) as usize) * 4;
            if si + 4 <= src.len() {
                out[di..di + 4].copy_from_slice(&src[si..si + 4]);
            }
        }
    }
    out
}

/// Inflate `input`, tolerating a stream that never reaches its terminator.
///
/// WZ canvas blobs are stored as a raw inflate window whose last deflate block
/// is not marked BFINAL and which carries no adler32 trailer — the archive
/// records the byte length instead, so the writer never had to close the
/// stream. Reference C zlib therefore reports `Z_BUF_ERROR` / "incomplete or
/// truncated stream" on them even though every pixel byte is present
/// (a 26×16 BGRA4444 face inflates to exactly 832 = w·h·2 bytes and then stops).
///
/// `miniz_oxide` 0.8.x silently accepted that and returned the bytes; 0.9
/// aligned with C zlib and surfaces the error, so the previous
/// `Read::read_to_end` here threw away fully-decoded pixel data for *every*
/// canvas. Driving the inflater directly lets us tell "ran out of input after
/// producing N bytes" (fine — return them) apart from a real data error or a
/// stream that produced nothing (still an error).
fn inflate_lenient(
    input: &[u8],
    zlib_header: bool,
    expected_size: Option<usize>,
) -> WzResult<Vec<u8>> {
    use flate2::{Decompress, FlushDecompress, Status};

    const MIN_CHUNK: usize = 4 * 1024;
    // Cap initial reserve so corrupt metadata cannot reserve hundreds of MB up front.
    const MAX_PREALLOC: usize = 16 * 1024 * 1024;

    let initial_cap = match expected_size {
        Some(sz) if sz > 0 => sz.min(MAX_PREALLOC),
        _ => input.len().saturating_mul(4).clamp(MIN_CHUNK, MAX_PREALLOC),
    };

    let mut inflater = Decompress::new(zlib_header);
    let mut output: Vec<u8> = Vec::with_capacity(initial_cap);
    let mut stream_end = false;

    loop {
        if output.len() == output.capacity() {
            output.reserve(output.capacity().max(MIN_CHUNK));
        }

        let consumed = (inflater.total_in() as usize).min(input.len());
        let before_in = inflater.total_in();
        let before_out = inflater.total_out();

        match inflater.decompress_vec(&input[consumed..], &mut output, FlushDecompress::None) {
            Ok(Status::StreamEnd) => {
                stream_end = true;
                break;
            }
            // No progress possible: the inflater wants more input that does not
            // exist (the unterminated-stream case) — stop and keep what we got.
            Ok(Status::BufError) => break,
            Ok(Status::Ok) => {
                if inflater.total_in() == before_in && inflater.total_out() == before_out {
                    break; // defensive: never spin on a no-op round
                }
            }
            Err(e) => return Err(WzError::DecompressionFailed(e.to_string())),
        }
    }

    if !stream_end && output.is_empty() {
        return Err(WzError::DecompressionFailed(
            "incomplete deflate stream (no data decoded)".into(),
        ));
    }

    Ok(output)
}

pub fn decompress_png_data(compressed: &[u8], wz_key: Option<&[u8]>) -> WzResult<Vec<u8>> {
    decompress_png_data_with_hint(compressed, wz_key, None)
}

pub fn decompress_png_data_with_hint(
    compressed: &[u8],
    wz_key: Option<&[u8]>,
    expected_size: Option<usize>,
) -> WzResult<Vec<u8>> {
    if compressed.len() < 2 {
        return Err(WzError::DecompressionFailed("Data too short".into()));
    }

    let is_zlib = matches!(
        (compressed[0], compressed[1]),
        (0x78, 0x9C) | (0x78, 0xDA) | (0x78, 0x01) | (0x78, 0x5E)
    );

    if is_zlib {
        inflate_lenient(compressed, true, expected_size)
    } else if let Some(key) = wz_key {
        // list.wz encrypted block format: [blocksize:i32][XOR'd bytes]... → zlib after decrypt
        let mut decrypted = Vec::with_capacity(compressed.len());
        let mut pos = 0usize;

        while pos < compressed.len() {
            if compressed.len() - pos < 4 {
                return Err(WzError::DecompressionFailed(
                    "Truncated encrypted PNG block header".into(),
                ));
            }
            let block_size = i32::from_le_bytes([
                compressed[pos],
                compressed[pos + 1],
                compressed[pos + 2],
                compressed[pos + 3],
            ]);
            pos += 4;
            if block_size < 0 {
                return Err(WzError::DecompressionFailed(format!(
                    "Negative encrypted PNG block size: {}",
                    block_size
                )));
            }
            let block_size = block_size as usize;
            if block_size > compressed.len() - pos {
                return Err(WzError::DecompressionFailed(format!(
                    "Encrypted PNG block size {} exceeds remaining {} bytes",
                    block_size,
                    compressed.len() - pos
                )));
            }

            let src = &compressed[pos..pos + block_size];
            pos += block_size;
            let klen = key.len().min(block_size);
            decrypted.extend(src[..klen].iter().zip(&key[..klen]).map(|(&b, &k)| b ^ k));
            if block_size > klen {
                decrypted.extend_from_slice(&src[klen..]);
            }
        }

        if decrypted.len() < 2 {
            return Err(WzError::DecompressionFailed(
                "Decrypted list.wz data too short".into(),
            ));
        }
        inflate_lenient(&decrypted[2..], false, expected_size) // skip 2-byte zlib header
    } else {
        inflate_lenient(compressed, false, expected_size)
    }
}

#[derive(Debug, Clone, Default)]
pub struct DecodeOptions {
    pub iv_hint: Option<[u8; 4]>,
    pub user_key: Option<[u8; 128]>,
    /// When true, reject decompressed pixel buffers shorter than the format's
    /// expected byte size instead of silently zero-padding.
    pub strict: bool,
}

impl DecodeOptions {
    pub fn strict() -> Self {
        DecodeOptions {
            strict: true,
            ..Default::default()
        }
    }

    pub fn with_iv(iv: [u8; 4]) -> Self {
        DecodeOptions {
            iv_hint: Some(iv),
            ..Default::default()
        }
    }

    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    pub fn with_user_key(mut self, user_key: [u8; 128]) -> Self {
        self.user_key = Some(user_key);
        self
    }
}

fn is_zlib_header(b0: u8, b1: u8) -> bool {
    (b0 & 0x0F) == 8 && (b0 >> 4) <= 7 && ((b0 as u16) << 8 | b1 as u16).is_multiple_of(31)
}

// Checks whether `data` is an exact sequence of `[len: i32 LE][payload: len]`
// encrypted chunks (GMS / MSEA list.wz canvas format). Checking this before
// raw deflate prevents lenient inflate from returning garbage on encrypted blobs.
fn is_chunked_layout(data: &[u8]) -> bool {
    if data.len() < 6 {
        return false;
    }
    let mut pos = 0usize;
    let mut chunks = 0usize;
    while pos < data.len() {
        if data.len() - pos < 4 {
            return false;
        }
        let len = i32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        if len <= 0 {
            return false;
        }
        pos += 4;
        let len = len as usize;
        if len > data.len() - pos {
            return false;
        }
        pos += len;
        chunks += 1;
    }
    chunks > 0 && pos == data.len()
}

fn try_decrypt_and_inflate_chunks(
    compressed: &[u8],
    iv: [u8; 4],
    user_key: Option<[u8; 128]>,
    expected_size: Option<usize>,
) -> Option<Vec<u8>> {
    let first_len =
        i32::from_le_bytes([compressed[0], compressed[1], compressed[2], compressed[3]]) as usize;
    let mut wz_key = match user_key {
        Some(uk) => WzKey::with_user_key(iv, uk),
        None => WzKey::new(iv),
    };

    // Fast filter: if the first chunk has >= 2 bytes, check the decrypted zlib
    // magic before allocating and decrypting the whole buffer.
    if first_len >= 2 {
        let b0 = compressed[4] ^ wz_key.get(0);
        let b1 = compressed[5] ^ wz_key.get(1);
        if !is_zlib_header(b0, b1) {
            return None;
        }
    }

    let mut decrypted = Vec::with_capacity(compressed.len());
    let mut pos = 0usize;
    while pos < compressed.len() {
        let block_size = i32::from_le_bytes([
            compressed[pos],
            compressed[pos + 1],
            compressed[pos + 2],
            compressed[pos + 3],
        ]) as usize;
        pos += 4;
        let src = &compressed[pos..pos + block_size];
        pos += block_size;
        let key = wz_key.get_slice(0, block_size);
        decrypted.extend(src.iter().zip(key.iter()).map(|(&b, &k)| b ^ k));
    }

    if decrypted.len() < 2 || !is_zlib_header(decrypted[0], decrypted[1]) {
        return None;
    }
    inflate_lenient(&decrypted[2..], false, expected_size).ok()
}

/// Decode a `CanvasProperty` directly to RGBA8888, automatically handling plain
/// zlib, raw deflate, and GMS/MSEA chunk-encrypted pixel payloads, plus scale
/// upscaling and optional strict length validation.
pub fn decode_canvas_auto(canvas: &CanvasProperty, options: DecodeOptions) -> WzResult<Vec<u8>> {
    if canvas.width <= 0 || canvas.height <= 0 {
        return Err(WzError::InvalidCanvasDimensions {
            width: canvas.width,
            height: canvas.height,
        });
    }
    if canvas.scale >= 32 {
        return Err(WzError::Custom(format!(
            "Invalid canvas scale exponent: {} (must be < 32)",
            canvas.scale
        )));
    }
    let width = canvas.width as u32;
    let height = canvas.height as u32;
    let sw = if canvas.scale == 0 {
        width
    } else {
        (width >> canvas.scale).max(1)
    };
    let sh = if canvas.scale == 0 {
        height
    } else {
        (height >> canvas.scale).max(1)
    };
    let expected_raw = canvas.format.raw_data_size(sw, sh);
    let hint = (expected_raw > 0).then_some(expected_raw);

    let compressed = canvas.png_data.as_bytes();
    if compressed.len() < 2 {
        return Err(WzError::DecompressionFailed("Data too short".into()));
    }

    let mut raw = if matches!(
        (compressed[0], compressed[1]),
        (0x78, 0x9C) | (0x78, 0xDA) | (0x78, 0x01) | (0x78, 0x5E)
    ) {
        inflate_lenient(compressed, true, hint)?
    } else {
        let mut decoded = None;
        if is_chunked_layout(compressed) {
            let mut candidates: Vec<([u8; 4], Option<[u8; 128]>)> = Vec::with_capacity(6);
            if let Some(uk) = options.user_key {
                if let Some(iv) = options.iv_hint {
                    candidates.push((iv, Some(uk)));
                } else {
                    candidates.push((WZ_GMSIV, Some(uk)));
                    candidates.push((WZ_MSEAIV, Some(uk)));
                }
            }
            if let Some(iv) = options.iv_hint {
                candidates.push((iv, None));
            }
            for iv in [WZ_GMSIV, WZ_MSEAIV, WZ_BMSCLASSIC_IV] {
                if !candidates
                    .iter()
                    .any(|&(c_iv, c_uk)| c_iv == iv && c_uk.is_none())
                {
                    candidates.push((iv, None));
                }
            }
            for (iv, uk) in candidates {
                if let Some(buf) = try_decrypt_and_inflate_chunks(compressed, iv, uk, hint) {
                    if !options.strict || expected_raw == 0 || buf.len() >= expected_raw {
                        decoded = Some(buf);
                        break;
                    }
                }
            }
        }
        match decoded {
            Some(buf) => buf,
            None => inflate_lenient(compressed, false, hint)?,
        }
    };

    if options.strict && expected_raw > 0 && raw.len() < expected_raw {
        return Err(WzError::InsufficientPixelData {
            expected: expected_raw,
            actual: raw.len(),
        });
    }

    // Fast in-place BGRA8888 → RGBA8888 when scale == 0 and no padding needed.
    if canvas.scale == 0 && canvas.format == WzPngFormat::Bgra8888 && raw.len() >= expected_raw {
        raw.truncate(expected_raw);
        for px in raw.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        return Ok(raw);
    }

    decode_canvas_pixels(&raw, width, height, canvas.scale, canvas.format)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    // ── decode_pixels ──────────────────────────────────────────────

    #[test]
    fn test_decode_pixels_bgra8888_white() {
        // 2×2 BGRA8888 all-white: B=FF, G=FF, R=FF, A=FF per pixel
        let raw = vec![0xFF; 2 * 2 * 4]; // 16 bytes
        let result = decode_pixels(&raw, 2, 2, WzPngFormat::Bgra8888).unwrap();
        assert_eq!(result.len(), 16); // 2*2*4
                                      // After BGRA→RGBA swap, still all 0xFF
        assert!(result.iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn test_decode_pixels_a8() {
        // 2×2 A8: alpha values [0, 128, 255, 64]
        let raw = vec![0, 128, 255, 64];
        let result = decode_pixels(&raw, 2, 2, WzPngFormat::A8).unwrap();
        assert_eq!(result.len(), 16);
        // Pixel 0: R=255, G=255, B=255, A=0
        assert_eq!(&result[0..4], &[255, 255, 255, 0]);
        // Pixel 2: R=255, G=255, B=255, A=255
        assert_eq!(&result[8..12], &[255, 255, 255, 255]);
    }

    // ── decode_canvas_pixels (scale exponent) ─────────────────────────

    #[test]
    fn test_decode_canvas_scale0_equals_decode_pixels() {
        let raw = vec![0xFF; 2 * 2 * 4];
        let a = decode_canvas_pixels(&raw, 2, 2, 0, WzPngFormat::Bgra8888).unwrap();
        let b = decode_pixels(&raw, 2, 2, WzPngFormat::Bgra8888).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn test_decode_canvas_scale_upscales_nearest() {
        // 2×2 source stored, scale=1 → upscale to 4×4. BGRA8888 distinct pixels:
        // (0,0)=red (1,0)=green (0,1)=blue (1,1)=white. Bytes are B,G,R,A.
        let raw = vec![
            0x00, 0x00, 0xFF, 0xFF, // px(0,0) red
            0x00, 0xFF, 0x00, 0xFF, // px(1,0) green
            0xFF, 0x00, 0x00, 0xFF, // px(0,1) blue
            0xFF, 0xFF, 0xFF, 0xFF, // px(1,1) white
        ];
        let out = decode_canvas_pixels(&raw, 4, 4, 1, WzPngFormat::Bgra8888).unwrap();
        assert_eq!(out.len(), 4 * 4 * 4);
        let px = |x: usize, y: usize| {
            let i = (y * 4 + x) * 4;
            &out[i..i + 4]
        };
        // top-left 2×2 block = red (RGBA after BGRA swap)
        assert_eq!(px(0, 0), &[0xFF, 0x00, 0x00, 0xFF]);
        assert_eq!(px(1, 1), &[0xFF, 0x00, 0x00, 0xFF]);
        // top-right 2×2 block = green
        assert_eq!(px(2, 0), &[0x00, 0xFF, 0x00, 0xFF]);
        assert_eq!(px(3, 1), &[0x00, 0xFF, 0x00, 0xFF]);
        // bottom-left = blue, bottom-right = white
        assert_eq!(px(0, 2), &[0x00, 0x00, 0xFF, 0xFF]);
        assert_eq!(px(3, 3), &[0xFF, 0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn test_decode_canvas_midforest_shape() {
        // Real midForest case: RGB565 (513) stored at 8×8, scale=4 → 128×128.
        // 8×8 RGB565 = 128 bytes; upscaled RGBA = 128*128*4.
        let raw = vec![0u8; 8 * 8 * 2];
        let out = decode_canvas_pixels(&raw, 128, 128, 4, WzPngFormat::Rgb565).unwrap();
        assert_eq!(out.len(), 128 * 128 * 4);
    }

    #[test]
    fn test_decode_pixels_unknown_format_error() {
        let raw = vec![0; 16];
        let err = decode_pixels(&raw, 2, 2, WzPngFormat::Unknown(999)).unwrap_err();
        matches!(err, WzError::UnsupportedPngFormat(999));
    }

    #[test]
    fn test_decode_pixels_short_data_zero_padded() {
        // BGRA8888 2×2 expects 16 bytes, provide only 8 → zero-padded
        let raw = vec![0xFF; 8]; // only half the data
        let result = decode_pixels(&raw, 2, 2, WzPngFormat::Bgra8888).unwrap();
        assert_eq!(result.len(), 16);
        // First 2 pixels have data, last 2 are zero-padded
        // Pixel 0: B=FF,G=FF,R=FF,A=FF → R=FF,G=FF,B=FF,A=FF
        assert_eq!(&result[0..4], &[0xFF, 0xFF, 0xFF, 0xFF]);
        // Pixel 2 (padded zeros): B=0,G=0,R=0,A=0 → R=0,G=0,B=0,A=0
        assert_eq!(&result[8..12], &[0, 0, 0, 0]);
    }

    // ── decompress_png_data ────────────────────────────────────────

    #[test]
    fn test_decompress_png_data_zlib() {
        // Compress known data with zlib, then decompress
        let original = b"Hello, WZ world!";
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(original).unwrap();
        let compressed = encoder.finish().unwrap();

        let result = decompress_png_data(&compressed, None).unwrap();
        assert_eq!(result, original);
    }

    #[test]
    fn test_decompress_png_data_too_short() {
        for input in [&[][..], &[0x78][..]] {
            let err = decompress_png_data(input, None).unwrap_err();
            assert!(
                matches!(err, WzError::DecompressionFailed(_)),
                "expected DecompressionFailed for {input:?}, got {err:?}"
            );
        }
    }

    // ── unterminated streams (WZ canvas shape) ─────────────────────
    //
    // WZ canvas blobs end without a BFINAL block or an adler32 trailer, so an
    // inflater never sees a stream terminator. Reproduced here with a
    // sync-flushed (never finished) stream, which has exactly that shape.

    /// zlib-headed stream carrying `payload` but never terminated.
    fn unterminated_zlib(payload: &[u8]) -> Vec<u8> {
        use flate2::{Compress, FlushCompress};

        let mut deflater = Compress::new(Compression::default(), true);
        let mut out = Vec::with_capacity(payload.len() + 128);
        deflater
            .compress_vec(payload, &mut out, FlushCompress::Sync)
            .unwrap();
        // No `FlushCompress::Finish` → no BFINAL block, no adler32 trailer.
        assert_eq!(deflater.total_in() as usize, payload.len());
        out
    }

    #[test]
    fn test_decompress_png_data_unterminated_zlib_canvas() {
        // A real 26×16 BGRA4444 face canvas: 832 = w·h·2 raw bytes, stored as
        // an unterminated stream. The decoded length must be exactly w·h·2 and
        // the pixels must survive the missing terminator.
        let (w, h) = (26u32, 16u32);
        let expected_len = WzPngFormat::Bgra4444.raw_data_size(w, h);
        assert_eq!(expected_len, (w * h * 2) as usize);

        let payload: Vec<u8> = (0..expected_len).map(|i| (i % 251) as u8).collect();
        let stream = unterminated_zlib(&payload);

        let raw = decompress_png_data(&stream, None).unwrap();
        assert_eq!(raw.len(), expected_len, "truncated stream lost pixel bytes");
        assert_eq!(raw, payload);

        // …and the canvas still decodes end-to-end to RGBA8888.
        let rgba = decode_pixels(&raw, w, h, WzPngFormat::Bgra4444).unwrap();
        assert_eq!(rgba.len(), (w * h * 4) as usize);
    }

    #[test]
    fn test_decompress_png_data_unterminated_raw_deflate() {
        use flate2::{Compress, FlushCompress};

        let payload: Vec<u8> = (0..4096).map(|i| (i % 97) as u8).collect();
        let mut deflater = Compress::new(Compression::default(), false); // raw deflate
        let mut stream = Vec::with_capacity(payload.len() + 128);
        deflater
            .compress_vec(&payload, &mut stream, FlushCompress::Sync)
            .unwrap();

        let raw = decompress_png_data(&stream, None).unwrap();
        assert_eq!(raw, payload);
    }

    #[test]
    fn test_decompress_png_data_unterminated_encrypted_blocks() {
        let payload: Vec<u8> = (0..1024).map(|i| (i % 211) as u8).collect();
        let zlib_data = unterminated_zlib(&payload);

        let mut compressed = Vec::new();
        compressed.extend_from_slice(&(zlib_data.len() as i32).to_le_bytes());
        compressed.extend_from_slice(&zlib_data);

        let key = vec![0u8; zlib_data.len()]; // zero key → XOR is a no-op
        let raw = decompress_png_data(&compressed, Some(&key)).unwrap();
        assert_eq!(raw, payload);
    }

    #[test]
    fn test_decompress_png_data_corrupt_still_errors() {
        // Tolerating a missing terminator must not swallow real data errors.
        let cases: Vec<(&str, Vec<u8>)> = vec![
            // zlib header + stored block whose NLEN is not !LEN
            (
                "invalid stored block lengths",
                vec![0x78, 0x9C, 0x00, 0x05, 0x00, 0x00, 0x00, 1, 2, 3, 4, 5],
            ),
            // raw deflate with the reserved block type 0b11
            ("reserved block type", vec![0xFF, 0xFF, 0x00, 0x00]),
            // zlib header, then nothing decodable at all
            ("empty after header", vec![0x78, 0x9C]),
        ];

        for (what, input) in cases {
            let err = decompress_png_data(&input, None).unwrap_err();
            assert!(
                matches!(err, WzError::DecompressionFailed(_)),
                "{what}: expected DecompressionFailed, got {err:?}"
            );
        }
    }

    #[test]
    fn test_decompress_png_data_encrypted_blocks() {
        // Build encrypted block format: [block_size:i32][encrypted_bytes:block_size]
        // With zero-key, XOR with key is a no-op, so we just need valid zlib after the 2-byte skip
        let original = b"test data for blocks";
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(original).unwrap();
        let zlib_data = encoder.finish().unwrap();

        // key = all zeros (BMS), so encrypted = plaintext.
        // Format: i32(block_size) + block_bytes
        let block_size = zlib_data.len() as i32;
        let mut compressed = Vec::new();
        compressed.extend_from_slice(&block_size.to_le_bytes());
        compressed.extend_from_slice(&zlib_data);

        let key = vec![0u8; zlib_data.len()]; // zero key
        let result = decompress_png_data(&compressed, Some(&key)).unwrap();
        assert_eq!(result, original);
    }

    #[test]
    fn test_decompress_png_data_rejects_negative_and_oversized_block_sizes() {
        let key = vec![0x42u8; 64];

        // Negative block size (-1i32) must error cleanly instead of OOM panicking.
        let neg = (-1i32).to_le_bytes();
        let err = decompress_png_data(&neg, Some(&key)).unwrap_err();
        assert!(matches!(err, WzError::DecompressionFailed(_)));

        // Block size larger than remaining buffer must error cleanly.
        let mut oversized = Vec::new();
        oversized.extend_from_slice(&1000i32.to_le_bytes());
        oversized.extend_from_slice(&[1, 2, 3, 4]);
        let err = decompress_png_data(&oversized, Some(&key)).unwrap_err();
        assert!(matches!(err, WzError::DecompressionFailed(_)));

        // Truncated header (< 4 trailing bytes).
        let truncated = [0x01, 0x00, 0x00];
        let err = decompress_png_data(&truncated, Some(&key)).unwrap_err();
        assert!(matches!(err, WzError::DecompressionFailed(_)));
    }

    #[test]
    fn test_decode_canvas_auto_plain_and_gms_encrypted_and_strict() {
        // 2×2 BGRA8888: B=10, G=20, R=30, A=255 → RGBA [30, 20, 10, 255]
        let bgra: Vec<u8> = [10u8, 20, 30, 255].repeat(4);
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&bgra).unwrap();
        let plain_zlib = encoder.finish().unwrap();

        // Plain zlib canvas
        let plain_canvas = CanvasProperty {
            width: 2,
            height: 2,
            format: WzPngFormat::Bgra8888,
            scale: 0,
            properties: vec![],
            png_data: plain_zlib.clone().into(),
        };
        let rgba = plain_canvas.decode_rgba(DecodeOptions::strict()).unwrap();
        assert_eq!(rgba.len(), 16);
        assert_eq!(&rgba[..4], &[30, 20, 10, 255]);

        // GMS chunk-encrypted canvas (split into 2 chunks)
        let mut gms_key = WzKey::new(WZ_GMSIV);
        let mid = plain_zlib.len() / 2;
        let mut chunked = Vec::new();
        for chunk in [&plain_zlib[..mid], &plain_zlib[mid..]] {
            let k = gms_key.get_slice(0, chunk.len());
            chunked.extend_from_slice(&(chunk.len() as i32).to_le_bytes());
            chunked.extend(chunk.iter().zip(k.iter()).map(|(&a, &b)| a ^ b));
        }
        let gms_canvas = CanvasProperty {
            width: 2,
            height: 2,
            format: WzPngFormat::Bgra8888,
            scale: 0,
            properties: vec![],
            png_data: chunked.into(),
        };
        // Auto-detects GMS even without an IV hint!
        let rgba_gms = decode_canvas_auto(&gms_canvas, DecodeOptions::strict()).unwrap();
        assert_eq!(rgba_gms, rgba);

        // Invalid dimensions rejected
        let bad_dims = CanvasProperty {
            width: 0,
            height: 2,
            format: WzPngFormat::Bgra8888,
            scale: 0,
            properties: vec![],
            png_data: plain_zlib.into(),
        };
        assert!(matches!(
            decode_canvas_auto(&bad_dims, DecodeOptions::default()),
            Err(WzError::InvalidCanvasDimensions {
                width: 0,
                height: 2
            })
        ));

        // Short payload: lenient zero-pads, strict rejects
        let mut enc_short = ZlibEncoder::new(Vec::new(), Compression::default());
        enc_short.write_all(&bgra[..8]).unwrap();
        let short_zlib = enc_short.finish().unwrap();
        let short_canvas = CanvasProperty {
            width: 2,
            height: 2,
            format: WzPngFormat::Bgra8888,
            scale: 0,
            properties: vec![],
            png_data: short_zlib.into(),
        };
        assert_eq!(
            decode_canvas_auto(&short_canvas, DecodeOptions::default())
                .unwrap()
                .len(),
            16
        );
        assert!(matches!(
            decode_canvas_auto(&short_canvas, DecodeOptions::strict()),
            Err(WzError::InsufficientPixelData {
                expected: 16,
                actual: 8
            })
        ));
    }

    #[test]
    fn test_decode_canvas_rejects_out_of_range_scale() {
        let raw = vec![0xFFu8; 4];
        assert!(decode_canvas_pixels(&raw, 4, 4, 32, WzPngFormat::Bgra8888).is_err());
        assert!(decode_canvas_pixels(&raw, 4, 4, 255, WzPngFormat::Bgra8888).is_err());

        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&raw).unwrap();
        let plain_zlib = encoder.finish().unwrap();
        for bad_scale in [32u8, 64, 255] {
            let canvas = CanvasProperty {
                width: 4,
                height: 4,
                format: WzPngFormat::Bgra8888,
                scale: bad_scale,
                properties: vec![],
                png_data: plain_zlib.clone().into(),
            };
            assert!(decode_canvas_auto(&canvas, DecodeOptions::default()).is_err());
        }
    }

    #[test]
    fn test_decode_canvas_auto_custom_user_key_and_standard_fallback() {
        let bgra: Vec<u8> = [10u8, 20, 30, 255].repeat(4);
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&bgra).unwrap();
        let plain_zlib = encoder.finish().unwrap();

        let custom_uk = [0x3Cu8; 128];
        let mut custom_key = WzKey::with_user_key(WZ_MSEAIV, custom_uk);
        let k = custom_key.get_slice(0, plain_zlib.len());
        let mut custom_chunked = (plain_zlib.len() as i32).to_le_bytes().to_vec();
        custom_chunked.extend(plain_zlib.iter().zip(k.iter()).map(|(&a, &b)| a ^ b));

        let custom_canvas = CanvasProperty {
            width: 2,
            height: 2,
            format: WzPngFormat::Bgra8888,
            scale: 0,
            properties: vec![],
            png_data: custom_chunked.into(),
        };
        let decoded = decode_canvas_auto(
            &custom_canvas,
            DecodeOptions::strict().with_user_key(custom_uk),
        )
        .unwrap();
        assert_eq!(&decoded[..4], &[30, 20, 10, 255]);

        let mut gms_key = WzKey::new(WZ_GMSIV);
        let gk = gms_key.get_slice(0, plain_zlib.len());
        let mut gms_chunked = (plain_zlib.len() as i32).to_le_bytes().to_vec();
        gms_chunked.extend(plain_zlib.iter().zip(gk.iter()).map(|(&a, &b)| a ^ b));
        let gms_canvas = CanvasProperty {
            width: 2,
            height: 2,
            format: WzPngFormat::Bgra8888,
            scale: 0,
            properties: vec![],
            png_data: gms_chunked.into(),
        };
        let fallback = decode_canvas_auto(
            &gms_canvas,
            DecodeOptions::with_iv(WZ_GMSIV)
                .with_strict(true)
                .with_user_key(custom_uk),
        )
        .unwrap();
        assert_eq!(fallback, decoded);
    }
}
