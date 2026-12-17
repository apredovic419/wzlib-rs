//! Canvas decoding, PNG encoding/decoding, and cached `_outlink` shard resolution.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use pyo3::exceptions::{PyIOError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;

use wzlib_rs::wz::properties::{CanvasProperty, WzProperty};
use wzlib_rs::wz::types::{WzMapleVersion, WzPngFormat};
use wzlib_rs::{compress_png_data, decode_canvas_auto, encode_pixels, DecodeOptions, WzArchive};

use crate::props::{path_parts, prop_type_name};

// ── PNG encode / decode ──────────────────────────────────────────────

pub fn rgba_to_png_bytes(rgba: &[u8], width: u32, height: u32) -> PyResult<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| PyValueError::new_err("Canvas dimensions overflow"))?;
    if rgba.len() < expected {
        return Err(PyValueError::new_err(format!(
            "RGBA buffer too short: expected {} bytes for {}x{}, got {}",
            expected,
            width,
            height,
            rgba.len()
        )));
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| PyRuntimeError::new_err(format!("PNG encode header failed: {}", e)))?;
        writer
            .write_image_data(&rgba[..expected])
            .map_err(|e| PyRuntimeError::new_err(format!("PNG encode data failed: {}", e)))?;
    }
    Ok(out)
}

pub fn png_bytes_to_rgba(png_bytes: &[u8]) -> PyResult<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|e| PyValueError::new_err(format!("PNG decode failed: {}", e)))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|e| PyValueError::new_err(format!("PNG decode frame failed: {}", e)))?;
    let w = frame.width;
    let h = frame.height;
    let raw = &buf[..frame.buffer_size()];

    let rgba = match frame.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut v = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for px in raw.chunks_exact(3) {
                v.extend_from_slice(px);
                v.push(255);
            }
            v
        }
        png::ColorType::GrayscaleAlpha => {
            let mut v = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for px in raw.chunks_exact(2) {
                v.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            v
        }
        png::ColorType::Grayscale => {
            let mut v = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for &g in raw {
                v.extend_from_slice(&[g, g, g, 255]);
            }
            v
        }
        other => {
            return Err(PyValueError::new_err(format!(
                "Unsupported PNG color type after expansion: {:?}",
                other
            )));
        }
    };

    Ok((w, h, rgba))
}

pub fn encode_canvas_bytes(
    rgba: &[u8],
    width: u32,
    height: u32,
    format: WzPngFormat,
) -> PyResult<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(PyValueError::new_err(
            "Canvas width and height must be positive",
        ));
    }
    let encoded = encode_pixels(rgba, width, height, format)
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    compress_png_data(&encoded).map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

// ── Canvas decoding & cached _outlink shard resolution ───────────────

struct CachedShard {
    len: u64,
    modified: Option<SystemTime>,
    archive: WzArchive<BufReader<File>>,
}

static SHARD_CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<CachedShard>>>>> = OnceLock::new();

fn shard_cache() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<CachedShard>>>> {
    SHARD_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn open_shard_archive(shard_path: &Path, iv_hint: [u8; 4]) -> PyResult<WzArchive<BufReader<File>>> {
    let candidates = [
        (WzMapleVersion::Bms, iv_hint),
        (WzMapleVersion::Gms, WzMapleVersion::Gms.iv()),
        (WzMapleVersion::Ems, WzMapleVersion::Ems.iv()),
        (WzMapleVersion::Bms, WzMapleVersion::Bms.iv()),
    ];
    let mut last_err = None;
    let mut tried = Vec::with_capacity(candidates.len());
    for (mv, iv) in candidates {
        if tried.contains(&iv) {
            continue;
        }
        tried.push(iv);
        let file = File::open(shard_path).map_err(|e| PyIOError::new_err(e.to_string()))?;
        match WzArchive::open_with_iv(BufReader::new(file), mv, iv, None) {
            Ok(archive) => return Ok(archive),
            Err(e) => last_err = Some(e),
        }
    }
    Err(PyRuntimeError::new_err(format!(
        "Failed to open canvas shard '{}': {}",
        shard_path.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".into())
    )))
}

fn get_or_open_shard(shard_path: &Path, iv_hint: [u8; 4]) -> PyResult<Arc<Mutex<CachedShard>>> {
    let meta = std::fs::metadata(shard_path).map_err(|e| PyIOError::new_err(e.to_string()))?;
    let len = meta.len();
    let modified = meta.modified().ok();

    let cache = shard_cache()
        .lock()
        .map_err(|_| PyRuntimeError::new_err("internal shard cache lock poisoned"))?;
    if let Some(existing) = cache.get(shard_path) {
        if let Ok(guard) = existing.lock() {
            if guard.len == len && guard.modified == modified {
                return Ok(Arc::clone(existing));
            }
        }
    }

    // Open outside global cache lock so other threads are not blocked on I/O.
    drop(cache);
    let archive = open_shard_archive(shard_path, iv_hint)?;
    let entry = Arc::new(Mutex::new(CachedShard {
        len,
        modified,
        archive,
    }));

    let mut cache = shard_cache()
        .lock()
        .map_err(|_| PyRuntimeError::new_err("internal shard cache lock poisoned"))?;
    cache.insert(shard_path.to_path_buf(), Arc::clone(&entry));
    Ok(entry)
}

fn parse_outlink_parts(outlink: &str) -> PyResult<(&str, &str)> {
    let (_, after_canvas) = outlink.split_once("/_Canvas/").ok_or_else(|| {
        PyRuntimeError::new_err(format!(
            "_outlink '{}' is not a /_Canvas/ reference",
            outlink
        ))
    })?;
    let mut img_end = None;
    let mut offset = 0usize;
    for seg in after_canvas.split('/') {
        let next = offset + seg.len();
        if seg.ends_with(".img") {
            img_end = Some(next);
        }
        offset = next + 1;
    }
    let split_at = img_end.ok_or_else(|| {
        PyRuntimeError::new_err(format!(
            "_outlink '{}' does not contain an .img segment",
            outlink
        ))
    })?;
    let img_name = &after_canvas[..split_at];
    let inner_path = after_canvas[split_at..].trim_start_matches('/');
    if inner_path.is_empty() {
        return Err(PyRuntimeError::new_err(format!(
            "_outlink '{}' is missing an inner property path",
            outlink
        )));
    }
    Ok((img_name, inner_path))
}

pub fn resolve_canvas_outlink(
    outlink: &str,
    wz_file_path: &Path,
    iv: [u8; 4],
    strict: bool,
) -> PyResult<(Vec<u8>, u32, u32)> {
    let (img_name, inner_path) = parse_outlink_parts(outlink)?;
    let inner_parts = path_parts(inner_path);

    let canvas_dir = wz_file_path
        .parent()
        .ok_or_else(|| PyRuntimeError::new_err("Cannot determine parent dir of WZ file"))?
        .join("_Canvas");

    for i in 0..=99u32 {
        let shard_path = canvas_dir.join(format!("_Canvas_{:03}.wz", i));
        if !shard_path.exists() {
            break;
        }

        let shard_arc = match get_or_open_shard(&shard_path, iv) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let mut shard = shard_arc
            .lock()
            .map_err(|_| PyRuntimeError::new_err("internal shard lock poisoned"))?;
        if shard.archive.find_image(img_name).is_none() {
            continue;
        }

        let (prop_opt, detected_iv) = shard
            .archive
            .parse_image_path(img_name, &inner_parts)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let prop = prop_opt.ok_or_else(|| {
            PyRuntimeError::new_err(format!(
                "Path '{}' not found in outlink canvas '{}'",
                inner_path, img_name
            ))
        })?;

        return match prop {
            WzProperty::Canvas(c) => {
                let opts = DecodeOptions::with_iv(detected_iv).with_strict(strict);
                let rgba = decode_canvas_auto(&c, opts)
                    .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
                Ok((rgba, c.width as u32, c.height as u32))
            }
            other => Err(PyValueError::new_err(format!(
                "Outlink target '{}' in '{}' is {}, not Canvas",
                inner_path,
                img_name,
                prop_type_name(&other)
            ))),
        };
    }

    Err(PyRuntimeError::new_err(format!(
        "Could not find '{}' in canvas shards under '{}'",
        img_name,
        canvas_dir.display()
    )))
}

pub fn decode_canvas_property(
    canvas: &CanvasProperty,
    iv: [u8; 4],
    file_path: Option<&Path>,
    strict: bool,
) -> PyResult<(Vec<u8>, u32, u32)> {
    if let Some(outlink) = canvas
        .properties
        .iter()
        .find(|(n, _)| n == "_outlink")
        .and_then(|(_, p)| p.as_str())
    {
        if outlink.contains("/_Canvas/") {
            if let Some(fp) = file_path {
                return resolve_canvas_outlink(outlink, fp, iv, strict);
            }
        }
    }

    let opts = DecodeOptions::with_iv(iv).with_strict(strict);
    let rgba =
        decode_canvas_auto(canvas, opts).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    Ok((rgba, canvas.width as u32, canvas.height as u32))
}
