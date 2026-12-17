//! Python bindings for wzlib-rs via PyO3.

mod canvas;
mod ms;
mod props;

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use pyo3::exceptions::{PyIOError, PyKeyError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes, PyList};

use wzlib_rs::crypto::{WZ_BMSCLASSIC_IV, WZ_GMSIV, WZ_MSEAIV};
use wzlib_rs::wz::directory::{compute_image_checksum, WzDirectoryEntry, WzImageEntry};
use wzlib_rs::wz::error::WzError;
use wzlib_rs::wz::file::{compute_version_hash, detect_file_type, WzFileType};
use wzlib_rs::wz::list_file::parse_list_file;
use wzlib_rs::wz::properties::{BlobData, WzProperty};
use wzlib_rs::wz::types::{WzDirectoryType, WzMapleVersion, WzPngFormat};
use wzlib_rs::{
    detect_image_iv as rs_detect_image_iv, parse_img_lazy,
    parse_img_path_lazy as rs_parse_img_path_lazy, parse_img_root_keys as rs_parse_img_root_keys,
    parse_wz_image_path, parse_wz_image_root_keys, resolve_uol_with_path, save_hotfix_data_wz,
    WzArchive, WzBinaryReader, WzFile, WzHeader,
};

use crate::canvas::{
    decode_canvas_property, encode_canvas_bytes, png_bytes_to_rgba, rgba_to_png_bytes,
};
use crate::ms::{build_ms_file, parse_ms_file, PyMsFile};
use crate::props::{
    extract_convex_points, extract_vector_xy, get_prop_hinted, get_prop_hinted_mut, json_string,
    make_canvas_from_png, make_canvas_property, make_raw_data_property, make_sound_property,
    make_video_property, path_parts, prop_to_json, prop_to_json_b64, prop_to_tree, prop_type_name,
    py_value_to_property, py_value_to_typed_property, resolve_path_with_hints,
    set_property_at_path, upsert_child, validate_child_for_parent,
};

// ── Version & IV helpers ─────────────────────────────────────────────

pub(crate) fn version_to_maple(version: &str) -> PyResult<WzMapleVersion> {
    match version.to_lowercase().as_str() {
        "gms" => Ok(WzMapleVersion::Gms),
        "ems" | "msea" => Ok(WzMapleVersion::Ems),
        "bms" | "classic" => Ok(WzMapleVersion::Bms),
        other => Err(PyValueError::new_err(format!(
            "Unknown version '{}'. Use 'gms', 'ems'/'msea', or 'bms'/'classic'.",
            other
        ))),
    }
}

pub(crate) fn version_to_iv(version: &str) -> PyResult<[u8; 4]> {
    Ok(version_to_maple(version)?.iv())
}

pub(crate) fn version_to_iv_hint(version: &str) -> PyResult<Option<[u8; 4]>> {
    if version.eq_ignore_ascii_case("auto") {
        Ok(None)
    } else {
        Ok(Some(version_to_maple(version)?.iv()))
    }
}

pub(crate) fn iv_to_version_name(iv: [u8; 4]) -> &'static str {
    if iv == WZ_GMSIV {
        "gms"
    } else if iv == WZ_MSEAIV {
        "ems"
    } else if iv == WZ_BMSCLASSIC_IV {
        "bms"
    } else {
        "custom"
    }
}

// Tie-breaking uses strict `>`, so degenerate / empty inputs deterministically
// resolve to "gms" (CANDIDATES[0]).
const CANDIDATES: [(&str, WzMapleVersion); 3] = [
    ("gms", WzMapleVersion::Gms),
    ("ems", WzMapleVersion::Ems),
    ("bms", WzMapleVersion::Bms),
];

const DETECT_EARLY_STOP_RATE: f64 = 0.95;
const DETECT_LOW_CONFIDENCE_RATE: f64 = 0.5;

fn printable_rate<'a>(names: impl Iterator<Item = &'a str>) -> f64 {
    let (mut recognized, mut total) = (0usize, 0usize);
    for name in names {
        for c in name.chars() {
            if ('\x20'..='\x7E').contains(&c) {
                recognized += 1;
            }
        }
        total += name.chars().count();
    }
    if total == 0 {
        0.0
    } else {
        recognized as f64 / total as f64
    }
}

fn open_wz_archive_auto(
    path: &str,
    patch_version: Option<i16>,
) -> PyResult<(&'static str, WzArchive<BufReader<File>>)> {
    // Validate file existence / readability upfront so missing files always raise IOError.
    let mut first_file = Some(File::open(path).map_err(|e| PyIOError::new_err(e.to_string()))?);
    let mut best: Option<(&'static str, f64, WzArchive<BufReader<File>>)> = None;

    for &(name, mv) in &CANDIDATES {
        let file = match first_file.take() {
            Some(f) => f,
            None => File::open(path).map_err(|e| PyIOError::new_err(e.to_string()))?,
        };
        let archive = match WzArchive::open(BufReader::new(file), mv, patch_version) {
            Ok(a) => a,
            Err(_) => continue,
        };
        let rate = printable_rate(
            archive
                .directory()
                .subdirectories
                .iter()
                .map(|s| s.name.as_str())
                .chain(archive.directory().images.iter().map(|i| i.name.as_str())),
        );
        if best.as_ref().is_none_or(|(_, br, _)| rate > *br) {
            best = Some((name, rate, archive));
        }
        if rate >= DETECT_EARLY_STOP_RATE {
            break;
        }
    }

    let (name, rate, archive) = best.ok_or_else(|| {
        PyRuntimeError::new_err(
            "Could not auto-detect WZ encryption variant. Try passing -V gms/ems/bms explicitly.",
        )
    })?;

    if rate < DETECT_LOW_CONFIDENCE_RATE {
        eprintln!(
            "warning: low-confidence encryption detection (rate={:.2}, picked '{}'). \
             File may use a custom IV; pass -V explicitly if results look wrong.",
            rate, name
        );
    }
    Ok((name, archive))
}

fn detect_version_from_path(path: &str) -> PyResult<&'static str> {
    let mut file = File::open(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
    let mut head = [0u8; 256];
    let n = file
        .read(&mut head)
        .map_err(|e| PyIOError::new_err(e.to_string()))?;
    let prefix = &head[..n];

    match detect_file_type(prefix) {
        WzFileType::Standard => {
            let (name, _) = open_wz_archive_auto(path, None)?;
            Ok(name)
        }
        WzFileType::HotfixDataWz => {
            if let Ok(iv) = rs_detect_image_iv(prefix, None) {
                return Ok(iv_to_version_name(iv));
            }
            let raw = std::fs::read(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
            let iv = rs_detect_image_iv(&raw, None)
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
            Ok(iv_to_version_name(iv))
        }
        WzFileType::ListFile => {
            if !prefix.is_empty() && (prefix[0] == 0x1B || prefix[0] == 0x01) {
                let raw = std::fs::read(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
                if let Ok(iv) = rs_detect_image_iv(&raw, None) {
                    return Ok(iv_to_version_name(iv));
                }
            }
            let raw = std::fs::read(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
            let mut best: Option<(&'static str, f64)> = None;
            for &(name, mv) in &CANDIDATES {
                let rate = match parse_list_file(&raw, mv) {
                    Ok(entries) => printable_rate(entries.iter().map(|s| s.as_str())),
                    Err(_) => continue,
                };
                if best.as_ref().is_none_or(|(_, br)| rate > *br) {
                    best = Some((name, rate));
                }
                if rate >= DETECT_EARLY_STOP_RATE {
                    break;
                }
            }
            let (name, rate) = best.ok_or_else(|| {
                PyRuntimeError::new_err(
                    "Could not auto-detect WZ encryption variant. Try passing -V gms/ems/bms explicitly.",
                )
            })?;
            if rate < DETECT_LOW_CONFIDENCE_RATE {
                eprintln!(
                    "warning: low-confidence encryption detection (rate={:.2}, picked '{}'). \
                     File may use a custom IV; pass -V explicitly if results look wrong.",
                    rate, name
                );
            }
            Ok(name)
        }
    }
}

fn parse_xml_mode(mode: &str) -> PyResult<wzlib_rs::XmlMode> {
    match mode.to_lowercase().as_str() {
        "server" | "metadata" | "metadataonly" => Ok(wzlib_rs::XmlMode::MetadataOnly),
        "client" | "full" | "withbinarydata" => Ok(wzlib_rs::XmlMode::WithBinaryData),
        other => Err(PyValueError::new_err(format!(
            "Unknown XML mode '{}'. Use 'server' or 'client'.",
            other
        ))),
    }
}

pub(crate) fn lock_err() -> PyErr {
    PyRuntimeError::new_err("internal lock poisoned")
}

fn map_archive_err(err: WzError) -> PyErr {
    match err {
        WzError::ImageNotFound(name) => PyKeyError::new_err(format!("Image not found: '{}'", name)),
        WzError::Io(e) => PyIOError::new_err(e.to_string()),
        other => PyRuntimeError::new_err(other.to_string()),
    }
}

fn read_img_root_keys_from_file(path: &Path, version: &str) -> PyResult<Vec<String>> {
    let iv = version_to_iv_hint(version)?.unwrap_or(WZ_GMSIV);
    let file = File::open(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = WzBinaryReader::new(BufReader::new(file), iv, WzHeader::dummy(len), 0);
    parse_wz_image_root_keys(&mut reader).map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

fn read_img_path_from_file(
    path: &Path,
    prop_path: &str,
    version: &str,
) -> PyResult<Option<WzNode>> {
    let parts = path_parts(prop_path);
    if parts.is_empty() {
        return Err(PyValueError::new_err("prop_path must not be empty"));
    }
    let iv = version_to_iv_hint(version)?.unwrap_or(WZ_GMSIV);
    let file = File::open(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = WzBinaryReader::new(BufReader::new(file), iv, WzHeader::dummy(len), 0);
    let prop_opt = parse_wz_image_path(&mut reader, &parts)
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    let detected_iv = reader.wz_key.iv();
    Ok(prop_opt.map(|prop| {
        WzNode::from_partial_prop(
            &parts,
            prop,
            detected_iv,
            Some(Arc::new(path.to_path_buf())),
        )
    }))
}

fn read_img_path_from_bytes(
    data: &[u8],
    prop_path: &str,
    version: &str,
) -> PyResult<Option<WzNode>> {
    let parts = path_parts(prop_path);
    if parts.is_empty() {
        return Err(PyValueError::new_err("prop_path must not be empty"));
    }
    let iv_hint = version_to_iv_hint(version)?;
    let (prop_opt, detected_iv) = rs_parse_img_path_lazy(Arc::<[u8]>::from(data), &parts, iv_hint)
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    Ok(prop_opt.map(|prop| WzNode::from_partial_prop(&parts, prop, detected_iv, None)))
}

// ── Build-from-scratch helpers ───────────────────────────────────────

fn insert_image_path(tree: &mut WzDirectoryEntry, parts: &[&str], bytes: Vec<u8>) -> PyResult<()> {
    let (leaf, dirs) = parts
        .split_last()
        .ok_or_else(|| PyValueError::new_err("Empty image path"))?;
    let mut cur = tree;
    for d in dirs {
        let idx = match cur.subdirectories.iter().position(|s| s.name == *d) {
            Some(i) => i,
            None => {
                cur.subdirectories.push(WzDirectoryEntry::new(
                    d.to_string(),
                    WzDirectoryType::Directory as u8,
                ));
                cur.subdirectories.len() - 1
            }
        };
        cur = &mut cur.subdirectories[idx];
    }
    if cur.images.iter().any(|i| i.name == *leaf) {
        return Err(PyValueError::new_err(format!(
            "Duplicate image path in build entries: '{}'",
            parts.join("/")
        )));
    }
    cur.images.push(WzImageEntry {
        name: leaf.to_string(),
        size: bytes.len() as i32,
        checksum: compute_image_checksum(&bytes),
        offset: 0,
        properties: None,
        raw_data: Some(bytes),
        iv: None,
    });
    Ok(())
}

// Order must match `attach_image_data` / `save_with_image_data` (images first, then subdirs).
fn drain_image_data(tree: &mut WzDirectoryEntry, out: &mut Vec<Vec<u8>>) {
    for img in tree.images.iter_mut() {
        out.push(img.raw_data.take().unwrap_or_default());
    }
    for sub in tree.subdirectories.iter_mut() {
        drain_image_data(sub, out);
    }
}

fn build_wz_bytes(
    entries: Vec<(String, Vec<u8>)>,
    version: &str,
    patch_version: i16,
    is_64bit: bool,
) -> PyResult<Vec<u8>> {
    let maple = version_to_maple(version)?;
    if entries.is_empty() {
        return Err(PyValueError::new_err(
            "Cannot build WZ file with zero images",
        ));
    }

    let mut root = WzDirectoryEntry::new(String::new(), WzDirectoryType::Directory as u8);
    for (path, bytes) in entries {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return Err(PyValueError::new_err(format!(
                "Invalid empty path: '{}'",
                path
            )));
        }
        insert_image_path(&mut root, &parts, bytes)?;
    }

    let mut owned_blobs: Vec<Vec<u8>> = Vec::new();
    drain_image_data(&mut root, &mut owned_blobs);
    let blob_refs: Vec<&[u8]> = owned_blobs.iter().map(|v| v.as_slice()).collect();

    let mut wz_file = WzFile {
        header: WzHeader {
            ident: "PKG1".into(),
            file_size: 0,
            data_start: 60,
            copyright: "Package file v1.0 Copyright 2002 Wizet, ZMS".into(),
        },
        version: patch_version,
        version_hash: compute_version_hash(patch_version),
        maple_version: maple,
        iv: maple.iv(),
        user_key: None,
        is_64bit,
        directory: root,
    };

    wz_file
        .save_with_image_data(&blob_refs)
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

// ── WzNode ───────────────────────────────────────────────────────────

#[pyclass(name = "WzNode", module = "wzlib")]
pub struct WzNode {
    pub(crate) root: Arc<RwLock<Vec<(String, WzProperty)>>>,
    pub(crate) path: Vec<String>,
    pub(crate) index_hint: Vec<usize>,
    pub(crate) path_prefix: Vec<String>,
    pub(crate) iv: [u8; 4],
    pub(crate) file_path: Option<Arc<PathBuf>>,
}

impl WzNode {
    pub(crate) fn from_partial_prop(
        parts: &[&str],
        prop: WzProperty,
        iv: [u8; 4],
        file_path: Option<Arc<PathBuf>>,
    ) -> Self {
        let (&leaf, prefix) = parts
            .split_last()
            .expect("partial property path must be non-empty");
        Self {
            root: Arc::new(RwLock::new(vec![(leaf.to_string(), prop)])),
            path: vec![leaf.to_string()],
            index_hint: vec![0],
            path_prefix: prefix.iter().map(|s| (*s).to_string()).collect(),
            iv,
            file_path,
        }
    }

    fn child_handle(&self, name: &str, idx: usize) -> WzNode {
        let mut new_path = self.path.clone();
        new_path.push(name.to_string());
        let mut new_hint = self.index_hint.clone();
        new_hint.push(idx);
        WzNode {
            root: Arc::clone(&self.root),
            path: new_path,
            index_hint: new_hint,
            path_prefix: self.path_prefix.clone(),
            iv: self.iv,
            file_path: self.file_path.clone(),
        }
    }

    fn insert_child_prop(&self, name: &str, prop: WzProperty) -> PyResult<WzNode> {
        let mut root = self.root.write().map_err(|_| lock_err())?;
        let node = get_prop_hinted_mut(&mut root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        validate_child_for_parent(node, &prop)?;
        let type_name = prop_type_name(node);
        let children = node.children_mut().ok_or_else(|| {
            PyValueError::new_err(format!(
                "'{}' is a leaf node ({}), cannot add children",
                self.full_path(),
                type_name
            ))
        })?;
        let idx = upsert_child(children, name, prop);
        Ok(self.child_handle(name, idx))
    }

    fn full_path(&self) -> String {
        if self.path_prefix.is_empty() {
            self.path.join("/")
        } else {
            let mut joined = String::new();
            for (i, seg) in self.path_prefix.iter().chain(self.path.iter()).enumerate() {
                if i > 0 {
                    joined.push('/');
                }
                joined.push_str(seg);
            }
            joined
        }
    }

    fn decode_canvas_internal(&self, strict: bool) -> PyResult<(Vec<u8>, u32, u32)> {
        let canvas_snapshot = {
            let root = self.root.read().map_err(|_| lock_err())?;
            let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
                .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
            match prop {
                WzProperty::Canvas(c) => (**c).clone(),
                other => {
                    return Err(PyValueError::new_err(format!(
                        "Node '{}' is {}, not Canvas",
                        self.full_path(),
                        prop_type_name(other)
                    )))
                }
            }
        }; // drop read lock before decompressing / resolving outlink shards

        decode_canvas_property(
            &canvas_snapshot,
            self.iv,
            self.file_path.as_deref().map(PathBuf::as_path),
            strict,
        )
    }
}

#[pymethods]
impl WzNode {
    /// The property type name: "Int", "String", "Canvas", "SubProperty", etc.
    fn node_type(&self) -> PyResult<&'static str> {
        let root = self.root.read().map_err(|_| lock_err())?;
        get_prop_hinted(&root, &self.path, &self.index_hint)
            .map(prop_type_name)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))
    }

    /// Return the integer value (Short/Int/Long), or None if not an integer type.
    fn as_int(&self) -> PyResult<Option<i64>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        Ok(get_prop_hinted(&root, &self.path, &self.index_hint).and_then(WzProperty::as_int))
    }

    /// Coerce numeric or plain-decimal string properties to an integer, or None.
    fn as_int_coerced(&self) -> PyResult<Option<i64>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        Ok(get_prop_hinted(&root, &self.path, &self.index_hint)
            .and_then(WzProperty::as_int_coerced))
    }

    /// Return the float value (Float/Double), or None if not a float type.
    fn as_float(&self) -> PyResult<Option<f64>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        Ok(get_prop_hinted(&root, &self.path, &self.index_hint).and_then(WzProperty::as_float))
    }

    /// Return the string value (String/UOL), or None if not a string type.
    fn as_str(&self) -> PyResult<Option<String>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        Ok(get_prop_hinted(&root, &self.path, &self.index_hint)
            .and_then(|p| p.as_str().map(str::to_string)))
    }

    /// Return (x, y) for a Vector node, or None if not a Vector.
    fn as_vec(&self) -> PyResult<Option<(i32, i32)>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        Ok(get_prop_hinted(&root, &self.path, &self.index_hint).and_then(WzProperty::as_vector))
    }

    /// Names of direct child nodes. Returns [] for leaf nodes.
    fn children(&self) -> PyResult<Vec<String>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        Ok(prop
            .children()
            .map(|c| c.iter().map(|(n, _)| n.clone()).collect())
            .unwrap_or_default())
    }

    /// Alias for `children()`.
    fn keys(&self) -> PyResult<Vec<String>> {
        self.children()
    }

    /// Return `[(name, WzNode), ...]` for all direct children in a single read lock.
    fn items(&self) -> PyResult<Vec<(String, WzNode)>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        Ok(prop
            .children()
            .map(|c| {
                c.iter()
                    .enumerate()
                    .map(|(i, (n, _))| (n.clone(), self.child_handle(n, i)))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Return `[WzNode, ...]` for all direct children in a single read lock.
    fn values(&self) -> PyResult<Vec<WzNode>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        Ok(prop
            .children()
            .map(|c| {
                c.iter()
                    .enumerate()
                    .map(|(i, (n, _))| self.child_handle(n, i))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Get a child node by name. Returns None if not found.
    fn get(&self, name: &str) -> PyResult<Option<WzNode>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = match get_prop_hinted(&root, &self.path, &self.index_hint) {
            Some(p) => p,
            None => return Ok(None),
        };
        let Some(children) = prop.children() else {
            return Ok(None);
        };
        let Some(idx) = children.iter().position(|(n, _)| n == name) else {
            return Ok(None);
        };
        Ok(Some(self.child_handle(name, idx)))
    }

    /// Follow UOL links starting from this node (up to 32 hops). Returns None if broken or cyclic.
    fn resolve_uol(&self) -> PyResult<Option<WzNode>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let refs: Vec<&str> = self.path.iter().map(String::as_str).collect();
        let Some((resolved_path, _)) = resolve_uol_with_path(&root, &refs) else {
            return Ok(None);
        };
        let resolved_refs: Vec<&str> = resolved_path.iter().map(String::as_str).collect();
        let hints = resolve_path_with_hints(&root, &resolved_refs).unwrap_or_default();
        Ok(Some(WzNode {
            root: Arc::clone(&self.root),
            path: resolved_path,
            index_hint: hints,
            path_prefix: self.path_prefix.clone(),
            iv: self.iv,
            file_path: self.file_path.clone(),
        }))
    }

    /// Set the scalar value of this node (int, float, str, or (x, y) / {'x', 'y'} for Vector).
    fn set(&self, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let mut root = self.root.write().map_err(|_| lock_err())?;
        let prop = get_prop_hinted_mut(&mut root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;

        if matches!(prop, WzProperty::Vector { .. }) {
            let (x, y) = extract_vector_xy(value)?;
            *prop = WzProperty::Vector { x, y };
            return Ok(());
        }

        if let Ok(v) = value.extract::<i64>() {
            *prop = match prop {
                WzProperty::Short(_) => {
                    let s = i16::try_from(v).map_err(|_| {
                        PyValueError::new_err(format!(
                            "value {} out of range for Short (-32768..=32767)",
                            v
                        ))
                    })?;
                    WzProperty::Short(s)
                }
                WzProperty::Long(_) => WzProperty::Long(v),
                _ => {
                    let i = i32::try_from(v).map_err(|_| {
                        PyValueError::new_err(format!(
                            "value {} out of range for Int (-2147483648..=2147483647)",
                            v
                        ))
                    })?;
                    WzProperty::Int(i)
                }
            };
        } else if let Ok(v) = value.extract::<f64>() {
            *prop = match prop {
                WzProperty::Double(_) => WzProperty::Double(v),
                _ => WzProperty::Float(v as f32),
            };
        } else if let Ok(v) = value.extract::<String>() {
            *prop = match prop {
                WzProperty::Uol(_) => WzProperty::Uol(v),
                _ => WzProperty::String(v),
            };
        } else if let Ok((x, y)) = value.extract::<(i32, i32)>() {
            *prop = WzProperty::Vector { x, y };
        } else {
            return Err(PyValueError::new_err(
                "value must be int, float, str, or (x, y) tuple",
            ));
        }
        Ok(())
    }

    /// Add or replace a child node. The parent must be a container (SubProperty, Canvas, etc.).
    fn add(&self, name: &str, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let new_prop = py_value_to_property(value)?;
        self.insert_child_prop(name, new_prop)?;
        Ok(())
    }

    /// Add or replace a child node with an explicit WZ type (all 16 types supported).
    #[pyo3(signature = (name, type_hint, value = None))]
    fn add_typed(
        &self,
        name: &str,
        type_hint: &str,
        value: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let new_prop = py_value_to_typed_property(type_hint, value)?;
        self.insert_child_prop(name, new_prop)?;
        Ok(())
    }

    /// Create or replace a property at a relative slash-separated path and return its WzNode.
    #[pyo3(signature = (path, value = None, type_hint = None, create_parents = false))]
    fn set_property(
        &self,
        path: &str,
        value: Option<&Bound<'_, PyAny>>,
        type_hint: Option<&str>,
        create_parents: bool,
    ) -> PyResult<WzNode> {
        let parts = path_parts(path);
        if parts.is_empty() {
            return Err(PyValueError::new_err("Property path must not be empty"));
        }
        let new_prop = match type_hint {
            Some(hint) => py_value_to_typed_property(hint, value)?,
            None => match value {
                Some(v) => py_value_to_property(v)?,
                None => WzProperty::Null,
            },
        };
        let mut root = self.root.write().map_err(|_| lock_err())?;
        let node = get_prop_hinted_mut(&mut root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        let is_convex = matches!(node, WzProperty::Convex { .. });
        let type_name = prop_type_name(node);
        let children = node.children_mut().ok_or_else(|| {
            PyValueError::new_err(format!(
                "'{}' is a leaf node ({}), cannot add children",
                self.full_path(),
                type_name
            ))
        })?;
        let rel_hints =
            set_property_at_path(children, &parts, new_prop, create_parents, true, is_convex)?;
        let mut new_path = self.path.clone();
        new_path.extend(parts.into_iter().map(str::to_string));
        let mut new_hint = self.index_hint.clone();
        new_hint.extend(rel_hints);
        Ok(WzNode {
            root: Arc::clone(&self.root),
            path: new_path,
            index_hint: new_hint,
            path_prefix: self.path_prefix.clone(),
            iv: self.iv,
            file_path: self.file_path.clone(),
        })
    }

    /// Add or replace an empty SubProperty container and return its WzNode.
    fn add_subproperty(&self, name: &str) -> PyResult<WzNode> {
        self.insert_child_prop(
            name,
            WzProperty::SubProperty {
                properties: Vec::new(),
            },
        )
    }

    /// Add or replace a Vector(x, y) child and return its WzNode.
    fn add_vector(&self, name: &str, x: i32, y: i32) -> PyResult<WzNode> {
        self.insert_child_prop(name, WzProperty::Vector { x, y })
    }

    /// Add or replace a Canvas child from RGBA8888 bytes and return its WzNode.
    #[pyo3(signature = (name, rgba, width, height, format = 2))]
    fn add_canvas(
        &self,
        name: &str,
        rgba: &[u8],
        width: u32,
        height: u32,
        format: u32,
    ) -> PyResult<WzNode> {
        let prop = make_canvas_property(rgba, width, height, format)?;
        self.insert_child_prop(name, prop)
    }

    /// Alias for `add_canvas(name, rgba, width, height, format=2)`.
    #[pyo3(signature = (name, rgba, width, height, format = 2))]
    fn add_canvas_rgba(
        &self,
        name: &str,
        rgba: &[u8],
        width: u32,
        height: u32,
        format: u32,
    ) -> PyResult<WzNode> {
        self.add_canvas(name, rgba, width, height, format)
    }

    /// Add or replace a Canvas child directly from standard PNG bytes and return its WzNode.
    #[pyo3(signature = (name, png_bytes, format = 2))]
    fn add_canvas_png(&self, name: &str, png_bytes: &[u8], format: u32) -> PyResult<WzNode> {
        let prop = make_canvas_from_png(png_bytes, format)?;
        self.insert_child_prop(name, prop)
    }

    /// Add or replace a Convex container (optionally initialized with `(x, y)` points).
    #[pyo3(signature = (name, points = None))]
    fn add_convex(&self, name: &str, points: Option<&Bound<'_, PyAny>>) -> PyResult<WzNode> {
        let pts = match points.filter(|v| !v.is_none()) {
            Some(v) => extract_convex_points(v)?,
            None => Vec::new(),
        };
        self.insert_child_prop(name, WzProperty::Convex { points: pts })
    }

    /// Add or replace a Sound child and return its WzNode.
    #[pyo3(signature = (name, data, duration_ms = 0, header = None))]
    fn add_sound(
        &self,
        name: &str,
        data: Vec<u8>,
        duration_ms: i32,
        header: Option<Vec<u8>>,
    ) -> PyResult<WzNode> {
        let prop = make_sound_property(data, duration_ms, header);
        self.insert_child_prop(name, prop)
    }

    /// Add or replace a RawData child (`raw_type=1` supports child properties) and return its WzNode.
    #[pyo3(signature = (name, data = Vec::new(), raw_type = 1))]
    fn add_raw_data(&self, name: &str, data: Vec<u8>, raw_type: u8) -> PyResult<WzNode> {
        let prop = make_raw_data_property(data, raw_type);
        self.insert_child_prop(name, prop)
    }

    /// Add or replace a Video child and return its WzNode.
    #[pyo3(signature = (name, data = Vec::new(), video_type = 0))]
    fn add_video(&self, name: &str, data: Vec<u8>, video_type: u8) -> PyResult<WzNode> {
        let prop = make_video_property(data, video_type);
        self.insert_child_prop(name, prop)
    }

    /// Remove a named child node. Returns True if removed, False if not found.
    fn remove(&self, name: &str) -> PyResult<bool> {
        let mut root = self.root.write().map_err(|_| lock_err())?;
        let prop = get_prop_hinted_mut(&mut root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        let children = prop.children_mut().ok_or_else(|| {
            PyValueError::new_err(format!(
                "'{}' is a leaf node, cannot remove children",
                self.full_path()
            ))
        })?;
        let before = children.len();
        children.retain(|(n, _)| n != name);
        Ok(children.len() < before)
    }

    /// The WZ pixel-codec id a Canvas node is stored in (1=BGRA4444, 2=BGRA8888, ...).
    fn canvas_format(&self) -> PyResult<u32> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::Canvas(c) => Ok(c.format.format_id()),
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not Canvas",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Return (width, height) of a Canvas node without decompressing pixels.
    fn canvas_size(&self) -> PyResult<(i32, i32)> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::Canvas(c) => Ok((c.width, c.height)),
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not Canvas",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Return the scale exponent (`format2`) of a Canvas node without decompressing pixels.
    fn canvas_scale(&self) -> PyResult<u8> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::Canvas(c) => Ok(c.scale),
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not Canvas",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Decode a Canvas node to raw RGBA8888 bytes, returning (rgba_bytes, width, height).
    #[pyo3(signature = (strict = false))]
    fn decode_canvas<'py>(
        &self,
        py: Python<'py>,
        strict: bool,
    ) -> PyResult<(Bound<'py, PyBytes>, u32, u32)> {
        let (rgba, w, h) = self.decode_canvas_internal(strict)?;
        Ok((PyBytes::new(py, &rgba), w, h))
    }

    /// Decode a Canvas node and encode it directly as standard RGBA PNG bytes.
    #[pyo3(signature = (strict = false))]
    fn to_png<'py>(&self, py: Python<'py>, strict: bool) -> PyResult<Bound<'py, PyBytes>> {
        let (rgba, w, h) = self.decode_canvas_internal(strict)?;
        let png = rgba_to_png_bytes(&rgba, w, h)?;
        Ok(PyBytes::new(py, &png))
    }

    /// Replace the Canvas pixel data with new RGBA8888 bytes (default BGRA8888).
    #[pyo3(signature = (rgba, width, height, format = 2))]
    fn replace_canvas(&self, rgba: &[u8], width: u32, height: u32, format: u32) -> PyResult<()> {
        let mut root = self.root.write().map_err(|_| lock_err())?;
        let prop = get_prop_hinted_mut(&mut root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        let fmt = WzPngFormat::from_combined(format);
        match prop {
            WzProperty::Canvas(c) => {
                let compressed = encode_canvas_bytes(rgba, width, height, fmt)?;
                c.width = width as i32;
                c.height = height as i32;
                c.format = fmt;
                c.scale = 0;
                c.png_data = BlobData::Loaded(compressed);
                Ok(())
            }
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not Canvas",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Replace the Canvas pixel data directly from standard PNG bytes (no Pillow needed).
    #[pyo3(signature = (png_bytes, format = 2))]
    fn replace_canvas_png(&self, png_bytes: &[u8], format: u32) -> PyResult<()> {
        let (w, h, rgba) = png_bytes_to_rgba(png_bytes)?;
        self.replace_canvas(&rgba, w, h, format)
    }

    /// Extract raw audio bytes from a Sound node.
    fn extract_sound<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::Sound(s) => Ok(PyBytes::new(py, s.data.as_bytes())),
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not Sound",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Return duration in milliseconds for a Sound node.
    fn sound_duration(&self) -> PyResult<i32> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::Sound(s) => Ok(s.duration_ms),
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not Sound",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Return the raw media header bytes of a Sound node.
    fn sound_header<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::Sound(s) => Ok(PyBytes::new(py, &s.header)),
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not Sound",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Extract raw bytes from a RawData, Lua, or Video node.
    fn extract_raw_data<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::RawData(r) => Ok(PyBytes::new(py, r.data.as_bytes())),
            WzProperty::Lua(b) => Ok(PyBytes::new(py, b.as_bytes())),
            WzProperty::Video(v) => {
                let bytes = v.video_data.as_ref().map(BlobData::as_bytes).unwrap_or(&[]);
                Ok(PyBytes::new(py, bytes))
            }
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not RawData/Lua/Video",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Extract raw video bytes from a Video node.
    fn extract_video<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::Video(v) => {
                let bytes = v.video_data.as_ref().map(BlobData::as_bytes).unwrap_or(&[]);
                Ok(PyBytes::new(py, bytes))
            }
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not Video",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Return `raw_type` of a RawData node (1 = has optional child properties).
    fn raw_data_type(&self) -> PyResult<u8> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::RawData(r) => Ok(r.raw_type),
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not RawData",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Return `video_type` of a Video node.
    fn video_type(&self) -> PyResult<u8> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        match prop {
            WzProperty::Video(v) => Ok(v.video_type),
            other => Err(PyValueError::new_err(format!(
                "Node '{}' is {}, not Video",
                self.full_path(),
                prop_type_name(other)
            ))),
        }
    }

    /// Serialise this node and its subtree as a compact JSON string.
    #[pyo3(signature = (max_depth = -1))]
    fn to_json(&self, max_depth: i32) -> PyResult<String> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        let path_str = self.full_path();
        let mut out = String::new();
        prop_to_json(prop, &path_str, max_depth, 0, &mut out);
        Ok(out)
    }

    /// Like `to_json()` but binary properties include base64-encoded `"base64Data"`.
    #[pyo3(signature = (max_depth = -1))]
    fn to_json_base64(&self, max_depth: i32) -> PyResult<String> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        let path_str = self.full_path();
        let mut out = String::new();
        prop_to_json_b64(prop, &path_str, max_depth, 0, &mut out);
        Ok(out)
    }

    /// Export this node and its subtree as WZ XML ("server" or "client").
    #[pyo3(signature = (mode = "server"))]
    fn to_xml(&self, mode: &str) -> PyResult<String> {
        use wzlib_rs::export_wz_xml;
        let xml_mode = parse_xml_mode(mode)?;
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        let node_name = self.path.last().cloned().unwrap_or_default();
        let children = prop.children().unwrap_or(&[]);
        Ok(export_wz_xml(&node_name, children, &xml_mode))
    }

    /// Format this node and its subtree as a human-readable tree string.
    #[pyo3(signature = (max_depth = -1))]
    fn to_tree_str(&self, max_depth: i32) -> PyResult<String> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        let label = self.path.last().map(String::as_str).unwrap_or("root");
        let mut out = String::new();
        prop_to_tree(prop, label, "", "", max_depth, 0, &mut out);
        Ok(out)
    }

    #[getter]
    fn path(&self) -> String {
        self.full_path()
    }

    fn __bool__(&self) -> bool {
        true
    }

    fn __len__(&self) -> PyResult<usize> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let prop = get_prop_hinted(&root, &self.path, &self.index_hint)
            .ok_or_else(|| PyKeyError::new_err(self.full_path()))?;
        Ok(prop.children().map(<[_]>::len).unwrap_or(0))
    }

    fn __contains__(&self, name: &str) -> PyResult<bool> {
        let root = self.root.read().map_err(|_| lock_err())?;
        let Some(prop) = get_prop_hinted(&root, &self.path, &self.index_hint) else {
            return Ok(false);
        };
        Ok(prop
            .children()
            .is_some_and(|c| c.iter().any(|(n, _)| n == name)))
    }

    fn __getitem__(&self, name: &str) -> PyResult<WzNode> {
        self.get(name)?
            .ok_or_else(|| PyKeyError::new_err(name.to_string()))
    }

    fn __iter__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let names = self.children()?;
        let list = PyList::new(py, names)?;
        list.call_method0("__iter__")
    }

    fn __repr__(&self) -> PyResult<String> {
        let path_str = self.full_path();
        let type_name = self
            .root
            .read()
            .ok()
            .and_then(|r| get_prop_hinted(&r, &self.path, &self.index_hint).map(prop_type_name))
            .unwrap_or("?");
        Ok(format!("WzNode('{}', type={})", path_str, type_name))
    }
}

// ── WzImage ──────────────────────────────────────────────────────────

#[pyclass(name = "WzImage", module = "wzlib")]
pub struct WzImage {
    pub(crate) props: Arc<RwLock<Vec<(String, WzProperty)>>>,
    pub(crate) iv: [u8; 4],
    pub(crate) file_path: Option<Arc<PathBuf>>,
}

impl WzImage {
    fn root_child_handle(&self, name: &str, idx: usize) -> WzNode {
        WzNode {
            root: Arc::clone(&self.props),
            path: vec![name.to_string()],
            index_hint: vec![idx],
            path_prefix: Vec::new(),
            iv: self.iv,
            file_path: self.file_path.clone(),
        }
    }

    fn insert_root_prop(&self, name: &str, prop: WzProperty) -> PyResult<WzNode> {
        let mut root = self.props.write().map_err(|_| lock_err())?;
        let idx = upsert_child(&mut root, name, prop);
        Ok(self.root_child_handle(name, idx))
    }

    pub(crate) fn build_bytes_internal(&self) -> PyResult<Vec<u8>> {
        let root = self.props.read().map_err(|_| lock_err())?;
        save_hotfix_data_wz(&root, self.iv).map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }
}

#[pymethods]
impl WzImage {
    /// Create a blank WzImage from scratch (`version`: "bms", "gms", "ems"/"msea").
    #[new]
    #[pyo3(signature = (version = "bms"))]
    fn py_new(version: &str) -> PyResult<Self> {
        let iv = version_to_iv(version)?;
        Ok(Self {
            props: Arc::new(RwLock::new(Vec::new())),
            iv,
            file_path: None,
        })
    }

    /// Create a blank WzImage from scratch (static constructor alias for `WzImage(version)`).
    #[staticmethod]
    #[pyo3(signature = (version = "bms"))]
    fn new(version: &str) -> PyResult<Self> {
        Self::py_new(version)
    }

    /// Open a standalone img file (hotfix Data.wz or any bare WzImage binary).
    #[staticmethod]
    #[pyo3(signature = (path, version = "auto"))]
    fn open(path: &str, version: &str) -> PyResult<Self> {
        let raw = std::fs::read(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
        let iv_hint = version_to_iv_hint(version)?;
        let parsed = parse_img_lazy(Arc::from(raw), iv_hint)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok(Self {
            props: Arc::new(RwLock::new(parsed.properties)),
            iv: parsed.detected_iv,
            file_path: Some(Arc::new(PathBuf::from(path))),
        })
    }

    /// Parse a WzImage from raw bytes using zero-copy lazy blob references.
    #[staticmethod]
    #[pyo3(signature = (data, version = "auto"))]
    fn from_bytes(data: &[u8], version: &str) -> PyResult<Self> {
        let iv_hint = version_to_iv_hint(version)?;
        let arc: Arc<[u8]> = Arc::from(data);
        let parsed =
            parse_img_lazy(arc, iv_hint).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok(Self {
            props: Arc::new(RwLock::new(parsed.properties)),
            iv: parsed.detected_iv,
            file_path: None,
        })
    }

    /// List root-level keys of a standalone `.img` file via streaming seek (skips all values).
    #[staticmethod]
    #[pyo3(signature = (path, version = "auto"))]
    fn root_keys(path: &str, version: &str) -> PyResult<Vec<String>> {
        read_img_root_keys_from_file(Path::new(path), version)
    }

    /// List root-level keys from standalone `.img` bytes without parsing any property values.
    #[staticmethod]
    #[pyo3(signature = (data, version = "auto"))]
    fn root_keys_from_bytes(data: &[u8], version: &str) -> PyResult<Vec<String>> {
        let iv_hint = version_to_iv_hint(version)?;
        let (keys, _) = rs_parse_img_root_keys(data, iv_hint)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok(keys)
    }

    /// Parse only a single slash-separated path from a standalone `.img` file via streaming seek.
    #[staticmethod]
    #[pyo3(signature = (path, prop_path, version = "auto"))]
    fn open_path(path: &str, prop_path: &str, version: &str) -> PyResult<Option<WzNode>> {
        read_img_path_from_file(Path::new(path), prop_path, version)
    }

    /// Parse only a single slash-separated path from `.img` bytes lazily (zero-copy blobs).
    #[staticmethod]
    #[pyo3(signature = (data, prop_path, version = "auto"))]
    fn parse_path_lazy(data: &[u8], prop_path: &str, version: &str) -> PyResult<Option<WzNode>> {
        read_img_path_from_bytes(data, prop_path, version)
    }

    /// Get a node by slash-separated path, e.g. "info/hp". Returns None if not found.
    fn get(&self, path: &str) -> PyResult<Option<WzNode>> {
        let parts = path_parts(path);
        let root = self.props.read().map_err(|_| lock_err())?;
        if let Some(hints) = resolve_path_with_hints(&root, &parts) {
            Ok(Some(WzNode {
                root: Arc::clone(&self.props),
                path: parts.into_iter().map(str::to_string).collect(),
                index_hint: hints,
                path_prefix: Vec::new(),
                iv: self.iv,
                file_path: self.file_path.clone(),
            }))
        } else {
            Ok(None)
        }
    }

    /// Resolve a path following relative UOL links (up to 32 hops). Returns None if missing/cyclic.
    fn resolve_uol(&self, path: &str) -> PyResult<Option<WzNode>> {
        let parts = path_parts(path);
        let root = self.props.read().map_err(|_| lock_err())?;
        let Some((resolved_path, _)) = resolve_uol_with_path(&root, &parts) else {
            return Ok(None);
        };
        let resolved_refs: Vec<&str> = resolved_path.iter().map(String::as_str).collect();
        let hints = resolve_path_with_hints(&root, &resolved_refs).unwrap_or_default();
        Ok(Some(WzNode {
            root: Arc::clone(&self.props),
            path: resolved_path,
            index_hint: hints,
            path_prefix: Vec::new(),
            iv: self.iv,
            file_path: self.file_path.clone(),
        }))
    }

    /// Names of the root-level child nodes.
    fn children(&self) -> PyResult<Vec<String>> {
        let root = self.props.read().map_err(|_| lock_err())?;
        Ok(root.iter().map(|(n, _)| n.clone()).collect())
    }

    /// Alias for `children()`.
    fn keys(&self) -> PyResult<Vec<String>> {
        self.children()
    }

    /// Return `[(name, WzNode), ...]` for all root nodes in a single read lock.
    fn items(&self) -> PyResult<Vec<(String, WzNode)>> {
        let root = self.props.read().map_err(|_| lock_err())?;
        Ok(root
            .iter()
            .enumerate()
            .map(|(i, (n, _))| (n.clone(), self.root_child_handle(n, i)))
            .collect())
    }

    /// Return `[WzNode, ...]` for all root nodes in a single read lock.
    fn values(&self) -> PyResult<Vec<WzNode>> {
        let root = self.props.read().map_err(|_| lock_err())?;
        Ok(root
            .iter()
            .enumerate()
            .map(|(i, (n, _))| self.root_child_handle(n, i))
            .collect())
    }

    /// Detected or configured encryption version ("gms", "ems", "bms", or "custom").
    fn version(&self) -> &'static str {
        iv_to_version_name(self.iv)
    }

    /// Add or replace a root-level node. `value` may be None, int, float, str, bytes, or dict.
    fn add(&self, name: &str, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let new_prop = py_value_to_property(value)?;
        self.insert_root_prop(name, new_prop)?;
        Ok(())
    }

    /// Add or replace a root-level node with an explicit WZ type (all 16 types supported).
    #[pyo3(signature = (name, type_hint, value = None))]
    fn add_typed(
        &self,
        name: &str,
        type_hint: &str,
        value: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let new_prop = py_value_to_typed_property(type_hint, value)?;
        self.insert_root_prop(name, new_prop)?;
        Ok(())
    }

    /// Create or replace a property at a slash-separated path and return its WzNode.
    #[pyo3(signature = (path, value = None, type_hint = None, create_parents = false))]
    fn set_property(
        &self,
        path: &str,
        value: Option<&Bound<'_, PyAny>>,
        type_hint: Option<&str>,
        create_parents: bool,
    ) -> PyResult<WzNode> {
        let parts = path_parts(path);
        if parts.is_empty() {
            return Err(PyValueError::new_err("Property path must not be empty"));
        }
        let new_prop = match type_hint {
            Some(hint) => py_value_to_typed_property(hint, value)?,
            None => match value {
                Some(v) => py_value_to_property(v)?,
                None => WzProperty::Null,
            },
        };
        let mut root = self.props.write().map_err(|_| lock_err())?;
        let hints =
            set_property_at_path(&mut root, &parts, new_prop, create_parents, false, false)?;
        Ok(WzNode {
            root: Arc::clone(&self.props),
            path: parts.into_iter().map(str::to_string).collect(),
            index_hint: hints,
            path_prefix: Vec::new(),
            iv: self.iv,
            file_path: self.file_path.clone(),
        })
    }

    /// Add or replace an empty root SubProperty container and return its WzNode.
    fn add_subproperty(&self, name: &str) -> PyResult<WzNode> {
        self.insert_root_prop(
            name,
            WzProperty::SubProperty {
                properties: Vec::new(),
            },
        )
    }

    /// Add or replace a root Vector(x, y) node and return its WzNode.
    fn add_vector(&self, name: &str, x: i32, y: i32) -> PyResult<WzNode> {
        self.insert_root_prop(name, WzProperty::Vector { x, y })
    }

    /// Add or replace a root Canvas node from RGBA8888 bytes and return its WzNode.
    #[pyo3(signature = (name, rgba, width, height, format = 2))]
    fn add_canvas(
        &self,
        name: &str,
        rgba: &[u8],
        width: u32,
        height: u32,
        format: u32,
    ) -> PyResult<WzNode> {
        let prop = make_canvas_property(rgba, width, height, format)?;
        self.insert_root_prop(name, prop)
    }

    /// Alias for `add_canvas(name, rgba, width, height, format=2)`.
    #[pyo3(signature = (name, rgba, width, height, format = 2))]
    fn add_canvas_rgba(
        &self,
        name: &str,
        rgba: &[u8],
        width: u32,
        height: u32,
        format: u32,
    ) -> PyResult<WzNode> {
        self.add_canvas(name, rgba, width, height, format)
    }

    /// Add or replace a root Canvas node directly from standard PNG bytes and return its WzNode.
    #[pyo3(signature = (name, png_bytes, format = 2))]
    fn add_canvas_png(&self, name: &str, png_bytes: &[u8], format: u32) -> PyResult<WzNode> {
        let prop = make_canvas_from_png(png_bytes, format)?;
        self.insert_root_prop(name, prop)
    }

    /// Add or replace a root Convex container (optionally initialized with `(x, y)` points).
    #[pyo3(signature = (name, points = None))]
    fn add_convex(&self, name: &str, points: Option<&Bound<'_, PyAny>>) -> PyResult<WzNode> {
        let pts = match points.filter(|v| !v.is_none()) {
            Some(v) => extract_convex_points(v)?,
            None => Vec::new(),
        };
        self.insert_root_prop(name, WzProperty::Convex { points: pts })
    }

    /// Add or replace a root Sound node and return its WzNode.
    #[pyo3(signature = (name, data, duration_ms = 0, header = None))]
    fn add_sound(
        &self,
        name: &str,
        data: Vec<u8>,
        duration_ms: i32,
        header: Option<Vec<u8>>,
    ) -> PyResult<WzNode> {
        let prop = make_sound_property(data, duration_ms, header);
        self.insert_root_prop(name, prop)
    }

    /// Add or replace a root RawData node and return its WzNode.
    #[pyo3(signature = (name, data = Vec::new(), raw_type = 1))]
    fn add_raw_data(&self, name: &str, data: Vec<u8>, raw_type: u8) -> PyResult<WzNode> {
        let prop = make_raw_data_property(data, raw_type);
        self.insert_root_prop(name, prop)
    }

    /// Add or replace a root Video node and return its WzNode.
    #[pyo3(signature = (name, data = Vec::new(), video_type = 0))]
    fn add_video(&self, name: &str, data: Vec<u8>, video_type: u8) -> PyResult<WzNode> {
        let prop = make_video_property(data, video_type);
        self.insert_root_prop(name, prop)
    }

    /// Remove a root-level node by name. Returns True if removed.
    fn remove(&self, name: &str) -> PyResult<bool> {
        let mut root = self.props.write().map_err(|_| lock_err())?;
        let before = root.len();
        root.retain(|(n, _)| n != name);
        Ok(root.len() < before)
    }

    /// Serialize to WZ image binary.
    fn build<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        Ok(PyBytes::new(py, &self.build_bytes_internal()?))
    }

    /// Serialize and write to a file.
    fn save(&self, path: &str) -> PyResult<()> {
        std::fs::write(path, self.build_bytes_internal()?)
            .map_err(|e| PyIOError::new_err(e.to_string()))
    }

    /// Serialise all root nodes as a compact JSON object `{name: {path,type,...}}`.
    #[pyo3(signature = (max_depth = -1))]
    fn to_json(&self, max_depth: i32) -> PyResult<String> {
        let root = self.props.read().map_err(|_| lock_err())?;
        let mut out = String::from("{");
        for (i, (name, prop)) in root.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&json_string(name));
            out.push(':');
            prop_to_json(prop, name, max_depth, 0, &mut out);
        }
        out.push('}');
        Ok(out)
    }

    /// Like `to_json()` but binary properties include `"base64Data"`.
    #[pyo3(signature = (max_depth = -1))]
    fn to_json_base64(&self, max_depth: i32) -> PyResult<String> {
        let root = self.props.read().map_err(|_| lock_err())?;
        let mut out = String::from("{");
        for (i, (name, prop)) in root.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&json_string(name));
            out.push(':');
            prop_to_json_b64(prop, name, max_depth, 0, &mut out);
        }
        out.push('}');
        Ok(out)
    }

    /// Export all root nodes as WZ XML ("server" or "client").
    #[pyo3(signature = (mode = "server", name = "root"))]
    fn to_xml(&self, mode: &str, name: &str) -> PyResult<String> {
        use wzlib_rs::export_wz_xml;
        let xml_mode = parse_xml_mode(mode)?;
        let root = self.props.read().map_err(|_| lock_err())?;
        Ok(export_wz_xml(name, &root, &xml_mode))
    }

    /// Parse an XML string and create a new WzImage.
    #[staticmethod]
    #[pyo3(signature = (xml, version = "bms"))]
    fn from_xml(xml: &str, version: &str) -> PyResult<Self> {
        use wzlib_rs::import_wz_xml;
        let iv = version_to_iv(version)?;
        let (_name, props) =
            import_wz_xml(xml).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok(Self {
            props: Arc::new(RwLock::new(props)),
            iv,
            file_path: None,
        })
    }

    /// Format all root nodes as a human-readable tree string.
    #[pyo3(signature = (max_depth = -1))]
    fn to_tree_str(&self, max_depth: i32) -> PyResult<String> {
        let root = self.props.read().map_err(|_| lock_err())?;
        let mut out = String::new();
        for (i, (name, prop)) in root.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            prop_to_tree(prop, name, "", "", max_depth, 0, &mut out);
        }
        Ok(out)
    }

    fn __bool__(&self) -> bool {
        true
    }

    fn __len__(&self) -> PyResult<usize> {
        Ok(self.props.read().map_err(|_| lock_err())?.len())
    }

    fn __contains__(&self, path: &str) -> PyResult<bool> {
        let parts = path_parts(path);
        let root = self.props.read().map_err(|_| lock_err())?;
        Ok(resolve_path_with_hints(&root, &parts).is_some())
    }

    fn __getitem__(&self, path: &str) -> PyResult<WzNode> {
        self.get(path)?
            .ok_or_else(|| PyKeyError::new_err(path.to_string()))
    }

    fn __iter__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let names = self.children()?;
        let list = PyList::new(py, names)?;
        list.call_method0("__iter__")
    }

    fn __repr__(&self) -> String {
        let count = self.props.read().map(|r| r.len()).unwrap_or(0);
        format!("WzImage({} root nodes)", count)
    }
}

// ── WzFile internals ─────────────────────────────────────────────────

// Match WzArchive / WzDirectoryEntry's canonical `"Dir/Image.img"` keys so leading,
// trailing, or repeated slashes share one cache entry and persist on `save()`.
fn normalize_image_name(name: &str) -> Cow<'_, str> {
    let trimmed = name.trim_matches('/');
    if !trimmed.contains("//") {
        Cow::Borrowed(trimmed)
    } else {
        Cow::Owned(
            trimmed
                .split('/')
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("/"),
        )
    }
}

struct CachedImage {
    props: Arc<RwLock<Vec<(String, WzProperty)>>>,
    iv: [u8; 4],
}

struct WzFileInner {
    archive: WzArchive<BufReader<File>>,
    image_cache: HashMap<String, CachedImage>,
    file_path: Arc<PathBuf>,
}

fn populate_directory_from_archive(
    dir: &mut WzDirectoryEntry,
    archive: &mut WzArchive<BufReader<File>>,
    cache: &HashMap<String, CachedImage>,
    prefix: &str,
) -> PyResult<()> {
    for img in dir.images.iter_mut() {
        let full_path = if prefix.is_empty() {
            img.name.clone()
        } else {
            format!("{}/{}", prefix, img.name)
        };

        if let Some(cached) = cache.get(&full_path) {
            img.properties = Some(cached.props.read().map_err(|_| lock_err())?.clone());
            img.raw_data = None;
            img.iv = Some(cached.iv);
        } else {
            let bytes = archive
                .read_image_bytes(&full_path)
                .map_err(map_archive_err)?;
            img.properties = None;
            img.raw_data = Some(bytes);
        }
    }

    for sub in dir.subdirectories.iter_mut() {
        let sub_prefix = if prefix.is_empty() {
            sub.name.clone()
        } else {
            format!("{}/{}", prefix, sub.name)
        };
        populate_directory_from_archive(sub, archive, cache, &sub_prefix)?;
    }

    Ok(())
}

// ── WzFile ───────────────────────────────────────────────────────────

#[pyclass(name = "WzFile", module = "wzlib")]
pub struct PyWzFile {
    inner: Arc<Mutex<WzFileInner>>,
}

#[pymethods]
impl PyWzFile {
    /// Open a standard PKG1 WZ file using seek-based streaming (only directory table is read).
    #[staticmethod]
    #[pyo3(signature = (path, version = "auto", patch_version = None))]
    fn open(path: &str, version: &str, patch_version: Option<i16>) -> PyResult<Self> {
        let archive = if version.eq_ignore_ascii_case("auto") {
            let (_, archive) = open_wz_archive_auto(path, patch_version)?;
            archive
        } else {
            let file = File::open(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
            let maple = version_to_maple(version)?;
            WzArchive::open(BufReader::new(file), maple, patch_version)
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?
        };
        Ok(Self {
            inner: Arc::new(Mutex::new(WzFileInner {
                archive,
                image_cache: HashMap::new(),
                file_path: Arc::new(PathBuf::from(path)),
            })),
        })
    }

    /// Auto-detect the encryption variant for a WZ/IMG/List file ("gms", "ems", or "bms").
    #[staticmethod]
    fn detect_version(path: &str) -> PyResult<String> {
        Ok(detect_version_from_path(path)?.to_string())
    }

    /// Build a complete WZ file from a flat list of `(path, image_bytes)` entries.
    #[staticmethod]
    #[pyo3(signature = (
        entries, output_path,
        version = "gms", patch_version = 83, is_64bit = false,
    ))]
    fn build_to_file(
        entries: Vec<(String, Vec<u8>)>,
        output_path: &str,
        version: &str,
        patch_version: i16,
        is_64bit: bool,
    ) -> PyResult<u64> {
        let bytes = build_wz_bytes(entries, version, patch_version, is_64bit)?;
        let len = bytes.len() as u64;
        std::fs::write(output_path, &bytes).map_err(|e| PyIOError::new_err(e.to_string()))?;
        Ok(len)
    }

    /// All image paths in depth-first order, e.g. ["0100000.img", "Mob/0100100.img"].
    fn list_images(&self) -> PyResult<Vec<String>> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(guard.archive.list_images())
    }

    /// Read an image's raw on-disk bytes via O(1) index lookup + seek (no parsing).
    fn get_image_bytes<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyBytes>> {
        let norm = normalize_image_name(name);
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let bytes = guard
            .archive
            .read_image_bytes(norm.as_ref())
            .map_err(map_archive_err)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Load and cache an image by path (e.g. "0100000.img" or "Mob/0100100.img").
    fn image(&self, name: &str) -> PyResult<WzImage> {
        self.load_image_cached(name)
    }

    /// Alias for `image(name)` — parses and caches the image via streaming seek reads.
    fn parse_image(&self, name: &str) -> PyResult<WzImage> {
        self.load_image_cached(name)
    }

    /// Parse only a single property path inside an image without parsing sibling subtrees.
    fn parse_image_path(&self, name: &str, prop_path: &str) -> PyResult<Option<WzNode>> {
        let parts = path_parts(prop_path);
        if parts.is_empty() {
            return Err(PyValueError::new_err("prop_path must not be empty"));
        }
        let norm = normalize_image_name(name);
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        if let Some(cached) = guard.image_cache.get(norm.as_ref()) {
            let root = cached.props.read().map_err(|_| lock_err())?;
            if let Some(hints) = resolve_path_with_hints(&root, &parts) {
                return Ok(Some(WzNode {
                    root: Arc::clone(&cached.props),
                    path: parts.into_iter().map(str::to_string).collect(),
                    index_hint: hints,
                    path_prefix: Vec::new(),
                    iv: cached.iv,
                    file_path: Some(Arc::clone(&guard.file_path)),
                }));
            }
            return Ok(None);
        }

        let file_path = Arc::clone(&guard.file_path);
        let (prop_opt, detected_iv) = guard
            .archive
            .parse_image_path(norm.as_ref(), &parts)
            .map_err(map_archive_err)?;
        Ok(prop_opt
            .map(|prop| WzNode::from_partial_prop(&parts, prop, detected_iv, Some(file_path))))
    }

    /// List root property names of an image inside this archive without parsing values.
    fn image_root_keys(&self, name: &str) -> PyResult<Vec<String>> {
        let norm = normalize_image_name(name);
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        if let Some(cached) = guard.image_cache.get(norm.as_ref()) {
            let root = cached.props.read().map_err(|_| lock_err())?;
            return Ok(root.iter().map(|(n, _)| n.clone()).collect());
        }
        let entry = guard
            .archive
            .find_image(norm.as_ref())
            .ok_or_else(|| PyKeyError::new_err(format!("Image not found: '{}'", name)))?;
        let offset = entry.offset;
        let iv = entry.iv.unwrap_or(guard.archive.iv());
        let header = guard.archive.header().clone();
        let version_hash = guard.archive.version_hash();
        let file_path = Arc::clone(&guard.file_path);
        drop(guard);

        let mut file = File::open(&*file_path).map_err(|e| PyIOError::new_err(e.to_string()))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| PyIOError::new_err(e.to_string()))?;
        let mut reader = WzBinaryReader::new(BufReader::new(file), iv, header, 0);
        reader.hash = version_hash;
        parse_wz_image_root_keys(&mut reader).map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    /// Drop cached parsed property tree for a single image (or all images when `name` is None).
    #[pyo3(signature = (name = None))]
    fn evict_image(&self, name: Option<&str>) -> PyResult<()> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        match name {
            Some(n) => {
                let norm = normalize_image_name(n);
                guard.image_cache.remove(norm.as_ref());
            }
            None => {
                guard.image_cache.clear();
            }
        }
        Ok(())
    }

    /// Write an image's raw on-disk bytes directly to `output_path` via seek read.
    fn dump_image_raw(&self, name: &str, output_path: &str) -> PyResult<u64> {
        let norm = normalize_image_name(name);
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let bytes = guard
            .archive
            .read_image_bytes(norm.as_ref())
            .map_err(map_archive_err)?;
        std::fs::write(output_path, &bytes).map_err(|e| PyIOError::new_err(e.to_string()))?;
        Ok(bytes.len() as u64)
    }

    /// Serialize the entire WZ file to bytes (unloaded images are copied verbatim; loaded images are re-serialized).
    fn build<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        Ok(PyBytes::new(py, &self.build_bytes_internal()?))
    }

    /// Serialize and write to a file.
    fn save(&self, path: &str) -> PyResult<()> {
        let bytes = self.build_bytes_internal()?;
        std::fs::write(path, &bytes).map_err(|e| PyIOError::new_err(e.to_string()))?;

        // If overwritten in place, reopen the backing archive so subsequent reads
        // see the updated on-disk offsets.
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let same_file = match (
            std::fs::canonicalize(Path::new(path)),
            std::fs::canonicalize(&*guard.file_path),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => Path::new(path) == guard.file_path.as_path(),
        };
        if same_file {
            let file = File::open(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
            let mv = guard.archive.file().maple_version;
            let iv = guard.archive.iv();
            let ver = Some(guard.archive.version());
            let uk = guard.archive.file().user_key;
            guard.archive =
                WzArchive::open_with_iv_and_user_key(BufReader::new(file), mv, iv, ver, uk)
                    .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        }
        Ok(())
    }

    /// The detected patch version number.
    fn version(&self) -> PyResult<i16> {
        Ok(self.inner.lock().map_err(|_| lock_err())?.archive.version())
    }

    /// Whether this is a 64-bit WZ format (v770+).
    fn is_64bit(&self) -> PyResult<bool> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| lock_err())?
            .archive
            .file()
            .is_64bit)
    }

    fn __bool__(&self) -> bool {
        true
    }

    fn __len__(&self) -> PyResult<usize> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| lock_err())?
            .archive
            .list_images()
            .len())
    }

    fn __contains__(&self, name: &str) -> PyResult<bool> {
        let norm = normalize_image_name(name);
        Ok(self
            .inner
            .lock()
            .map_err(|_| lock_err())?
            .archive
            .find_image(norm.as_ref())
            .is_some())
    }

    fn __repr__(&self) -> PyResult<String> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let count = guard.archive.list_images().len();
        Ok(format!(
            "WzFile(version={}, is_64bit={}, images={})",
            guard.archive.version(),
            guard.archive.file().is_64bit,
            count
        ))
    }
}

impl PyWzFile {
    fn load_image_cached(&self, name: &str) -> PyResult<WzImage> {
        let norm = normalize_image_name(name);
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;

        if let Some(cached) = guard.image_cache.get(norm.as_ref()) {
            return Ok(WzImage {
                props: Arc::clone(&cached.props),
                iv: cached.iv,
                file_path: Some(Arc::clone(&guard.file_path)),
            });
        }

        let iv_hint = guard
            .archive
            .find_image(norm.as_ref())
            .and_then(|e| e.iv)
            .unwrap_or_else(|| guard.archive.iv());
        let raw = guard
            .archive
            .read_image_bytes(norm.as_ref())
            .map_err(map_archive_err)?;
        let file_path = Arc::clone(&guard.file_path);

        // Parse outside the archive mutex so concurrent readers are not blocked.
        drop(guard);

        let parsed = parse_img_lazy(Arc::from(raw), Some(iv_hint))
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let props_arc = Arc::new(RwLock::new(parsed.properties));

        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let cached = guard
            .image_cache
            .entry(norm.into_owned())
            .or_insert_with(|| CachedImage {
                props: Arc::clone(&props_arc),
                iv: parsed.detected_iv,
            });
        Ok(WzImage {
            props: Arc::clone(&cached.props),
            iv: cached.iv,
            file_path: Some(file_path),
        })
    }

    fn build_bytes_internal(&self) -> PyResult<Vec<u8>> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let orig = guard.archive.file();
        let mut tmp_wz = WzFile {
            header: orig.header.clone(),
            version: orig.version,
            version_hash: orig.version_hash,
            maple_version: orig.maple_version,
            iv: orig.iv,
            user_key: orig.user_key,
            is_64bit: orig.is_64bit,
            directory: orig.directory.clone(),
        };

        let inner = &mut *guard;
        populate_directory_from_archive(
            &mut tmp_wz.directory,
            &mut inner.archive,
            &inner.image_cache,
            "",
        )?;

        tmp_wz
            .save()
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }
}

// ── Single-IMG partial read & IV detection functions ─────────────────

/// Parse only the single property at `path` from `.img` bytes (zero-copy) or a file path (seek).
#[pyfunction]
#[pyo3(signature = (source, path, version = "auto"))]
fn parse_img_path_lazy(
    source: &Bound<'_, PyAny>,
    path: &str,
    version: &str,
) -> PyResult<Option<WzNode>> {
    if let Ok(b) = source.cast::<PyBytes>() {
        return read_img_path_from_bytes(b.as_bytes(), path, version);
    }
    if let Ok(b) = source.cast::<PyByteArray>() {
        let raw = b.to_vec();
        return read_img_path_from_bytes(&raw, path, version);
    }
    if let Ok(file_path) = source.extract::<PathBuf>() {
        return read_img_path_from_file(&file_path, path, version);
    }
    Err(PyValueError::new_err(
        "source must be bytes or a file path (str / PathLike)",
    ))
}

/// List root-level keys of a standalone `.img` from bytes or a file path without parsing values.
#[pyfunction]
#[pyo3(signature = (source, version = "auto"))]
fn parse_img_root_keys(source: &Bound<'_, PyAny>, version: &str) -> PyResult<Vec<String>> {
    if let Ok(b) = source.cast::<PyBytes>() {
        let iv_hint = version_to_iv_hint(version)?;
        let (keys, _) = rs_parse_img_root_keys(b.as_bytes(), iv_hint)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        return Ok(keys);
    }
    if let Ok(b) = source.cast::<PyByteArray>() {
        let iv_hint = version_to_iv_hint(version)?;
        let raw = b.to_vec();
        let (keys, _) = rs_parse_img_root_keys(&raw, iv_hint)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        return Ok(keys);
    }
    if let Ok(file_path) = source.extract::<PathBuf>() {
        return read_img_root_keys_from_file(&file_path, version);
    }
    Err(PyValueError::new_err(
        "source must be bytes or a file path (str / PathLike)",
    ))
}

/// Detect the encryption variant ("gms", "ems", "bms", or "custom") of a standalone `.img`
/// from bytes or a file path without parsing its property tree.
#[pyfunction]
#[pyo3(signature = (source, version = "auto"))]
fn detect_image_iv(source: &Bound<'_, PyAny>, version: &str) -> PyResult<&'static str> {
    let iv_hint = version_to_iv_hint(version)?;
    if let Ok(b) = source.cast::<PyBytes>() {
        let iv = rs_detect_image_iv(b.as_bytes(), iv_hint)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        return Ok(iv_to_version_name(iv));
    }
    if let Ok(b) = source.cast::<PyByteArray>() {
        let raw = b.to_vec();
        let iv = rs_detect_image_iv(&raw, iv_hint)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        return Ok(iv_to_version_name(iv));
    }
    if let Ok(file_path) = source.extract::<PathBuf>() {
        let mut file = File::open(&file_path).map_err(|e| PyIOError::new_err(e.to_string()))?;
        let mut head = [0u8; 256];
        let n = file
            .read(&mut head)
            .map_err(|e| PyIOError::new_err(e.to_string()))?;
        if let Ok(iv) = rs_detect_image_iv(&head[..n], iv_hint) {
            return Ok(iv_to_version_name(iv));
        }
        let raw = std::fs::read(&file_path).map_err(|e| PyIOError::new_err(e.to_string()))?;
        let iv = rs_detect_image_iv(&raw, iv_hint)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        return Ok(iv_to_version_name(iv));
    }
    Err(PyValueError::new_err(
        "source must be bytes or a file path (str / PathLike)",
    ))
}

// ── Module ────────────────────────────────────────────────────────────

#[pymodule]
fn _wzlib(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyWzFile>()?;
    m.add_class::<WzImage>()?;
    m.add_class::<WzNode>()?;
    m.add_class::<PyMsFile>()?;
    m.add_function(wrap_pyfunction!(parse_ms_file, m)?)?;
    m.add_function(wrap_pyfunction!(build_ms_file, m)?)?;
    m.add_function(wrap_pyfunction!(parse_img_path_lazy, m)?)?;
    m.add_function(wrap_pyfunction!(parse_img_root_keys, m)?)?;
    m.add_function(wrap_pyfunction!(detect_image_iv, m)?)?;
    Ok(())
}
