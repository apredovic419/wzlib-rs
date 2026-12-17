//! WZ image parsing — reads property trees from IMG data blocks.
//!
//! A WZ image is a block of data containing a tree of typed properties.
//! The first byte determines the image format:
//! - 0x73: "Property" image (standard)
//! - 0x1B: Offset-based new format
//! - 0x01: Lua property

use std::io::{Cursor, Read, Seek};
use std::sync::Arc;

use super::binary_reader::WzBinaryReader;
use super::error::{WzError, WzResult};
use super::header::WzHeader;
use super::keys::WzKey;
use super::properties::{
    BlobData, CanvasProperty, RawDataProperty, SoundProperty, VideoProperty, WzProperty,
};
use super::types::WzPngFormat;
use crate::crypto::{WZ_BMSCLASSIC_IV, WZ_GMSIV, WZ_MSEAIV};

const KNOWN_IVS: [[u8; 4]; 3] = [WZ_BMSCLASSIC_IV, WZ_GMSIV, WZ_MSEAIV];

// Validates the root `"Property"` header (`0x73` inline or `0x1B` offset) and
// leaves the reader at the property list count. Some JMS/KMS/CMS files encrypt
// images with a different IV than their directory, so on mismatch we retry the
// other known IVs.
fn locate_root_header<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
    header_byte: u8,
) -> WzResult<()> {
    match header_byte {
        0x73 => {
            let pos_after_header = reader.position()?;
            if let Ok(prop_str) = reader.read_wz_string() {
                if reader.read_u16().ok() == Some(0) && prop_str == "Property" {
                    return Ok(());
                }
            }
            let initial_iv = reader.wz_key.iv();
            let has_custom_user_key = reader.wz_key.has_custom_user_key();
            for &iv in &KNOWN_IVS {
                if !has_custom_user_key && iv == initial_iv {
                    continue;
                }
                reader.wz_key = WzKey::new(iv);
                reader.seek(pos_after_header)?;
                if let Ok(s) = reader.read_wz_string() {
                    if s == "Property" && reader.read_u16().ok() == Some(0) {
                        return Ok(());
                    }
                }
            }
            Err(WzError::InvalidImageHeader(0x73))
        }
        0x1B => {
            let str_offset = reader.read_i32()?;
            let string_pos = offset.wrapping_add(str_offset as i64 as u64);
            let initial_prop = reader.read_string_at_offset(string_pos).ok();
            let val = reader.read_u16()?;
            if val != 0 {
                return Err(WzError::InvalidImageHeader(0x1B));
            }
            if initial_prop.as_deref() == Some("Property") {
                return Ok(());
            }
            let initial_iv = reader.wz_key.iv();
            let has_custom_user_key = reader.wz_key.has_custom_user_key();
            for &iv in &KNOWN_IVS {
                if !has_custom_user_key && iv == initial_iv {
                    continue;
                }
                reader.wz_key = WzKey::new(iv);
                if let Ok(s) = reader.read_string_at_offset(string_pos) {
                    if s == "Property" {
                        return Ok(());
                    }
                }
            }
            Err(WzError::InvalidImageHeader(0x1B))
        }
        other => Err(WzError::InvalidImageHeader(other)),
    }
}

pub fn parse_image<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
) -> WzResult<Vec<(String, WzProperty)>> {
    let offset = reader.position()?; // used for string block resolution (C#'s WzImage.offset)
    let header_byte = reader.read_u8()?;

    match header_byte {
        0x73 | 0x1B => {
            locate_root_header(reader, offset, header_byte)?;
            parse_property_list(reader, offset)
        }
        0x01 => {
            let data = read_lua_data(reader)?;
            Ok(vec![(
                "Script".to_string(),
                WzProperty::Lua(Box::new(data)),
            )])
        }
        other => Err(WzError::InvalidImageHeader(other)),
    }
}

/// Like [`parse_image`], but binary payloads (`Canvas`, `Sound`, `RawData`,
/// `Video`, and `Lua`) are stored as zero-copy [`BlobData::Ref`] slices into
/// `src` rather than copied. `src` must be the exact byte buffer `reader` reads
/// from (index 0 = reader position 0) and must outlive the returned property
/// tree (the `Arc` co-owns it, so this is automatic).
///
/// Use this when parsing large IMGs where most binary payloads are never
/// decoded: it avoids duplicating compressed pixels or audio into the tree.
pub fn parse_image_lazy<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    src: std::sync::Arc<[u8]>,
) -> WzResult<Vec<(String, WzProperty)>> {
    reader.lazy_src = Some(src);
    let result = parse_image(reader);
    reader.lazy_src = None;
    result
}

/// Parse only the single property at `path` within an IMG, **skipping sibling
/// subtrees** instead of materializing the whole tree.
///
/// Each non-matching extended (`0x09`) sibling is skipped by reading its
/// block-size prefix and seeking past it, so reaching a deep node in a large
/// IMG parses only the nodes along `path` (plus a few seeks), not the entire
/// tree. Binary payloads (`Canvas`, `Sound`, `RawData`, `Video`, `Lua`) on the
/// matched subtree are stored lazily as [`BlobData::Ref`] into `src`, same
/// contract as [`parse_image_lazy`].
///
/// Returns `Ok(None)` when `path` is absent (a sibling name never matched, or a
/// non-final component was a leaf or childless container — only `Property`,
/// `Canvas`, `RawData` (`raw_type == 1`), and `Video` carry named children).
/// `path` must be non-empty. Useful for extracting one property from a large
/// IMG that contains many entries (e.g. one item's `info` out of a packed
/// bucket file); for reading a whole tree use [`parse_image`] /
/// [`parse_image_lazy`].
pub fn parse_image_path_lazy<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    src: std::sync::Arc<[u8]>,
    path: &[&str],
) -> WzResult<Option<WzProperty>> {
    reader.lazy_src = Some(src);
    let result = parse_image_path(reader, path);
    reader.lazy_src = None;
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtendedTag {
    Property,
    Canvas,
    Vector,
    Convex,
    Sound,
    Uol,
    RawData,
    Video,
}

impl ExtendedTag {
    fn from_str(s: &str) -> Option<Self> {
        use super::{
            WZ_TYPE_CANVAS, WZ_TYPE_CONVEX, WZ_TYPE_PROPERTY, WZ_TYPE_RAW_DATA, WZ_TYPE_SOUND,
            WZ_TYPE_UOL, WZ_TYPE_VECTOR, WZ_TYPE_VIDEO,
        };
        match s {
            WZ_TYPE_PROPERTY => Some(ExtendedTag::Property),
            WZ_TYPE_CANVAS => Some(ExtendedTag::Canvas),
            WZ_TYPE_VECTOR => Some(ExtendedTag::Vector),
            WZ_TYPE_CONVEX => Some(ExtendedTag::Convex),
            WZ_TYPE_SOUND => Some(ExtendedTag::Sound),
            WZ_TYPE_UOL => Some(ExtendedTag::Uol),
            WZ_TYPE_RAW_DATA => Some(ExtendedTag::RawData),
            WZ_TYPE_VIDEO => Some(ExtendedTag::Video),
            _ => None,
        }
    }
}

// Per-image scratch buffer and 8-slot offset cache for `0x09` extended type tags.
struct ParseCtx {
    scratch: String,
    tag_cache: [(u64, ExtendedTag); 8],
    tag_cache_len: usize,
}

impl ParseCtx {
    fn new() -> Self {
        ParseCtx {
            scratch: String::with_capacity(32),
            tag_cache: [(0, ExtendedTag::Property); 8],
            tag_cache_len: 0,
        }
    }

    #[inline]
    fn lookup_tag(&self, pos: u64) -> Option<ExtendedTag> {
        for &(cached_pos, tag) in &self.tag_cache[..self.tag_cache_len] {
            if cached_pos == pos {
                return Some(tag);
            }
        }
        None
    }

    #[inline]
    fn insert_tag(&mut self, pos: u64, tag: ExtendedTag) {
        if self.tag_cache_len < self.tag_cache.len() {
            self.tag_cache[self.tag_cache_len] = (pos, tag);
            self.tag_cache_len += 1;
        }
    }
}

enum ParsedTag {
    Known(ExtendedTag),
    Unknown(String),
}

fn read_extended_tag<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
    ctx: &mut ParseCtx,
) -> WzResult<ParsedTag> {
    let type_byte = reader.read_u8()?;
    match type_byte {
        0x01 | 0x1B => {
            let str_offset = reader.read_i32()?;
            let pos = offset.wrapping_add(str_offset as i64 as u64);
            if let Some(tag) = ctx.lookup_tag(pos) {
                return Ok(ParsedTag::Known(tag));
            }
            reader.read_string_at_offset_into(pos, &mut ctx.scratch)?;
            if let Some(tag) = ExtendedTag::from_str(&ctx.scratch) {
                ctx.insert_tag(pos, tag);
                Ok(ParsedTag::Known(tag))
            } else {
                Ok(ParsedTag::Unknown(ctx.scratch.clone()))
            }
        }
        0x00 | 0x73 => {
            reader.read_wz_string_into(&mut ctx.scratch)?;
            if let Some(tag) = ExtendedTag::from_str(&ctx.scratch) {
                Ok(ParsedTag::Known(tag))
            } else {
                Ok(ParsedTag::Unknown(ctx.scratch.clone()))
            }
        }
        _ => Err(WzError::Custom(format!(
            "Invalid extended prop type byte: 0x{:02X}",
            type_byte
        ))),
    }
}

/// [`parse_image_path_lazy`] without the zero-copy blob contract: binary
/// payloads on the matched subtree are **copied** out of the reader, so the
/// reader does not have to be an in-memory buffer — a seekable file works, and
/// only the bytes along `path` (plus the block-size seeks past siblings) are
/// ever read.
pub fn parse_image_path<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    path: &[&str],
) -> WzResult<Option<WzProperty>> {
    if path.is_empty() {
        return Err(WzError::Custom("parse_image_path: empty path".into()));
    }
    let offset = locate_root_property_list(reader)?;
    let mut ctx = ParseCtx::new();
    parse_property_list_path(reader, offset, path, &mut ctx)
}

/// Read the IMG header and leave the reader at the root property list's
/// count — the cursor [`parse_property_list`] starts from — returning the
/// image `offset` that string blocks resolve against. Handles both header
/// forms (`0x73` inline string, `0x1B` offset string) and retries the known
/// IVs via `locate_root_header` when the image was encrypted differently from
/// its directory. `0x01` Lua images have no property list and are rejected.
fn locate_root_property_list<R: Read + Seek>(reader: &mut WzBinaryReader<R>) -> WzResult<u64> {
    let offset = reader.position()?;
    let header_byte = reader.read_u8()?;
    locate_root_header(reader, offset, header_byte)?;
    Ok(offset)
}

/// The names of the root property list's children, **without** parsing any
/// of their values: each value is stepped over without decoding, so an
/// extended subtree costs one block-size seek.
///
/// For an IMG with many top-level entries this is a header read plus one seek
/// per entry — a cheap way to learn which keys a file contains before deciding
/// whether a [`parse_image_path`] / [`parse_image_path_lazy`] is worth doing.
pub fn parse_image_root_keys<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
) -> WzResult<Vec<String>> {
    let offset = locate_root_property_list(reader)?;
    let count = reader.read_compressed_int()?;
    if !(0..=super::MAX_PROPERTY_COUNT).contains(&count) {
        return Err(WzError::Custom(format!(
            "Invalid property count: {}",
            count
        )));
    }
    let mut keys = Vec::with_capacity(count as usize);
    for _ in 0..count {
        keys.push(reader.read_string_block(offset)?);
        skip_property_value(reader)?;
    }
    Ok(keys)
}

#[derive(Debug, Clone)]
pub struct ParsedImage {
    pub properties: Vec<(String, WzProperty)>,
    pub detected_iv: [u8; 4],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootEntryIndex {
    pub name: String,
    pub value_offset: u64,
    pub value_size: u64,
}

pub fn parse_image_root_index<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
) -> WzResult<(u64, Vec<RootEntryIndex>)> {
    let offset = locate_root_property_list(reader)?;
    let count = reader.read_compressed_int()?;
    if !(0..=super::MAX_PROPERTY_COUNT).contains(&count) {
        return Err(WzError::Custom(format!(
            "Invalid property count: {}",
            count
        )));
    }
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let name = reader.read_string_block(offset)?;
        let value_offset = reader.position()?;
        skip_property_value(reader)?;
        let value_end = reader.position()?;
        entries.push(RootEntryIndex {
            name,
            value_offset,
            value_size: value_end.saturating_sub(value_offset),
        });
    }
    Ok((offset, entries))
}

pub fn parse_image_value_at<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    image_offset: u64,
    value_offset: u64,
) -> WzResult<Option<WzProperty>> {
    reader.seek(value_offset)?;
    let mut ctx = ParseCtx::new();
    parse_property_value(reader, image_offset, &mut ctx)
}

pub fn parse_image_value_at_lazy<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    src: Arc<[u8]>,
    image_offset: u64,
    value_offset: u64,
) -> WzResult<Option<WzProperty>> {
    reader.lazy_src = Some(src);
    let result = parse_image_value_at(reader, image_offset, value_offset);
    reader.lazy_src = None;
    result
}

/// Detect the 4-byte IV of a standalone `.img` buffer without parsing its tree.
pub fn detect_image_iv(data: &[u8], iv_hint: Option<[u8; 4]>) -> WzResult<[u8; 4]> {
    let iv = iv_hint.unwrap_or(WZ_GMSIV);
    let mut reader =
        WzBinaryReader::new(Cursor::new(data), iv, WzHeader::dummy(data.len() as u64), 0);
    let header_byte = reader.read_u8()?;
    match header_byte {
        0x73 | 0x1B => {
            locate_root_header(&mut reader, 0, header_byte)?;
            Ok(reader.wz_key.iv())
        }
        0x01 => Ok(iv_hint.unwrap_or(WZ_BMSCLASSIC_IV)),
        other => Err(WzError::InvalidImageHeader(other)),
    }
}

pub fn parse_img_bytes(data: &[u8], iv_hint: Option<[u8; 4]>) -> WzResult<ParsedImage> {
    let iv = iv_hint.unwrap_or(WZ_GMSIV);
    let mut reader =
        WzBinaryReader::new(Cursor::new(data), iv, WzHeader::dummy(data.len() as u64), 0);
    let properties = parse_image(&mut reader)?;
    Ok(ParsedImage {
        properties,
        detected_iv: reader.wz_key.iv(),
    })
}

pub fn parse_img_lazy(data: Arc<[u8]>, iv_hint: Option<[u8; 4]>) -> WzResult<ParsedImage> {
    let iv = iv_hint.unwrap_or(WZ_GMSIV);
    let len = data.len() as u64;
    let mut reader = WzBinaryReader::new(Cursor::new(&*data), iv, WzHeader::dummy(len), 0);
    let properties = parse_image_lazy(&mut reader, Arc::clone(&data))?;
    Ok(ParsedImage {
        properties,
        detected_iv: reader.wz_key.iv(),
    })
}

pub fn parse_img_path_lazy(
    data: Arc<[u8]>,
    path: &[&str],
    iv_hint: Option<[u8; 4]>,
) -> WzResult<(Option<WzProperty>, [u8; 4])> {
    let iv = iv_hint.unwrap_or(WZ_GMSIV);
    let len = data.len() as u64;
    let mut reader = WzBinaryReader::new(Cursor::new(&*data), iv, WzHeader::dummy(len), 0);
    let prop = parse_image_path_lazy(&mut reader, Arc::clone(&data), path)?;
    Ok((prop, reader.wz_key.iv()))
}

pub fn parse_img_root_keys(
    data: &[u8],
    iv_hint: Option<[u8; 4]>,
) -> WzResult<(Vec<String>, [u8; 4])> {
    let iv = iv_hint.unwrap_or(WZ_GMSIV);
    let mut reader =
        WzBinaryReader::new(Cursor::new(data), iv, WzHeader::dummy(data.len() as u64), 0);
    let keys = parse_image_root_keys(&mut reader)?;
    Ok((keys, reader.wz_key.iv()))
}

pub fn parse_img_root_index(
    data: &[u8],
    iv_hint: Option<[u8; 4]>,
) -> WzResult<(u64, Vec<RootEntryIndex>, [u8; 4])> {
    let iv = iv_hint.unwrap_or(WZ_GMSIV);
    let mut reader =
        WzBinaryReader::new(Cursor::new(data), iv, WzHeader::dummy(data.len() as u64), 0);
    let (img_offset, entries) = parse_image_root_index(&mut reader)?;
    Ok((img_offset, entries, reader.wz_key.iv()))
}

/// Walk one property list looking for `path[0]`. On a match: if it is the
/// final component, parse and return its value; otherwise descend into it
/// (`Property`, `Canvas`, `RawData` with `raw_type == 1`, or `Video`) and
/// recurse on `path[1..]`. Non-matching children are skipped by
/// `skip_property_value`. Stops as soon as the matched child is handled — later
/// siblings are never read.
fn parse_property_list_path<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
    path: &[&str],
    ctx: &mut ParseCtx,
) -> WzResult<Option<WzProperty>> {
    let count = reader.read_compressed_int()?;
    if !(0..=super::MAX_PROPERTY_COUNT).contains(&count) {
        return Err(WzError::Custom(format!(
            "Invalid property count: {}",
            count
        )));
    }
    let want = path[0];
    for _ in 0..count {
        reader.read_string_block_into(offset, &mut ctx.scratch)?;
        if ctx.scratch == want {
            if path.len() == 1 {
                return parse_property_value(reader, offset, ctx);
            }
            return descend_into_property(reader, offset, &path[1..], ctx);
        }
        skip_property_value(reader)?;
    }
    Ok(None)
}

/// Descend into the just-matched child (whose value bytes start at the reader)
/// when more path remains. Supports `Property`, `Canvas`, `RawData` (`raw_type == 1`),
/// and `Video` containers; leaf or childless nodes return `Ok(None)`.
fn descend_into_property<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
    rest: &[&str],
    ctx: &mut ParseCtx,
) -> WzResult<Option<WzProperty>> {
    if reader.read_u8()? != 0x09 {
        return Ok(None); // a scalar/string — cannot descend by name
    }
    let _block_size = reader.read_u32()?; // we read within the block, not past it
    let tag = match read_extended_tag(reader, offset, ctx)? {
        ParsedTag::Known(t) => t,
        ParsedTag::Unknown(_) => return Ok(None),
    };
    match tag {
        ExtendedTag::Property => {
            let _padding = reader.read_u16()?;
            parse_property_list_path(reader, offset, rest, ctx)
        }
        ExtendedTag::Canvas | ExtendedTag::Video => {
            let _skip = reader.read_u8()?;
            let has_children = reader.read_u8()?;
            if has_children != 1 {
                return Ok(None);
            }
            let _padding = reader.read_u16()?;
            parse_property_list_path(reader, offset, rest, ctx)
        }
        ExtendedTag::RawData => {
            let raw_type = reader.read_u8()?;
            if raw_type != 1 {
                return Ok(None);
            }
            let has_props = reader.read_u8()?;
            if has_props != 1 {
                return Ok(None);
            }
            let _padding = reader.read_u16()?;
            parse_property_list_path(reader, offset, rest, ctx)
        }
        _ => Ok(None),
    }
}

/// Advance the reader past one property value without building it. Mirrors the
/// cursor movement of [`parse_property_value`]; the win is the `0x09` arm,
/// which seeks past the whole extended block (a sibling subtree — another
/// item, an animation frame) using its block-size prefix instead of recursing.
fn skip_property_value<R: Read + Seek>(reader: &mut WzBinaryReader<R>) -> WzResult<()> {
    let prop_type = reader.read_u8()?;
    match prop_type {
        0x00 => {}
        0x02 | 0x0B => {
            reader.read_i16()?;
        }
        0x03 | 0x13 => {
            reader.read_compressed_int()?;
        }
        0x14 => {
            reader.read_compressed_long()?;
        }
        0x04 => {
            if reader.read_u8()? == 0x80 {
                reader.read_f32()?;
            }
        }
        0x05 => {
            reader.read_f64()?;
        }
        0x08 => {
            reader.skip_string_block()?;
        }
        0x09 => {
            let block_size = reader.read_u32()?;
            let end_of_block = reader.position()? + block_size as u64;
            reader.seek(end_of_block)?;
        }
        other => return Err(WzError::UnknownPropertyType(format!("0x{:02X}", other))),
    }
    Ok(())
}

pub fn parse_property_list<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
) -> WzResult<Vec<(String, WzProperty)>> {
    let mut ctx = ParseCtx::new();
    parse_property_list_ctx(reader, offset, &mut ctx)
}

fn parse_property_list_ctx<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
    ctx: &mut ParseCtx,
) -> WzResult<Vec<(String, WzProperty)>> {
    let count = reader.read_compressed_int()?;
    if !(0..=super::MAX_PROPERTY_COUNT).contains(&count) {
        return Err(WzError::Custom(format!(
            "Invalid property count: {}",
            count
        )));
    }
    let mut properties = Vec::with_capacity(count as usize);

    for _ in 0..count {
        let name = reader.read_string_block(offset)?;
        if let Some(prop) = parse_property_value(reader, offset, ctx)? {
            properties.push((name, prop));
        }
        // C# silently drops the property for unknown float indicator bytes,
        // so we skip it here when parse_property_value returns None.
    }

    Ok(properties)
}

// Returns `None` for properties C# silently drops (e.g. unknown float indicators).
fn parse_property_value<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
    ctx: &mut ParseCtx,
) -> WzResult<Option<WzProperty>> {
    let prop_type = reader.read_u8()?;

    match prop_type {
        0x00 => Ok(Some(WzProperty::Null)),

        0x02 | 0x0B => {
            let val = reader.read_i16()?;
            Ok(Some(WzProperty::Short(val)))
        }

        0x03 | 0x13 => {
            let val = reader.read_compressed_int()?;
            Ok(Some(WzProperty::Int(val)))
        }

        0x14 => {
            let val = reader.read_compressed_long()?;
            Ok(Some(WzProperty::Long(val)))
        }

        0x04 => {
            let indicator = reader.read_u8()?;
            match indicator {
                0x80 => Ok(Some(WzProperty::Float(reader.read_f32()?))),
                0x00 => Ok(Some(WzProperty::Float(0.0))),
                // C# silently drops the property for unknown indicator bytes
                // (the `break` exits the case without calling properties.Add).
                _ => Ok(None),
            }
        }

        0x05 => {
            let val = reader.read_f64()?;
            Ok(Some(WzProperty::Double(val)))
        }

        0x08 => {
            let val = reader.read_string_block(offset)?;
            Ok(Some(WzProperty::String(val)))
        }

        0x09 => {
            let block_size = reader.read_u32()?;
            let end_of_block = reader.position()? + block_size as u64;
            let result = parse_extended_property(reader, offset, Some(end_of_block), ctx)?;
            if reader.position()? != end_of_block {
                reader.seek(end_of_block)?;
            }
            Ok(Some(result))
        }

        other => Err(WzError::UnknownPropertyType(format!("0x{:02X}", other))),
    }
}

fn parse_extended_property<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
    end_of_block: Option<u64>,
    ctx: &mut ParseCtx,
) -> WzResult<WzProperty> {
    let tag = match read_extended_tag(reader, offset, ctx)? {
        ParsedTag::Known(tag) => tag,
        ParsedTag::Unknown(other) => return Ok(WzProperty::String(other)),
    };

    match tag {
        ExtendedTag::Property => {
            let _padding = reader.read_u16()?;
            let properties = parse_property_list_ctx(reader, offset, ctx)?;
            Ok(WzProperty::SubProperty { properties })
        }

        ExtendedTag::Canvas => parse_canvas_property(reader, offset, ctx),

        ExtendedTag::Vector => {
            let x = reader.read_compressed_int()?;
            let y = reader.read_compressed_int()?;
            Ok(WzProperty::Vector { x, y })
        }

        ExtendedTag::Convex => {
            let count = reader.read_compressed_int()?;
            if !(0..=super::MAX_CONVEX_POINTS).contains(&count) {
                return Err(WzError::Custom(format!(
                    "Invalid convex point count: {}",
                    count
                )));
            }
            let mut points = Vec::with_capacity(count as usize);
            for i in 0..count {
                points.push((
                    i.to_string(),
                    parse_extended_property(reader, offset, None, ctx)?,
                ));
            }
            Ok(WzProperty::Convex { points })
        }

        ExtendedTag::Sound => parse_sound_property(reader, end_of_block),

        ExtendedTag::Uol => {
            let _skip = reader.read_u8()?;
            let uol_type = reader.read_u8()?;
            let path = match uol_type {
                0x00 => reader.read_wz_string()?,
                0x01 => {
                    let str_offset = reader.read_i32()?;
                    reader.read_string_at_offset(offset.wrapping_add(str_offset as i64 as u64))?
                }
                other => {
                    return Err(WzError::Custom(format!(
                        "Unsupported UOL type: 0x{:02X}",
                        other
                    )));
                }
            };
            Ok(WzProperty::Uol(path))
        }

        ExtendedTag::RawData => {
            let raw_type = reader.read_u8()?;
            let properties = if raw_type == 1 {
                let has_props = reader.read_u8()?;
                if has_props == 1 {
                    let _padding = reader.read_u16()?;
                    parse_property_list_ctx(reader, offset, ctx)?
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            let len = reader.read_compressed_int()?;
            if len < 0 {
                return Err(WzError::Custom(format!("Invalid RawData length: {}", len)));
            }
            let data = read_blob(reader, len as usize)?;
            Ok(WzProperty::RawData(Box::new(RawDataProperty {
                raw_type,
                properties,
                data,
            })))
        }

        ExtendedTag::Video => {
            let _skip = reader.read_u8()?;
            let has_props = reader.read_u8()?;
            let properties = read_optional_properties(reader, offset, has_props, ctx)?;
            let video_type = reader.read_u8()?;
            let data_len = reader.read_compressed_int()?;
            if data_len < 0 {
                return Err(WzError::Custom(format!(
                    "Invalid Video data length: {}",
                    data_len
                )));
            }
            let data_offset = reader.position()?;
            let video_data = read_blob(reader, data_len as usize)?;

            let mcv_header = if video_data.len() >= 36 {
                super::mcv::parse_mcv_header(&video_data[..36]).ok()
            } else {
                None
            };

            Ok(WzProperty::Video(Box::new(VideoProperty {
                video_type,
                properties,
                data_offset,
                data_length: data_len as u32,
                mcv_header,
                video_data: Some(video_data),
            })))
        }
    }
}

fn read_optional_properties<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
    flag: u8,
    ctx: &mut ParseCtx,
) -> WzResult<Vec<(String, WzProperty)>> {
    if flag == 1 {
        let _padding = reader.read_u16()?;
        parse_property_list_ctx(reader, offset, ctx)
    } else {
        Ok(Vec::new())
    }
}

fn read_blob<R: Read + Seek>(reader: &mut WzBinaryReader<R>, len: usize) -> WzResult<BlobData> {
    if len == 0 {
        return Ok(BlobData::Loaded(Vec::new()));
    }
    if let Some(src) = reader.lazy_src.clone() {
        let offset = reader.position()? as usize;
        let end = offset.checked_add(len).ok_or_else(|| {
            WzError::Custom(format!(
                "Blob range overflow: offset={}, len={}",
                offset, len
            ))
        })?;
        if end > src.len() {
            return Err(WzError::Custom(format!(
                "Blob data range {}..{} exceeds source buffer ({} bytes)",
                offset,
                end,
                src.len()
            )));
        }
        reader.seek(end as u64)?;
        Ok(BlobData::Ref { src, offset, len })
    } else {
        Ok(BlobData::Loaded(reader.read_bytes(len)?))
    }
}

fn parse_canvas_property<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    offset: u64,
    ctx: &mut ParseCtx,
) -> WzResult<WzProperty> {
    let _skip = reader.read_u8()?;
    let has_children = reader.read_u8()?;
    let properties = read_optional_properties(reader, offset, has_children, ctx)?;

    let width = reader.read_compressed_int()?;
    let height = reader.read_compressed_int()?;
    let format_low = reader.read_compressed_int()?;
    let format_high = reader.read_compressed_int()?;
    let _zero = reader.read_i32()?; // Always 0

    let raw_data_len = reader.read_i32()?;
    let _header_byte = reader.read_u8()?; // 0x00

    if raw_data_len <= 1 {
        return Err(WzError::Custom(format!(
            "Invalid PNG data length: {}",
            raw_data_len
        )));
    }
    let data_len = (raw_data_len - 1) as usize;
    let png_data = read_blob(reader, data_len)?;

    // The first compressed int (`format_low`) is the full pixel-codec id; the
    // second (`format_high`) is a scale exponent (`format2`), not part of the
    // codec. Image data is stored at `(w >> scale) × (h >> scale)` and is
    // upscaled by `decode_canvas_pixels`. Folding the two together (the old
    // `low + (high << 8)`) silently corrupted scaled canvases.
    let format = WzPngFormat::from_combined(format_low.max(0) as u32);
    let scale = format_high.clamp(0, u8::MAX as i32) as u8;

    Ok(WzProperty::Canvas(Box::new(CanvasProperty {
        width,
        height,
        format,
        scale,
        properties,
        png_data,
    })))
}

const SOUND_HEADER_LEN: usize = 51; // 1B version + 16B majortype + 16B subtype + 2B flags + 16B formattype
const SOUND_FORMATTYPE_OFFSET: usize = 35; // 16-byte formattype GUID at the tail of the 51-byte media header
const WAVE_FORMAT_SIZE: usize = 18; // WAVEFORMATEX base (no extra data)

// Validates WAVEFORMATEX size; if invalid, tries XOR decryption with WzKey.
fn try_decrypt_wave_format(wav_header: &mut [u8], wz_key: &[u8]) -> bool {
    if wav_header.len() < WAVE_FORMAT_SIZE {
        return false;
    }

    let extra_size = u16::from_le_bytes([wav_header[16], wav_header[17]]) as usize;
    if WAVE_FORMAT_SIZE + extra_size == wav_header.len() {
        return false;
    }

    for i in 0..wav_header.len() {
        if i < wz_key.len() {
            wav_header[i] ^= wz_key[i];
        }
    }

    let extra_size = u16::from_le_bytes([wav_header[16], wav_header[17]]) as usize;
    WAVE_FORMAT_SIZE + extra_size == wav_header.len()
}

fn parse_sound_property<R: Read + Seek>(
    reader: &mut WzBinaryReader<R>,
    end_of_block: Option<u64>,
) -> WzResult<WzProperty> {
    let _padding = reader.read_u8()?;
    let sound_data_len = reader.read_compressed_int()?;
    if sound_data_len < 0 {
        return Err(WzError::Custom(format!(
            "Invalid sound data length: {}",
            sound_data_len
        )));
    }
    let declared_len = sound_data_len as usize;
    let duration = reader.read_compressed_int()?;

    let header_off = reader.position()?;
    let sound_header_bytes = reader.read_bytes(SOUND_HEADER_LEN)?;

    // Official tracks without WAVEFORMATEX (e.g. BgmGL.img/Amorianchallenge in both
    // v83 and modern GMS) store GUID_NULL as formattype and begin the audio stream
    // (such as ID3/MP3) right at byte 51, so the block holds exactly 51 + declared_len.
    let has_null_formattype = sound_header_bytes[SOUND_FORMATTYPE_OFFSET..]
        .iter()
        .all(|&b| b == 0);
    let rem_from_header = end_of_block.map(|end| end.saturating_sub(header_off) as usize);
    let header = if has_null_formattype && rem_from_header == Some(SOUND_HEADER_LEN + declared_len)
    {
        sound_header_bytes
    } else {
        let unk1 = reader.read_bytes(1)?;
        let wav_format_len = unk1[0] as usize;
        let mut wav_format_bytes = reader.read_bytes(wav_format_len)?;

        let key_slice = reader.wz_key.get_slice(0, wav_format_len.max(1));
        try_decrypt_wave_format(&mut wav_format_bytes, key_slice);

        let mut header = Vec::with_capacity(SOUND_HEADER_LEN + 1 + wav_format_len);
        header.extend_from_slice(&sound_header_bytes);
        header.extend_from_slice(&unk1);
        header.extend_from_slice(&wav_format_bytes);
        header
    };

    // Clamp to the enclosing 0x09 block boundary: some repacked v83 IMGs truncated
    // each clip's payload by len(header) while leaving sound_data_len at its original
    // value, which would otherwise overread into the next sibling or EOF on the last.
    let audio_off = reader.position()?;
    let audio_len = match end_of_block {
        Some(end) => declared_len.min(end.saturating_sub(audio_off) as usize),
        None => declared_len,
    };
    let audio_data = read_blob(reader, audio_len)?;

    Ok(WzProperty::Sound(Box::new(SoundProperty {
        duration_ms: duration,
        data: audio_data,
        header,
    })))
}

fn read_lua_data<R: Read + Seek>(reader: &mut WzBinaryReader<R>) -> WzResult<BlobData> {
    let len = reader.read_compressed_int()?;
    if len < 0 {
        return Err(WzError::Custom(format!("Invalid Lua length: {}", len)));
    }
    read_blob(reader, len as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wz::test_utils::*;

    /// Encode an ASCII string with a specific IV's key (for testing IV fallback).
    fn encode_ascii_with_iv(s: &str, iv: [u8; 4]) -> Vec<u8> {
        let len = s.len();
        assert!(len > 0 && len < 128);
        let mut key = WzKey::new(iv);
        key.ensure_size(len);
        let indicator = -(len as i8);
        let mut out = vec![indicator as u8];
        let mut mask: u8 = 0xAA;
        for (i, b) in s.bytes().enumerate() {
            out.push(b ^ mask ^ key[i]);
            mask = mask.wrapping_add(1);
        }
        out
    }

    /// Build a 0x73 Property header encrypted with the given IV.
    fn property_image_header_with_iv(iv: [u8; 4]) -> Vec<u8> {
        let mut out = vec![0x73u8];
        out.extend_from_slice(&encode_ascii_with_iv("Property", iv));
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    // ── Header dispatch ────────────────────────────────────────────

    #[test]
    fn test_parse_image_0x73_iv_fallback() {
        // Image encrypted with GMS key, but reader starts with BMS (zero) key
        let mut data = property_image_header_with_iv(WZ_GMSIV);
        data.push(0); // count = 0

        let mut reader = make_reader(data);
        // reader was constructed with [0;4] (BMS), but image uses GMS key
        let props = parse_image(&mut reader).unwrap();
        assert!(props.is_empty());
    }

    #[test]
    fn test_parse_image_0x73_iv_fallback_ems() {
        // Image encrypted with EMS key, reader starts with BMS key
        let mut data = property_image_header_with_iv(WZ_MSEAIV);
        data.push(0);

        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert!(props.is_empty());
    }

    #[test]
    fn test_parse_image_0x73_empty_property_list() {
        let mut data = property_image_header();
        data.push(0); // count = 0
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert!(props.is_empty());
    }

    #[test]
    fn test_parse_image_invalid_header() {
        let data = vec![0xFF];
        let mut reader = make_reader(data);
        let err = parse_image(&mut reader).unwrap_err();
        matches!(err, WzError::InvalidImageHeader(0xFF));
    }

    #[test]
    fn test_parse_image_lua() {
        // Header 0x01 → Lua: compressed_int(len) + bytes
        let lua_bytes = b"print('hello')";
        let mut data = vec![0x01u8];
        data.push(lua_bytes.len() as u8); // compressed int = len
        data.extend_from_slice(lua_bytes);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props.len(), 1);
        assert_eq!(props[0].0, "Script");
        if let WzProperty::Lua(ref d) = props[0].1 {
            assert_eq!(d.as_bytes(), lua_bytes);
        } else {
            panic!("Expected Lua property");
        }
    }

    // ── Null property (marker 0x00) ────────────────────────────────

    #[test]
    fn test_parse_null_property() {
        let data = build_image_with_property("n", &[0x00]);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props.len(), 1);
        assert_eq!(props[0].0, "n");
        assert!(matches!(props[0].1, WzProperty::Null));
    }

    // ── Short property (marker 0x02) ───────────────────────────────

    #[test]
    fn test_parse_short_property() {
        let mut value = vec![0x02u8];
        value.extend_from_slice(&42i16.to_le_bytes());
        let data = build_image_with_property("s", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props[0].1.as_int(), Some(42));
    }

    // ── Int property (marker 0x03) ─────────────────────────────────

    #[test]
    fn test_parse_int_property_small() {
        // Compressed int: indicator=99 → value=99
        let value = vec![0x03u8, 99];
        let data = build_image_with_property("i", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props[0].1.as_int(), Some(99));
    }

    #[test]
    fn test_parse_int_property_large() {
        // Compressed int: indicator=0x80 + i32
        let mut value = vec![0x03u8, 0x80];
        value.extend_from_slice(&100_000i32.to_le_bytes());
        let data = build_image_with_property("i", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props[0].1.as_int(), Some(100_000));
    }

    // ── Long property (marker 0x14) ────────────────────────────────

    #[test]
    fn test_parse_long_property() {
        let mut value = vec![0x14u8, 0x80]; // indicator -128 → read i64
        value.extend_from_slice(&9_999_999i64.to_le_bytes());
        let data = build_image_with_property("l", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props[0].1.as_int(), Some(9_999_999));
    }

    // ── Float property (marker 0x04) ───────────────────────────────

    #[test]
    fn test_parse_float_property_value() {
        let mut value = vec![0x04u8, 0x80]; // indicator 0x80 → read f32
        value.extend_from_slice(&1.5f32.to_le_bytes());
        let data = build_image_with_property("f", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        let v = props[0].1.as_float().unwrap();
        assert!((v - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn test_parse_float_property_zero() {
        let value = vec![0x04u8, 0x00]; // indicator 0x00 → Float(0.0)
        let data = build_image_with_property("f", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props[0].1.as_float(), Some(0.0));
    }

    #[test]
    fn test_parse_float_property_unknown_indicator_skipped() {
        // indicator 0x42 → property silently dropped (returns None)
        let value = vec![0x04u8, 0x42];
        let data = build_image_with_property("f", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        // Property was skipped, so it should not appear
        assert!(props.is_empty());
    }

    // ── Double property (marker 0x05) ──────────────────────────────

    #[test]
    fn test_parse_double_property() {
        let mut value = vec![0x05u8];
        value.extend_from_slice(&3.14f64.to_le_bytes());
        let data = build_image_with_property("d", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        let v = props[0].1.as_float().unwrap();
        assert!((v - 3.14).abs() < f64::EPSILON);
    }

    // ── String property (marker 0x08) ──────────────────────────────

    #[test]
    fn test_parse_string_property() {
        let mut value = vec![0x08u8];
        value.extend_from_slice(&string_block("hello"));
        let data = build_image_with_property("str", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props[0].1.as_str(), Some("hello"));
    }

    // ── Vector extended property (marker 0x09) ─────────────────────

    #[test]
    fn test_parse_vector_property() {
        // Extended: block_size(u32) + type_byte(0x73) + "Shape2D#Vector2D" string + x + y
        let mut inner = vec![0x73u8]; // inline type name
        inner.extend_from_slice(&encode_wz_ascii("Shape2D#Vector2D"));
        inner.push(10); // x = 10 (compressed int)
        inner.push(20); // y = 20 (compressed int)

        let mut value = vec![0x09u8];
        value.extend_from_slice(&(inner.len() as u32).to_le_bytes()); // block_size
        value.extend_from_slice(&inner);

        let data = build_image_with_property("v", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        if let WzProperty::Vector { x, y } = &props[0].1 {
            assert_eq!(*x, 10);
            assert_eq!(*y, 20);
        } else {
            panic!("Expected Vector, got {:?}", props[0].1);
        }
    }

    // ── Multiple properties ────────────────────────────────────────

    #[test]
    fn test_parse_multiple_properties() {
        let mut data = property_image_header();
        data.push(3); // count = 3

        // Property 1: "a" = Null
        data.extend_from_slice(&string_block("a"));
        data.push(0x00);

        // Property 2: "b" = Short(7)
        data.extend_from_slice(&string_block("b"));
        data.push(0x02);
        data.extend_from_slice(&7i16.to_le_bytes());

        // Property 3: "c" = Int(42)
        data.extend_from_slice(&string_block("c"));
        data.push(0x03);
        data.push(42); // compressed int = 42

        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props.len(), 3);
        assert_eq!(props[0].0, "a");
        assert!(matches!(props[0].1, WzProperty::Null));
        assert_eq!(props[1].0, "b");
        assert_eq!(props[1].1.as_int(), Some(7));
        assert_eq!(props[2].0, "c");
        assert_eq!(props[2].1.as_int(), Some(42));
    }

    // ── Path (partial) parse — parse_image_path_lazy ───────────────

    /// A small compressed-int property value (`|v| < 128`).
    fn int_value(v: i32) -> Vec<u8> {
        vec![0x03u8, v as i8 as u8]
    }

    /// A `Property` SubProperty value from a child name→value list.
    fn subproperty(children: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut content = vec![0u8, 0u8]; // u16 padding read by WZ_TYPE_PROPERTY
        content.push(children.len() as u8); // count (compressed int, small)
        for (name, value) in children {
            content.extend_from_slice(&string_block(name));
            content.extend_from_slice(value);
        }
        build_extended_property("Property", &content)
    }

    /// Root tree:  first=Int(1), target={ junk={x:100}, info={icon:7, price:99} }, last=Int(2).
    /// `target` is reached by skipping the scalar `first`; `info` is reached by
    /// skipping the 0x09 SubProperty `junk` via its block-size — exercising the
    /// sibling-skip seek path.
    fn nested_path_image() -> Vec<u8> {
        let mut data = property_image_header();
        data.push(3); // count
        data.extend_from_slice(&string_block("first"));
        data.extend_from_slice(&int_value(1));
        data.extend_from_slice(&string_block("target"));
        data.extend_from_slice(&subproperty(&[
            ("junk", subproperty(&[("x", int_value(100))])),
            (
                "info",
                subproperty(&[("icon", int_value(7)), ("price", int_value(99))]),
            ),
        ]));
        data.extend_from_slice(&string_block("last"));
        data.extend_from_slice(&int_value(2));
        data
    }

    #[test]
    fn parse_image_path_reaches_nested_leaf_skipping_siblings() {
        let data = nested_path_image();
        let src: std::sync::Arc<[u8]> = std::sync::Arc::from(data.clone().into_boxed_slice());

        let mut reader = make_reader(data.clone());
        let node =
            parse_image_path_lazy(&mut reader, src.clone(), &["target", "info", "icon"]).unwrap();
        assert!(
            matches!(node, Some(WzProperty::Int(7))),
            "must reach the leaf past the scalar `first` + the 0x09 `junk` sibling, got {node:?}"
        );

        // A non-final match returns the whole matched SubProperty.
        let mut reader = make_reader(data.clone());
        let info = parse_image_path_lazy(&mut reader, src.clone(), &["target", "info"])
            .unwrap()
            .expect("info present");
        match info {
            WzProperty::SubProperty { properties } => {
                assert_eq!(properties.len(), 2, "info has icon + price");
                assert_eq!(properties[0].0, "icon");
            }
            other => panic!("expected SubProperty, got {other:?}"),
        }
    }

    #[test]
    fn parse_image_path_returns_none_for_absent_paths() {
        let data = nested_path_image();
        let src: std::sync::Arc<[u8]> = std::sync::Arc::from(data.clone().into_boxed_slice());
        for path in [
            &["target", "info", "missing"][..],
            &["target", "nope"][..],
            &["nope"][..],
            &["first", "x"][..], // can't descend into a scalar
        ] {
            let mut reader = make_reader(data.clone());
            assert!(
                parse_image_path_lazy(&mut reader, src.clone(), path)
                    .unwrap()
                    .is_none(),
                "absent path {path:?} must be None"
            );
        }
    }

    #[test]
    fn parse_image_path_matches_full_parse_at_that_path() {
        // The partial result must equal what a full parse holds at the path.
        let data = nested_path_image();
        let src: std::sync::Arc<[u8]> = std::sync::Arc::from(data.clone().into_boxed_slice());

        let mut reader = make_reader(data.clone());
        let full = parse_image(&mut reader).unwrap();
        let target = &full.iter().find(|(n, _)| n == "target").unwrap().1;
        let info = target
            .children()
            .unwrap()
            .iter()
            .find(|(n, _)| n == "info")
            .unwrap();
        let icon_full = info
            .1
            .children()
            .unwrap()
            .iter()
            .find(|(n, _)| n == "icon")
            .unwrap();
        assert_eq!(icon_full.1.as_int(), Some(7));

        let mut reader = make_reader(data.clone());
        let icon_partial =
            parse_image_path_lazy(&mut reader, src, &["target", "info", "icon"]).unwrap();
        assert_eq!(icon_partial.and_then(|p| p.as_int()), icon_full.1.as_int());
    }

    // ── Canvas property ───────────────────────────────────────────

    #[test]
    fn test_parse_canvas_property_no_children() {
        let png_payload = vec![0xAA, 0xBB, 0xCC]; // 3 bytes of fake PNG data
        let raw_data_len: i32 = png_payload.len() as i32 + 1; // +1 for header byte

        let mut inner = Vec::new();
        inner.push(0x00); // _skip byte
        inner.push(0x00); // has_children = 0 (no sub-properties)
        inner.push(4); // width = 4 (compressed int)
        inner.push(8); // height = 8 (compressed int)
        inner.push(2); // format_low = 2 → Bgra8888 (compressed int)
        inner.push(0); // format_high = 0 (compressed int)
        inner.extend_from_slice(&0i32.to_le_bytes()); // _zero
        inner.extend_from_slice(&raw_data_len.to_le_bytes()); // raw_data_len
        inner.push(0x00); // header byte
        inner.extend_from_slice(&png_payload);

        let value = build_extended_property("Canvas", &inner);
        let data = build_image_with_property("img", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();

        assert_eq!(props.len(), 1);
        assert_eq!(props[0].0, "img");
        if let WzProperty::Canvas(c) = &props[0].1 {
            assert_eq!(c.width, 4);
            assert_eq!(c.height, 8);
            assert_eq!(c.format, WzPngFormat::Bgra8888);
            assert!(c.properties.is_empty());
            assert_eq!(c.png_data.as_bytes(), &png_payload[..]);
        } else {
            panic!("Expected Canvas, got {:?}", props[0].1);
        }
    }

    #[test]
    fn test_parse_canvas_property_with_children() {
        let png_payload = vec![0xDD, 0xEE];
        let raw_data_len: i32 = png_payload.len() as i32 + 1;

        let mut inner = Vec::new();
        inner.push(0x00); // _skip byte
        inner.push(0x01); // has_children = 1
        inner.extend_from_slice(&0u16.to_le_bytes()); // _padding
                                                      // Child property list: count=1, name="delay", type=0x03(Int), value=100
        inner.push(1); // count
        inner.extend_from_slice(&string_block("delay"));
        inner.push(0x03); // Int marker
        inner.push(100); // compressed int = 100
                         // PNG fields
        inner.push(16); // width = 16
        inner.push(16); // height = 16
        inner.push(1); // format_low = 1 → Bgra4444
        inner.push(0); // format_high = 0
        inner.extend_from_slice(&0i32.to_le_bytes());
        inner.extend_from_slice(&raw_data_len.to_le_bytes());
        inner.push(0x00);
        inner.extend_from_slice(&png_payload);

        let value = build_extended_property("Canvas", &inner);
        let data = build_image_with_property("icon", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();

        if let WzProperty::Canvas(c) = &props[0].1 {
            assert_eq!(c.width, 16);
            assert_eq!(c.height, 16);
            assert_eq!(c.format, WzPngFormat::Bgra4444);
            assert_eq!(c.properties.len(), 1);
            assert_eq!(c.properties[0].0, "delay");
            assert_eq!(c.properties[0].1.as_int(), Some(100));
        } else {
            panic!("Expected Canvas");
        }
    }

    #[test]
    fn test_parse_canvas_lazy_zero_copy() {
        use std::sync::Arc;

        let png_payload = vec![0xAA, 0xBB, 0xCC, 0xDD];
        let raw_data_len: i32 = png_payload.len() as i32 + 1;

        let mut inner = Vec::new();
        inner.push(0x00); // _skip
        inner.push(0x00); // has_children = 0
        inner.push(4); // width
        inner.push(8); // height
        inner.push(2); // format_low → Bgra8888
        inner.push(0); // format_high
        inner.extend_from_slice(&0i32.to_le_bytes()); // _zero
        inner.extend_from_slice(&raw_data_len.to_le_bytes());
        inner.push(0x00); // header byte
        inner.extend_from_slice(&png_payload);

        let value = build_extended_property("Canvas", &inner);
        let data = build_image_with_property("img", &value);

        // Eager parse (baseline) and lazy parse must agree on the decoded bytes.
        let eager = parse_image(&mut make_reader(data.clone())).unwrap();
        let src: Arc<[u8]> = Arc::from(data.clone());
        let mut reader = make_reader(data);
        let lazy = parse_image_lazy(&mut reader, src.clone()).unwrap();

        let eager_png = match &eager[0].1 {
            WzProperty::Canvas(c) => &c.png_data,
            _ => panic!("Expected Canvas"),
        };
        match &lazy[0].1 {
            WzProperty::Canvas(c) => {
                assert_eq!(c.width, 4);
                assert_eq!(c.height, 8);
                // Lazy must be a zero-copy Ref, not an owned copy.
                assert!(
                    matches!(c.png_data, BlobData::Ref { .. }),
                    "lazy parse should produce BlobData::Ref"
                );
                // The Ref must point at the same bytes within the shared buffer.
                assert_eq!(c.png_data.as_bytes(), &png_payload[..]);
                assert_eq!(c.png_data.as_bytes(), eager_png.as_bytes());
                if let BlobData::Ref {
                    src: ref_src,
                    offset,
                    len,
                } = &c.png_data
                {
                    assert!(
                        Arc::ptr_eq(ref_src, &src),
                        "Ref should share the source Arc"
                    );
                    assert_eq!(&src[*offset..*offset + *len], &png_payload[..]);
                }
            }
            _ => panic!("Expected Canvas"),
        }
    }

    #[test]
    fn test_parse_canvas_invalid_data_len() {
        let mut inner = Vec::new();
        inner.push(0x00); // _skip
        inner.push(0x00); // has_children = 0
        inner.push(1); // width
        inner.push(1); // height
        inner.push(2); // format_low
        inner.push(0); // format_high
        inner.extend_from_slice(&0i32.to_le_bytes());
        inner.extend_from_slice(&0i32.to_le_bytes()); // raw_data_len = 0 (invalid, must be > 1)
        inner.push(0x00);

        let value = build_extended_property("Canvas", &inner);
        let data = build_image_with_property("bad", &value);
        let mut reader = make_reader(data);
        let err = parse_image(&mut reader).unwrap_err();
        assert!(matches!(err, WzError::Custom(_)));
    }

    // ── Sound property ────────────────────────────────────────────

    #[test]
    fn test_parse_sound_property() {
        let audio_data = vec![0x01, 0x02, 0x03, 0x04]; // 4 bytes fake audio
        let sound_header = vec![0xAA; SOUND_HEADER_LEN]; // 51 bytes
        let wav_format_len: u8 = 4;
        let wav_format = vec![0xBB; wav_format_len as usize];

        let mut inner = Vec::new();
        inner.push(0x00); // _padding
        inner.push(audio_data.len() as u8); // sound_data_len (compressed int)
        inner.push(100); // duration = 100ms (compressed int)
                         // Data from header_off onward:
        inner.extend_from_slice(&sound_header); // 51 bytes
        inner.push(wav_format_len); // wav_format_len byte (also read as unk1)
        inner.extend_from_slice(&wav_format); // wav_format_len bytes
        inner.extend_from_slice(&audio_data); // sound_data_len bytes

        let value = build_extended_property("Sound_DX8", &inner);
        let data = build_image_with_property("snd", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();

        assert_eq!(props.len(), 1);
        assert_eq!(props[0].0, "snd");
        if let WzProperty::Sound(s) = &props[0].1 {
            assert_eq!(s.duration_ms, 100);
            assert_eq!(s.data, audio_data);
            // header = sound_header(51) + unk1(1) + wav_format(wav_format_len)
            assert_eq!(
                s.header.len(),
                SOUND_HEADER_LEN + 1 + wav_format_len as usize
            );
        } else {
            panic!("Expected Sound, got {:?}", props[0].1);
        }
    }

    #[test]
    fn test_parse_sound_property_zero_wav_format() {
        let audio_data = vec![0xFF; 2];
        let sound_header = vec![0x00; SOUND_HEADER_LEN];
        let wav_format_len: u8 = 0;

        let mut inner = Vec::new();
        inner.push(0x00); // _padding
        inner.push(audio_data.len() as u8);
        inner.push(50); // duration = 50ms
        inner.extend_from_slice(&sound_header);
        inner.push(wav_format_len); // unk1 / wav_format_len = 0
                                    // no wav_format bytes
        inner.extend_from_slice(&audio_data);

        let value = build_extended_property("Sound_DX8", &inner);
        let data = build_image_with_property("s2", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();

        if let WzProperty::Sound(s) = &props[0].1 {
            assert_eq!(s.duration_ms, 50);
            assert_eq!(s.data, audio_data);
            // header = 51 bytes + 1 byte unk1 + 0 wav_format bytes
            assert_eq!(s.header.len(), SOUND_HEADER_LEN + 1);
        } else {
            panic!("Expected Sound");
        }
    }

    #[test]
    fn test_parse_sound_property_clamped_to_block_end() {
        // Two consecutive truncated Sound_DX8 nodes (like repacked v83 Mob.img / Bgm*.img):
        // declared length exceeds the actual payload in the 0x09 block by len(header).
        // The first node must not overread into the second, and the final node must not hit EOF.
        let build_truncated_sound = |actual_audio: &[u8], header_extra: usize| {
            let mut sound_header = vec![0xAA; SOUND_HEADER_LEN];
            sound_header[0] = 0x02;
            let header_len = SOUND_HEADER_LEN + 1 + header_extra;
            let declared_len = (actual_audio.len() + header_len) as i32;

            let mut inner = Vec::new();
            inner.push(0x00); // _padding
            inner.push(0x80); // compressed i32
            inner.extend_from_slice(&declared_len.to_le_bytes());
            inner.push(0); // duration = 0
            inner.extend_from_slice(&sound_header);
            inner.push(header_extra as u8);
            inner.extend(std::iter::repeat_n(0xBB, header_extra));
            inner.extend_from_slice(actual_audio);
            build_extended_property("Sound_DX8", &inner)
        };

        let first_audio = vec![0xFF, 0xF3, 0x30, 0xC4, 0x11, 0x22];
        let second_audio = vec![0xFF, 0xF3, 0x30, 0xC4, 0x33, 0x44, 0x55];
        let v1 = build_truncated_sound(&first_audio, 30);
        let v2 = build_truncated_sound(&second_audio, 18);

        let mut img = property_image_header();
        img.push(2); // 2 root properties
        img.push(0x00);
        img.extend_from_slice(&encode_wz_ascii("first"));
        img.extend_from_slice(&v1);
        img.push(0x00);
        img.extend_from_slice(&encode_wz_ascii("last"));
        img.extend_from_slice(&v2);

        // Full-tree parse
        let mut reader = make_reader(img.clone());
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props.len(), 2);
        match &props[0].1 {
            WzProperty::Sound(s) => {
                assert_eq!(s.header.len(), 82);
                assert_eq!(s.data, first_audio);
            }
            other => panic!("Expected Sound for first, got {:?}", other),
        }
        match &props[1].1 {
            WzProperty::Sound(s) => {
                assert_eq!(s.header.len(), 70);
                assert_eq!(s.data, second_audio);
            }
            other => panic!("Expected Sound for last, got {:?}", other),
        }

        // Targeted path parse (both eager and lazy) on both first and EOF-adjacent last node
        let mut reader = make_reader(img.clone());
        let found_first = parse_image_path(&mut reader, &["first"]).unwrap().unwrap();
        assert!(matches!(found_first, WzProperty::Sound(ref s) if s.data == first_audio));

        let src: std::sync::Arc<[u8]> = std::sync::Arc::from(img.into_boxed_slice());
        let mut reader = make_reader(src.to_vec());
        let found_last = parse_image_path_lazy(&mut reader, src, &["last"])
            .unwrap()
            .unwrap();
        assert!(
            matches!(found_last, WzProperty::Sound(ref s) if s.data == second_audio && s.data.is_lazy())
        );
    }

    #[test]
    fn test_parse_sound_property_without_wave_format() {
        // BgmGL.img/Amorianchallenge layout: 51-byte header with GUID_NULL formattype
        // followed directly by an ID3-tagged MP3 (byte 51 is 'I' = 0x49 = 73, NOT wav_format_len).
        let mut sound_header = vec![0x00; SOUND_HEADER_LEN];
        sound_header[0] = 0x01;
        sound_header[1] = 0x83; // MEDIATYPE_Stream prefix
        sound_header[33] = 0x01;
        sound_header[34] = 0x01;
        // bytes [35..51] remain zero (GUID_NULL)

        let audio_data = b"ID3\x03\x00\x00\x00\x00\x00\x00\xff\xfb\xd2\x00".to_vec();
        let mut inner = Vec::new();
        inner.push(0x00); // _padding
        inner.push(audio_data.len() as u8);
        inner.push(0x80); // compressed i32 duration
        inner.extend_from_slice(&168_081i32.to_le_bytes());
        inner.extend_from_slice(&sound_header);
        inner.extend_from_slice(&audio_data);

        let snd_val = build_extended_property("Sound_DX8", &inner);

        let mut img = property_image_header();
        img.push(2);
        img.push(0x00);
        img.extend_from_slice(&encode_wz_ascii("Amorianchallenge"));
        img.extend_from_slice(&snd_val);
        // Trailing sibling to ensure no overread past block_end
        img.push(0x00);
        img.extend_from_slice(&encode_wz_ascii("next"));
        img.push(0x03);
        img.push(42);

        let mut reader = make_reader(img);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props.len(), 2);
        match &props[0].1 {
            WzProperty::Sound(s) => {
                assert_eq!(s.duration_ms, 168_081);
                assert_eq!(s.header.len(), SOUND_HEADER_LEN);
                assert_eq!(s.header, sound_header);
                assert_eq!(s.data, audio_data);
            }
            other => panic!("Expected Sound, got {:?}", other),
        }
        assert_eq!(props[1].0, "next");
        assert_eq!(props[1].1.as_int(), Some(42));
    }

    #[test]
    fn test_parse_sound_property_negative_length_errors() {
        let mut inner = Vec::new();
        inner.push(0x00); // _padding
        inner.push((-1i8) as u8); // sound_data_len = -1
        inner.push(0); // duration
        inner.extend_from_slice(&[0u8; SOUND_HEADER_LEN]);

        let value = build_extended_property("Sound_DX8", &inner);
        let data = build_image_with_property("bad", &value);
        let mut reader = make_reader(data);
        let err = parse_image(&mut reader).unwrap_err();
        assert!(matches!(err, WzError::Custom(_)));
    }

    // ── UOL property ──────────────────────────────────────────────

    #[test]
    fn test_parse_uol_property_inline() {
        let mut inner = Vec::new();
        inner.push(0x00); // _skip byte
        inner.push(0x00); // uol_type = 0x00 (inline WZ string)
        inner.extend_from_slice(&encode_wz_ascii("../stand/0"));

        let value = build_extended_property("UOL", &inner);
        let data = build_image_with_property("link", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();

        assert_eq!(props.len(), 1);
        assert_eq!(props[0].0, "link");
        if let WzProperty::Uol(path) = &props[0].1 {
            assert_eq!(path, "../stand/0");
        } else {
            panic!("Expected Uol, got {:?}", props[0].1);
        }
    }

    #[test]
    fn test_parse_uol_unsupported_type() {
        let mut inner = Vec::new();
        inner.push(0x00); // _skip
        inner.push(0x99); // unsupported uol_type

        let value = build_extended_property("UOL", &inner);
        let data = build_image_with_property("bad", &value);
        let mut reader = make_reader(data);
        let err = parse_image(&mut reader).unwrap_err();
        assert!(matches!(err, WzError::Custom(_)));
    }

    // ── Convex property ───────────────────────────────────────────

    #[test]
    fn test_parse_convex_property() {
        let mut inner = Vec::new();
        inner.push(2); // count = 2 points
                       // Point 1: extended Vector
        inner.push(0x73);
        inner.extend_from_slice(&encode_wz_ascii("Shape2D#Vector2D"));
        inner.push(1); // x = 1
        inner.push(2); // y = 2
                       // Point 2: extended Vector
        inner.push(0x73);
        inner.extend_from_slice(&encode_wz_ascii("Shape2D#Vector2D"));
        inner.push(3); // x = 3
        inner.push(4); // y = 4

        let value = build_extended_property("Shape2D#Convex2D", &inner);
        let data = build_image_with_property("cv", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();

        if let WzProperty::Convex { points } = &props[0].1 {
            assert_eq!(points.len(), 2);
            assert!(matches!(points[0].1, WzProperty::Vector { x: 1, y: 2 }));
            assert!(matches!(points[1].1, WzProperty::Vector { x: 3, y: 4 }));
        } else {
            panic!("Expected Convex");
        }
    }

    // ── SubProperty extended ──────────────────────────────────────

    #[test]
    fn test_parse_sub_property_extended() {
        let mut inner = Vec::new();
        inner.extend_from_slice(&0u16.to_le_bytes()); // _padding
        inner.push(1); // count = 1
        inner.extend_from_slice(&string_block("val"));
        inner.push(0x00); // Null property

        let value = build_extended_property("Property", &inner);
        let data = build_image_with_property("sub", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();

        if let WzProperty::SubProperty { properties, .. } = &props[0].1 {
            assert_eq!(properties.len(), 1);
            assert_eq!(properties[0].0, "val");
            assert!(matches!(properties[0].1, WzProperty::Null));
        } else {
            panic!("Expected SubProperty");
        }
    }

    // ── try_decrypt_wave_format ───────────────────────────────────

    #[test]
    fn test_try_decrypt_wave_format_already_valid() {
        // Build a valid WAVEFORMATEX: extra_size = 0, total = 18 bytes
        let mut wav = vec![0u8; WAVE_FORMAT_SIZE];
        wav[16] = 0;
        wav[17] = 0; // extra_size = 0
        let key = vec![0xFF; 18];
        let original = wav.clone();
        let result = try_decrypt_wave_format(&mut wav, &key);
        assert!(!result); // No decryption needed
        assert_eq!(wav, original); // Data unchanged
    }

    #[test]
    fn test_try_decrypt_wave_format_too_short() {
        let mut wav = vec![0u8; 10]; // < WAVE_FORMAT_SIZE
        let result = try_decrypt_wave_format(&mut wav, &[]);
        assert!(!result);
    }

    #[test]
    fn test_try_decrypt_wave_format_decrypts() {
        // Build a WAVEFORMATEX with extra_size=2, total=20 bytes
        let mut plain = vec![0u8; 20];
        plain[16] = 2;
        plain[17] = 0; // extra_size = 2 → 18 + 2 = 20 ✓

        // Encrypt with a key
        let key = vec![0x55u8; 20];
        let mut encrypted: Vec<u8> = plain.iter().zip(key.iter()).map(|(a, b)| a ^ b).collect();

        // Verify encrypted version is NOT valid before decryption
        let extra_before = u16::from_le_bytes([encrypted[16], encrypted[17]]) as usize;
        assert_ne!(WAVE_FORMAT_SIZE + extra_before, encrypted.len());

        let result = try_decrypt_wave_format(&mut encrypted, &key);
        assert!(result);
        assert_eq!(encrypted, plain); // Decrypted back to original
    }

    // ── Error cases ────────────────────────────────────────────────

    #[test]
    fn test_parse_unknown_property_type_error() {
        let value = vec![0xFEu8]; // unknown marker
        let data = build_image_with_property("x", &value);
        let mut reader = make_reader(data);
        let err = parse_image(&mut reader).unwrap_err();
        matches!(err, WzError::UnknownPropertyType(_));
    }

    #[test]
    fn test_parse_invalid_property_count() {
        let mut data = property_image_header();
        // Compressed int for 600,000: indicator=0x80 + i32
        data.push(0x80);
        data.extend_from_slice(&600_000i32.to_le_bytes());
        let mut reader = make_reader(data);
        let err = parse_image(&mut reader).unwrap_err();
        matches!(err, WzError::Custom(_));
    }

    #[test]
    fn test_parse_extended_invalid_type_byte() {
        // Extended property with invalid type byte (not 0x00, 0x01, 0x1B, 0x73)
        let inner = vec![0xFFu8]; // invalid type byte

        let mut value = vec![0x09u8];
        value.extend_from_slice(&(inner.len() as u32).to_le_bytes());
        value.extend_from_slice(&inner);

        let data = build_image_with_property("bad", &value);
        let mut reader = make_reader(data);
        let err = parse_image(&mut reader).unwrap_err();
        assert!(matches!(err, WzError::Custom(_)));
    }

    #[test]
    fn test_parse_unknown_extended_type_returns_string() {
        // An unknown type name falls through to the catch-all → WzProperty::String
        let inner: Vec<u8> = Vec::new();
        let value = build_extended_property("SomeUnknownType", &inner);
        let data = build_image_with_property("unk", &value);
        let mut reader = make_reader(data);
        let props = parse_image(&mut reader).unwrap();
        assert_eq!(props[0].1.as_str(), Some("SomeUnknownType"));
    }

    #[cfg(feature = "write")]
    #[test]
    fn test_parse_image_path_skips_string_siblings_and_caches_tags() {
        // Build via write_image so string deduplication creates 0x01 offset refs
        // for repeated "Property" / "Shape2D#Vector2D" tags and string values.
        let tree = vec![
            ("str_a".into(), WzProperty::String("HelloWorld".into())),
            ("str_b".into(), WzProperty::String("HelloWorld".into())),
            (
                "v1".into(),
                WzProperty::SubProperty {
                    properties: vec![
                        ("origin".into(), WzProperty::Vector { x: 1, y: 2 }),
                        ("lt".into(), WzProperty::Vector { x: 3, y: 4 }),
                    ],
                },
            ),
            (
                "target".into(),
                WzProperty::SubProperty {
                    properties: vec![("val".into(), WzProperty::Int(42))],
                },
            ),
        ];
        let mut writer = crate::wz::binary_writer::WzBinaryWriter::new(
            std::io::Cursor::new(Vec::new()),
            WZ_GMSIV,
            dummy_header(0),
        );
        crate::wz::image_writer::write_image(&mut writer, &tree).unwrap();
        let bytes = writer.into_inner().into_inner();

        let header = dummy_header(bytes.len() as u64);
        let mut reader = WzBinaryReader::new(
            std::io::Cursor::new(bytes.clone()),
            WZ_GMSIV,
            header.clone(),
            0,
        );
        let full = parse_image(&mut reader).unwrap();
        assert_eq!(full.len(), 4);

        let mut reader = WzBinaryReader::new(std::io::Cursor::new(bytes), WZ_GMSIV, header, 0);
        let found = parse_image_path(&mut reader, &["target", "val"]).unwrap();
        assert_eq!(found.and_then(|p| p.as_int()), Some(42));
    }

    #[test]
    fn test_parse_image_path_propagates_truncation_errors() {
        let data = nested_path_image();
        for len in 0..data.len() {
            let mut reader = make_reader(data[..len].to_vec());
            let res = parse_image_path(&mut reader, &["target", "info", "icon"]);
            assert!(
                !matches!(res, Ok(None)),
                "truncated IMG at len={len}/{} must not silently return Ok(None)",
                data.len()
            );
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn test_parse_image_lazy_zero_copy_rawdata_video_lua() {
        let tree = vec![
            (
                "raw".into(),
                WzProperty::RawData(Box::new(RawDataProperty {
                    raw_type: 1,
                    properties: vec![("k".into(), WzProperty::Int(9))],
                    data: vec![0xDE, 0xAD, 0xBE, 0xEF].into(),
                })),
            ),
            (
                "vid".into(),
                WzProperty::Video(Box::new(VideoProperty {
                    video_type: 2,
                    properties: vec![],
                    data_offset: 0,
                    data_length: 0,
                    mcv_header: None,
                    video_data: Some(vec![1, 2, 3, 4, 5].into()),
                })),
            ),
        ];
        let mut writer = crate::wz::binary_writer::WzBinaryWriter::new(
            std::io::Cursor::new(Vec::new()),
            [0; 4],
            dummy_header(0),
        );
        crate::wz::image_writer::write_image(&mut writer, &tree).unwrap();
        let bytes = writer.into_inner().into_inner();
        let src: std::sync::Arc<[u8]> = std::sync::Arc::from(bytes.as_slice());

        let mut reader = make_reader(bytes);
        let parsed = parse_image_lazy(&mut reader, src).unwrap();
        match &parsed[0].1 {
            WzProperty::RawData(r) => {
                assert!(r.data.is_lazy());
                assert_eq!(r.data, [0xDE, 0xAD, 0xBE, 0xEF]);
            }
            other => panic!("Expected RawData, got {:?}", other),
        }
        match &parsed[1].1 {
            WzProperty::Video(v) => {
                let vd = v.video_data.as_ref().unwrap();
                assert!(vd.is_lazy());
                assert_eq!(*vd, [1, 2, 3, 4, 5]);
            }
            other => panic!("Expected Video, got {:?}", other),
        }

        // Lua image lazy parse
        let lua_tree = vec![(
            "Script".into(),
            WzProperty::Lua(Box::new(vec![0x1B, 0x4C, 0x75, 0x61].into())),
        )];
        let mut writer = crate::wz::binary_writer::WzBinaryWriter::new(
            std::io::Cursor::new(Vec::new()),
            [0; 4],
            dummy_header(0),
        );
        crate::wz::image_writer::write_image(&mut writer, &lua_tree).unwrap();
        let lua_bytes = writer.into_inner().into_inner();
        let lua_src: std::sync::Arc<[u8]> = std::sync::Arc::from(lua_bytes.as_slice());
        let mut reader = make_reader(lua_bytes);
        let parsed_lua = parse_image_lazy(&mut reader, lua_src).unwrap();
        match &parsed_lua[0].1 {
            WzProperty::Lua(b) => {
                assert!(b.is_lazy());
                assert_eq!(b.as_bytes(), &[0x1B, 0x4C, 0x75, 0x61]);
            }
            other => panic!("Expected Lua, got {:?}", other),
        }
    }

    #[cfg(feature = "write")]
    #[test]
    fn test_parse_image_path_descends_into_canvas_rawdata_video() {
        let tree = vec![
            (
                "stand".into(),
                WzProperty::SubProperty {
                    properties: vec![(
                        "0".into(),
                        WzProperty::Canvas(Box::new(CanvasProperty {
                            width: 10,
                            height: 10,
                            format: WzPngFormat::Bgra8888,
                            scale: 0,
                            properties: vec![
                                ("origin".into(), WzProperty::Vector { x: 12, y: 34 }),
                                ("delay".into(), WzProperty::Int(120)),
                            ],
                            png_data: vec![0xAA, 0xBB, 0xCC].into(),
                        })),
                    )],
                },
            ),
            (
                "raw".into(),
                WzProperty::RawData(Box::new(RawDataProperty {
                    raw_type: 1,
                    properties: vec![("meta".into(), WzProperty::String("ok".into()))],
                    data: vec![1, 2, 3].into(),
                })),
            ),
            (
                "vid".into(),
                WzProperty::Video(Box::new(VideoProperty {
                    video_type: 1,
                    properties: vec![("fps".into(), WzProperty::Int(60))],
                    data_offset: 0,
                    data_length: 0,
                    mcv_header: None,
                    video_data: Some(vec![9, 8, 7].into()),
                })),
            ),
        ];
        let mut writer = crate::wz::binary_writer::WzBinaryWriter::new(
            std::io::Cursor::new(Vec::new()),
            [0; 4],
            dummy_header(0),
        );
        crate::wz::image_writer::write_image(&mut writer, &tree).unwrap();
        let bytes = writer.into_inner().into_inner();

        let origin = parse_image_path(&mut make_reader(bytes.clone()), &["stand", "0", "origin"])
            .unwrap()
            .unwrap();
        assert!(matches!(origin, WzProperty::Vector { x: 12, y: 34 }));

        let meta = parse_image_path(&mut make_reader(bytes.clone()), &["raw", "meta"])
            .unwrap()
            .unwrap();
        assert_eq!(meta.as_str(), Some("ok"));

        let fps = parse_image_path(&mut make_reader(bytes.clone()), &["vid", "fps"])
            .unwrap()
            .unwrap();
        assert_eq!(fps.as_int(), Some(60));

        assert!(
            parse_image_path(&mut make_reader(bytes), &["stand", "0", "missing"])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_parse_image_path_0x1b_header_iv_fallback() {
        // Build a 0x1B header image whose "Property" string is GMS-encrypted and stored after the list.
        let mut data = Vec::new();
        data.push(0x1B);
        let str_offset_pos = data.len();
        data.extend_from_slice(&0i32.to_le_bytes()); // patched below
        data.extend_from_slice(&0u16.to_le_bytes()); // val = 0
        data.push(1); // property count = 1
        data.push(0x00); // inline name
        data.extend_from_slice(&encode_ascii_with_iv("hp", WZ_GMSIV));
        data.push(0x03); // Int
        data.push(55); // value = 55
        let prop_str_offset = data.len() as i32;
        data.extend_from_slice(&encode_ascii_with_iv("Property", WZ_GMSIV));
        data[str_offset_pos..str_offset_pos + 4].copy_from_slice(&prop_str_offset.to_le_bytes());

        // Start with wrong (BMS) IV — locate_root_property_list must fall back to GMS.
        let mut reader = make_reader(data);
        let found = parse_image_path(&mut reader, &["hp"]).unwrap().unwrap();
        assert_eq!(found.as_int(), Some(55));
        assert_eq!(reader.wz_key.iv(), WZ_GMSIV);
    }

    #[cfg(feature = "write")]
    #[test]
    fn test_high_level_img_helpers_and_root_index() {
        let tree = vec![
            ("alpha".into(), WzProperty::Int(11)),
            (
                "beta".into(),
                WzProperty::SubProperty {
                    properties: vec![("inner".into(), WzProperty::String("hi".into()))],
                },
            ),
            (
                "gamma".into(),
                WzProperty::Canvas(Box::new(CanvasProperty {
                    width: 2,
                    height: 2,
                    format: WzPngFormat::Bgra8888,
                    scale: 0,
                    properties: vec![("origin".into(), WzProperty::Vector { x: 5, y: 6 })],
                    png_data: vec![0xAA, 0xBB, 0xCC, 0xDD].into(),
                })),
            ),
        ];
        let mut writer = crate::wz::binary_writer::WzBinaryWriter::new(
            Cursor::new(Vec::new()),
            WZ_GMSIV,
            dummy_header(0),
        );
        crate::wz::image_writer::write_image(&mut writer, &tree).unwrap();
        let bytes = writer.into_inner().into_inner();

        assert_eq!(detect_image_iv(&bytes, None).unwrap(), WZ_GMSIV);

        let parsed = parse_img_bytes(&bytes, Some(WZ_BMSCLASSIC_IV)).unwrap();
        assert_eq!(parsed.detected_iv, WZ_GMSIV);
        assert_eq!(parsed.properties.len(), 3);

        let arc: Arc<[u8]> = Arc::from(bytes.as_slice());
        let lazy = parse_img_lazy(Arc::clone(&arc), None).unwrap();
        assert_eq!(lazy.detected_iv, WZ_GMSIV);
        assert!(matches!(&lazy.properties[2].1, WzProperty::Canvas(c) if c.png_data.is_lazy()));

        let (origin, iv) =
            parse_img_path_lazy(Arc::clone(&arc), &["gamma", "origin"], None).unwrap();
        assert_eq!(iv, WZ_GMSIV);
        assert!(matches!(origin, Some(WzProperty::Vector { x: 5, y: 6 })));

        let (keys, iv) = parse_img_root_keys(&bytes, None).unwrap();
        assert_eq!(iv, WZ_GMSIV);
        assert_eq!(keys, vec!["alpha", "beta", "gamma"]);

        let (img_off, index, iv) = parse_img_root_index(&bytes, None).unwrap();
        assert_eq!(iv, WZ_GMSIV);
        assert_eq!(index.len(), 3);
        assert_eq!(index[2].name, "gamma");
        assert!(index[2].value_size > 0);

        let mut reader =
            WzBinaryReader::new(Cursor::new(&*arc), iv, WzHeader::dummy(arc.len() as u64), 0);
        let gamma = parse_image_value_at_lazy(
            &mut reader,
            Arc::clone(&arc),
            img_off,
            index[2].value_offset,
        )
        .unwrap()
        .unwrap();
        assert!(matches!(gamma, WzProperty::Canvas(c) if c.png_data.is_lazy() && c.width == 2));
    }
}
