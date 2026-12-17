//! WZ binary reader — reads encrypted strings, compressed ints, and offsets.
//!
//! Ported from MapleLib's `WzBinaryReader.cs`.

use std::io::{Read, Seek, SeekFrom};

use super::error::{WzError, WzResult};
use super::header::WzHeader;
use super::keys::WzKey;
use crate::crypto::constants::WZ_OFFSET_CONSTANT;

/// Maximum bytes allocated in a single read (256 MiB).
///
/// Prevents OOM panics (which become WASM `unreachable` traps) from corrupted
/// size fields in a single WZ property or `.img` entry.
pub(crate) const MAX_READ: usize = 256 * 1024 * 1024;

pub struct WzBinaryReader<R: Read + Seek> {
    reader: R,
    pub wz_key: WzKey,
    pub hash: u32,
    pub header: WzHeader,
    pub start_offset: u64,
    /// When set, binary payloads (Canvas, Sound, RawData, Video, Lua) record
    /// `offset`/`len` into this shared buffer instead of copying. Set by
    /// [`parse_image_lazy`](crate::wz::image::parse_image_lazy); the buffer must
    /// be the same bytes this reader reads from, with index 0 = reader position 0.
    pub(crate) lazy_src: Option<std::sync::Arc<[u8]>>,
}

macro_rules! impl_read_le {
    ($($name:ident -> $ty:ty),+ $(,)?) => { $(
        pub fn $name(&mut self) -> WzResult<$ty> {
            let mut buf = [0u8; std::mem::size_of::<$ty>()];
            self.reader.read_exact(&mut buf)?;
            Ok(<$ty>::from_le_bytes(buf))
        }
    )+ };
}

impl<R: Read + Seek> WzBinaryReader<R> {
    pub fn new(reader: R, iv: [u8; 4], header: WzHeader, start_offset: u64) -> Self {
        WzBinaryReader {
            reader,
            wz_key: WzKey::new(iv),
            hash: 0,
            header,
            start_offset,
            lazy_src: None,
        }
    }

    pub fn position(&mut self) -> WzResult<u64> {
        Ok(self.reader.stream_position()?)
    }

    pub fn seek(&mut self, pos: u64) -> WzResult<()> {
        self.reader.seek(SeekFrom::Start(pos))?;
        Ok(())
    }

    pub fn available(&mut self) -> WzResult<u64> {
        let pos = self.position()?;
        let end = self.header.data_start as u64 + self.header.file_size;
        Ok(end.saturating_sub(pos))
    }

    // ── Primitive reads ──────────────────────────────────────────────

    impl_read_le! {
        read_u8  -> u8,
        read_u16 -> u16,
        read_i16 -> i16,
        read_u32 -> u32,
        read_i32 -> i32,
        read_i64 -> i64,
        read_f32 -> f32,
        read_f64 -> f64,
    }

    pub fn read_i8(&mut self) -> WzResult<i8> {
        Ok(self.read_u8()? as i8)
    }

    pub fn read_bytes(&mut self, len: usize) -> WzResult<Vec<u8>> {
        if len > MAX_READ {
            return Err(WzError::Custom(format!(
                "Read request too large: {} bytes (max {})",
                len, MAX_READ
            )));
        }
        let mut buf = vec![0u8; len];
        self.reader.read_exact(&mut buf)?;
        Ok(buf)
    }

    // ── WZ-specific compressed reads ─────────────────────────────────

    pub fn read_compressed_int(&mut self) -> WzResult<i32> {
        let indicator = self.read_i8()?;
        if indicator == -128 {
            self.read_i32()
        } else {
            Ok(indicator as i32)
        }
    }

    pub fn read_compressed_long(&mut self) -> WzResult<i64> {
        let indicator = self.read_i8()?;
        if indicator == -128 {
            self.read_i64()
        } else {
            Ok(indicator as i64)
        }
    }

    // ── WZ encrypted string reads ────────────────────────────────────

    pub fn read_wz_string(&mut self) -> WzResult<String> {
        let indicator = self.read_i8()?;
        if indicator >= 0 {
            self.read_wz_unicode_string(indicator)
        } else {
            self.read_wz_ascii_string(indicator)
        }
    }

    pub(crate) fn read_wz_string_into(&mut self, out: &mut String) -> WzResult<()> {
        out.clear();
        let indicator = self.read_i8()?;
        if indicator >= 0 {
            self.read_wz_unicode_string_into(indicator, out)
        } else {
            self.read_wz_ascii_string_into(indicator, out)
        }
    }

    fn read_unicode_len(&mut self, indicator: i8) -> WzResult<usize> {
        let length = if indicator == 127 {
            let len = self.read_i32()?;
            if len <= 0 {
                return Ok(0);
            }
            len as usize
        } else {
            indicator as usize
        };
        if length > super::MAX_WZ_STRING_LEN {
            return Err(WzError::Custom(format!(
                "Unicode string length too large: {}",
                length
            )));
        }
        Ok(length)
    }

    fn read_ascii_len(&mut self, indicator: i8) -> WzResult<usize> {
        let length = if indicator == -128 {
            let len = self.read_i32()?;
            if len <= 0 {
                return Ok(0);
            }
            len as usize
        } else {
            -(indicator as i32) as usize
        };
        if length > super::MAX_WZ_STRING_LEN {
            return Err(WzError::Custom(format!(
                "ASCII string length too large: {}",
                length
            )));
        }
        Ok(length)
    }

    fn read_wz_unicode_string(&mut self, indicator: i8) -> WzResult<String> {
        let length = self.read_unicode_len(indicator)?;
        if length == 0 {
            return Ok(String::new());
        }
        let mut out = String::with_capacity(length);
        self.decode_wz_unicode_into(length, &mut out)?;
        Ok(out)
    }

    fn read_wz_unicode_string_into(&mut self, indicator: i8, out: &mut String) -> WzResult<()> {
        let length = self.read_unicode_len(indicator)?;
        if length == 0 {
            return Ok(());
        }
        self.decode_wz_unicode_into(length, out)
    }

    fn decode_wz_unicode_into(&mut self, length: usize, out: &mut String) -> WzResult<()> {
        const STACK_CHARS: usize = 64;
        let byte_len = length * 2;
        if length <= STACK_CHARS {
            let mut raw = [0u8; STACK_CHARS * 2];
            let mut units = [0u16; STACK_CHARS];
            self.reader.read_exact(&mut raw[..byte_len])?;
            decrypt_unicode_bytes(&raw[..byte_len], &mut units[..length], &mut self.wz_key);
            push_utf16_lossy(out, &units[..length]);
        } else {
            let raw = self.read_bytes(byte_len)?;
            let mut units = vec![0u16; length];
            decrypt_unicode_bytes(&raw, &mut units, &mut self.wz_key);
            push_utf16_lossy(out, &units);
        }
        Ok(())
    }

    fn read_wz_ascii_string(&mut self, indicator: i8) -> WzResult<String> {
        const STACK_BYTES: usize = 64;
        let length = self.read_ascii_len(indicator)?;
        if length == 0 {
            return Ok(String::new());
        }

        if length <= STACK_BYTES {
            let mut stack = [0u8; STACK_BYTES];
            let slice = &mut stack[..length];
            self.reader.read_exact(slice)?;
            decrypt_ascii_in_place(slice, &mut self.wz_key);
            Ok(match std::str::from_utf8(slice) {
                Ok(s) => s.to_owned(),
                Err(_) => String::from_utf8_lossy(slice).into_owned(),
            })
        } else {
            let mut bytes = self.read_bytes(length)?;
            decrypt_ascii_in_place(&mut bytes, &mut self.wz_key);
            Ok(match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
            })
        }
    }

    fn read_wz_ascii_string_into(&mut self, indicator: i8, out: &mut String) -> WzResult<()> {
        const STACK_BYTES: usize = 64;
        let length = self.read_ascii_len(indicator)?;
        if length == 0 {
            return Ok(());
        }

        if length <= STACK_BYTES {
            let mut stack = [0u8; STACK_BYTES];
            let slice = &mut stack[..length];
            self.reader.read_exact(slice)?;
            decrypt_ascii_in_place(slice, &mut self.wz_key);
            push_utf8_lossy(out, slice);
        } else {
            let mut bytes = self.read_bytes(length)?;
            decrypt_ascii_in_place(&mut bytes, &mut self.wz_key);
            push_utf8_lossy(out, &bytes);
        }
        Ok(())
    }

    pub fn skip_wz_string(&mut self) -> WzResult<()> {
        let indicator = self.read_i8()?;
        let byte_len = if indicator >= 0 {
            self.read_unicode_len(indicator)? * 2
        } else {
            self.read_ascii_len(indicator)?
        };
        if byte_len > 0 {
            self.reader.seek(SeekFrom::Current(byte_len as i64))?;
        }
        Ok(())
    }

    // C#'s `ReadStringAtOffset()`: adjusts by start_offset for embedded sub-files.
    pub fn read_string_at_offset(&mut self, offset: u64) -> WzResult<String> {
        let saved = self.position()?;
        let target = offset.checked_sub(self.start_offset).ok_or_else(|| {
            WzError::Custom(format!(
                "String offset {} is before start_offset {}",
                offset, self.start_offset
            ))
        })?;
        self.seek(target)?;
        let res = self.read_wz_string();
        self.seek(saved)?;
        res
    }

    pub(crate) fn read_string_at_offset_into(
        &mut self,
        offset: u64,
        out: &mut String,
    ) -> WzResult<()> {
        let saved = self.position()?;
        let target = offset.checked_sub(self.start_offset).ok_or_else(|| {
            WzError::Custom(format!(
                "String offset {} is before start_offset {}",
                offset, self.start_offset
            ))
        })?;
        self.seek(target)?;
        let res = self.read_wz_string_into(out);
        self.seek(saved)?;
        res
    }

    // Type byte: 0x00|0x73 = inline string, 0x01|0x1B = string at offset, else empty
    pub fn read_string_block(&mut self, offset: u64) -> WzResult<String> {
        let type_byte = self.read_u8()?;
        match type_byte {
            0x00 | 0x73 => self.read_wz_string(),
            0x01 | 0x1B => {
                let str_offset = self.read_i32()?;
                self.read_string_at_offset(offset.wrapping_add(str_offset as i64 as u64))
            }
            _ => Ok(String::new()),
        }
    }

    pub(crate) fn read_string_block_into(&mut self, offset: u64, out: &mut String) -> WzResult<()> {
        let type_byte = self.read_u8()?;
        match type_byte {
            0x00 | 0x73 => self.read_wz_string_into(out),
            0x01 | 0x1B => {
                let str_offset = self.read_i32()?;
                self.read_string_at_offset_into(offset.wrapping_add(str_offset as i64 as u64), out)
            }
            _ => {
                out.clear();
                Ok(())
            }
        }
    }

    pub fn skip_string_block(&mut self) -> WzResult<()> {
        let type_byte = self.read_u8()?;
        match type_byte {
            0x00 | 0x73 => self.skip_wz_string(),
            0x01 | 0x1B => {
                self.read_i32()?;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    // ── WZ offset decryption ─────────────────────────────────────────

    pub fn read_wz_offset(&mut self) -> WzResult<u64> {
        let cur_pos = self.position()? as u32;
        let fstart = self.header.data_start;

        let mut offset = (cur_pos.wrapping_sub(fstart)) ^ 0xFFFF_FFFF;
        offset = offset.wrapping_mul(self.hash);
        offset = offset.wrapping_sub(WZ_OFFSET_CONSTANT);
        offset = offset.rotate_left(offset & 0x1F);

        let encrypted = self.read_u32()?;
        offset ^= encrypted;
        offset = offset.wrapping_add(fstart.wrapping_mul(2));

        Ok(offset as u64 + self.start_offset)
    }
}

fn decrypt_ascii_in_place(bytes: &mut [u8], wz_key: &mut WzKey) {
    let mut mask: u8 = super::WZ_ASCII_MASK_INIT;
    if wz_key.is_zero() {
        for byte in bytes.iter_mut() {
            *byte ^= mask;
            mask = mask.wrapping_add(1);
        }
    } else {
        wz_key.ensure_size(bytes.len());
        let key = &wz_key.as_slice()[..bytes.len()];
        for (byte, &k) in bytes.iter_mut().zip(key.iter()) {
            *byte ^= mask ^ k;
            mask = mask.wrapping_add(1);
        }
    }
}

fn decrypt_unicode_bytes(raw: &[u8], out_units: &mut [u16], wz_key: &mut WzKey) {
    let mut mask: u16 = super::WZ_UNICODE_MASK_INIT;
    if wz_key.is_zero() {
        for (chunk, dst) in raw.chunks_exact(2).zip(out_units.iter_mut()) {
            let encrypted = u16::from_le_bytes([chunk[0], chunk[1]]);
            *dst = encrypted ^ mask;
            mask = mask.wrapping_add(1);
        }
    } else {
        wz_key.ensure_size(raw.len());
        let key = &wz_key.as_slice()[..raw.len()];
        for ((chunk, key_chunk), dst) in raw
            .chunks_exact(2)
            .zip(key.chunks_exact(2))
            .zip(out_units.iter_mut())
        {
            let encrypted = u16::from_le_bytes([chunk[0], chunk[1]]);
            let key_word = u16::from_le_bytes([key_chunk[0], key_chunk[1]]);
            *dst = encrypted ^ mask ^ key_word;
            mask = mask.wrapping_add(1);
        }
    }
}

fn push_utf8_lossy(out: &mut String, bytes: &[u8]) {
    match std::str::from_utf8(bytes) {
        Ok(s) => out.push_str(s),
        Err(_) => out.push_str(&String::from_utf8_lossy(bytes)),
    }
}

fn push_utf16_lossy(out: &mut String, units: &[u16]) {
    out.extend(
        char::decode_utf16(units.iter().copied()).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wz::test_utils::*;
    use std::io::Cursor;

    // ── Compressed int (existing) ──────────────────────────────────

    #[test]
    fn test_read_compressed_int_small() {
        let mut reader = make_reader(vec![42]); // indicator = 42
        assert_eq!(reader.read_compressed_int().unwrap(), 42);
    }

    #[test]
    fn test_read_compressed_int_large() {
        let mut data = vec![0x80u8]; // indicator = -128 → read i32
        data.extend_from_slice(&1000i32.to_le_bytes());
        let mut reader = make_reader(data);
        assert_eq!(reader.read_compressed_int().unwrap(), 1000);
    }

    #[test]
    fn test_read_compressed_int_negative() {
        let mut reader = make_reader(vec![0xFE]); // -2 as i8
        assert_eq!(reader.read_compressed_int().unwrap(), -2);
    }

    // ── Compressed long ────────────────────────────────────────────

    #[test]
    fn test_read_compressed_long_small() {
        let mut reader = make_reader(vec![42]);
        assert_eq!(reader.read_compressed_long().unwrap(), 42i64);
    }

    #[test]
    fn test_read_compressed_long_large() {
        let mut data = vec![0x80u8]; // indicator = -128 → read i64
        data.extend_from_slice(&999_999_999i64.to_le_bytes());
        let mut reader = make_reader(data);
        assert_eq!(reader.read_compressed_long().unwrap(), 999_999_999);
    }

    #[test]
    fn test_read_compressed_long_negative() {
        let mut reader = make_reader(vec![0xFDu8]); // -3 as i8
        assert_eq!(reader.read_compressed_long().unwrap(), -3i64);
    }

    // ── ASCII string (BMS zero-key) ────────────────────────────────

    #[test]
    fn test_read_wz_string_ascii_short() {
        // Encode "Hi" with BMS zero-key
        let data = encode_wz_ascii("Hi");
        let mut reader = make_reader(data);
        assert_eq!(reader.read_wz_string().unwrap(), "Hi");
    }

    #[test]
    fn test_read_wz_string_ascii_property() {
        let data = encode_wz_ascii("Property");
        let mut reader = make_reader(data);
        assert_eq!(reader.read_wz_string().unwrap(), "Property");
    }

    #[test]
    fn test_read_wz_string_ascii_long_indicator() {
        // indicator = -128 (0x80), then i32 length, then encrypted bytes
        let s = "TestLongString";
        let len = s.len() as i32;
        let mut data = vec![0x80u8];
        data.extend_from_slice(&len.to_le_bytes());
        let mut mask: u8 = 0xAA;
        for b in s.bytes() {
            data.push(b ^ mask);
            mask = mask.wrapping_add(1);
        }
        let mut reader = make_reader(data);
        assert_eq!(reader.read_wz_string().unwrap(), s);
    }

    // ── Unicode string (BMS zero-key) ──────────────────────────────

    #[test]
    fn test_read_wz_string_unicode_short() {
        let data = encode_wz_unicode("AB");
        let mut reader = make_reader(data);
        assert_eq!(reader.read_wz_string().unwrap(), "AB");
    }

    #[test]
    fn test_read_wz_string_unicode_single_char() {
        let data = encode_wz_unicode("X");
        let mut reader = make_reader(data);
        assert_eq!(reader.read_wz_string().unwrap(), "X");
    }

    // ── String block ───────────────────────────────────────────────

    #[test]
    fn test_read_string_block_inline_0x73() {
        // type=0x73 → inline WZ string
        let mut data = vec![0x73u8];
        data.extend_from_slice(&encode_wz_ascii("Hello"));
        let mut reader = make_reader(data);
        assert_eq!(reader.read_string_block(0).unwrap(), "Hello");
    }

    #[test]
    fn test_read_string_block_inline_0x00() {
        let mut data = vec![0x00u8];
        data.extend_from_slice(&encode_wz_ascii("Test"));
        let mut reader = make_reader(data);
        assert_eq!(reader.read_string_block(0).unwrap(), "Test");
    }

    #[test]
    fn test_read_string_block_unknown_type_returns_empty() {
        let data = vec![0xFFu8];
        let mut reader = make_reader(data);
        assert_eq!(reader.read_string_block(0).unwrap(), "");
    }

    #[test]
    fn test_read_string_block_offset_0x01() {
        // Layout: [type=0x01 at pos 0] [offset i32 at pos 1..5] [...padding...] [string at pos 10]
        // We set base_offset=0, and the i32 offset value = 10
        // So it reads string at position (0 + 10) - start_offset(0) = 10
        let target_str = encode_wz_ascii("AtOffset");
        let mut data = vec![0x01u8];
        data.extend_from_slice(&10i32.to_le_bytes()); // offset = 10
                                                      // Pad to position 10
        while data.len() < 10 {
            data.push(0x00);
        }
        data.extend_from_slice(&target_str);
        let mut reader = make_reader(data);
        assert_eq!(reader.read_string_block(0).unwrap(), "AtOffset");
    }

    // ── Position / seek / available ────────────────────────────────

    #[test]
    fn test_position_starts_at_zero() {
        let mut reader = make_reader(vec![0; 10]);
        assert_eq!(reader.position().unwrap(), 0);
    }

    #[test]
    fn test_seek_and_position_roundtrip() {
        let mut reader = make_reader(vec![0; 100]);
        reader.seek(42).unwrap();
        assert_eq!(reader.position().unwrap(), 42);
        reader.seek(0).unwrap();
        assert_eq!(reader.position().unwrap(), 0);
    }

    #[test]
    fn test_available_full() {
        // file_size=100, data_start=0, pos=0 → available = 0+100-0 = 100
        let mut reader = make_reader_with_header(vec![0; 100], 0, 100);
        assert_eq!(reader.available().unwrap(), 100);
    }

    #[test]
    fn test_available_after_read() {
        let mut reader = make_reader_with_header(vec![0; 100], 0, 100);
        reader.read_u8().unwrap(); // consume 1 byte
        assert_eq!(reader.available().unwrap(), 99);
    }

    #[test]
    fn test_available_with_data_start() {
        // file_size=50, data_start=10, pos=0 → end = 10+50=60, available = 60-0=60
        let mut reader = make_reader_with_header(vec![0; 100], 10, 50);
        assert_eq!(reader.available().unwrap(), 60);
    }

    // ── WZ offset decryption ───────────────────────────────────────

    // ── read_string_at_offset ─────────────────────────────────────

    #[test]
    fn test_read_string_at_offset() {
        let encoded = encode_wz_ascii("TargetString");
        let mut data = vec![0u8; 20];
        data.extend_from_slice(&encoded);
        data.extend_from_slice(&[0u8; 10]); // trailing padding

        let mut reader = make_reader(data);
        reader.seek(5).unwrap();
        let result = reader.read_string_at_offset(20).unwrap();
        assert_eq!(result, "TargetString");
        // Position restored
        assert_eq!(reader.position().unwrap(), 5);
    }

    #[test]
    fn test_read_string_at_offset_with_start_offset() {
        // String at buffer position 10. start_offset=5, so caller passes offset=15.
        let encoded = encode_wz_ascii("Offset");
        let mut data = vec![0u8; 10];
        data.extend_from_slice(&encoded);
        let header = dummy_header(data.len() as u64);
        let mut reader = WzBinaryReader::new(Cursor::new(data), [0; 4], header, 5);
        let result = reader.read_string_at_offset(15).unwrap();
        assert_eq!(result, "Offset");
    }

    #[test]
    fn test_read_wz_offset_deterministic() {
        // Set up: data_start=60, hash=713421, position at byte 60
        // We need 4 bytes of encrypted offset data at position 60
        let fstart: u32 = 60;
        let hash: u32 = 713421;

        // Calculate expected intermediate values:
        // cur_pos = 60, offset = (60-60) ^ 0xFFFFFFFF = 0xFFFFFFFF
        // offset *= 713421 (wrapping) → some value
        // offset -= WZ_OFFSET_CONSTANT → some value
        // offset = rotate_left(offset, offset & 0x1F)
        // Then we pick encrypted=0 so offset ^= 0 is unchanged
        // offset += fstart * 2 = 120

        let mut offset: u32 = (fstart.wrapping_sub(fstart)) ^ 0xFFFF_FFFF;
        offset = offset.wrapping_mul(hash);
        offset = offset.wrapping_sub(WZ_OFFSET_CONSTANT);
        offset = offset.rotate_left(offset & 0x1F);
        let pre_xor = offset;
        // If encrypted_u32 = 0, final = pre_xor + fstart*2
        let expected = pre_xor.wrapping_add(fstart.wrapping_mul(2)) as u64;

        // Build data: 60 bytes of padding + 4 bytes of encrypted offset (0)
        let data = vec![0u8; 64];
        // encrypted u32 = 0 (already zero)

        let mut reader = make_reader_with_header(data.clone(), fstart, data.len() as u64);
        reader.hash = hash;
        reader.seek(fstart as u64).unwrap();
        let result = reader.read_wz_offset().unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn test_read_wz_string_long_ascii_and_unicode() {
        let long_ascii: String = (0..100).map(|i| (b'a' + (i % 26) as u8) as char).collect();
        let mut data = encode_wz_ascii(&long_ascii);
        let long_unicode: String = "枫之谷".repeat(30); // 90 UTF-16 code units (> 64 stack buf)
        data.extend_from_slice(&encode_wz_unicode(&long_unicode));

        let mut reader = make_reader(data);
        assert_eq!(reader.read_wz_string().unwrap(), long_ascii);
        assert_eq!(reader.read_wz_string().unwrap(), long_unicode);
    }

    #[test]
    fn test_read_wz_string_into_and_skip_string_block() {
        let mut data = Vec::new();
        // Inline ASCII block (0x00)
        data.push(0x00);
        data.extend_from_slice(&encode_wz_ascii("FirstKey"));
        // Offset-ref block (0x01) pointing to inline string at byte 1
        data.push(0x01);
        data.extend_from_slice(&1i32.to_le_bytes());
        // Inline Unicode block (0x73)
        data.push(0x73);
        data.extend_from_slice(&encode_wz_unicode("测试键"));
        // Trailing sentinel byte
        data.push(0xAB);

        let mut reader = make_reader(data.clone());
        let mut buf = String::new();
        reader.read_string_block_into(0, &mut buf).unwrap();
        assert_eq!(buf, "FirstKey");
        reader.read_string_block_into(0, &mut buf).unwrap();
        assert_eq!(buf, "FirstKey");
        reader.read_string_block_into(0, &mut buf).unwrap();
        assert_eq!(buf, "测试键");
        assert_eq!(reader.read_u8().unwrap(), 0xAB);

        let mut skipper = make_reader(data);
        skipper.skip_string_block().unwrap();
        skipper.skip_string_block().unwrap();
        skipper.skip_string_block().unwrap();
        assert_eq!(skipper.read_u8().unwrap(), 0xAB);
    }

    #[test]
    fn test_read_string_at_offset_restores_position_on_error() {
        let mut data = vec![0u8; 10];
        data.push(0x80); // ASCII long indicator with missing i32 length -> UnexpectedEof
        let mut reader = make_reader(data);
        reader.seek(4).unwrap();
        assert!(reader.read_string_at_offset(10).is_err());
        assert_eq!(reader.position().unwrap(), 4);

        let header = dummy_header(16);
        let mut offset_reader = WzBinaryReader::new(Cursor::new(vec![0u8; 16]), [0; 4], header, 10);
        assert!(offset_reader.read_string_at_offset(5).is_err());
    }
}
