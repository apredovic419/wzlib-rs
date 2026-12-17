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
    if i32::try_from(width).is_err() || i32::try_from(height).is_err() {
        return Err(PyValueError::new_err(format!(
            "Canvas dimensions {}x{} exceed i32::MAX",
            width, height
        )));
    }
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
    let encoded = encode_pixels(rgba, width, height, format)
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    compress_png_data(&encoded).map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

// ── Canvas decoding & cached _outlink shard resolution ───────────────

// Bound open file descriptors well below macOS's default ulimit -n (256).
const MAX_CACHED_SHARDS: usize = 32;
// Path-only index (no file descriptors) to avoid linear shard rescans when >MAX_CACHED_SHARDS.
const MAX_IMAGE_SHARD_HINTS: usize = 65_536;

struct CachedShard {
    len: u64,
    modified: Option<SystemTime>,
    archive: WzArchive<BufReader<File>>,
}

struct ShardCacheEntry {
    shard: Arc<Mutex<CachedShard>>,
    last_used: u64,
}

struct ShardCacheState {
    clock: u64,
    entries: HashMap<PathBuf, ShardCacheEntry>,
    image_hints: HashMap<PathBuf, HashMap<String, PathBuf>>,
    hint_count: usize,
}

impl ShardCacheState {
    fn new() -> Self {
        Self {
            clock: 0,
            entries: HashMap::new(),
            image_hints: HashMap::new(),
            hint_count: 0,
        }
    }

    fn get_hint(&self, canvas_dir: &Path, img_name: &str) -> Option<PathBuf> {
        self.image_hints
            .get(canvas_dir)
            .and_then(|dir_map| dir_map.get(img_name))
            .cloned()
    }

    fn record_hint(&mut self, canvas_dir: &Path, img_name: &str, shard_path: &Path) {
        if self.hint_count >= MAX_IMAGE_SHARD_HINTS {
            self.image_hints.clear();
            self.hint_count = 0;
        }
        let dir_map = self
            .image_hints
            .entry(canvas_dir.to_path_buf())
            .or_default();
        if dir_map
            .insert(img_name.to_string(), shard_path.to_path_buf())
            .is_none()
        {
            self.hint_count += 1;
        }
    }

    fn index_shard_images(&mut self, canvas_dir: &Path, shard_path: &Path, images: Vec<String>) {
        if self.hint_count.saturating_add(images.len()) > MAX_IMAGE_SHARD_HINTS {
            self.image_hints.clear();
            self.hint_count = 0;
        }
        if images.len() > MAX_IMAGE_SHARD_HINTS {
            return;
        }
        let dir_map = self
            .image_hints
            .entry(canvas_dir.to_path_buf())
            .or_default();
        for img in images {
            if dir_map.insert(img, shard_path.to_path_buf()).is_none() {
                self.hint_count += 1;
            }
        }
    }

    fn remove_hint(&mut self, canvas_dir: &Path, img_name: &str) {
        if let Some(dir_map) = self.image_hints.get_mut(canvas_dir) {
            if dir_map.remove(img_name).is_some() {
                self.hint_count = self.hint_count.saturating_sub(1);
            }
        }
    }

    fn get_if_fresh(
        &mut self,
        path: &Path,
        len: u64,
        modified: Option<SystemTime>,
    ) -> Option<Arc<Mutex<CachedShard>>> {
        let entry = self.entries.get_mut(path)?;
        let fresh = entry
            .shard
            .lock()
            .map(|g| g.len == len && g.modified == modified)
            .unwrap_or(false);
        if fresh {
            self.clock = self.clock.wrapping_add(1);
            entry.last_used = self.clock;
            Some(Arc::clone(&entry.shard))
        } else {
            self.entries.remove(path);
            None
        }
    }

    fn insert(&mut self, path: PathBuf, shard: Arc<Mutex<CachedShard>>) {
        if !self.entries.contains_key(&path) && self.entries.len() >= MAX_CACHED_SHARDS {
            if let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&evict_key);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        let ts = self.clock;
        self.entries.insert(
            path,
            ShardCacheEntry {
                shard,
                last_used: ts,
            },
        );
    }
}

static SHARD_CACHE: OnceLock<Mutex<ShardCacheState>> = OnceLock::new();

fn shard_cache() -> &'static Mutex<ShardCacheState> {
    SHARD_CACHE.get_or_init(|| Mutex::new(ShardCacheState::new()))
}

enum ShardOpenError {
    Io(std::io::Error),
    Parse(String),
}

fn open_shard_archive(
    shard_path: &Path,
    iv_hint: [u8; 4],
) -> Result<WzArchive<BufReader<File>>, ShardOpenError> {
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
        let file = File::open(shard_path).map_err(ShardOpenError::Io)?;
        match WzArchive::open_with_iv(BufReader::new(file), mv, iv, None) {
            Ok(archive) => return Ok(archive),
            Err(wzlib_rs::wz::error::WzError::Io(e))
                if e.kind() != std::io::ErrorKind::UnexpectedEof =>
            {
                return Err(ShardOpenError::Io(e))
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(ShardOpenError::Parse(format!(
        "Failed to open canvas shard '{}': {}",
        shard_path.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".into())
    )))
}

fn get_or_open_shard(
    shard_path: &Path,
    len: u64,
    modified: Option<SystemTime>,
    iv_hint: [u8; 4],
) -> Result<Arc<Mutex<CachedShard>>, ShardOpenError> {
    {
        let mut cache = shard_cache()
            .lock()
            .map_err(|_| ShardOpenError::Parse("internal shard cache lock poisoned".into()))?;
        if let Some(existing) = cache.get_if_fresh(shard_path, len, modified) {
            return Ok(existing);
        }
    }

    // Open outside global cache lock so other threads are not blocked on I/O.
    let archive = open_shard_archive(shard_path, iv_hint)?;
    let images = archive.list_images();
    let entry = Arc::new(Mutex::new(CachedShard {
        len,
        modified,
        archive,
    }));

    let mut cache = shard_cache()
        .lock()
        .map_err(|_| ShardOpenError::Parse("internal shard cache lock poisoned".into()))?;
    if let Some(canvas_dir) = shard_path.parent() {
        cache.index_shard_images(canvas_dir, shard_path, images);
    }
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

enum ShardProbe {
    Found((Vec<u8>, u32, u32)),
    MissingImage,
    NotFound,
    ParseError(String),
}

fn probe_shard(
    shard_path: &Path,
    img_name: &str,
    inner_path: &str,
    inner_parts: &[&str],
    iv: [u8; 4],
    strict: bool,
) -> PyResult<ShardProbe> {
    let meta = match std::fs::metadata(shard_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ShardProbe::NotFound),
        Err(e) => {
            return Err(PyIOError::new_err(format!(
                "{}: {}",
                shard_path.display(),
                e
            )))
        }
    };

    let shard_arc = match get_or_open_shard(shard_path, meta.len(), meta.modified().ok(), iv) {
        Ok(s) => s,
        Err(ShardOpenError::Io(e)) => {
            return Err(PyIOError::new_err(format!(
                "{}: {}",
                shard_path.display(),
                e
            )))
        }
        Err(ShardOpenError::Parse(msg)) => return Ok(ShardProbe::ParseError(msg)),
    };

    let mut shard = shard_arc
        .lock()
        .map_err(|_| PyRuntimeError::new_err("internal shard lock poisoned"))?;
    if shard.archive.find_image(img_name).is_none() {
        return Ok(ShardProbe::MissingImage);
    }

    let (prop_opt, detected_iv) = shard
        .archive
        .parse_image_path(img_name, inner_parts)
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    let prop = prop_opt.ok_or_else(|| {
        PyRuntimeError::new_err(format!(
            "Path '{}' not found in outlink canvas '{}'",
            inner_path, img_name
        ))
    })?;

    match prop {
        WzProperty::Canvas(c) => {
            let opts = DecodeOptions::with_iv(detected_iv).with_strict(strict);
            let rgba =
                decode_canvas_auto(&c, opts).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
            Ok(ShardProbe::Found((rgba, c.width as u32, c.height as u32)))
        }
        other => Err(PyValueError::new_err(format!(
            "Outlink target '{}' in '{}' is {}, not Canvas",
            inner_path,
            img_name,
            prop_type_name(&other)
        ))),
    }
}

pub fn resolve_canvas_outlink(
    outlink: &str,
    wz_file_path: &Path,
    iv: [u8; 4],
    strict: bool,
) -> PyResult<(Vec<u8>, u32, u32)> {
    let (img_name, inner_path) = parse_outlink_parts(outlink)?;
    let img_name = img_name.trim_matches('/');
    let inner_parts = path_parts(inner_path);

    let canvas_dir = wz_file_path
        .parent()
        .ok_or_else(|| PyRuntimeError::new_err("Cannot determine parent dir of WZ file"))?
        .join("_Canvas");

    let mut last_parse_err: Option<String> = None;
    let mut skip_shard: Option<PathBuf> = None;

    let hint_path = shard_cache()
        .lock()
        .ok()
        .and_then(|c| c.get_hint(&canvas_dir, img_name));
    if let Some(hint) = hint_path {
        match probe_shard(&hint, img_name, inner_path, &inner_parts, iv, strict)? {
            ShardProbe::Found(decoded) => return Ok(decoded),
            ShardProbe::NotFound => {
                if let Ok(mut c) = shard_cache().lock() {
                    c.remove_hint(&canvas_dir, img_name);
                }
            }
            ShardProbe::MissingImage => {
                if let Ok(mut c) = shard_cache().lock() {
                    c.remove_hint(&canvas_dir, img_name);
                }
                skip_shard = Some(hint);
            }
            ShardProbe::ParseError(msg) => {
                if let Ok(mut c) = shard_cache().lock() {
                    c.remove_hint(&canvas_dir, img_name);
                }
                last_parse_err = Some(msg);
                skip_shard = Some(hint);
            }
        }
    }

    for i in 0..1000u32 {
        let shard_path = canvas_dir.join(format!("_Canvas_{:03}.wz", i));
        if skip_shard.as_deref() == Some(shard_path.as_path()) {
            continue;
        }
        match probe_shard(&shard_path, img_name, inner_path, &inner_parts, iv, strict)? {
            ShardProbe::Found(decoded) => {
                if let Ok(mut c) = shard_cache().lock() {
                    c.record_hint(&canvas_dir, img_name, &shard_path);
                }
                return Ok(decoded);
            }
            ShardProbe::MissingImage => continue,
            ShardProbe::NotFound => break,
            ShardProbe::ParseError(msg) => {
                last_parse_err = Some(msg);
                continue;
            }
        }
    }

    match last_parse_err {
        Some(err) => Err(PyRuntimeError::new_err(format!(
            "Could not find '{}' in canvas shards under '{}' (last shard error: {})",
            img_name,
            canvas_dir.display(),
            err
        ))),
        None => Err(PyRuntimeError::new_err(format!(
            "Could not find '{}' in canvas shards under '{}'",
            img_name,
            canvas_dir.display()
        ))),
    }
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
