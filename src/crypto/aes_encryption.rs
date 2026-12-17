//! AES-based encryption used for WZ key generation and packet encryption.
//!
//! Ported from MapleLib's `MapleAESEncryption.cs`.

use std::sync::{Arc, OnceLock, RwLock};

use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes256;

use super::constants::{trimmed_key_from, trimmed_user_key, WZ_GMSIV, WZ_MSEAIV};

const KEY_BLOCK_CHUNK: usize = 4096;
// Cap the process-wide built-in IV cache so an unusually large request falls
// back to a per-instance buffer instead of pinning tens of MB globally.
pub(crate) const MAX_CACHED_KEY_SIZE: usize = 1024 * 1024;

static ZERO_FAST_KEY: [u8; KEY_BLOCK_CHUNK] = [0u8; KEY_BLOCK_CHUNK];
static GMS_FAST_KEY: OnceLock<[u8; KEY_BLOCK_CHUNK]> = OnceLock::new();
static MSEA_FAST_KEY: OnceLock<[u8; KEY_BLOCK_CHUNK]> = OnceLock::new();
static GMS_EXTENDED_KEY: OnceLock<RwLock<Arc<[u8]>>> = OnceLock::new();
static MSEA_EXTENDED_KEY: OnceLock<RwLock<Arc<[u8]>>> = OnceLock::new();

fn expand_iv(iv: &[u8; 4]) -> [u8; 16] {
    let mut block = [0u8; 16];
    for i in 0..4 {
        block[i * 4..i * 4 + 4].copy_from_slice(iv);
    }
    block
}

fn fill_aes_blocks(buf: &mut [u8], iv: &[u8; 4], start_block: usize, user_key: Option<&[u8; 128]>) {
    let aes_key = match user_key {
        Some(uk) => trimmed_key_from(uk),
        None => trimmed_user_key(),
    };
    let cipher = Aes256::new((&aes_key).into());
    let end_block = buf.len() / 16;

    let mut prev_block = if start_block == 0 {
        let mut block = expand_iv(iv);
        cipher.encrypt_block((&mut block).into());
        buf[..16].copy_from_slice(&block);
        block
    } else {
        let mut block = [0u8; 16];
        let prev_start = (start_block - 1) * 16;
        block.copy_from_slice(&buf[prev_start..prev_start + 16]);
        block
    };

    let first_loop = if start_block == 0 { 1 } else { start_block };
    for i in first_loop..end_block {
        cipher.encrypt_block((&mut prev_block).into());
        buf[i * 16..(i + 1) * 16].copy_from_slice(&prev_block);
    }
}

fn build_fast_key(iv: [u8; 4]) -> [u8; KEY_BLOCK_CHUNK] {
    let mut buf = [0u8; KEY_BLOCK_CHUNK];
    fill_aes_blocks(&mut buf, &iv, 0, None);
    buf
}

pub(crate) fn zero_fast_key() -> &'static [u8] {
    &ZERO_FAST_KEY
}

pub(crate) fn builtin_fast_key(iv: [u8; 4]) -> Option<&'static [u8]> {
    if iv == WZ_GMSIV {
        Some(GMS_FAST_KEY.get_or_init(|| build_fast_key(WZ_GMSIV)))
    } else if iv == WZ_MSEAIV {
        Some(MSEA_FAST_KEY.get_or_init(|| build_fast_key(WZ_MSEAIV)))
    } else {
        None
    }
}

pub(crate) fn builtin_extended_key(iv: [u8; 4], min_size: usize) -> Option<Arc<[u8]>> {
    if min_size > MAX_CACHED_KEY_SIZE {
        return None;
    }

    let lock = if iv == WZ_GMSIV {
        let fast = GMS_FAST_KEY.get_or_init(|| build_fast_key(WZ_GMSIV));
        GMS_EXTENDED_KEY.get_or_init(|| RwLock::new(Arc::from(fast.as_slice())))
    } else if iv == WZ_MSEAIV {
        let fast = MSEA_FAST_KEY.get_or_init(|| build_fast_key(WZ_MSEAIV));
        MSEA_EXTENDED_KEY.get_or_init(|| RwLock::new(Arc::from(fast.as_slice())))
    } else {
        return None;
    };

    {
        let guard = lock.read().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= min_size {
            return Some(Arc::clone(&guard));
        }
    }

    let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= min_size {
        return Some(Arc::clone(&guard));
    }

    let target_len = min_size.div_ceil(KEY_BLOCK_CHUNK) * KEY_BLOCK_CHUNK;
    let mut buf = Vec::with_capacity(target_len);
    buf.extend_from_slice(&guard);
    extend_wz_key(&mut buf, &iv, min_size, None);
    let shared: Arc<[u8]> = Arc::from(buf);
    *guard = Arc::clone(&shared);
    Some(shared)
}

// Incrementally extends `buf` in 4096-byte chunks by continuing AES-ECB
// from the last full 16-byte block, avoiding regeneration from block 0.
pub fn extend_wz_key(buf: &mut Vec<u8>, iv: &[u8; 4], size: usize, user_key: Option<&[u8; 128]>) {
    if size == 0 || buf.len() >= size {
        return;
    }

    let target_len = size.div_ceil(KEY_BLOCK_CHUNK) * KEY_BLOCK_CHUNK;
    if iv == &[0u8; 4] {
        buf.resize(target_len, 0);
        return;
    }

    let valid_blocks = buf.len() / 16;
    buf.truncate(valid_blocks * 16);
    buf.resize(target_len, 0);
    fill_aes_blocks(buf, iv, valid_blocks, user_key);
}

// Key generation from `WzMutableKey`: repeatedly AES-ECB encrypts blocks.
// Block 0 = IV repeated 4x, Block N = previous encrypted block.
//
// When `user_key` is provided, it is used as the AES-256 key material
// (trimmed from 128 bytes to 32). Otherwise the standard `UserKey` is used.
pub fn generate_wz_key(iv: &[u8; 4], size: usize, user_key: Option<&[u8; 128]>) -> Vec<u8> {
    if size == 0 {
        return Vec::new();
    }
    if iv == &[0u8; 4] {
        return vec![0u8; size];
    }

    if user_key.is_none() {
        if size <= KEY_BLOCK_CHUNK {
            if let Some(fast) = builtin_fast_key(*iv) {
                return fast[..size].to_vec();
            }
        } else if let Some(ext) = builtin_extended_key(*iv, size) {
            return ext[..size].to_vec();
        }
    }

    let mut keys = Vec::new();
    if user_key.is_none() {
        if let Some(fast) = builtin_fast_key(*iv) {
            keys.extend_from_slice(fast);
        }
    }
    extend_wz_key(&mut keys, iv, size, user_key);
    keys.truncate(size);
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::constants::{WZ_BMSCLASSIC_IV, WZ_GMSIV};

    #[test]
    fn test_zero_iv_produces_zero_keys() {
        let keys = generate_wz_key(&WZ_BMSCLASSIC_IV, 256, None);
        assert!(keys.iter().all(|&b| b == 0));
    }

    #[test]
    fn test_gms_iv_produces_nonzero_keys() {
        let keys = generate_wz_key(&WZ_GMSIV, 256, None);
        assert!(!keys.iter().all(|&b| b == 0));
        assert_eq!(keys.len(), 256);
    }

    #[test]
    fn test_expand_iv() {
        let iv = [0x4D, 0x23, 0xC7, 0x2B];
        let block = expand_iv(&iv);
        assert_eq!(
            block,
            [
                0x4D, 0x23, 0xC7, 0x2B, 0x4D, 0x23, 0xC7, 0x2B, 0x4D, 0x23, 0xC7, 0x2B, 0x4D, 0x23,
                0xC7, 0x2B,
            ]
        );
    }

    #[test]
    fn test_gms_key_deterministic_snapshot() {
        // GMS key generation must produce identical output across runs
        let key1 = generate_wz_key(&WZ_GMSIV, 32, None);
        let key2 = generate_wz_key(&WZ_GMSIV, 32, None);
        assert_eq!(key1, key2);
        assert_eq!(key1.len(), 32);
        // First 16 bytes must be non-zero (encrypted IV block)
        assert!(key1[..16].iter().any(|&b| b != 0));
    }

    #[test]
    fn test_ems_key_differs_from_gms() {
        let gms = generate_wz_key(&WZ_GMSIV, 32, None);
        let ems = generate_wz_key(&crate::crypto::WZ_MSEAIV, 32, None);
        assert_ne!(gms, ems);
        assert!(ems[..16].iter().any(|&b| b != 0));
    }

    #[test]
    fn test_generate_wz_key_size_respected() {
        let key = generate_wz_key(&WZ_GMSIV, 100, None);
        assert_eq!(key.len(), 100);
        let key = generate_wz_key(&WZ_GMSIV, 1, None);
        assert_eq!(key.len(), 1);
        assert!(generate_wz_key(&WZ_GMSIV, 0, None).is_empty());
    }

    #[test]
    fn test_extend_wz_key_matches_full_generation() {
        let custom_iv = [0x12, 0x34, 0x56, 0x78];
        let full = generate_wz_key(&custom_iv, 10_000, None);

        let mut inc = Vec::new();
        extend_wz_key(&mut inc, &custom_iv, 64, None);
        assert_eq!(inc.len(), 4096);
        assert_eq!(&inc[..64], &full[..64]);

        extend_wz_key(&mut inc, &custom_iv, 5000, None);
        assert_eq!(inc.len(), 8192);
        assert_eq!(&inc[..5000], &full[..5000]);

        extend_wz_key(&mut inc, &custom_iv, 10_000, None);
        assert_eq!(inc.len(), 12_288);
        assert_eq!(&inc[..10_000], &full[..10_000]);
    }

    #[test]
    fn test_builtin_extended_cache_matches_incremental() {
        let mut manual = Vec::new();
        extend_wz_key(&mut manual, &WZ_GMSIV, 9000, None);

        let cached = generate_wz_key(&WZ_GMSIV, 9000, None);
        assert_eq!(cached.len(), 9000);
        assert_eq!(cached.as_slice(), &manual[..9000]);
    }

    #[test]
    fn test_builtin_extended_cache_respects_cap() {
        assert!(builtin_extended_key(WZ_GMSIV, MAX_CACHED_KEY_SIZE + 1).is_none());
    }
}
