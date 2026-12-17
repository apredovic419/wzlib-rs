//! Property tree lookup, hinted indexing, serialization, and Python value conversions.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes, PyDict, PyList, PyString};

use wzlib_rs::wz::mcv::parse_mcv_header;
use wzlib_rs::wz::properties::{
    BlobData, CanvasProperty, RawDataProperty, SoundProperty, VideoProperty, WzProperty,
};
use wzlib_rs::wz::types::WzPngFormat;

use crate::canvas::{encode_canvas_bytes, png_bytes_to_rgba};

// 51-byte null-formattype media header: matches `image::SOUND_HEADER_LEN` so raw MP3/WAV/OGG
// audio payloads roundtrip through `parse_sound_property` without needing a WAVEFORMATEX struct.
pub const DEFAULT_SOUND_HEADER_LEN: usize = 51;

// ── Type metadata & path lookup ──────────────────────────────────────

pub fn prop_type_name(prop: &WzProperty) -> &'static str {
    match prop {
        WzProperty::Null => "Null",
        WzProperty::Short(_) => "Short",
        WzProperty::Int(_) => "Int",
        WzProperty::Long(_) => "Long",
        WzProperty::Float(_) => "Float",
        WzProperty::Double(_) => "Double",
        WzProperty::String(_) => "String",
        WzProperty::SubProperty { .. } => "SubProperty",
        WzProperty::Canvas(_) => "Canvas",
        WzProperty::Vector { .. } => "Vector",
        WzProperty::Convex { .. } => "Convex",
        WzProperty::Sound(_) => "Sound",
        WzProperty::Uol(_) => "UOL",
        WzProperty::Lua(_) => "Lua",
        WzProperty::RawData(_) => "RawData",
        WzProperty::Video(_) => "Video",
    }
}

pub fn path_parts(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

pub fn resolve_path_with_hints(
    root: &[(String, WzProperty)],
    parts: &[&str],
) -> Option<Vec<usize>> {
    if parts.is_empty() {
        return None;
    }
    let mut hints = Vec::with_capacity(parts.len());
    let mut cur_slice = root;
    for (depth, &seg) in parts.iter().enumerate() {
        let idx = cur_slice.iter().position(|(n, _)| n == seg)?;
        hints.push(idx);
        if depth + 1 < parts.len() {
            cur_slice = cur_slice[idx].1.children()?;
        }
    }
    Some(hints)
}

pub fn get_prop_hinted<'a>(
    root: &'a [(String, WzProperty)],
    path: &[String],
    hints: &[usize],
) -> Option<&'a WzProperty> {
    let (first, rest) = path.split_first()?;
    let mut cur = find_child_hinted(root, first, hints.first().copied())?;
    for (i, seg) in rest.iter().enumerate() {
        let children = cur.children()?;
        cur = find_child_hinted(children, seg, hints.get(i + 1).copied())?;
    }
    Some(cur)
}

pub fn get_prop_hinted_mut<'a>(
    root: &'a mut [(String, WzProperty)],
    path: &[String],
    hints: &[usize],
) -> Option<&'a mut WzProperty> {
    let (first, rest) = path.split_first()?;
    let mut cur = find_child_hinted_mut(root, first, hints.first().copied())?;
    for (i, seg) in rest.iter().enumerate() {
        let children = cur.children_mut()?;
        cur = find_child_hinted_mut(children, seg, hints.get(i + 1).copied())?;
    }
    Some(cur)
}

#[inline]
fn find_child_hinted<'a>(
    children: &'a [(String, WzProperty)],
    name: &str,
    hint: Option<usize>,
) -> Option<&'a WzProperty> {
    if let Some(idx) = hint {
        if let Some((n, p)) = children.get(idx) {
            if n == name {
                return Some(p);
            }
        }
    }
    children.iter().find(|(n, _)| n == name).map(|(_, p)| p)
}

#[inline]
fn find_child_hinted_mut<'a>(
    children: &'a mut [(String, WzProperty)],
    name: &str,
    hint: Option<usize>,
) -> Option<&'a mut WzProperty> {
    if let Some(idx) = hint {
        if children.get(idx).is_some_and(|(n, _)| n == name) {
            return Some(&mut children[idx].1);
        }
    }
    children.iter_mut().find(|(n, _)| n == name).map(|(_, p)| p)
}

pub fn upsert_child(
    children: &mut Vec<(String, WzProperty)>,
    name: &str,
    prop: WzProperty,
) -> usize {
    if let Some(idx) = children.iter().position(|(n, _)| n == name) {
        children[idx].1 = prop;
        idx
    } else {
        children.push((name.to_string(), prop));
        children.len() - 1
    }
}

pub fn validate_child_for_parent(parent: &WzProperty, child: &WzProperty) -> PyResult<()> {
    if matches!(child, WzProperty::Lua(_)) {
        return Err(PyValueError::new_err(
            "Lua property can only exist as the sole root property of a WzImage, not inside a container node",
        ));
    }
    if matches!(parent, WzProperty::Convex { .. }) && !matches!(child, WzProperty::Vector { .. }) {
        return Err(PyValueError::new_err(format!(
            "Convex container only accepts Vector children, got {}",
            prop_type_name(child)
        )));
    }
    Ok(())
}

/// Insert or replace `prop` at `parts` under `children`, returning the index path along `parts`.
pub fn set_property_at_path(
    children: &mut Vec<(String, WzProperty)>,
    parts: &[&str],
    prop: WzProperty,
    create_parents: bool,
    initial_inside_container: bool,
    initial_parent_is_convex: bool,
) -> PyResult<Vec<usize>> {
    let (&leaf, parents) = parts
        .split_last()
        .ok_or_else(|| PyValueError::new_err("Property path must not be empty"))?;

    let mut cur = children;
    let mut hints = Vec::with_capacity(parts.len());
    let mut inside_container = initial_inside_container;
    let mut parent_is_convex = initial_parent_is_convex;

    for (i, &seg) in parents.iter().enumerate() {
        let idx = match cur.iter().position(|(n, _)| n == seg) {
            Some(idx) => idx,
            None if create_parents => {
                if parent_is_convex {
                    return Err(PyValueError::new_err(
                        "Convex container only accepts Vector children, got SubProperty",
                    ));
                }
                cur.push((
                    seg.to_string(),
                    WzProperty::SubProperty {
                        properties: Vec::new(),
                    },
                ));
                cur.len() - 1
            }
            None => {
                return Err(PyValueError::new_err(format!(
                    "Parent path '{}' not found",
                    parents[..=i].join("/")
                )));
            }
        };
        hints.push(idx);
        let type_name = prop_type_name(&cur[idx].1);
        parent_is_convex = matches!(cur[idx].1, WzProperty::Convex { .. });
        inside_container = true;
        cur = cur[idx].1.children_mut().ok_or_else(|| {
            PyValueError::new_err(format!(
                "'{}' is a leaf node ({}), cannot add children",
                parents[..=i].join("/"),
                type_name
            ))
        })?;
    }

    if inside_container && matches!(prop, WzProperty::Lua(_)) {
        return Err(PyValueError::new_err(
            "Lua property can only exist as the sole root property of a WzImage, not inside a container node",
        ));
    }
    if parent_is_convex && !matches!(prop, WzProperty::Vector { .. }) {
        return Err(PyValueError::new_err(format!(
            "Convex container only accepts Vector children, got {}",
            prop_type_name(&prop)
        )));
    }

    let leaf_idx = upsert_child(cur, leaf, prop);
    hints.push(leaf_idx);
    Ok(hints)
}

// ── JSON / tree-string serialization ─────────────────────────────────

pub fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn prop_to_json(
    prop: &WzProperty,
    path_str: &str,
    max_depth: i32,
    depth: i32,
    out: &mut String,
) {
    let type_name = prop_type_name(prop);
    out.push('{');
    out.push_str("\"path\":");
    out.push_str(&json_string(path_str));
    out.push_str(",\"type\":");
    out.push_str(&json_string(type_name));

    match prop {
        WzProperty::Short(v) => {
            out.push_str(",\"value\":");
            out.push_str(&v.to_string());
        }
        WzProperty::Int(v) => {
            out.push_str(",\"value\":");
            out.push_str(&v.to_string());
        }
        WzProperty::Long(v) => {
            out.push_str(",\"value\":");
            out.push_str(&v.to_string());
        }
        WzProperty::Float(v) => {
            out.push_str(",\"value\":");
            if v.is_finite() {
                out.push_str(&v.to_string());
            } else {
                out.push_str("null");
            }
        }
        WzProperty::Double(v) => {
            out.push_str(",\"value\":");
            if v.is_finite() {
                out.push_str(&v.to_string());
            } else {
                out.push_str("null");
            }
        }
        WzProperty::String(s) | WzProperty::Uol(s) => {
            out.push_str(",\"value\":");
            out.push_str(&json_string(s));
        }
        WzProperty::Vector { x, y } => {
            out.push_str(",\"value\":{\"x\":");
            out.push_str(&x.to_string());
            out.push_str(",\"y\":");
            out.push_str(&y.to_string());
            out.push('}');
        }
        WzProperty::Null => {
            out.push_str(",\"value\":null");
        }
        _ => {}
    }

    if let Some(children) = prop.children() {
        if !children.is_empty() {
            if max_depth < 0 || depth < max_depth {
                out.push_str(",\"children\":{");
                for (i, (name, child)) in children.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&json_string(name));
                    out.push(':');
                    let child_path = if path_str.is_empty() {
                        name.clone()
                    } else {
                        format!("{}/{}", path_str, name)
                    };
                    prop_to_json(child, &child_path, max_depth, depth + 1, out);
                }
                out.push('}');
            } else {
                out.push_str(",\"children_count\":");
                out.push_str(&children.len().to_string());
            }
        }
    }

    out.push('}');
}

pub fn prop_to_json_b64(
    prop: &WzProperty,
    path_str: &str,
    max_depth: i32,
    depth: i32,
    out: &mut String,
) {
    use base64::Engine as _;

    let type_name = prop_type_name(prop);
    out.push('{');
    out.push_str("\"path\":");
    out.push_str(&json_string(path_str));
    out.push_str(",\"type\":");
    out.push_str(&json_string(type_name));

    match prop {
        WzProperty::Short(v) => {
            out.push_str(",\"value\":");
            out.push_str(&v.to_string());
        }
        WzProperty::Int(v) => {
            out.push_str(",\"value\":");
            out.push_str(&v.to_string());
        }
        WzProperty::Long(v) => {
            out.push_str(",\"value\":");
            out.push_str(&v.to_string());
        }
        WzProperty::Float(v) => {
            out.push_str(",\"value\":");
            if v.is_finite() {
                out.push_str(&v.to_string());
            } else {
                out.push_str("null");
            }
        }
        WzProperty::Double(v) => {
            out.push_str(",\"value\":");
            if v.is_finite() {
                out.push_str(&v.to_string());
            } else {
                out.push_str("null");
            }
        }
        WzProperty::String(s) | WzProperty::Uol(s) => {
            out.push_str(",\"value\":");
            out.push_str(&json_string(s));
        }
        WzProperty::Vector { x, y } => {
            out.push_str(",\"value\":{\"x\":");
            out.push_str(&x.to_string());
            out.push_str(",\"y\":");
            out.push_str(&y.to_string());
            out.push('}');
        }
        WzProperty::Null => {
            out.push_str(",\"value\":null");
        }
        WzProperty::Canvas(c) => {
            out.push_str(",\"width\":");
            out.push_str(&c.width.to_string());
            out.push_str(",\"height\":");
            out.push_str(&c.height.to_string());
            out.push_str(",\"format\":");
            out.push_str(&c.format.format_id().to_string());
            out.push_str(",\"base64Data\":");
            out.push_str(&json_string(
                &base64::engine::general_purpose::STANDARD.encode(c.png_data.as_bytes()),
            ));
        }
        WzProperty::Sound(s) => {
            out.push_str(",\"duration_ms\":");
            out.push_str(&s.duration_ms.to_string());
            let mut blob = Vec::with_capacity(4 + s.header.len() + s.data.len());
            blob.extend_from_slice(&(s.header.len() as u32).to_le_bytes());
            blob.extend_from_slice(&s.header);
            blob.extend_from_slice(s.data.as_bytes());
            out.push_str(",\"base64Data\":");
            out.push_str(&json_string(
                &base64::engine::general_purpose::STANDARD.encode(&blob),
            ));
        }
        WzProperty::Lua(data) => {
            out.push_str(",\"base64Data\":");
            out.push_str(&json_string(
                &base64::engine::general_purpose::STANDARD.encode(data.as_bytes()),
            ));
        }
        WzProperty::RawData(r) => {
            out.push_str(",\"base64Data\":");
            out.push_str(&json_string(
                &base64::engine::general_purpose::STANDARD.encode(r.data.as_bytes()),
            ));
        }
        WzProperty::Video(v) => {
            if let Some(ref data) = v.video_data {
                out.push_str(",\"base64Data\":");
                out.push_str(&json_string(
                    &base64::engine::general_purpose::STANDARD.encode(data.as_bytes()),
                ));
            }
        }
        _ => {}
    }

    if let Some(children) = prop.children() {
        if !children.is_empty() {
            if max_depth < 0 || depth < max_depth {
                out.push_str(",\"children\":{");
                for (i, (name, child)) in children.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&json_string(name));
                    out.push(':');
                    let child_path = if path_str.is_empty() {
                        name.clone()
                    } else {
                        format!("{}/{}", path_str, name)
                    };
                    prop_to_json_b64(child, &child_path, max_depth, depth + 1, out);
                }
                out.push('}');
            } else {
                out.push_str(",\"children_count\":");
                out.push_str(&children.len().to_string());
            }
        }
    }

    out.push('}');
}

pub fn prop_to_tree(
    prop: &WzProperty,
    label: &str,
    line_prefix: &str,
    child_indent: &str,
    max_depth: i32,
    depth: i32,
    out: &mut String,
) {
    let type_name = prop_type_name(prop);
    let val = match prop {
        WzProperty::Short(v) => format!(" = {}", v),
        WzProperty::Int(v) => format!(" = {}", v),
        WzProperty::Long(v) => format!(" = {}", v),
        WzProperty::Float(v) => format!(" = {}", v),
        WzProperty::Double(v) => format!(" = {}", v),
        WzProperty::String(s) | WzProperty::Uol(s) => {
            let truncated: String = s.chars().take(60).collect();
            let display = if s.chars().count() > 60 {
                format!("{}...", truncated)
            } else {
                truncated
            };
            format!(" = \"{}\"", display)
        }
        WzProperty::Vector { x, y } => format!(" = ({}, {})", x, y),
        WzProperty::Null => " = null".to_string(),
        _ => String::new(),
    };

    out.push_str(line_prefix);
    out.push_str(label);
    out.push_str(" [");
    out.push_str(type_name);
    out.push(']');
    out.push_str(&val);

    if let Some(children) = prop.children() {
        if !children.is_empty() && (max_depth < 0 || depth < max_depth) {
            for (i, (name, child)) in children.iter().enumerate() {
                out.push('\n');
                let is_last = i == children.len() - 1;
                let connector = if is_last { "└─" } else { "├─" };
                let next_indent = if is_last { "  " } else { "│ " };
                let next_line_prefix = format!("{}{}", child_indent, connector);
                let next_child_indent = format!("{}{}", child_indent, next_indent);
                prop_to_tree(
                    child,
                    name,
                    &next_line_prefix,
                    &next_child_indent,
                    max_depth,
                    depth + 1,
                    out,
                );
            }
        } else if !children.is_empty() {
            out.push('\n');
            out.push_str(child_indent);
            out.push_str(&format!("  ... ({} children)", children.len()));
        }
    }
}

// ── Property builders & Python conversions ───────────────────────────

pub fn make_canvas_property(
    rgba: &[u8],
    width: u32,
    height: u32,
    format_id: u32,
) -> PyResult<WzProperty> {
    let format = WzPngFormat::from_combined(format_id);
    let compressed = encode_canvas_bytes(rgba, width, height, format)?;
    Ok(WzProperty::Canvas(Box::new(CanvasProperty {
        width: width as i32,
        height: height as i32,
        format,
        scale: 0,
        properties: Vec::new(),
        png_data: BlobData::Loaded(compressed),
    })))
}

pub fn make_canvas_from_png(png_bytes: &[u8], format_id: u32) -> PyResult<WzProperty> {
    let (w, h, rgba) = png_bytes_to_rgba(png_bytes)?;
    make_canvas_property(&rgba, w, h, format_id)
}

pub fn make_sound_property(data: Vec<u8>, duration_ms: i32, header: Option<Vec<u8>>) -> WzProperty {
    let header = header.unwrap_or_else(|| vec![0u8; DEFAULT_SOUND_HEADER_LEN]);
    WzProperty::Sound(Box::new(SoundProperty {
        duration_ms,
        data: BlobData::Loaded(data),
        header,
    }))
}

pub fn make_raw_data_property(data: Vec<u8>, raw_type: u8) -> WzProperty {
    WzProperty::RawData(Box::new(RawDataProperty {
        raw_type,
        properties: Vec::new(),
        data: BlobData::Loaded(data),
    }))
}

pub fn make_video_property(data: Vec<u8>, video_type: u8) -> WzProperty {
    let mcv_header = if data.len() >= 36 {
        parse_mcv_header(&data[..36]).ok()
    } else {
        None
    };
    let data_length = data.len() as u32;
    WzProperty::Video(Box::new(VideoProperty {
        video_type,
        properties: Vec::new(),
        data_offset: 0,
        data_length,
        mcv_header,
        video_data: Some(BlobData::Loaded(data)),
    }))
}

// Reject Python lists/tuples of ints (which PyO3's `extract::<Vec<u8>>()` would accept).
pub fn extract_strict_bytes(value: &Bound<'_, PyAny>) -> Option<Vec<u8>> {
    if let Ok(b) = value.cast::<PyBytes>() {
        Some(b.as_bytes().to_vec())
    } else if let Ok(b) = value.cast::<PyByteArray>() {
        Some(b.to_vec())
    } else {
        None
    }
}

pub fn extract_convex_points(value: &Bound<'_, PyAny>) -> PyResult<Vec<(String, WzProperty)>> {
    if value.is_instance_of::<PyString>()
        || value.is_instance_of::<PyBytes>()
        || value.is_instance_of::<PyByteArray>()
        || value.is_instance_of::<PyDict>()
    {
        return Err(PyValueError::new_err(
            "'convex' requires an iterable of (x, y) points, not str/bytes/dict",
        ));
    }
    let mut points = Vec::new();
    for (i, item) in value.try_iter()?.enumerate() {
        let (x, y) = extract_vector_xy(&item?)?;
        points.push((i.to_string(), WzProperty::Vector { x, y }));
    }
    Ok(points)
}

pub fn extract_vector_xy(value: &Bound<'_, PyAny>) -> PyResult<(i32, i32)> {
    if let Ok((x, y)) = value.extract::<(i32, i32)>() {
        return Ok((x, y));
    }
    if let Ok(list) = value.cast::<PyList>() {
        if list.len() == 2 {
            if let (Ok(x), Ok(y)) = (
                list.get_item(0)?.extract::<i32>(),
                list.get_item(1)?.extract::<i32>(),
            ) {
                return Ok((x, y));
            }
        }
    }
    if let Ok(dict) = value.cast::<PyDict>() {
        let x: i32 = dict
            .get_item("x")?
            .ok_or_else(|| PyValueError::new_err("Vector dict missing 'x'"))?
            .extract()?;
        let y: i32 = dict
            .get_item("y")?
            .ok_or_else(|| PyValueError::new_err("Vector dict missing 'y'"))?
            .extract()?;
        return Ok((x, y));
    }
    if let Ok(s) = value.extract::<String>() {
        let trimmed = s.trim().trim_start_matches('(').trim_end_matches(')');
        if let Some((xs, ys)) = trimmed.split_once(',') {
            let x = xs
                .trim()
                .parse::<i32>()
                .map_err(|_| PyValueError::new_err(format!("Invalid vector x: '{}'", xs)))?;
            let y = ys
                .trim()
                .parse::<i32>()
                .map_err(|_| PyValueError::new_err(format!("Invalid vector y: '{}'", ys)))?;
            return Ok((x, y));
        }
    }
    Err(PyValueError::new_err(
        "'vector' requires a (x, y) tuple/list, {'x': x, 'y': y} dict, or 'x,y' string",
    ))
}

fn dict_to_subproperty(dict: &Bound<'_, PyDict>) -> PyResult<WzProperty> {
    let mut properties = Vec::with_capacity(dict.len());
    for (k, v) in dict.iter() {
        let key: String = k.extract()?;
        let child = py_value_to_property(&v)?;
        if matches!(child, WzProperty::Lua(_)) {
            return Err(PyValueError::new_err(
                "Lua property can only exist as the sole root property of a WzImage, not inside a SubProperty dict",
            ));
        }
        properties.push((key, child));
    }
    Ok(WzProperty::SubProperty { properties })
}

pub fn py_value_to_property(value: &Bound<'_, PyAny>) -> PyResult<WzProperty> {
    if value.is_none() {
        return Ok(WzProperty::Null);
    }
    if let Ok(v) = value.extract::<i64>() {
        let i = i32::try_from(v).map_err(|_| {
            PyValueError::new_err(format!(
                "value {} out of range for Int. Use add_typed() with \"long\" for large integers.",
                v
            ))
        })?;
        Ok(WzProperty::Int(i))
    } else if let Ok(v) = value.extract::<f64>() {
        Ok(WzProperty::Float(v as f32))
    } else if let Ok(v) = value.extract::<String>() {
        Ok(WzProperty::String(v))
    } else if let Some(v) = extract_strict_bytes(value) {
        Ok(WzProperty::Lua(Box::new(BlobData::Loaded(v))))
    } else if let Ok(dict) = value.cast::<PyDict>() {
        dict_to_subproperty(dict)
    } else {
        Err(PyValueError::new_err(
            "value must be None, int, float, str, bytes, or dict",
        ))
    }
}

pub fn py_value_to_typed_property(
    type_hint: &str,
    value: Option<&Bound<'_, PyAny>>,
) -> PyResult<WzProperty> {
    let val = value.filter(|v| !v.is_none());
    let req = |hint: &str| -> PyResult<&Bound<'_, PyAny>> {
        val.ok_or_else(|| PyValueError::new_err(format!("'{}' requires a non-None value", hint)))
    };

    match type_hint.to_lowercase().as_str() {
        "null" => Ok(WzProperty::Null),
        "short" => {
            let v = req("short")?
                .extract::<i64>()
                .map_err(|_| PyValueError::new_err("'short' requires an int value"))?;
            let s = i16::try_from(v).map_err(|_| {
                PyValueError::new_err(format!(
                    "value {} out of range for Short (-32768..=32767)",
                    v
                ))
            })?;
            Ok(WzProperty::Short(s))
        }
        "int" => {
            let v = req("int")?
                .extract::<i64>()
                .map_err(|_| PyValueError::new_err("'int' requires an int value"))?;
            let i = i32::try_from(v).map_err(|_| {
                PyValueError::new_err(format!(
                    "value {} out of range for Int (-2147483648..=2147483647)",
                    v
                ))
            })?;
            Ok(WzProperty::Int(i))
        }
        "long" => {
            let v = req("long")?
                .extract::<i64>()
                .map_err(|_| PyValueError::new_err("'long' requires an int value"))?;
            Ok(WzProperty::Long(v))
        }
        "float" => {
            let v = req("float")?
                .extract::<f64>()
                .map_err(|_| PyValueError::new_err("'float' requires a float value"))?;
            Ok(WzProperty::Float(v as f32))
        }
        "double" => {
            let v = req("double")?
                .extract::<f64>()
                .map_err(|_| PyValueError::new_err("'double' requires a float value"))?;
            Ok(WzProperty::Double(v))
        }
        "string" | "str" => {
            let v = req("string")?
                .extract::<String>()
                .map_err(|_| PyValueError::new_err("'string' requires a str value"))?;
            Ok(WzProperty::String(v))
        }
        "uol" => {
            let v = req("uol")?
                .extract::<String>()
                .map_err(|_| PyValueError::new_err("'uol' requires a str value"))?;
            Ok(WzProperty::Uol(v))
        }
        "lua" | "bytes" => {
            let v = extract_strict_bytes(req("lua")?)
                .ok_or_else(|| PyValueError::new_err("'lua' requires a bytes value"))?;
            Ok(WzProperty::Lua(Box::new(BlobData::Loaded(v))))
        }
        "vector" | "vec" => {
            let (x, y) = extract_vector_xy(req("vector")?)?;
            Ok(WzProperty::Vector { x, y })
        }
        "subproperty" | "sub" | "imgdir" => match val {
            None => Ok(WzProperty::SubProperty {
                properties: Vec::new(),
            }),
            Some(v) => {
                let dict = v.cast::<PyDict>().map_err(|_| {
                    PyValueError::new_err(
                        "'subproperty' accepts None or a dict of child properties",
                    )
                })?;
                dict_to_subproperty(dict)
            }
        },
        "convex" => {
            let points = match val {
                Some(v) => extract_convex_points(v)?,
                None => Vec::new(),
            };
            Ok(WzProperty::Convex { points })
        }
        "canvas" => match val {
            None => make_canvas_property(&[0, 0, 0, 0], 1, 1, 2),
            Some(v) => {
                if let Some(png_bytes) = extract_strict_bytes(v) {
                    return make_canvas_from_png(&png_bytes, 2);
                }
                if let Ok((rgba, w, h, fmt)) = v.extract::<(Vec<u8>, u32, u32, u32)>() {
                    return make_canvas_property(&rgba, w, h, fmt);
                }
                if let Ok((rgba, w, h)) = v.extract::<(Vec<u8>, u32, u32)>() {
                    return make_canvas_property(&rgba, w, h, 2);
                }
                if let Ok(dict) = v.cast::<PyDict>() {
                    let fmt: u32 = match dict.get_item("format")? {
                        Some(f) if !f.is_none() => f.extract()?,
                        _ => 2,
                    };
                    if let Some(png) = dict.get_item("png")? {
                        let png_bytes = extract_strict_bytes(&png).ok_or_else(|| {
                            PyValueError::new_err("Canvas dict 'png' must be bytes")
                        })?;
                        return make_canvas_from_png(&png_bytes, fmt);
                    }
                    let rgba_obj = dict.get_item("rgba")?.ok_or_else(|| {
                        PyValueError::new_err("Canvas dict requires 'rgba' or 'png'")
                    })?;
                    let rgba = extract_strict_bytes(&rgba_obj)
                        .ok_or_else(|| PyValueError::new_err("Canvas dict 'rgba' must be bytes"))?;
                    let w: u32 = dict
                        .get_item("width")?
                        .ok_or_else(|| PyValueError::new_err("Canvas dict missing 'width'"))?
                        .extract()?;
                    let h: u32 = dict
                        .get_item("height")?
                        .ok_or_else(|| PyValueError::new_err("Canvas dict missing 'height'"))?
                        .extract()?;
                    return make_canvas_property(&rgba, w, h, fmt);
                }
                Err(PyValueError::new_err(
                    "'canvas' requires None, PNG bytes, (rgba, w, h[, format]), or dict",
                ))
            }
        },
        "sound" => match val {
            None => Ok(make_sound_property(Vec::new(), 0, None)),
            Some(v) => {
                if let Some(data) = extract_strict_bytes(v) {
                    return Ok(make_sound_property(data, 0, None));
                }
                if let Ok((data, duration_ms, header)) = v.extract::<(Vec<u8>, i32, Vec<u8>)>() {
                    return Ok(make_sound_property(data, duration_ms, Some(header)));
                }
                if let Ok((data, duration_ms)) = v.extract::<(Vec<u8>, i32)>() {
                    return Ok(make_sound_property(data, duration_ms, None));
                }
                if let Ok(dict) = v.cast::<PyDict>() {
                    let data = match dict.get_item("data")? {
                        Some(d) if !d.is_none() => extract_strict_bytes(&d).ok_or_else(|| {
                            PyValueError::new_err("Sound dict 'data' must be bytes")
                        })?,
                        _ => Vec::new(),
                    };
                    let duration_ms: i32 = match dict.get_item("duration_ms")? {
                        Some(d) if !d.is_none() => d.extract()?,
                        _ => 0,
                    };
                    let header = match dict.get_item("header")? {
                        Some(h) if !h.is_none() => {
                            Some(extract_strict_bytes(&h).ok_or_else(|| {
                                PyValueError::new_err("Sound dict 'header' must be bytes")
                            })?)
                        }
                        _ => None,
                    };
                    return Ok(make_sound_property(data, duration_ms, header));
                }
                Err(PyValueError::new_err(
                    "'sound' requires None, bytes, (bytes, duration_ms[, header]), or dict",
                ))
            }
        },
        "rawdata" | "raw" => match val {
            None => Ok(make_raw_data_property(Vec::new(), 1)),
            Some(v) => {
                if let Some(data) = extract_strict_bytes(v) {
                    return Ok(make_raw_data_property(data, 1));
                }
                if let Ok((data, raw_type)) = v.extract::<(Vec<u8>, u8)>() {
                    return Ok(make_raw_data_property(data, raw_type));
                }
                if let Ok(dict) = v.cast::<PyDict>() {
                    let data = match dict.get_item("data")? {
                        Some(d) if !d.is_none() => extract_strict_bytes(&d).ok_or_else(|| {
                            PyValueError::new_err("RawData dict 'data' must be bytes")
                        })?,
                        _ => Vec::new(),
                    };
                    let raw_type: u8 = match dict.get_item("raw_type")? {
                        Some(t) if !t.is_none() => t.extract()?,
                        _ => 1,
                    };
                    return Ok(make_raw_data_property(data, raw_type));
                }
                Err(PyValueError::new_err(
                    "'rawdata' requires None, bytes, (bytes, raw_type), or dict",
                ))
            }
        },
        "video" => match val {
            None => Ok(make_video_property(Vec::new(), 0)),
            Some(v) => {
                if let Some(data) = extract_strict_bytes(v) {
                    return Ok(make_video_property(data, 0));
                }
                if let Ok((data, video_type)) = v.extract::<(Vec<u8>, u8)>() {
                    return Ok(make_video_property(data, video_type));
                }
                if let Ok(dict) = v.cast::<PyDict>() {
                    let data = match dict.get_item("data")? {
                        Some(d) if !d.is_none() => extract_strict_bytes(&d).ok_or_else(|| {
                            PyValueError::new_err("Video dict 'data' must be bytes")
                        })?,
                        _ => Vec::new(),
                    };
                    let video_type: u8 = match dict.get_item("video_type")? {
                        Some(t) if !t.is_none() => t.extract()?,
                        _ => 0,
                    };
                    return Ok(make_video_property(data, video_type));
                }
                Err(PyValueError::new_err(
                    "'video' requires None, bytes, (bytes, video_type), or dict",
                ))
            }
        },
        other => Err(PyValueError::new_err(format!(
            "Unknown type hint '{}'. Use: null, short, int, long, float, double, string, uol, \
             lua, vector, subproperty, convex, canvas, sound, rawdata, video",
            other
        ))),
    }
}
