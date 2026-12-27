//! Compact binary disk cache for extracted `64x64` premultiplied BGRA icons.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const CACHE_MAGIC: &[u8; 8] = b"LUMAICON";
const CACHE_VERSION: u32 = 1;
const MAX_CACHE_ENTRIES: usize = 512;
const MAX_ICON_DIM: u32 = 256;

/// Cached icon bitmap payload in top-down premultiplied BGRA format.
#[derive(Debug, Clone)]
pub struct CachedIcon {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Binary cache stored at `%LocalAppData%\luma\icons.cache`.
#[derive(Debug, Default)]
pub struct IconDiskCache {
    path: Option<PathBuf>,
    entries: HashMap<u64, (u64, CachedIcon)>,
    dirty: bool,
    unsaved_inserts: usize,
}

impl IconDiskCache {
    pub fn default_path() -> Option<PathBuf> {
        crate::indexer::luma_data_dir().map(|dir| dir.join("icons.cache"))
    }

    pub fn load_default() -> Self {
        match Self::default_path() {
            Some(path) => Self::load(path),
            None => Self::default(),
        }
    }

    /// Loads cache entries from disk; discards corrupt or outdated files safely.
    pub fn load(path: PathBuf) -> Self {
        let mut cache = Self {
            path: Some(path.clone()),
            entries: HashMap::new(),
            dirty: false,
            unsaved_inserts: 0,
        };

        let Ok(mut file) = File::open(&path) else {
            return cache;
        };
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            return cache;
        }

        if let Some(parsed) = decode_cache(&bytes) {
            cache.entries = parsed;
        }
        cache
    }

    pub fn get(&self, key_hash: u64, mtime_hash: u64) -> Option<CachedIcon> {
        let (stored_mtime, icon) = self.entries.get(&key_hash)?;
        if *stored_mtime == mtime_hash {
            Some(icon.clone())
        } else {
            None
        }
    }

    pub fn insert(&mut self, key_hash: u64, mtime_hash: u64, width: u32, height: u32, bgra: Vec<u8>) {
        if width == 0
            || height == 0
            || width > MAX_ICON_DIM
            || height > MAX_ICON_DIM
            || bgra.len() != (width as usize) * (height as usize) * 4
        {
            return;
        }

        if self.entries.len() >= MAX_CACHE_ENTRIES && !self.entries.contains_key(&key_hash) {
            if let Some(&evict_key) = self.entries.keys().next() {
                self.entries.remove(&evict_key);
            }
        }

        self.entries.insert(
            key_hash,
            (
                mtime_hash,
                CachedIcon {
                    width,
                    height,
                    bgra,
                },
            ),
        );
        self.dirty = true;
        self.unsaved_inserts += 1;
    }

    pub fn unsaved_inserts(&self) -> usize {
        self.unsaved_inserts
    }

    pub fn save_if_dirty(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let Some(path) = self.path.clone() else {
            self.dirty = false;
            self.unsaved_inserts = 0;
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let tmp = path.with_extension("cache.tmp");
        let encoded = encode_cache(&self.entries);
        {
            let mut file = File::create(&tmp)?;
            file.write_all(&encoded)?;
            file.flush()?;
            let _ = file.sync_data();
        }
        fs::rename(&tmp, &path)?;
        self.dirty = false;
        self.unsaved_inserts = 0;
        Ok(())
    }
}

/// Deterministic FNV-1a 64-bit hash of the canonical lowercase icon path.
pub fn hash_key(path: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.bytes() {
        hash ^= b.to_ascii_lowercase() as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Computes a lightweight modification fingerprint for cache invalidation.
pub fn compute_mtime_hash(path: &str) -> u64 {
    if path.starts_with("shell:") {
        return 0;
    }
    let Ok(meta) = fs::metadata(Path::new(path)) else {
        return 0;
    };
    let len = meta.len();
    let nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ len.rotate_left(17)
}

fn encode_cache(entries: &HashMap<u64, (u64, CachedIcon)>) -> Vec<u8> {
    let count = entries.len().min(MAX_CACHE_ENTRIES);
    let mut out = Vec::with_capacity(16 + count * (24 + 64 * 64 * 4));
    out.extend_from_slice(CACHE_MAGIC);
    out.extend_from_slice(&CACHE_VERSION.to_le_bytes());
    out.extend_from_slice(&(count as u32).to_le_bytes());

    for (&key_hash, (mtime_hash, icon)) in entries.iter().take(count) {
        out.extend_from_slice(&key_hash.to_le_bytes());
        out.extend_from_slice(&mtime_hash.to_le_bytes());
        out.extend_from_slice(&(icon.width as u16).to_le_bytes());
        out.extend_from_slice(&(icon.height as u16).to_le_bytes());
        out.extend_from_slice(&(icon.bgra.len() as u32).to_le_bytes());
        out.extend_from_slice(&icon.bgra);
    }
    out
}

fn decode_cache(bytes: &[u8]) -> Option<HashMap<u64, (u64, CachedIcon)>> {
    if bytes.len() < 16 {
        return None;
    }
    if &bytes[..8] != CACHE_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if version != CACHE_VERSION {
        return None;
    }
    let count = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as usize;
    if count > MAX_CACHE_ENTRIES {
        return None;
    }

    let mut pos = 16usize;
    let mut entries = HashMap::with_capacity(count);
    for _ in 0..count {
        if pos + 24 > bytes.len() {
            return None;
        }
        let key_hash = u64::from_le_bytes(bytes[pos..pos + 8].try_into().ok()?);
        let mtime_hash = u64::from_le_bytes(bytes[pos + 8..pos + 16].try_into().ok()?);
        let width = u16::from_le_bytes(bytes[pos + 16..pos + 18].try_into().ok()?) as u32;
        let height = u16::from_le_bytes(bytes[pos + 18..pos + 20].try_into().ok()?) as u32;
        let data_len = u32::from_le_bytes(bytes[pos + 20..pos + 24].try_into().ok()?) as usize;
        pos += 24;

        let expected_len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if width == 0
            || height == 0
            || width > MAX_ICON_DIM
            || height > MAX_ICON_DIM
            || data_len != expected_len
            || pos + data_len > bytes.len()
        {
            return None;
        }

        let bgra = bytes[pos..pos + data_len].to_vec();
        pos += data_len;
        entries.insert(
            key_hash,
            (
                mtime_hash,
                CachedIcon {
                    width,
                    height,
                    bgra,
                },
            ),
        );
    }

    if pos != bytes.len() {
        return None;
    }
    Some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip_and_corruption() {
        let mut map = HashMap::new();
        let key = hash_key("C:\\Apps\\Test.exe");
        map.insert(
            key,
            (
                42u64,
                CachedIcon {
                    width: 2,
                    height: 2,
                    bgra: vec![1, 2, 3, 255, 0, 0, 0, 0, 10, 20, 30, 128, 4, 5, 6, 255],
                },
            ),
        );
        let bytes = encode_cache(&map);
        let decoded = decode_cache(&bytes).expect("valid cache");
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[&key].0, 42);
        assert_eq!(decoded[&key].1.width, 2);

        // Corrupt header magic and truncated payload must be discarded.
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(decode_cache(&bad_magic).is_none());
        assert!(decode_cache(&bytes[..bytes.len() - 3]).is_none());
    }
}
