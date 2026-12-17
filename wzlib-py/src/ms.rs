//! Python bindings for MapleStory v220+ `.ms` archives (v1 Snow2 & v2 ChaCha20).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use pyo3::exceptions::{PyIOError, PyKeyError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes, PyDict, PyList};

use wzlib_rs::crypto::WZ_BMSCLASSIC_IV;
use wzlib_rs::wz::properties::WzProperty;
use wzlib_rs::{
    build_ms_file as rs_build_ms_file, decrypt_entry_data, parse_img_lazy,
    parse_img_path_lazy as rs_parse_img_path_lazy, parse_img_root_keys as rs_parse_img_root_keys,
    parse_ms_file as rs_parse_ms_file, save_hotfix_data_wz, MsParsedFile, MsSaveEntry, MsVersion,
};

use crate::props::{path_parts, resolve_path_with_hints};
use crate::{lock_err, WzImage, WzNode};

// ── Validation & helpers ─────────────────────────────────────────────

fn parse_ms_version(version: u8) -> PyResult<MsVersion> {
    match version {
        1 => Ok(MsVersion::V1),
        2 => Ok(MsVersion::V2),
        other => Err(PyValueError::new_err(format!(
            "Unknown MS version {}. Use 1 (Snow2) or 2 (ChaCha20).",
            other
        ))),
    }
}

fn ms_version_to_u8(version: MsVersion) -> u8 {
    match version {
        MsVersion::V1 => 1,
        MsVersion::V2 => 2,
    }
}

// Mirrors `ms_file::rand_byte_count` so we reject out-of-range salts before Rust slices `rand_bytes[i]`.
fn ms_rand_byte_count(file_name_lower: &str) -> usize {
    let char_sum: u32 = file_name_lower.bytes().map(|b| b as u32).sum();
    (char_sum % 312 + 30) as usize
}

fn validate_ms_build_params(file_name: &str, salt: &str) -> PyResult<()> {
    if file_name.is_empty() {
        return Err(PyValueError::new_err("file_name must not be empty"));
    }
    if salt.is_empty() || !salt.is_ascii() {
        return Err(PyValueError::new_err(
            "salt must be a non-empty ASCII string",
        ));
    }
    let max_salt = ms_rand_byte_count(&file_name.to_lowercase()).min(255);
    if salt.len() > max_salt {
        return Err(PyValueError::new_err(format!(
            "salt length {} exceeds maximum {} for file_name '{}'",
            salt.len(),
            max_salt,
            file_name
        )));
    }
    Ok(())
}

fn default_entry_key(entry_name: &str) -> [u8; 16] {
    let mut key = [0u8; 16];
    let mut h: u32 = 0x811C_9DC5;
    for b in entry_name.bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    for (i, slot) in key.iter_mut().enumerate() {
        h = h.wrapping_mul(0x41C6_4E6D).wrapping_add(0x3039 + i as u32);
        *slot = (h >> 16) as u8;
    }
    key
}

fn parse_entry_key(raw: &[u8]) -> PyResult<[u8; 16]> {
    if raw.len() != 16 {
        return Err(PyValueError::new_err(format!(
            "entry_key must be exactly 16 bytes, got {}",
            raw.len()
        )));
    }
    let mut key = [0u8; 16];
    key.copy_from_slice(raw);
    Ok(key)
}

fn basename_from_path(path: &str) -> PyResult<String> {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| PyValueError::new_err(format!("Cannot extract filename from '{}'", path)))
}

fn extract_ms_save_entries(entries: &Bound<'_, PyAny>) -> PyResult<Vec<MsSaveEntry>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for item in entries.try_iter()? {
        let item = item?;
        let (name, image_data, entry_key, original_size) = if let Ok(dict) = item.cast::<PyDict>() {
            let name: String = dict
                .get_item("name")?
                .ok_or_else(|| PyValueError::new_err("MS entry dict missing 'name'"))?
                .extract()?;
            let data_obj = dict
                .get_item("data")?
                .or(dict.get_item("image_data")?)
                .ok_or_else(|| PyValueError::new_err("MS entry dict missing 'data'"))?;
            let image_data: Vec<u8> = data_obj.extract()?;
            let entry_key = match dict.get_item("entry_key")? {
                Some(k) if !k.is_none() => parse_entry_key(&k.extract::<Vec<u8>>()?)?,
                _ => default_entry_key(&name),
            };
            let original_size: Option<usize> = match dict.get_item("original_size")? {
                Some(s) if !s.is_none() => Some(s.extract()?),
                _ => None,
            };
            (name, image_data, entry_key, original_size)
        } else if let Ok((name, image_data, raw_key)) = item.extract::<(String, Vec<u8>, Vec<u8>)>()
        {
            let key = parse_entry_key(&raw_key)?;
            (name, image_data, key, None)
        } else if let Ok((name, image_data)) = item.extract::<(String, Vec<u8>)>() {
            let key = default_entry_key(&name);
            (name, image_data, key, None)
        } else {
            return Err(PyValueError::new_err(
                "Each MS entry must be (name, bytes), (name, bytes, key_16bytes), or a dict",
            ));
        };

        if name.is_empty() {
            return Err(PyValueError::new_err("MS entry name must not be empty"));
        }
        if !seen.insert(name.clone()) {
            return Err(PyValueError::new_err(format!(
                "Duplicate MS entry name: '{}'",
                name
            )));
        }
        out.push(MsSaveEntry {
            name,
            image_data,
            entry_key,
            original_size,
        });
    }

    Ok(out)
}

// ── MsFile internals ─────────────────────────────────────────────────

struct CachedMsImage {
    props: Arc<RwLock<Vec<(String, WzProperty)>>>,
    iv: [u8; 4],
}

struct MsFileInner {
    raw: Arc<Vec<u8>>,
    parsed: MsParsedFile,
    file_name: String,
    file_path: Option<Arc<PathBuf>>,
    entry_order: Vec<String>,
    entry_index: HashMap<String, usize>,
    entry_overrides: HashMap<String, (Vec<u8>, [u8; 16])>,
    image_cache: HashMap<String, CachedMsImage>,
}

impl MsFileInner {
    fn from_raw(
        raw: Vec<u8>,
        file_name: String,
        file_path: Option<Arc<PathBuf>>,
    ) -> PyResult<Self> {
        if file_name.is_empty() {
            return Err(PyValueError::new_err("file_name must not be empty"));
        }
        let parsed = rs_parse_ms_file(&raw, &file_name)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let mut entry_order = Vec::with_capacity(parsed.entries.len());
        let mut entry_index = HashMap::with_capacity(parsed.entries.len());
        for (i, entry) in parsed.entries.iter().enumerate() {
            entry_order.push(entry.name.clone());
            entry_index.insert(entry.name.clone(), i);
        }
        Ok(Self {
            raw: Arc::new(raw),
            parsed,
            file_name,
            file_path,
            entry_order,
            entry_index,
            entry_overrides: HashMap::new(),
            image_cache: HashMap::new(),
        })
    }

    fn decrypt_bytes(&self, name: &str) -> PyResult<Vec<u8>> {
        if let Some((data, _)) = self.entry_overrides.get(name) {
            return Ok(data.clone());
        }
        let &idx = self
            .entry_index
            .get(name)
            .ok_or_else(|| PyKeyError::new_err(format!("MS entry not found: '{}'", name)))?;
        decrypt_entry_data(&self.raw, &self.parsed, idx)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }
}

// ── PyMsFile ─────────────────────────────────────────────────────────

#[pyclass(name = "MsFile", module = "wzlib")]
pub struct PyMsFile {
    inner: Arc<Mutex<MsFileInner>>,
}

#[pymethods]
impl PyMsFile {
    /// Open a `.ms` archive from disk. `file_name` defaults to the basename of `path`
    /// because `.ms` key derivation depends on the archive filename.
    #[staticmethod]
    #[pyo3(signature = (path, file_name = None))]
    fn open(path: &str, file_name: Option<&str>) -> PyResult<Self> {
        let raw = std::fs::read(path).map_err(|e| PyIOError::new_err(e.to_string()))?;
        let fname = match file_name {
            Some(f) => f.to_string(),
            None => basename_from_path(path)?,
        };
        let inner = MsFileInner::from_raw(raw, fname, Some(Arc::new(PathBuf::from(path))))?;
        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
        })
    }

    /// Parse a `.ms` archive from in-memory bytes and its filename.
    #[staticmethod]
    fn from_bytes(data: &[u8], file_name: &str) -> PyResult<Self> {
        let inner = MsFileInner::from_raw(data.to_vec(), file_name.to_string(), None)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
        })
    }

    /// Build a `.ms` archive from `(name, image_bytes[, entry_key])` entries and write to disk.
    #[staticmethod]
    #[pyo3(signature = (entries, output_path, file_name = None, salt = "wzlib", version = 1))]
    fn build_to_file(
        entries: &Bound<'_, PyAny>,
        output_path: &str,
        file_name: Option<&str>,
        salt: &str,
        version: u8,
    ) -> PyResult<u64> {
        let fname = match file_name {
            Some(f) => f.to_string(),
            None => basename_from_path(output_path)?,
        };
        let bytes = build_ms_bytes(&fname, entries, salt, version)?;
        let len = bytes.len() as u64;
        std::fs::write(output_path, &bytes).map_err(|e| PyIOError::new_err(e.to_string()))?;
        Ok(len)
    }

    /// Format version: 1 (Snow2) or 2 (ChaCha20).
    fn version(&self) -> PyResult<u8> {
        Ok(ms_version_to_u8(
            self.inner.lock().map_err(|_| lock_err())?.parsed.version,
        ))
    }

    /// Archive salt string recovered from the header.
    fn salt(&self) -> PyResult<String> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| lock_err())?
            .parsed
            .salt
            .clone())
    }

    /// Archive filename used for key derivation.
    fn file_name(&self) -> PyResult<String> {
        Ok(self.inner.lock().map_err(|_| lock_err())?.file_name.clone())
    }

    /// All entry names in archive order (e.g. ["Mob/0100000.img", ...]).
    fn list_images(&self) -> PyResult<Vec<String>> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| lock_err())?
            .entry_order
            .clone())
    }

    /// Alias for `list_images()`.
    fn list_entries(&self) -> PyResult<Vec<String>> {
        self.list_images()
    }

    /// Metadata dicts for all entries: `{name, size, size_aligned, start_pos, entry_key}`.
    fn entries<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let list = PyList::empty(py);
        for name in &guard.entry_order {
            let d = PyDict::new(py);
            d.set_item("name", name)?;
            if let Some((data, key)) = guard.entry_overrides.get(name) {
                d.set_item("size", data.len())?;
                d.set_item("size_aligned", (data.len() + 1023) & !1023)?;
                d.set_item("start_pos", 0usize)?;
                d.set_item("entry_key", PyBytes::new(py, key))?;
            } else if let Some(&idx) = guard.entry_index.get(name) {
                let e = &guard.parsed.entries[idx];
                d.set_item("size", e.size)?;
                d.set_item("size_aligned", e.size_aligned)?;
                d.set_item("start_pos", e.start_pos)?;
                d.set_item("entry_key", PyBytes::new(py, &e.entry_key))?;
            }
            list.append(d)?;
        }
        Ok(list)
    }

    /// Decrypt and return an entry's raw `.img` bytes.
    fn get_image_bytes<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyBytes>> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let bytes = guard.decrypt_bytes(name)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Decrypt, parse, and cache an entry as a `WzImage` (edits persist on `build`/`save`).
    fn image(&self, name: &str) -> PyResult<WzImage> {
        self.load_image_cached(name)
    }

    /// Alias for `image(name)`.
    fn parse_image(&self, name: &str) -> PyResult<WzImage> {
        self.load_image_cached(name)
    }

    /// Parse only a single property path inside an entry without parsing sibling subtrees.
    fn parse_image_path(&self, name: &str, prop_path: &str) -> PyResult<Option<WzNode>> {
        let parts = path_parts(prop_path);
        if parts.is_empty() {
            return Err(PyValueError::new_err("prop_path must not be empty"));
        }
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        if let Some(cached) = guard.image_cache.get(name) {
            let root = cached.props.read().map_err(|_| lock_err())?;
            if let Some(hints) = resolve_path_with_hints(&root, &parts) {
                return Ok(Some(WzNode {
                    root: Arc::clone(&cached.props),
                    path: parts.into_iter().map(str::to_string).collect(),
                    index_hint: hints,
                    path_prefix: Vec::new(),
                    iv: cached.iv,
                    file_path: guard.file_path.clone(),
                }));
            }
            return Ok(None);
        }
        let raw = guard.decrypt_bytes(name)?;
        let file_path = guard.file_path.clone();
        drop(guard);

        let (prop_opt, detected_iv) =
            rs_parse_img_path_lazy(Arc::from(raw), &parts, Some(WZ_BMSCLASSIC_IV))
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok(prop_opt.map(|prop| WzNode::from_partial_prop(&parts, prop, detected_iv, file_path)))
    }

    /// List root property names of an entry without parsing values.
    fn image_root_keys(&self, name: &str) -> PyResult<Vec<String>> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        if let Some(cached) = guard.image_cache.get(name) {
            let root = cached.props.read().map_err(|_| lock_err())?;
            return Ok(root.iter().map(|(n, _)| n.clone()).collect());
        }
        let raw = guard.decrypt_bytes(name)?;
        drop(guard);

        let (keys, _) = rs_parse_img_root_keys(&raw, Some(WZ_BMSCLASSIC_IV))
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok(keys)
    }

    /// Decrypt an entry and write its raw `.img` bytes to `output_path`.
    fn dump_image_raw(&self, name: &str, output_path: &str) -> PyResult<u64> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let bytes = guard.decrypt_bytes(name)?;
        drop(guard);
        std::fs::write(output_path, &bytes).map_err(|e| PyIOError::new_err(e.to_string()))?;
        Ok(bytes.len() as u64)
    }

    /// Drop cached parsed property tree for one entry (or all when `name` is None).
    #[pyo3(signature = (name = None))]
    fn evict_image(&self, name: Option<&str>) -> PyResult<()> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        match name {
            Some(n) => {
                guard.image_cache.remove(n);
            }
            None => {
                guard.image_cache.clear();
            }
        }
        Ok(())
    }

    /// Add or replace an entry with raw `.img` bytes.
    #[pyo3(signature = (name, data, entry_key = None))]
    fn set_entry_bytes(&self, name: &str, data: Vec<u8>, entry_key: Option<&[u8]>) -> PyResult<()> {
        if name.is_empty() {
            return Err(PyValueError::new_err("MS entry name must not be empty"));
        }
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let key = match entry_key {
            Some(k) => parse_entry_key(k)?,
            None => guard
                .entry_index
                .get(name)
                .map(|&idx| guard.parsed.entries[idx].entry_key)
                .unwrap_or_else(|| default_entry_key(name)),
        };
        if !guard.entry_order.iter().any(|n| n == name) {
            guard.entry_order.push(name.to_string());
        }
        guard.image_cache.remove(name);
        guard.entry_overrides.insert(name.to_string(), (data, key));
        Ok(())
    }

    /// Remove an entry by name. Returns True if removed.
    fn remove_entry(&self, name: &str) -> PyResult<bool> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let before = guard.entry_order.len();
        guard.entry_order.retain(|n| n != name);
        guard.entry_index.remove(name);
        guard.entry_overrides.remove(name);
        guard.image_cache.remove(name);
        Ok(guard.entry_order.len() < before)
    }

    /// Serialize the entire `.ms` archive to bytes.
    #[pyo3(signature = (file_name = None, salt = None, version = None))]
    fn build<'py>(
        &self,
        py: Python<'py>,
        file_name: Option<&str>,
        salt: Option<&str>,
        version: Option<u8>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = self.build_bytes_internal(file_name, salt, version)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Serialize and write to disk. Defaults `file_name` to the output path's basename so
    /// `MsFile.open(path)` derives the matching key.
    #[pyo3(signature = (path, file_name = None, salt = None, version = None))]
    fn save(
        &self,
        path: &str,
        file_name: Option<&str>,
        salt: Option<&str>,
        version: Option<u8>,
    ) -> PyResult<()> {
        let target_name = match file_name {
            Some(f) => f.to_string(),
            None => basename_from_path(path)?,
        };
        let bytes = self.build_bytes_internal(Some(&target_name), salt, version)?;
        std::fs::write(path, &bytes).map_err(|e| PyIOError::new_err(e.to_string()))
    }

    fn __bool__(&self) -> bool {
        true
    }

    fn __len__(&self) -> PyResult<usize> {
        Ok(self.inner.lock().map_err(|_| lock_err())?.entry_order.len())
    }

    fn __contains__(&self, name: &str) -> PyResult<bool> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(guard.entry_order.iter().any(|n| n == name))
    }

    fn __repr__(&self) -> PyResult<String> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(format!(
            "MsFile(file_name='{}', version={}, entries={})",
            guard.file_name,
            ms_version_to_u8(guard.parsed.version),
            guard.entry_order.len()
        ))
    }
}

impl PyMsFile {
    fn load_image_cached(&self, name: &str) -> PyResult<WzImage> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        if let Some(cached) = guard.image_cache.get(name) {
            return Ok(WzImage {
                props: Arc::clone(&cached.props),
                iv: cached.iv,
                file_path: guard.file_path.clone(),
            });
        }
        let raw = guard.decrypt_bytes(name)?;
        let file_path = guard.file_path.clone();
        drop(guard);

        let parsed = parse_img_lazy(Arc::from(raw), Some(WZ_BMSCLASSIC_IV))
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let props_arc = Arc::new(RwLock::new(parsed.properties));

        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let cached = guard
            .image_cache
            .entry(name.to_string())
            .or_insert_with(|| CachedMsImage {
                props: Arc::clone(&props_arc),
                iv: parsed.detected_iv,
            });
        Ok(WzImage {
            props: Arc::clone(&cached.props),
            iv: cached.iv,
            file_path,
        })
    }

    fn build_bytes_internal(
        &self,
        file_name: Option<&str>,
        salt: Option<&str>,
        version: Option<u8>,
    ) -> PyResult<Vec<u8>> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let fname = file_name.unwrap_or(&guard.file_name);
        let salt_str = salt.unwrap_or(&guard.parsed.salt);
        let ms_ver = match version {
            Some(v) => parse_ms_version(v)?,
            None => guard.parsed.version,
        };
        validate_ms_build_params(fname, salt_str)?;

        let mut save_entries = Vec::with_capacity(guard.entry_order.len());
        for name in &guard.entry_order {
            let orig_entry = guard
                .entry_index
                .get(name)
                .map(|&idx| &guard.parsed.entries[idx]);

            if let Some(cached) = guard.image_cache.get(name) {
                let props = cached.props.read().map_err(|_| lock_err())?;
                let image_data = save_hotfix_data_wz(&props, cached.iv)
                    .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
                let entry_key = guard
                    .entry_overrides
                    .get(name)
                    .map(|(_, k)| *k)
                    .or_else(|| orig_entry.map(|e| e.entry_key))
                    .unwrap_or_else(|| default_entry_key(name));
                save_entries.push(MsSaveEntry {
                    name: name.clone(),
                    image_data,
                    entry_key,
                    original_size: orig_entry.map(|e| e.size),
                });
            } else if let Some((data, key)) = guard.entry_overrides.get(name) {
                save_entries.push(MsSaveEntry {
                    name: name.clone(),
                    image_data: data.clone(),
                    entry_key: *key,
                    original_size: None,
                });
            } else if let Some(orig) = orig_entry {
                let &idx = guard.entry_index.get(name).unwrap();
                let image_data = decrypt_entry_data(&guard.raw, &guard.parsed, idx)
                    .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
                save_entries.push(MsSaveEntry {
                    name: name.clone(),
                    image_data,
                    entry_key: orig.entry_key,
                    original_size: Some(orig.size),
                });
            }
        }

        rs_build_ms_file(fname, salt_str, &save_entries, ms_ver)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }
}

fn build_ms_bytes(
    file_name: &str,
    entries: &Bound<'_, PyAny>,
    salt: &str,
    version: u8,
) -> PyResult<Vec<u8>> {
    let ms_ver = parse_ms_version(version)?;
    validate_ms_build_params(file_name, salt)?;
    let save_entries = extract_ms_save_entries(entries)?;
    rs_build_ms_file(file_name, salt, &save_entries, ms_ver)
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

// ── Module-level functions ───────────────────────────────────────────

/// Parse a `.ms` file from a filesystem path (`str`/`PathLike`) or in-memory `bytes`.
/// When passing `bytes`, `file_name` is required for key derivation.
#[pyfunction]
#[pyo3(signature = (source, file_name = None))]
pub fn parse_ms_file(source: &Bound<'_, PyAny>, file_name: Option<&str>) -> PyResult<PyMsFile> {
    if let Ok(b) = source.cast::<PyBytes>() {
        let fname = file_name.ok_or_else(|| {
            PyValueError::new_err("file_name is required when parsing MsFile from bytes")
        })?;
        let inner = MsFileInner::from_raw(b.as_bytes().to_vec(), fname.to_string(), None)?;
        return Ok(PyMsFile {
            inner: Arc::new(Mutex::new(inner)),
        });
    }
    if let Ok(b) = source.cast::<PyByteArray>() {
        let fname = file_name.ok_or_else(|| {
            PyValueError::new_err("file_name is required when parsing MsFile from bytes")
        })?;
        let inner = MsFileInner::from_raw(b.to_vec(), fname.to_string(), None)?;
        return Ok(PyMsFile {
            inner: Arc::new(Mutex::new(inner)),
        });
    }
    if let Ok(path) = source.extract::<PathBuf>() {
        let path_str = path.to_string_lossy();
        return PyMsFile::open(&path_str, file_name);
    }
    Err(PyValueError::new_err(
        "source must be bytes or a file path (str / PathLike)",
    ))
}

/// Build a `.ms` archive in memory and return its bytes.
/// `entries`: iterable of `(name, image_bytes)`, `(name, image_bytes, key_16bytes)`, or dicts.
/// `version`: 1 (Snow2, default) or 2 (ChaCha20).
#[pyfunction]
#[pyo3(signature = (file_name, entries, salt = "wzlib", version = 1))]
pub fn build_ms_file<'py>(
    py: Python<'py>,
    file_name: &str,
    entries: &Bound<'_, PyAny>,
    salt: &str,
    version: u8,
) -> PyResult<Bound<'py, PyBytes>> {
    let bytes = build_ms_bytes(file_name, entries, salt, version)?;
    Ok(PyBytes::new(py, &bytes))
}
