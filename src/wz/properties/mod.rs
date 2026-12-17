//! WZ property types — the value nodes in the WZ object tree.

use std::sync::Arc;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::wz::mcv::McvHeader;
use crate::wz::types::WzPngFormat;

/// Binary payload for WZ properties (Canvas, Sound, RawData, Video, Lua),
/// either owned or referencing a shared source buffer.
///
/// `Loaded` is the eager form produced by [`parse_wz_image`](crate::parse_wz_image)
/// and build/edit/xml paths. `Ref` is produced by
/// [`parse_wz_image_lazy`](crate::parse_wz_image_lazy): it records an
/// `offset`/`len` into a shared `Arc<[u8]>` instead of copying.
/// Both forms deref to `&[u8]`, so consumers read them identically.
#[derive(Debug, Clone)]
pub enum BlobData {
    Loaded(Vec<u8>),
    Ref {
        src: Arc<[u8]>,
        offset: usize,
        len: usize,
    },
}

pub type CanvasData = BlobData;

impl BlobData {
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            BlobData::Loaded(v) => v,
            // offset/len are recorded from real read positions, so the range is valid
            // by construction; fall back to empty if a corrupt Ref ever escapes.
            BlobData::Ref { src, offset, len } => src.get(*offset..*offset + *len).unwrap_or(&[]),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            BlobData::Loaded(v) => v.len(),
            BlobData::Ref { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_lazy(&self) -> bool {
        matches!(self, BlobData::Ref { .. })
    }

    pub fn to_vec(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }

    pub fn into_vec(self) -> Vec<u8> {
        match self {
            BlobData::Loaded(v) => v,
            BlobData::Ref { .. } => self.as_bytes().to_vec(),
        }
    }
}

impl std::ops::Deref for BlobData {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsRef<[u8]> for BlobData {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl Default for BlobData {
    fn default() -> Self {
        BlobData::Loaded(Vec::new())
    }
}

impl From<Vec<u8>> for BlobData {
    fn from(v: Vec<u8>) -> Self {
        BlobData::Loaded(v)
    }
}

impl PartialEq for BlobData {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for BlobData {}

impl PartialEq<[u8]> for BlobData {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_bytes() == other
    }
}

impl PartialEq<&[u8]> for BlobData {
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_bytes() == *other
    }
}

impl PartialEq<Vec<u8>> for BlobData {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.as_bytes() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<[u8; N]> for BlobData {
    fn eq(&self, other: &[u8; N]) -> bool {
        self.as_bytes() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<&[u8; N]> for BlobData {
    fn eq(&self, other: &&[u8; N]) -> bool {
        self.as_bytes() == other.as_slice()
    }
}

// Serializes identically to the old `Vec<u8>` field (a byte sequence); always
// deserializes back into the owned `Loaded` form.
#[cfg(feature = "serde")]
impl Serialize for BlobData {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_bytes().serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for BlobData {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(BlobData::Loaded(Vec::<u8>::deserialize(deserializer)?))
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CanvasProperty {
    pub width: i32,
    pub height: i32,
    pub format: WzPngFormat,
    /// WZ scale exponent (`format2`). The pixel data is stored at
    /// `(width >> scale) × (height >> scale)` and must be nearest-neighbor
    /// upscaled to `(width, height)`. Almost always 0. See
    /// [`crate::image::decode_canvas_pixels`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub scale: u8,
    pub properties: Vec<(String, WzProperty)>,
    pub png_data: BlobData,
}

impl CanvasProperty {
    pub fn decode_rgba(
        &self,
        options: crate::image::DecodeOptions,
    ) -> crate::wz::error::WzResult<Vec<u8>> {
        crate::image::decode_canvas_auto(self, options)
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SoundProperty {
    pub duration_ms: i32,
    pub data: BlobData,
    pub header: Vec<u8>,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct RawDataProperty {
    pub raw_type: u8,
    pub properties: Vec<(String, WzProperty)>,
    pub data: BlobData,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct VideoProperty {
    pub video_type: u8,
    pub properties: Vec<(String, WzProperty)>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub data_offset: u64,
    #[cfg_attr(feature = "serde", serde(default))]
    pub data_length: u32,
    pub mcv_header: Option<McvHeader>,
    pub video_data: Option<BlobData>,
}

// Heavy payload variants are boxed so `size_of::<WzProperty>() <= 32` bytes
// and scalar/string/subproperty trees do not pay for Canvas/Video fields.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum WzProperty {
    Null,           // 0x00
    Short(i16),     // 0x02
    Int(i32),       // 0x03
    Long(i64),      // 0x14
    Float(f32),     // 0x04
    Double(f64),    // 0x05
    String(String), // 0x08

    SubProperty {
        properties: Vec<(String, WzProperty)>,
    },

    Canvas(Box<CanvasProperty>),

    Vector {
        x: i32,
        y: i32,
    },

    Convex {
        points: Vec<(String, WzProperty)>,
    },

    Sound(Box<SoundProperty>),

    Uol(String),

    Lua(Box<BlobData>),

    RawData(Box<RawDataProperty>),

    Video(Box<VideoProperty>),
}

impl WzProperty {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            WzProperty::Short(v) => Some(*v as i64),
            WzProperty::Int(v) => Some(*v as i64),
            WzProperty::Long(v) => Some(*v),
            _ => None,
        }
    }

    /// Coerces numeric and plain-decimal string properties to `i64`.
    ///
    /// Accepts `Short`/`Int`/`Long` directly, finite in-range `Float`/`Double`
    /// (rounded with ties-to-even), and whitespace-trimmed plain decimal `String`s
    /// (`[+-]?(?:\d+(?:\.\d*)?|\.\d+)`, also rounded with ties-to-even).
    /// Rejects `NaN`, infinities, out-of-range values, thousands separators,
    /// scientific notation, and non-decimal prefixes.
    pub fn as_int_coerced(&self) -> Option<i64> {
        match self {
            WzProperty::Short(v) => Some(*v as i64),
            WzProperty::Int(v) => Some(*v as i64),
            WzProperty::Long(v) => Some(*v),
            WzProperty::Float(v) => round_to_i64(*v as f64),
            WzProperty::Double(v) => round_to_i64(*v),
            WzProperty::String(s) => {
                let trimmed = s.trim();
                trimmed
                    .parse::<i64>()
                    .ok()
                    .or_else(|| parse_plain_decimal_f64(trimmed).and_then(round_to_i64))
            }
            _ => None,
        }
    }

    pub fn as_float(&self) -> Option<f64> {
        match self {
            WzProperty::Float(v) => Some(*v as f64),
            WzProperty::Double(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            WzProperty::String(s) => Some(s),
            WzProperty::Uol(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_vector(&self) -> Option<(i32, i32)> {
        match self {
            WzProperty::Vector { x, y } => Some((*x, *y)),
            _ => None,
        }
    }

    pub fn as_canvas(&self) -> Option<&CanvasProperty> {
        match self {
            WzProperty::Canvas(c) => Some(c),
            _ => None,
        }
    }

    pub fn as_sound(&self) -> Option<&SoundProperty> {
        match self {
            WzProperty::Sound(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_raw_data(&self) -> Option<&RawDataProperty> {
        match self {
            WzProperty::RawData(r) => Some(r),
            _ => None,
        }
    }

    pub fn as_video(&self) -> Option<&VideoProperty> {
        match self {
            WzProperty::Video(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_lua(&self) -> Option<&BlobData> {
        match self {
            WzProperty::Lua(b) => Some(b),
            _ => None,
        }
    }

    pub fn children(&self) -> Option<&[(String, WzProperty)]> {
        match self {
            WzProperty::SubProperty { properties } => Some(properties),
            WzProperty::Canvas(c) => Some(&c.properties),
            WzProperty::Convex { points } => Some(points),
            WzProperty::Video(v) => Some(&v.properties),
            WzProperty::RawData(r) if !r.properties.is_empty() => Some(&r.properties),
            _ => None,
        }
    }

    pub fn children_mut(&mut self) -> Option<&mut Vec<(String, WzProperty)>> {
        match self {
            WzProperty::SubProperty { properties } => Some(properties),
            WzProperty::Canvas(c) => Some(&mut c.properties),
            WzProperty::Convex { points } => Some(points),
            WzProperty::Video(v) => Some(&mut v.properties),
            // Type-1 RawData can hold child properties even when initially empty,
            // allowing callers to populate them; `children()` keeps the legacy
            // `!r.properties.is_empty()` check.
            WzProperty::RawData(r) if r.raw_type == 1 => Some(&mut r.properties),
            _ => None,
        }
    }

    pub fn get(&self, name: &str) -> Option<&WzProperty> {
        self.children()?
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, p)| p)
    }

    pub fn get_path(&self, path: &[&str]) -> Option<&WzProperty> {
        let mut cur = self;
        for &seg in path {
            cur = cur.get(seg)?;
        }
        Some(cur)
    }

    pub fn resolve_uol(&self, path: &[&str]) -> Option<&WzProperty> {
        let children = self.children()?;
        resolve_uol(children, path)
    }
}

pub fn get_property_path<'a>(
    root: &'a [(String, WzProperty)],
    path: &[&str],
) -> Option<&'a WzProperty> {
    let (&first, rest) = path.split_first()?;
    let mut cur = root.iter().find(|(n, _)| n == first).map(|(_, p)| p)?;
    for &seg in rest {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

/// Resolve a property path in `root`, following relative `WzProperty::Uol` links
/// (such as `"../stand/0"`) up to 32 hops and returning `(resolved_path, target)`.
pub fn resolve_uol_with_path<'a>(
    root: &'a [(String, WzProperty)],
    source_path: &[&str],
) -> Option<(Vec<String>, &'a WzProperty)> {
    const MAX_UOL_DEPTH: usize = 32;

    let mut cur_path: Vec<String> = source_path.iter().map(|s| (*s).to_string()).collect();
    for _ in 0..=MAX_UOL_DEPTH {
        let refs: Vec<&str> = cur_path.iter().map(String::as_str).collect();
        let prop = get_property_path(root, &refs)?;
        match prop {
            WzProperty::Uol(target) => {
                // UOL paths are relative to the UOL node's parent container.
                let mut next = cur_path[..cur_path.len().saturating_sub(1)].to_vec();
                for seg in target.split('/') {
                    match seg {
                        "" | "." => {}
                        ".." => {
                            next.pop()?;
                        }
                        other => next.push(other.to_string()),
                    }
                }
                cur_path = next;
            }
            _ => return Some((cur_path, prop)),
        }
    }
    None
}

pub fn resolve_uol<'a>(
    root: &'a [(String, WzProperty)],
    source_path: &[&str],
) -> Option<&'a WzProperty> {
    resolve_uol_with_path(root, source_path).map(|(_, prop)| prop)
}

fn round_to_i64(v: f64) -> Option<i64> {
    // 2^63 is the exact f64 exclusive upper bound for i64; i64::MIN (-2^63) is exact in f64.
    const I64_MAX_EXCLUSIVE_F64: f64 = 9_223_372_036_854_775_808.0;
    if !v.is_finite() {
        return None;
    }
    let rounded = v.round_ties_even();
    if rounded >= i64::MIN as f64 && rounded < I64_MAX_EXCLUSIVE_F64 {
        Some(rounded as i64)
    } else {
        None
    }
}

fn parse_plain_decimal_f64(s: &str) -> Option<f64> {
    let body = s
        .strip_prefix('+')
        .or_else(|| s.strip_prefix('-'))
        .unwrap_or(s);
    if body.is_empty() {
        return None;
    }
    let mut saw_dot = false;
    let mut saw_digit = false;
    for b in body.bytes() {
        match b {
            b'0'..=b'9' => saw_digit = true,
            b'.' if !saw_dot => saw_dot = true,
            _ => return None,
        }
    }
    if !saw_digit {
        return None;
    }
    s.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── as_int ─────────────────────────────────────────────────────

    #[test]
    fn test_as_int_short() {
        assert_eq!(WzProperty::Short(42).as_int(), Some(42));
        assert_eq!(WzProperty::Short(-1).as_int(), Some(-1));
    }

    #[test]
    fn test_as_int_int() {
        assert_eq!(WzProperty::Int(100_000).as_int(), Some(100_000));
        assert_eq!(WzProperty::Int(-1).as_int(), Some(-1));
    }

    #[test]
    fn test_as_int_long() {
        assert_eq!(WzProperty::Long(i64::MAX).as_int(), Some(i64::MAX));
        assert_eq!(WzProperty::Long(i64::MIN).as_int(), Some(i64::MIN));
    }

    #[test]
    fn test_as_int_returns_none_for_non_integers() {
        assert_eq!(WzProperty::Null.as_int(), None);
        assert_eq!(WzProperty::Float(1.0).as_int(), None);
        assert_eq!(WzProperty::String("42".into()).as_int(), None);
    }

    // ── as_float ───────────────────────────────────────────────────

    #[test]
    fn test_as_float_float() {
        let v = WzProperty::Float(1.5).as_float().unwrap();
        assert!((v - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn test_as_float_double() {
        assert_eq!(WzProperty::Double(2.5).as_float(), Some(2.5));
    }

    #[test]
    fn test_as_float_returns_none_for_non_floats() {
        assert_eq!(WzProperty::Int(1).as_float(), None);
        assert_eq!(WzProperty::Null.as_float(), None);
    }

    // ── as_str ─────────────────────────────────────────────────────

    #[test]
    fn test_as_str_string() {
        assert_eq!(WzProperty::String("hello".into()).as_str(), Some("hello"));
    }

    #[test]
    fn test_as_str_uol() {
        assert_eq!(WzProperty::Uol("../link".into()).as_str(), Some("../link"));
    }

    #[test]
    fn test_as_str_returns_none_for_non_strings() {
        assert_eq!(WzProperty::Int(1).as_str(), None);
        assert_eq!(WzProperty::Null.as_str(), None);
    }

    // ── children ───────────────────────────────────────────────────

    #[test]
    fn test_children_sub_property() {
        let prop = WzProperty::SubProperty {
            properties: vec![("a".into(), WzProperty::Int(1))],
        };
        let kids = prop.children().unwrap();
        assert_eq!(kids.len(), 1);
        assert_eq!(kids[0].0, "a");
    }

    #[test]
    fn test_children_canvas() {
        let prop = WzProperty::Canvas(Box::new(CanvasProperty {
            width: 1,
            height: 1,
            format: WzPngFormat::Bgra8888,
            scale: 0,
            properties: vec![("origin".into(), WzProperty::Vector { x: 0, y: 0 })],
            png_data: BlobData::Loaded(vec![]),
        }));
        assert_eq!(prop.children().unwrap().len(), 1);
    }

    #[test]
    fn test_children_video() {
        let prop = WzProperty::Video(Box::new(VideoProperty {
            video_type: 0,
            properties: vec![("fps".into(), WzProperty::Int(30))],
            data_offset: 0,
            data_length: 0,
            mcv_header: None,
            video_data: None,
        }));
        assert_eq!(prop.children().unwrap().len(), 1);
    }

    #[test]
    fn test_wz_property_compact_size() {
        assert!(
            std::mem::size_of::<WzProperty>() <= 32,
            "WzProperty grew to {} bytes",
            std::mem::size_of::<WzProperty>()
        );
        assert!(
            std::mem::size_of::<(String, WzProperty)>() <= 56,
            "(String, WzProperty) grew to {} bytes",
            std::mem::size_of::<(String, WzProperty)>()
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn test_boxed_variants_serde_wire_compat() {
        let canvas = WzProperty::Canvas(Box::new(CanvasProperty {
            width: 2,
            height: 3,
            format: WzPngFormat::Bgra8888,
            scale: 0,
            properties: vec![],
            png_data: BlobData::Loaded(vec![1, 2]),
        }));
        let json = serde_json::to_value(&canvas).unwrap();
        assert_eq!(json["Canvas"]["width"], 2);
        assert_eq!(json["Canvas"]["png_data"], serde_json::json!([1, 2]));
        let roundtrip: WzProperty = serde_json::from_value(json).unwrap();
        assert!(matches!(roundtrip, WzProperty::Canvas(c) if c.width == 2 && c.png_data == [1, 2]));

        let lua = WzProperty::Lua(Box::new(BlobData::Loaded(vec![0x1B, 0x4C])));
        let json = serde_json::to_value(&lua).unwrap();
        assert_eq!(json["Lua"], serde_json::json!([0x1B, 0x4C]));
        let roundtrip: WzProperty = serde_json::from_value(json).unwrap();
        assert!(matches!(roundtrip, WzProperty::Lua(b) if *b == [0x1B, 0x4C]));
    }

    #[test]
    fn test_children_returns_none_for_leaf() {
        assert!(WzProperty::Null.children().is_none());
        assert!(WzProperty::Int(1).children().is_none());
        assert!(WzProperty::String("x".into()).children().is_none());
        assert!(WzProperty::Vector { x: 0, y: 0 }.children().is_none());
    }

    // ── get ────────────────────────────────────────────────────────

    #[test]
    fn test_get_finds_child() {
        let prop = WzProperty::SubProperty {
            properties: vec![
                ("x".into(), WzProperty::Int(10)),
                ("y".into(), WzProperty::Int(20)),
            ],
        };
        assert_eq!(prop.get("x").unwrap().as_int(), Some(10));
        assert_eq!(prop.get("y").unwrap().as_int(), Some(20));
    }

    #[test]
    fn test_get_returns_none_for_missing() {
        let prop = WzProperty::SubProperty {
            properties: vec![("x".into(), WzProperty::Int(10))],
        };
        assert!(prop.get("z").is_none());
    }

    #[test]
    fn test_get_returns_none_on_leaf() {
        assert!(WzProperty::Int(1).get("anything").is_none());
    }

    #[test]
    fn test_ergonomic_accessors_and_get_path() {
        assert_eq!(
            WzProperty::String(" 123 ".into()).as_int_coerced(),
            Some(123)
        );
        assert_eq!(WzProperty::Float(42.9).as_int_coerced(), Some(43));
        assert_eq!(WzProperty::Float(1.5).as_int_coerced(), Some(2));
        assert_eq!(WzProperty::Float(2.5).as_int_coerced(), Some(2));
        assert_eq!(WzProperty::Double(12.5).as_int_coerced(), Some(12));
        assert_eq!(WzProperty::Double(13.5).as_int_coerced(), Some(14));
        assert_eq!(WzProperty::Float(f32::NAN).as_int_coerced(), None);
        assert_eq!(WzProperty::Float(f32::INFINITY).as_int_coerced(), None);
        assert_eq!(WzProperty::Double(f64::NEG_INFINITY).as_int_coerced(), None);
        assert_eq!(WzProperty::Double(1e30).as_int_coerced(), None);
        assert_eq!(WzProperty::String("12.5".into()).as_int_coerced(), Some(12));
        assert_eq!(WzProperty::String("13.5".into()).as_int_coerced(), Some(14));
        assert_eq!(WzProperty::String("-2.6".into()).as_int_coerced(), Some(-3));
        assert_eq!(
            WzProperty::String("2.000000".into()).as_int_coerced(),
            Some(2)
        );
        assert_eq!(WzProperty::String(".5".into()).as_int_coerced(), Some(0));
        assert_eq!(WzProperty::String("1.".into()).as_int_coerced(), Some(1));
        assert_eq!(
            WzProperty::String(i64::MAX.to_string()).as_int_coerced(),
            Some(i64::MAX)
        );
        assert_eq!(
            WzProperty::String(i64::MIN.to_string()).as_int_coerced(),
            Some(i64::MIN)
        );
        assert_eq!(WzProperty::String("abc".into()).as_int_coerced(), None);
        assert_eq!(WzProperty::String("inf".into()).as_int_coerced(), None);
        assert_eq!(WzProperty::String("NaN".into()).as_int_coerced(), None);
        assert_eq!(WzProperty::String("1e3".into()).as_int_coerced(), None);
        assert_eq!(WzProperty::String("0x10".into()).as_int_coerced(), None);
        assert_eq!(WzProperty::String("1,000".into()).as_int_coerced(), None);
        assert_eq!(WzProperty::String(".".into()).as_int_coerced(), None);
        assert_eq!(WzProperty::String("-".into()).as_int_coerced(), None);
        assert_eq!(
            WzProperty::Vector { x: -5, y: 12 }.as_vector(),
            Some((-5, 12))
        );

        let mut root = WzProperty::SubProperty {
            properties: vec![(
                "stand".into(),
                WzProperty::SubProperty {
                    properties: vec![(
                        "0".into(),
                        WzProperty::Canvas(Box::new(CanvasProperty {
                            width: 10,
                            height: 20,
                            format: WzPngFormat::Bgra8888,
                            scale: 0,
                            properties: vec![("origin".into(), WzProperty::Vector { x: 1, y: 2 })],
                            png_data: BlobData::default(),
                        })),
                    )],
                },
            )],
        };

        assert_eq!(
            root.get_path(&["stand", "0", "origin"])
                .and_then(WzProperty::as_vector),
            Some((1, 2))
        );
        assert_eq!(
            root.get_path(&["stand", "0"])
                .and_then(WzProperty::as_canvas)
                .map(|c| (c.width, c.height)),
            Some((10, 20))
        );

        root.children_mut()
            .unwrap()
            .push(("extra".into(), WzProperty::Int(9)));
        assert_eq!(root.get("extra").and_then(WzProperty::as_int), Some(9));
    }

    #[test]
    fn test_resolve_uol_chained_and_cycle_guard() {
        let root = vec![
            (
                "stand".into(),
                WzProperty::SubProperty {
                    properties: vec![("0".into(), WzProperty::Int(777))],
                },
            ),
            (
                "walk".into(),
                WzProperty::SubProperty {
                    properties: vec![
                        ("0".into(), WzProperty::Uol("../stand/0".into())),
                        ("1".into(), WzProperty::Uol("0".into())),
                        ("loop_a".into(), WzProperty::Uol("loop_b".into())),
                        ("loop_b".into(), WzProperty::Uol("loop_a".into())),
                        ("escape".into(), WzProperty::Uol("../../../stand/0".into())),
                    ],
                },
            ),
        ];

        let (resolved_path, target) = resolve_uol_with_path(&root, &["walk", "1"]).unwrap();
        assert_eq!(resolved_path, vec!["stand", "0"]);
        assert_eq!(target.as_int(), Some(777));

        assert_eq!(
            resolve_uol(&root, &["stand", "0"]).and_then(WzProperty::as_int),
            Some(777)
        );
        assert!(resolve_uol(&root, &["walk", "loop_a"]).is_none());
        assert!(resolve_uol(&root, &["walk", "escape"]).is_none());
    }
}
