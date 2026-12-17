//! Property tree lookup, hinted indexing, serialization, and Python value conversions.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use wzlib_rs::wz::properties::{BlobData, WzProperty};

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

// ── Python value → WzProperty conversions ────────────────────────────

pub fn py_value_to_property(value: &Bound<'_, PyAny>) -> PyResult<WzProperty> {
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
    } else if let Ok(v) = value.extract::<Vec<u8>>() {
        Ok(WzProperty::Lua(Box::new(BlobData::Loaded(v))))
    } else {
        Err(PyValueError::new_err(
            "value must be int, float, str, or bytes",
        ))
    }
}

pub fn py_value_to_typed_property(
    type_hint: &str,
    value: &Bound<'_, PyAny>,
) -> PyResult<WzProperty> {
    match type_hint.to_lowercase().as_str() {
        "short" => {
            let v = value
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
            let v = value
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
            let v = value
                .extract::<i64>()
                .map_err(|_| PyValueError::new_err("'long' requires an int value"))?;
            Ok(WzProperty::Long(v))
        }
        "float" => {
            let v = value
                .extract::<f64>()
                .map_err(|_| PyValueError::new_err("'float' requires a float value"))?;
            Ok(WzProperty::Float(v as f32))
        }
        "double" => {
            let v = value
                .extract::<f64>()
                .map_err(|_| PyValueError::new_err("'double' requires a float value"))?;
            Ok(WzProperty::Double(v))
        }
        "string" | "str" => {
            let v = value
                .extract::<String>()
                .map_err(|_| PyValueError::new_err("'string' requires a str value"))?;
            Ok(WzProperty::String(v))
        }
        "uol" => {
            let v = value
                .extract::<String>()
                .map_err(|_| PyValueError::new_err("'uol' requires a str value"))?;
            Ok(WzProperty::Uol(v))
        }
        "lua" | "bytes" => {
            let v = value
                .extract::<Vec<u8>>()
                .map_err(|_| PyValueError::new_err("'lua' requires a bytes value"))?;
            Ok(WzProperty::Lua(Box::new(BlobData::Loaded(v))))
        }
        other => Err(PyValueError::new_err(format!(
            "Unknown type hint '{}'. Use: short, int, long, float, double, string, uol, lua",
            other
        ))),
    }
}
